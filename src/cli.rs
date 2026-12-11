use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;

use clap::{Parser, Subcommand};

use crate::alias::{
    get_alias, list_aliases, remove_alias, resolve_alias_chain, set_alias, DEFAULT_ALIAS,
};
use crate::paths::{update_symlink, Paths};
use crate::release::{download_and_install, install_versions, InstallOutcome, ReleaseSource};
use crate::self_update;
use crate::shell::{configure_rc, Shell};
use crate::version::{highest_matching, resolve_version_spec, Version, VersionSpec};
use crate::Result;

#[derive(Debug, Parser)]
#[command(name = "nshvm", version, about = "Version manager for nsh")]
pub struct Cli {
    /// GitHub personal access token for API and download requests
    #[arg(long, global = true)]
    pub token: Option<String>,
    /// Proxy URL for HTTP/HTTPS requests (e.g. http://127.0.0.1:7890)
    #[arg(long, global = true)]
    pub proxy: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install one or more nsh versions, semver ranges, aliases, lts, or the latest release
    Install {
        #[arg(
            conflicts_with = "latest",
            required_unless_present = "latest",
            num_args = 1..
        )]
        versions: Vec<String>,
        #[arg(long)]
        latest: bool,
    },
    /// Activate an nsh version for the current shell (auto-installs if missing)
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
    /// Manage version aliases (list, show, or set)
    Alias {
        /// Alias name (omit to list all aliases)
        name: Option<String>,
        /// Target version, semver range, latest, lts, or another alias
        version: Option<String>,
    },
    /// Remove a version alias
    Unalias {
        /// Alias name to remove
        name: String,
    },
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

struct ResolvedSpec {
    version: Version,
    aliases: Vec<String>,
}

pub fn execute(
    command: Command,
    paths: &Paths,
    source: &ReleaseSource,
    cwd: &Path,
    env_version: Option<&str>,
) -> Result<String> {
    match command {
        Command::Install { versions, latest } => {
            let targets = if latest {
                vec![resolve_spec(VersionSpec::Latest, paths, source, true)?.version]
            } else {
                let mut seen = HashSet::new();
                let mut parsed = Vec::with_capacity(versions.len());
                for raw in versions {
                    let spec = VersionSpec::parse(&raw)?;
                    let v = resolve_spec(spec, paths, source, true)?.version;
                    if seen.insert(v) {
                        parsed.push(v);
                    }
                }
                parsed
            };

            let outcomes =
                install_versions(source, &targets, paths, env::consts::OS, env::consts::ARCH);
            if outcomes.len() == 1 {
                let (v, res) = outcomes.into_iter().next().unwrap();
                return match res? {
                    InstallOutcome::Installed(dir) => {
                        Ok(format!("Installed nsh v{v} to {}", dir.display()))
                    }
                    InstallOutcome::AlreadyInstalled(dir) => {
                        Ok(format!("nsh v{v} is already installed ({})", dir.display()))
                    }
                };
            }

            let mut lines = Vec::with_capacity(outcomes.len());
            let mut failed = 0usize;
            for (v, res) in outcomes {
                match res {
                    Ok(InstallOutcome::Installed(dir)) => {
                        lines.push(format!("Installed nsh v{v} to {}", dir.display()));
                    }
                    Ok(InstallOutcome::AlreadyInstalled(dir)) => {
                        lines.push(format!("nsh v{v} is already installed ({})", dir.display()));
                    }
                    Err(e) => {
                        failed += 1;
                        lines.push(format!("Failed to install nsh v{v}: {e}"));
                    }
                }
            }
            if failed > 0 {
                Err(format!(
                    "{failed} of {} version(s) failed to install:\n{}",
                    targets.len(),
                    lines.join("\n")
                ))
            } else {
                Ok(lines.join("\n"))
            }
        }
        Command::Use {
            version,
            silent_if_unchanged,
        } => {
            let spec = match version {
                Some(raw) => VersionSpec::parse(&raw)?,
                None => resolve_version_spec(env_version, cwd, &paths.default_file())?.0,
            };
            let resolved = resolve_spec(spec, paths, source, false)?;
            let v = resolved.version;
            let (dir, auto_installed) = match paths.installed_bin_dir(&v) {
                Some(dir) => (dir, false),
                None => {
                    let dir =
                        download_and_install(source, &v, paths, env::consts::OS, env::consts::ARCH)
                            .map_err(|e| {
                                let installed = paths.list_installed().unwrap_or_default();
                                format!(
                                    "failed to auto-install nsh v{v}: {e}. Installed versions: {}",
                                    format_installed(&installed)
                                )
                            })?;
                    (dir, true)
                }
            };
            if let Some(multishell_path) = Paths::multishell_path_from_env() {
                let unchanged =
                    fs::read_link(&multishell_path).ok().as_deref() == Some(dir.as_path());
                if !auto_installed && unchanged && silent_if_unchanged {
                    return Ok(String::new());
                }
                update_symlink(&multishell_path, &dir)?;
                if auto_installed {
                    return Ok(format!(
                        "Installed nsh v{v} to {}\nUsing nsh v{v}",
                        dir.display()
                    ));
                }
                return Ok(format!("Using nsh v{v}"));
            }
            update_symlink(&paths.current_link(), &dir)?;
            if auto_installed {
                Ok(format!(
                    "Installed nsh v{v} to {}\nUsing nsh v{v}\nAdd to PATH: {}",
                    dir.display(),
                    dir.display()
                ))
            } else {
                Ok(format!("Using nsh v{v}\nAdd to PATH: {}", dir.display()))
            }
        }
        Command::Env { shell, use_on_cd } => {
            let shell = match shell {
                Some(s) => s,
                None => Shell::detect_from_env()?,
            };
            let multishell_path = paths.next_multishell_path()?;
            if let Ok((spec, _)) = resolve_version_spec(env_version, cwd, &paths.default_file()) {
                if let Ok(resolved) = resolve_spec(spec, paths, source, false) {
                    if let Some(bin_dir) = paths.installed_bin_dir(&resolved.version) {
                        update_symlink(&multishell_path, &bin_dir)?;
                    }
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
            let labels_by_ver = collect_installed_alias_labels(paths, &installed);
            let lines: Vec<String> = installed
                .into_iter()
                .map(|v| match labels_by_ver.get(&v) {
                    Some(labels) if !labels.is_empty() => {
                        format!("v{v} ({})", labels.join(", "))
                    }
                    _ => format!("v{v}"),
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
            let (spec, from) = resolve_version_spec(env_version, cwd, &paths.default_file())?;
            let resolved = resolve_spec(spec, paths, source, false)?;
            let v = resolved.version;
            let mut notes = vec![from.to_string()];
            if !resolved.aliases.is_empty() {
                notes.push(format!("alias: {}", resolved.aliases.join(" -> ")));
            }
            if paths.installed_bin_dir(&v).is_none() {
                notes.push("not installed".to_string());
            }
            Ok(format!("v{v} ({})", notes.join(", ")))
        }
        Command::Default { version: None } => {
            let Some(raw) = get_alias(paths, DEFAULT_ALIAS)? else {
                return Err("no default version set; run `nshvm default <version>`".to_string());
            };
            let spec = VersionSpec::parse(&raw)?;
            match spec {
                VersionSpec::Exact(v) => Ok(format!("v{v}")),
                other => match resolve_spec(other, paths, source, false) {
                    Ok(r) => Ok(format!("v{} ({raw})", r.version)),
                    Err(_) => Ok(raw),
                },
            }
        }
        Command::Default { version: Some(raw) } => {
            let spec = VersionSpec::parse(&raw)?;
            let resolved = resolve_spec(spec, paths, source, false)?;
            let v = resolved.version;
            let dir = paths
                .installed_bin_dir(&v)
                .ok_or_else(|| not_installed(&v, paths))?;
            set_alias(paths, DEFAULT_ALIAS, &v.to_string())?;
            update_symlink(&paths.current_link(), &dir)?;
            Ok(format!("Default version set to v{v}"))
        }
        Command::Alias {
            name: None,
            version: _,
        } => {
            let aliases = list_aliases(paths)?;
            if aliases.is_empty() {
                return Ok("No aliases set.".to_string());
            }
            let lines: Vec<String> = aliases
                .into_iter()
                .map(|(k, v)| format!("{k} -> {v}"))
                .collect();
            Ok(lines.join("\n"))
        }
        Command::Alias {
            name: Some(name),
            version: None,
        } => {
            let target =
                get_alias(paths, &name)?.ok_or_else(|| format!("alias '{name}' is not set"))?;
            Ok(format!("{name} -> {target}"))
        }
        Command::Alias {
            name: Some(name),
            version: Some(version),
        } => {
            let saved = set_alias(paths, &name, &version)?;
            Ok(format!("Alias '{name}' set to {saved}"))
        }
        Command::Unalias { name } => {
            remove_alias(paths, &name)?;
            Ok(format!("Removed alias '{name}'"))
        }
        Command::Uninstall { version } => {
            let spec = VersionSpec::parse(&version)?;
            let (resolved_spec, _) = resolve_alias_chain(paths, spec)?;
            let installed = paths.list_installed()?;
            let v = match resolved_spec {
                VersionSpec::Exact(v) => v,
                VersionSpec::Range { raw, req } => {
                    highest_matching(&installed, &req).ok_or_else(|| {
                        format!(
                            "no installed nsh version matches '{raw}'. Installed versions: {}",
                            format_installed(&installed)
                        )
                    })?
                }
                other => {
                    return Err(format!(
                        "cannot uninstall '{other}': specify an exact version, semver range, or alias"
                    ));
                }
            };
            if paths.installed_bin_dir(&v).is_none() {
                return Err(not_installed(&v, paths));
            }
            fs::remove_dir_all(paths.version_dir(&v))
                .map_err(|e| format!("remove version: {e}"))?;
            Ok(format!("Uninstalled nsh v{v}"))
        }
        Command::SelfUpdate { check, version } => {
            let update_source = source.self_update_source(paths);
            self_update::run_with_source(&update_source, check, version.as_deref())
        }
    }
}

fn resolve_spec(
    spec: VersionSpec,
    paths: &Paths,
    source: &ReleaseSource,
    prefer_remote_keywords: bool,
) -> Result<ResolvedSpec> {
    let (spec, aliases) = resolve_alias_chain(paths, spec)?;
    let installed = paths.list_installed()?;

    let version = match spec {
        VersionSpec::Exact(v) => v,
        VersionSpec::Range { raw, req } => {
            if let Some(v) = highest_matching(&installed, &req) {
                v
            } else {
                match source.fetch_matching(&req) {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        return Err(format!(
                            "no nsh version matching '{raw}' found locally or in remote releases. Installed versions: {}",
                            format_installed(&installed)
                        ));
                    }
                    Err(e) => {
                        return Err(format!(
                            "no locally installed nsh version matches '{raw}', and failed to query remote releases: {e}. Installed versions: {}",
                            format_installed(&installed)
                        ));
                    }
                }
            }
        }
        VersionSpec::Latest => match source.fetch_latest() {
            Ok(v) => v,
            Err(e) if !prefer_remote_keywords => installed.iter().copied().max().ok_or_else(|| {
                format!(
                    "failed to resolve 'latest' from remote releases: {e}. No versions installed locally."
                )
            })?,
            Err(e) => return Err(format!("failed to resolve 'latest': {e}")),
        },
        VersionSpec::Lts => match source.fetch_lts() {
            Ok(v) => v,
            Err(e) if !prefer_remote_keywords => installed.iter().copied().max().ok_or_else(|| {
                format!(
                    "failed to resolve 'lts' from remote releases: {e}. No versions installed locally."
                )
            })?,
            Err(e) => return Err(format!("failed to resolve 'lts': {e}")),
        },
        VersionSpec::Alias(_) => unreachable!("alias chain already resolved"),
    };

    Ok(ResolvedSpec { version, aliases })
}

fn collect_installed_alias_labels(
    paths: &Paths,
    installed: &[Version],
) -> BTreeMap<Version, Vec<String>> {
    let mut map: BTreeMap<Version, Vec<String>> = BTreeMap::new();
    let Ok(aliases) = list_aliases(paths) else {
        return map;
    };
    for (name, target) in aliases {
        let Ok(spec) = VersionSpec::parse(&target) else {
            continue;
        };
        let Ok((resolved, _)) = resolve_alias_chain(paths, spec) else {
            continue;
        };
        let matched = match resolved {
            VersionSpec::Exact(v) if installed.contains(&v) => Some(v),
            VersionSpec::Range { req, .. } => highest_matching(installed, &req),
            _ => None,
        };
        if let Some(v) = matched {
            map.entry(v).or_default().push(name);
        }
    }
    for labels in map.values_mut() {
        labels.sort_by(|a, b| match (a == DEFAULT_ALIAS, b == DEFAULT_ALIAS) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.cmp(b),
        });
    }
    map
}

fn format_installed(installed: &[Version]) -> String {
    if installed.is_empty() {
        "(none)".to_string()
    } else {
        installed
            .iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn not_installed(target: &Version, paths: &Paths) -> String {
    let installed = paths.list_installed().unwrap_or_default();
    format!(
        "nsh v{target} is not installed. Installed versions: {}. Run `nshvm install {target}` first.",
        format_installed(&installed)
    )
}
