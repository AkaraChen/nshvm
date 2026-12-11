use std::env;
use std::fs;
use std::path::Path;

use clap::{Parser, Subcommand};

use crate::paths::Paths;
use crate::release::{download_and_install, ReleaseSource};
use crate::self_update;
use crate::version::{read_version_file, resolve_version, Version};
use crate::Result;

#[derive(Debug, Parser)]
#[command(name = "nshvm", version, about = "Version manager for nsh")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install a specific nsh version or the latest release
    Install {
        #[arg(conflicts_with = "latest", required_unless_present = "latest")]
        version: Option<String>,
        #[arg(long)]
        latest: bool,
    },
    /// Print the PATH directory for an installed nsh version
    Use { version: Option<String> },
    /// List locally installed versions
    List,
    /// List available remote versions from GitHub Releases
    ListRemote {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show the currently resolved nsh version
    Current,
    /// Show or set the default nsh version
    Default { version: Option<String> },
    /// Uninstall an installed nsh version
    Uninstall { version: String },
    /// Check for or install updates to nshvm itself
    SelfUpdate {
        /// Only check whether a newer version is available without installing
        #[arg(long)]
        check: bool,
        /// Target a specific nshvm version
        #[arg(long)]
        version: Option<String>,
    },
}

pub fn execute(
    command: Command,
    paths: &Paths,
    source: &ReleaseSource,
    cwd: &Path,
    env_version: Option<&str>,
) -> Result<String> {
    match command {
        Command::Install { version, latest } => {
            let v = if latest {
                source.fetch_latest()?
            } else {
                Version::parse(version.as_deref().unwrap_or(""))?
            };
            if let Some(dir) = paths.installed_bin_dir(&v) {
                return Ok(format!("nsh v{v} is already installed ({})", dir.display()));
            }
            let dir = download_and_install(source, &v, paths, env::consts::OS, env::consts::ARCH)?;
            Ok(format!("Installed nsh v{v} to {}", dir.display()))
        }
        Command::Use { version } => {
            let v = match version {
                Some(raw) => Version::parse(&raw)?,
                None => resolve_version(env_version, cwd, &paths.default_file())?.0,
            };
            let dir = paths
                .installed_bin_dir(&v)
                .ok_or_else(|| not_installed(&v, paths))?;
            Ok(format!("Using nsh v{v}\nAdd to PATH: {}", dir.display()))
        }
        Command::List => {
            let installed = paths.list_installed()?;
            if installed.is_empty() {
                return Ok("No versions installed.".to_string());
            }
            let def = read_version_file(&paths.default_file()).ok();
            let lines: Vec<String> = installed
                .into_iter()
                .map(|v| {
                    if def == Some(v) {
                        format!("v{v} (default)")
                    } else {
                        format!("v{v}")
                    }
                })
                .collect();
            Ok(lines.join("\n"))
        }
        Command::ListRemote { limit } => {
            let releases = source.fetch_releases(limit)?;
            if releases.is_empty() {
                return Ok("No remote versions found.".to_string());
            }
            let lines: Vec<String> = releases.into_iter().map(|v| format!("v{v}")).collect();
            Ok(lines.join("\n"))
        }
        Command::Current => {
            let (v, from) = resolve_version(env_version, cwd, &paths.default_file())?;
            let note = if paths.installed_bin_dir(&v).is_some() {
                ""
            } else {
                ", not installed"
            };
            Ok(format!("v{v} ({from}{note})"))
        }
        Command::Default { version: None } => {
            let path = paths.default_file();
            if !path.is_file() {
                return Err("no default version set; run `nshvm default <version>`".to_string());
            }
            Ok(format!("v{}", read_version_file(&path)?))
        }
        Command::Default { version: Some(raw) } => {
            let v = Version::parse(&raw)?;
            if paths.installed_bin_dir(&v).is_none() {
                return Err(not_installed(&v, paths));
            }
            fs::create_dir_all(&paths.config_dir).map_err(|e| format!("create config dir: {e}"))?;
            fs::write(paths.default_file(), format!("{v}\n"))
                .map_err(|e| format!("write default: {e}"))?;
            Ok(format!("Default version set to v{v}"))
        }
        Command::Uninstall { version } => {
            let v = Version::parse(&version)?;
            if paths.installed_bin_dir(&v).is_none() {
                return Err(not_installed(&v, paths));
            }
            fs::remove_dir_all(paths.version_dir(&v))
                .map_err(|e| format!("remove version: {e}"))?;
            Ok(format!("Uninstalled nsh v{v}"))
        }
        Command::SelfUpdate { check, version } => {
            self_update::run_from_env(check, version.as_deref())
        }
    }
}

fn not_installed(target: &Version, paths: &Paths) -> String {
    let installed = paths.list_installed().unwrap_or_default();
    let list = if installed.is_empty() {
        "(none)".to_string()
    } else {
        installed
            .into_iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("nsh v{target} is not installed. Installed versions: {list}. Run `nshvm install {target}` first.")
}
