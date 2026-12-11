use std::env;
use std::fs;
use std::path::Path;

use clap::{Parser, Subcommand};

use crate::paths::{update_symlink, Paths};
use crate::release::{download_and_install, ReleaseSource};
use crate::self_update;
use crate::shell::{configure_rc, Shell};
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
    /// Activate an installed nsh version for the current shell
    Use {
        version: Option<String>,
        /// Suppress output if the active version is already unchanged
        #[arg(long)]
        silent_if_unchanged: bool,
    },
    /// Print shell initialization script to configure PATH and optional cd hook
    Env {
        /// Target shell (auto-detected if omitted)
        #[arg(long, value_enum)]
        shell: Option<Shell>,
        /// Automatically run `nshvm use` when entering a directory with `.nsh_version`
        #[arg(long)]
        use_on_cd: bool,
    },
    /// Automatically configure shell rc file with nshvm initialization block
    #[command(visible_alias = "setup")]
    Init {
        /// Target shell (auto-detected if omitted)
        #[arg(long, value_enum)]
        shell: Option<Shell>,
        /// Enable automatic version switching on directory change
        #[arg(long)]
        use_on_cd: bool,
        /// Show planned changes without modifying any files
        #[arg(long)]
        dry_run: bool,
        /// Remove the nshvm initialization block from the shell rc file
        #[arg(long, alias = "clean", alias = "remove")]
        uninstall: bool,
    },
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
        Command::Use {
            version,
            silent_if_unchanged,
        } => {
            let v = match version {
                Some(raw) => Version::parse(&raw)?,
                None => resolve_version(env_version, cwd, &paths.default_file())?.0,
            };
            let dir = paths
                .installed_bin_dir(&v)
                .ok_or_else(|| not_installed(&v, paths))?;
            if let Some(multishell_path) = Paths::multishell_path_from_env() {
                let unchanged =
                    fs::read_link(&multishell_path).ok().as_deref() == Some(dir.as_path());
                if unchanged && silent_if_unchanged {
                    return Ok(String::new());
                }
                update_symlink(&multishell_path, &dir)?;
                return Ok(format!("Using nsh v{v}"));
            }
            update_symlink(&paths.current_link(), &dir)?;
            Ok(format!("Using nsh v{v}\nAdd to PATH: {}", dir.display()))
        }
        Command::Env { shell, use_on_cd } => {
            let shell = match shell {
                Some(s) => s,
                None => Shell::detect_from_env()?,
            };
            let multishell_path = paths.next_multishell_path()?;
            if let Ok((v, _)) = resolve_version(env_version, cwd, &paths.default_file()) {
                if let Some(bin_dir) = paths.installed_bin_dir(&v) {
                    update_symlink(&multishell_path, &bin_dir)?;
                }
            }
            Ok(shell.env_script(&multishell_path, use_on_cd))
        }
        Command::Init {
            shell,
            use_on_cd,
            dry_run,
            uninstall,
        } => {
            let shell = match shell {
                Some(s) => s,
                None => Shell::detect_from_env()?,
            };
            let rc_path = shell.rc_path()?;
            configure_rc(shell, &rc_path, use_on_cd, dry_run, uninstall)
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
            let dir = paths
                .installed_bin_dir(&v)
                .ok_or_else(|| not_installed(&v, paths))?;
            fs::create_dir_all(&paths.config_dir).map_err(|e| format!("create config dir: {e}"))?;
            fs::write(paths.default_file(), format!("{v}\n"))
                .map_err(|e| format!("write default: {e}"))?;
            update_symlink(&paths.current_link(), &dir)?;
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
