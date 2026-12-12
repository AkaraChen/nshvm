use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;

use anyhow::{anyhow, bail, Context};
use clap::{Parser, Subcommand};

use crate::alias::{
    get_alias, list_aliases, remove_alias, resolve_alias_chain, set_alias, DEFAULT_ALIAS,
};
use crate::paths::{same_target, update_symlink, Paths};
use crate::release::{download_and_install, install_versions, InstallOutcome, ReleaseSource};
use crate::self_update;
use crate::shell::{configure_rc, Shell};
use crate::version::{highest_matching, resolve_version_spec, Version, VersionSpec};
use crate::Result;

#[derive(Debug, Parser)]
#[command(name = "nshvm", version, about = "Version manager for nsh")]
pub struct Cli {
    /// GitHub token for API and download requests
    #[arg(long, global = true)]
    pub token: Option<String>,
    /// Proxy URL for HTTP/HTTPS/SOCKS5 requests
    #[arg(long, global = true)]
    pub proxy: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install one or more nsh versions, ranges, aliases, lts, or latest
    Install {
        #[arg(conflicts_with = "latest", required_unless_present = "latest", num_args = 1..)]
        versions: Vec<String>,
        #[arg(long)]
        latest: bool,
    },
    /// Activate an nsh version (auto-installs if missing unless --no-install is set)
    Use {
        version: Option<String>,
        #[arg(long)]
        silent_if_unchanged: bool,
        /// Do not resolve or download versions over the network; print a warning instead
        #[arg(long)]
        no_install: bool,
    },
    /// Print shell initialization script
    Env {
        #[arg(long, value_enum)]
        shell: Option<Shell>,
        #[arg(long)]
        use_on_cd: bool,
    },
    /// Configure shell rc file with nshvm initialization block
    #[command(visible_alias = "setup")]
    Init {
        #[arg(long, value_enum)]
        shell: Option<Shell>,
        #[arg(long)]
        use_on_cd: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, alias = "clean", alias = "remove")]
        uninstall: bool,
    },
    /// List locally installed versions
    List,
    /// List available remote versions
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
        name: Option<String>,
        version: Option<String>,
    },
    /// Remove a version alias
    Unalias { name: String },
    /// Uninstall an installed nsh version
    Uninstall { version: String },
    /// Check for or install updates to nshvm itself
    SelfUpdate {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        version: Option<String>,
    },
}

pub fn execute(
    command: Command,
    paths: &Paths,
    source: &ReleaseSource,
    cwd: &Path,
    env_ver: Option<&str>,
) -> Result<String> {
    match command {
        Command::Install { versions, latest } => cmd_install(paths, source, versions, latest),
        Command::Use {
            version,
            silent_if_unchanged,
            no_install,
        } => cmd_use(
            paths,
            source,
            cwd,
            env_ver,
            version,
            silent_if_unchanged,
            no_install,
        ),
        Command::Env { shell, use_on_cd } => {
            let shell = shell.map_or_else(Shell::detect_from_env, Ok)?;
            let ms = paths.next_multishell_path()?;
            if let Ok((spec, _)) = resolve_version_spec(env_ver, cwd, &paths.default_file()) {
                if let Ok((v, _)) = resolve_spec(spec, paths, source, false, false) {
                    if let Some(dir) = paths.installed_bin_dir(&v) {
                        update_symlink(&ms, &dir)?;
                    }
                }
            }
            Ok(shell.env_script(&ms, use_on_cd))
        }
        Command::Init {
            shell,
            use_on_cd,
            dry_run,
            uninstall,
        } => {
            let shell = shell.map_or_else(Shell::detect_from_env, Ok)?;
            configure_rc(shell, &shell.rc_path()?, use_on_cd, dry_run, uninstall)
        }
        Command::List => cmd_list(paths),
        Command::ListRemote { limit } => {
            let rels = source.fetch_releases(limit)?;
            Ok(join_or(
                &rels.iter().map(|v| format!("v{v}")).collect::<Vec<_>>(),
                "No remote versions found.",
            ))
        }
        Command::Current => {
            let (spec, from) = resolve_version_spec(env_ver, cwd, &paths.default_file())?;
            let (v, aliases) = resolve_spec(spec, paths, source, false, false)?;
            let mut notes = vec![from.to_string()];
            if !aliases.is_empty() {
                notes.push(format!("alias: {}", aliases.join(" -> ")));
            }
            if paths.installed_bin_dir(&v).is_none() {
                notes.push("not installed".into());
            }
            Ok(format!("v{v} ({})", notes.join(", ")))
        }
        Command::Default { version: None } => {
            let raw = get_alias(paths, DEFAULT_ALIAS)?
                .context("no default version set; run `nshvm default <version>`")?;
            Ok(match VersionSpec::parse(&raw)? {
                VersionSpec::Exact(v) => format!("v{v}"),
                other => resolve_spec(other, paths, source, false, false)
                    .map_or(raw.clone(), |(v, _)| format!("v{v} ({raw})")),
            })
        }
        Command::Default { version: Some(raw) } => {
            let (v, _) = resolve_spec(VersionSpec::parse(&raw)?, paths, source, false, false)?;
            let dir = paths
                .installed_bin_dir(&v)
                .ok_or_else(|| not_installed(&v, paths))?;
            set_alias(paths, DEFAULT_ALIAS, &v.to_string())?;
            update_symlink(&paths.current_link(), &dir)?;
            Ok(format!("Default version set to v{v}"))
        }
        Command::Alias { name: None, .. } => {
            let items: Vec<_> = list_aliases(paths)?
                .into_iter()
                .map(|(k, v)| format!("{k} -> {v}"))
                .collect();
            Ok(join_or(&items, "No aliases set."))
        }
        Command::Alias {
            name: Some(name),
            version: None,
        } => {
            let target =
                get_alias(paths, &name)?.with_context(|| format!("alias '{name}' is not set"))?;
            Ok(format!("{name} -> {target}"))
        }
        Command::Alias {
            name: Some(name),
            version: Some(ver),
        } => Ok(format!(
            "Alias '{name}' set to {}",
            set_alias(paths, &name, &ver)?
        )),
        Command::Unalias { name } => {
            remove_alias(paths, &name)?;
            Ok(format!("Removed alias '{name}'"))
        }
        Command::Uninstall { version } => cmd_uninstall(paths, &version),
        Command::SelfUpdate { check, version } => {
            self_update::run_with_source(&*source.self_update_source(), check, version.as_deref())
        }
    }
}

fn cmd_install(
    paths: &Paths,
    source: &ReleaseSource,
    versions: Vec<String>,
    latest: bool,
) -> Result<String> {
    let specs: Vec<VersionSpec> = if latest {
        vec![VersionSpec::Latest]
    } else {
        versions
            .iter()
            .map(|s| VersionSpec::parse(s))
            .collect::<Result<_>>()?
    };
    let (mut targets, mut seen) = (Vec::new(), HashSet::new());
    for spec in specs {
        let (v, _) = resolve_spec(spec, paths, source, true, true)?;
        if seen.insert(v.clone()) {
            targets.push(v);
        }
    }

    let outcomes = install_versions(
        &**source,
        &targets,
        paths,
        env::consts::OS,
        env::consts::ARCH,
    );
    let fmt_ok = |v: &Version, o: InstallOutcome| match o {
        InstallOutcome::Installed(d) => format!("Installed nsh v{v} to {}", d.display()),
        InstallOutcome::AlreadyInstalled(d) => {
            format!("nsh v{v} is already installed ({})", d.display())
        }
    };
    if outcomes.len() == 1 {
        let (v, res) = outcomes.into_iter().next().unwrap();
        return Ok(fmt_ok(&v, res?));
    }
    let (mut lines, mut failed) = (Vec::new(), 0usize);
    for (v, res) in outcomes {
        match res {
            Ok(o) => lines.push(fmt_ok(&v, o)),
            Err(e) => {
                failed += 1;
                lines.push(format!("Failed to install nsh v{v}: {e:#}"));
            }
        }
    }
    if failed > 0 {
        bail!(
            "{failed} of {} version(s) failed to install:\n{}",
            targets.len(),
            lines.join("\n")
        );
    }
    Ok(lines.join("\n"))
}

fn cmd_use(
    paths: &Paths,
    source: &ReleaseSource,
    cwd: &Path,
    env_ver: Option<&str>,
    version: Option<String>,
    silent_if_unchanged: bool,
    no_install: bool,
) -> Result<String> {
    let spec = match version {
        Some(raw) => VersionSpec::parse(&raw)?,
        None => resolve_version_spec(env_ver, cwd, &paths.default_file())?.0,
    };
    if no_install {
        let (resolved, _) = resolve_alias_chain(paths, spec)?;
        let v = match resolved {
            VersionSpec::Exact(v) => v,
            VersionSpec::Range { raw, req } => {
                let installed = paths.list_installed()?;
                match highest_matching(&installed, &req) {
                    Some(v) => v,
                    None => {
                        eprintln!(
                            "warning: no locally installed nsh version matches '{raw}'; run `nshvm install '{raw}'` or `nshvm use` to install it."
                        );
                        return Ok(String::new());
                    }
                }
            }
            VersionSpec::Latest => {
                eprintln!(
                    "warning: 'latest' requires network resolution and is skipped with --no-install; run `nshvm install latest` or `nshvm use` to install it."
                );
                return Ok(String::new());
            }
            VersionSpec::Lts => {
                eprintln!(
                    "warning: 'lts' requires network resolution and is skipped with --no-install; run `nshvm install lts` or `nshvm use` to install it."
                );
                return Ok(String::new());
            }
            VersionSpec::Alias(_) => unreachable!("alias chain already resolved"),
        };
        let Some(dir) = paths.installed_bin_dir(&v) else {
            eprintln!(
                "warning: nsh v{v} is not installed; run `nshvm install {v}` or `nshvm use` to install it."
            );
            return Ok(String::new());
        };
        return activate_version(paths, &v, &dir, false, silent_if_unchanged);
    }

    let (v, _) = resolve_spec(spec, paths, source, false, !silent_if_unchanged)?;
    let (dir, installed_now) = match paths.installed_bin_dir(&v) {
        Some(dir) => (dir, false),
        None => {
            eprintln!("nsh v{v} is not installed; installing...");
            let dir = download_and_install(
                &**source,
                &v,
                paths,
                env::consts::OS,
                env::consts::ARCH,
                None,
            )
            .map_err(|e| {
                anyhow!(
                    "failed to auto-install nsh v{v}: {e:#}. Installed versions: {}",
                    fmt_installed(&paths.list_installed().unwrap_or_default())
                )
            })?;
            (dir, true)
        }
    };

    activate_version(paths, &v, &dir, installed_now, silent_if_unchanged)
}

fn activate_version(
    paths: &Paths,
    v: &Version,
    dir: &Path,
    installed_now: bool,
    silent_if_unchanged: bool,
) -> Result<String> {
    let mut out = Vec::new();
    if installed_now {
        out.push(format!("Installed nsh v{v} to {}", dir.display()));
    }
    if let Some(ms) = Paths::multishell_path_from_env() {
        if !installed_now && silent_if_unchanged && same_target(&ms, dir) {
            return Ok(String::new());
        }
        update_symlink(&ms, dir)?;
        out.push(format!("Using nsh v{v}"));
    } else {
        update_symlink(&paths.current_link(), dir)?;
        out.push(format!("Using nsh v{v}\nAdd to PATH: {}", dir.display()));
    }
    Ok(out.join("\n"))
}

fn cmd_list(paths: &Paths) -> Result<String> {
    let installed = paths.list_installed()?;
    if installed.is_empty() {
        return Ok("No versions installed.".into());
    }
    let mut labels: BTreeMap<Version, Vec<String>> = BTreeMap::new();
    for (name, target) in list_aliases(paths).unwrap_or_default() {
        let Ok((res, _)) = VersionSpec::parse(&target).and_then(|s| resolve_alias_chain(paths, s))
        else {
            continue;
        };
        let matched = match res {
            VersionSpec::Exact(v) if installed.contains(&v) => Some(v),
            VersionSpec::Range { req, .. } => highest_matching(&installed, &req),
            _ => None,
        };
        if let Some(v) = matched {
            labels.entry(v).or_default().push(name);
        }
    }
    for ls in labels.values_mut() {
        ls.sort_by(|a, b| {
            (b == DEFAULT_ALIAS)
                .cmp(&(a == DEFAULT_ALIAS))
                .then_with(|| a.cmp(b))
        });
    }
    let lines: Vec<_> = installed
        .into_iter()
        .map(|v| match labels.get(&v) {
            Some(ls) if !ls.is_empty() => format!("v{v} ({})", ls.join(", ")),
            _ => format!("v{v}"),
        })
        .collect();
    Ok(lines.join("\n"))
}

fn cmd_uninstall(paths: &Paths, version: &str) -> Result<String> {
    let (resolved, _) = resolve_alias_chain(paths, VersionSpec::parse(version)?)?;
    let installed = paths.list_installed()?;
    let v = match resolved {
        VersionSpec::Exact(v) => v,
        VersionSpec::Range { raw, req } => {
            highest_matching(&installed, &req).with_context(|| {
                format!(
                    "no installed nsh version matches '{raw}'. Installed versions: {}",
                    fmt_installed(&installed)
                )
            })?
        }
        other => {
            bail!("cannot uninstall '{other}': specify an exact version, semver range, or alias")
        }
    };
    if paths.installed_bin_dir(&v).is_none() {
        return Err(not_installed(&v, paths));
    }
    fs::remove_dir_all(paths.version_dir(&v)).context("remove version")?;
    Ok(format!("Uninstalled nsh v{v}"))
}

fn resolve_spec(
    spec: VersionSpec,
    paths: &Paths,
    source: &ReleaseSource,
    prefer_remote: bool,
    log_remote: bool,
) -> Result<(Version, Vec<String>)> {
    let (spec, aliases) = resolve_alias_chain(paths, spec)?;
    let installed = paths.list_installed()?;
    let fallback = |name: &str, res: Result<Version>| {
        match res {
        Ok(v) => Ok(v),
        Err(e) if !prefer_remote => installed.iter().max().cloned().with_context(|| {
            format!("failed to resolve '{name}' from remote releases: {e:#}. No versions installed locally.")
        }),
        Err(e) => bail!("failed to resolve '{name}': {e:#}"),
    }
    };
    let version = match spec {
        VersionSpec::Exact(v) => v,
        VersionSpec::Range { raw, req } => match highest_matching(&installed, &req) {
            Some(v) => v,
            None => {
                if log_remote {
                    eprintln!("Searching remote nsh releases matching '{raw}'...");
                }
                match source.fetch_matching(&req) {
                    Ok(Some(v)) => v,
                    Ok(None) => bail!(
                        "no nsh version matching '{raw}' found locally or in remote releases. Installed versions: {}",
                        fmt_installed(&installed)
                    ),
                    Err(e) => bail!(
                        "no locally installed nsh version matches '{raw}', and failed to query remote releases: {e:#}. Installed versions: {}",
                        fmt_installed(&installed)
                    ),
                }
            }
        },
        VersionSpec::Latest => {
            if log_remote {
                eprintln!("Resolving latest nsh release...");
            }
            fallback("latest", source.fetch_latest())?
        }
        VersionSpec::Lts => {
            if log_remote {
                eprintln!("Resolving LTS nsh release...");
            }
            fallback("lts", source.fetch_lts())?
        }
        VersionSpec::Alias(_) => unreachable!("alias chain already resolved"),
    };
    Ok((version, aliases))
}

fn join_or(lines: &[String], empty: &str) -> String {
    if lines.is_empty() {
        empty.into()
    } else {
        lines.join("\n")
    }
}

fn fmt_installed(installed: &[Version]) -> String {
    if installed.is_empty() {
        "(none)".into()
    } else {
        installed
            .iter()
            .map(|v| format!("v{v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn not_installed(target: &Version, paths: &Paths) -> anyhow::Error {
    anyhow!(
        "nsh v{target} is not installed. Installed versions: {}. Run `nshvm install {target}` first.",
        fmt_installed(&paths.list_installed().unwrap_or_default())
    )
}
