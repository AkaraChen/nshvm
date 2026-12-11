use std::env;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::Builder;

use crate::release::{
    asset_name_for_prefix, ensure_executable, parse_sha256, sha256_file, unpack, unwrap_single_dir,
    ReleaseSource,
};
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
    env::current_exe().map_err(err("resolve current executable"))
}

pub fn run_from_env(check_only: bool, requested_version: Option<&str>) -> Result<String> {
    let source = ReleaseSource::self_update_from_env();
    run_with_source(&source, check_only, requested_version)
}

pub fn run_with_source(
    source: &ReleaseSource,
    check_only: bool,
    requested_version: Option<&str>,
) -> Result<String> {
    let current = current_version()?;
    let target_exe = resolve_target_exe()?;
    run(
        source,
        current,
        &target_exe,
        env::consts::OS,
        env::consts::ARCH,
        check_only,
        requested_version,
    )
}

pub fn run(
    source: &ReleaseSource,
    current: Version,
    target_exe: &Path,
    os: &str,
    arch: &str,
    check_only: bool,
    requested_version: Option<&str>,
) -> Result<String> {
    let (target, explicit) = match requested_version {
        Some(raw) => (Version::parse(raw)?, true),
        None => (source.fetch_latest()?, false),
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
        if target > current {
            let cmd = if explicit {
                format!("nshvm self-update --version {target}")
            } else {
                "nshvm self-update".to_string()
            };
            return Ok(format!(
                "Update available: nshvm v{current} -> v{target}. Run `{cmd}` to update."
            ));
        }
        return Ok(format!(
            "Current nshvm is v{current}; requested version is v{target} (older). Run `nshvm self-update --version {target}` to switch."
        ));
    }

    let asset = asset_name_for(os, arch)?;
    let sha_text = io::read_to_string(
        source
            .open_asset(&target, &format!("{asset}.sha256"))?
            .reader,
    )
    .map_err(err("read sha256"))?;
    let expected = parse_sha256(&sha_text)?;

    let parent = target_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "cannot determine parent directory for {}",
                target_exe.display()
            )
        })?;
    fs::create_dir_all(parent).map_err(err("target dir"))?;

    let tmp = Builder::new()
        .prefix(".nshvm-update-")
        .tempdir_in(parent)
        .map_err(err("tempdir"))?;
    let archive = tmp.path().join(&asset);

    let mut out = File::create(&archive).map_err(err("create archive"))?;
    let mut asset_stream = source.open_asset(&target, &asset)?;
    io::copy(&mut asset_stream.reader, &mut out).map_err(err("download"))?;
    out.flush().map_err(err("flush"))?;
    drop(out);

    let actual = sha256_file(&archive)?;
    if actual != expected {
        return Err(format!(
            "sha256 mismatch for {asset}: expected {expected}, actual {actual}"
        ));
    }

    let stage = tmp.path().join("stage");
    fs::create_dir_all(&stage).map_err(err("stage"))?;
    unpack(&archive, &stage, &asset)?;

    let root = unwrap_single_dir(&stage)?;
    let bin_name = bin_name_for(os);
    let new_bin = locate_binary(&root, bin_name)
        .ok_or_else(|| format!("archive {asset} missing '{bin_name}' executable"))?;
    ensure_executable(&new_bin)?;

    replace_executable(&new_bin, target_exe)?;

    Ok(format!(
        "Updated nshvm from v{current} to v{target} ({})",
        target_exe.display()
    ))
}

fn locate_binary(root: &Path, bin_name: &str) -> Option<PathBuf> {
    let direct = root.join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let nested = root.join("bin").join(bin_name);
    if nested.is_file() {
        return Some(nested);
    }
    None
}

#[cfg(unix)]
fn replace_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    fs::rename(new_bin, target_exe).map_err(err("replace executable"))
}

#[cfg(windows)]
fn replace_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| format!("invalid target path: {}", target_exe.display()))?;
    let name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("nshvm.exe");
    let backup = parent.join(format!(".{name}.old"));
    let _ = fs::remove_file(&backup);

    let moved_old = if target_exe.exists() {
        fs::rename(target_exe, &backup).map_err(err("backup current executable"))?;
        true
    } else {
        false
    };

    if let Err(e) = fs::rename(new_bin, target_exe) {
        if moved_old {
            let _ = fs::rename(&backup, target_exe);
        }
        return Err(format!("replace executable: {e}"));
    }

    // On Windows a running executable cannot be unlinked immediately; best-effort
    // cleanup removes it when unlocked (or on the next update).
    let _ = fs::remove_file(&backup);
    Ok(())
}

fn err<E: Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}
