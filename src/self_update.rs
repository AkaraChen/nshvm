use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use indicatif::MultiProgress;

use crate::archive::{asset_name_for_prefix, ensure_executable, fetch_and_unpack, status_log};
use crate::release::ReleaseBackend;
use crate::version::Version;
use crate::Result;

pub fn asset_name_for(os: &str, arch: &str) -> Result<String> {
    asset_name_for_prefix("nshvm", os, arch)
}

pub fn bin_name_for(os: &str) -> &'static str {
    if os == "windows" {
        "nshvm.exe"
    } else {
        "nshvm"
    }
}

pub fn current_version() -> Result<Version> {
    Version::parse(env!("CARGO_PKG_VERSION"))
}

pub fn resolve_target_exe() -> Result<PathBuf> {
    if let Some(p) = env::var_os("NSHVM_SELF_UPDATE_TARGET").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    env::current_exe().context("resolve current executable")
}

pub fn run_with_source(
    source: &dyn ReleaseBackend,
    check_only: bool,
    requested_version: Option<&str>,
) -> Result<String> {
    run(
        source,
        current_version()?,
        &resolve_target_exe()?,
        env::consts::OS,
        env::consts::ARCH,
        check_only,
        requested_version,
    )
}

pub fn run(
    source: &dyn ReleaseBackend,
    current: Version,
    target_exe: &Path,
    os: &str,
    arch: &str,
    check_only: bool,
    requested_version: Option<&str>,
) -> Result<String> {
    run_with_multi(
        source,
        current,
        target_exe,
        os,
        arch,
        check_only,
        requested_version,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_with_multi(
    source: &dyn ReleaseBackend,
    current: Version,
    target_exe: &Path,
    os: &str,
    arch: &str,
    check_only: bool,
    requested_version: Option<&str>,
    multi: Option<&MultiProgress>,
) -> Result<String> {
    let (target, explicit) = match requested_version {
        Some(raw) => (Version::parse(raw)?, true),
        None => {
            status_log(multi, "Checking latest nshvm release...");
            (source.fetch_latest()?, false)
        }
    };
    if target == current {
        return Ok(format!("nshvm v{current} is already up to date."));
    }
    if !explicit && target < current {
        return Ok(format!(
            "nshvm v{current} is already up to date (latest is v{target})."
        ));
    }
    if check_only {
        return Ok(if target > current {
            let cmd = if explicit {
                format!("nshvm self-update --version {target}")
            } else {
                "nshvm self-update".into()
            };
            format!("Update available: nshvm v{current} -> v{target}. Run `{cmd}` to update.")
        } else {
            format!("Current nshvm is v{current}; requested version is v{target} (older). Run `nshvm self-update --version {target}` to switch.")
        });
    }

    if target_exe.is_dir() {
        anyhow::bail!(
            "target executable path is a directory: {}",
            target_exe.display()
        );
    }
    let asset = asset_name_for(os, arch)?;
    let parent = target_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot determine parent directory for {}",
                target_exe.display()
            )
        })?;
    let progress_label = format!("v{target}");
    let staged = fetch_and_unpack(
        |file| source.open_asset(&target, file),
        Some(&progress_label),
        &asset,
        parent,
        ".nshvm-update-",
        multi,
    )?;

    let bin_name = bin_name_for(os);
    let new_bin = staged
        .locate_binary(bin_name)
        .ok_or_else(|| anyhow!("archive {asset} missing '{bin_name}' executable"))?;
    ensure_executable(&new_bin)?;
    status_log(multi, &format!("v{target}: Installing {bin_name}..."));
    replace_executable(&new_bin, target_exe)?;
    Ok(format!(
        "Updated nshvm from v{current} to v{target} ({})",
        target_exe.display()
    ))
}

#[cfg(unix)]
fn replace_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    fs::rename(new_bin, target_exe).context("replace executable")
}

#[cfg(windows)]
fn replace_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| anyhow!("invalid target path: {}", target_exe.display()))?;
    let name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("nshvm.exe");
    let backup = parent.join(format!(".{name}.old"));
    let _ = fs::remove_file(&backup);
    let moved_old = target_exe.exists();
    if moved_old {
        fs::rename(target_exe, &backup).context("backup current executable")?;
    }
    if let Err(e) = fs::rename(new_bin, target_exe) {
        if moved_old {
            let _ = fs::rename(&backup, target_exe);
        }
        return Err(e).context("replace executable");
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}
