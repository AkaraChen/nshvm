use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context};
use flate2::read::GzDecoder;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};
use tempfile::{Builder, TempDir};
use zip::ZipArchive;

use crate::Result;

pub struct AssetStream {
    pub reader: Box<dyn Read + Send + Sync>,
    pub len: Option<u64>,
}

pub struct StagedArchive {
    _tmp: TempDir,
    pub root: PathBuf,
}

impl StagedArchive {
    pub fn locate_binary(&self, bin_name: &str) -> Option<PathBuf> {
        [
            self.root.join(bin_name),
            self.root.join("bin").join(bin_name),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }
}

pub fn asset_name_for_prefix(prefix: &str, os: &str, arch: &str) -> Result<String> {
    let (os_p, ext) = match os {
        "macos" => ("macos", "tar.gz"),
        "linux" => ("linux", "tar.gz"),
        "windows" => ("windows", "zip"),
        _ => bail!("unsupported platform: {os}/{arch}"),
    };
    let arch_p = match arch {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        _ => bail!("unsupported platform: {os}/{arch}"),
    };
    Ok(format!("{prefix}-{os_p}-{arch_p}.{ext}"))
}

pub fn parse_sha256(text: &str) -> Result<String> {
    let h = text
        .trim_start_matches('\u{FEFF}')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid sha256 checksum: '{}'", text.trim());
    }
    Ok(h)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path).context("open")?, &mut hasher).context("hash")?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Unified pipeline: fetch `.sha256` -> download (with optional progress) ->
/// verify SHA-256 -> unpack `.tar.gz`/`.zip` -> unwrap single root directory.
pub fn fetch_and_unpack(
    open_asset: impl Fn(&str) -> Result<AssetStream>,
    progress_label: Option<&str>,
    asset: &str,
    work_parent: &Path,
    tmp_prefix: &str,
    multi: Option<&MultiProgress>,
) -> Result<StagedArchive> {
    let sha = io::read_to_string(open_asset(&format!("{asset}.sha256"))?.reader)
        .context("read sha256")?;
    let expected = parse_sha256(&sha)?;

    fs::create_dir_all(work_parent).context("work dir")?;
    let tmp = Builder::new()
        .prefix(tmp_prefix)
        .tempdir_in(work_parent)
        .context("tempdir")?;
    let archive = tmp.path().join(asset);

    let mut stream = open_asset(asset)?;
    let mut out = File::create(&archive).context("create archive")?;
    if let Some(label) = progress_label {
        let pb = make_progress_bar(label, stream.len, multi);
        let res = io::copy(&mut pb.wrap_read(stream.reader), &mut out).context("download");
        pb.finish_and_clear();
        res?;
    } else {
        io::copy(&mut stream.reader, &mut out).context("download")?;
    }
    out.flush().context("flush")?;
    drop(out);

    let actual = sha256_file(&archive)?;
    if actual != expected {
        bail!("sha256 mismatch for {asset}: expected {expected}, actual {actual}");
    }

    let stage = tmp.path().join("stage");
    fs::create_dir_all(&stage).context("stage")?;
    let f = File::open(&archive).context("open archive")?;
    if asset.ends_with(".tar.gz") {
        unpack_tar_gz(f, &stage).context("unpack tar.gz")?;
    } else if asset.ends_with(".zip") {
        unpack_zip(f, &stage).context("extract zip")?;
    } else {
        bail!("unsupported archive format: {asset}");
    }

    let entries: Vec<PathBuf> = fs::read_dir(&stage)
        .context("stage")?
        .filter_map(|e| Some(e.ok()?.path()))
        .collect();
    let root = if entries.len() == 1
        && entries[0].is_dir()
        && entries[0].file_name().is_some_and(|n| n != "bin")
    {
        entries[0].clone()
    } else {
        stage
    };
    Ok(StagedArchive { _tmp: tmp, root })
}

pub fn progress_draw_target() -> ProgressDrawTarget {
    if io::stderr().is_terminal() {
        ProgressDrawTarget::stderr_with_hz(15)
    } else {
        ProgressDrawTarget::hidden()
    }
}

fn make_progress_bar(
    label: &str,
    total: Option<u64>,
    multi: Option<&MultiProgress>,
) -> ProgressBar {
    let pb = match (total, multi) {
        (Some(n), Some(mp)) => mp.add(ProgressBar::new(n)),
        (Some(n), None) => ProgressBar::with_draw_target(Some(n), progress_draw_target()),
        (None, Some(mp)) => mp.add(ProgressBar::new_spinner()),
        (None, None) => ProgressBar::with_draw_target(None, progress_draw_target()),
    };
    let style = match total {
        Some(_) => ProgressStyle::with_template(
            "{prefix:<10} [{bar:30.cyan/blue}] {percent:>3}% {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("=>-"),
        None => ProgressStyle::with_template("{prefix:<10} {spinner} {bytes} ({bytes_per_sec})")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    };
    pb.set_style(style);
    pb.set_prefix(label.to_string());
    pb
}

#[cfg(unix)]
pub fn ensure_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path).context("stat")?.permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p).context("chmod")
}

#[cfg(not(unix))]
pub fn ensure_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn sanitize_archive_rel_path(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.contains('\\') || s.contains(':') {
                    bail!("unsafe archive entry path: {}", path.display());
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("unsafe archive entry path: {}", path.display());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty archive entry path");
    }
    Ok(clean)
}

fn ensure_no_symlink_ancestors(stage: &Path, rel: &Path) -> Result<()> {
    let mut cur = stage.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                bail!(
                    "archive entry traverses symlink component: {}",
                    rel.display()
                );
            }
        }
    }
    Ok(())
}

fn unpack_tar_gz(file: File, stage: &Path) -> Result<()> {
    let mut archive = Archive::new(GzDecoder::new(file));
    for entry in archive.entries().context("read tar entries")? {
        let mut entry = entry.context("read tar entry")?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry.path().context("read tar entry path")?.into_owned();
        if raw_path.as_os_str() == "." || raw_path.as_os_str() == "./" {
            continue;
        }
        let rel = sanitize_archive_rel_path(&raw_path)?;
        ensure_no_symlink_ancestors(stage, &rel)?;
        match entry_type {
            EntryType::Symlink | EntryType::Link => {
                bail!(
                    "archive contains unsupported link entry: {}",
                    raw_path.display()
                );
            }
            EntryType::Directory => {
                fs::create_dir_all(stage.join(&rel))
                    .with_context(|| format!("create dir {}", rel.display()))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                let dest = stage.join(&rel);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("create dir {}", parent.display()))?;
                }
                let mut out =
                    File::create(&dest).with_context(|| format!("create {}", dest.display()))?;
                io::copy(&mut entry, &mut out)
                    .with_context(|| format!("write {}", dest.display()))?;
                #[cfg(unix)]
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let perms = fs::Permissions::from_mode(mode & 0o777);
                    fs::set_permissions(&dest, perms)
                        .with_context(|| format!("chmod {}", dest.display()))?;
                }
            }
            EntryType::XHeader
            | EntryType::XGlobalHeader
            | EntryType::GNULongName
            | EntryType::GNULongLink => {}
            other => {
                bail!(
                    "archive contains unsupported entry type {:?}: {}",
                    other,
                    raw_path.display()
                );
            }
        }
    }
    Ok(())
}

fn unpack_zip(file: File, stage: &Path) -> Result<()> {
    let mut zip = ZipArchive::new(file).context("open zip")?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).context("read zip entry")?;
        let raw_name = entry.name().to_string();
        if raw_name.starts_with(['/', '\\']) || raw_name.split(['/', '\\']).any(|seg| seg == "..") {
            bail!("unsafe zip entry path: {raw_name}");
        }
        let Some(enclosed) = entry.enclosed_name() else {
            bail!("unsafe zip entry path: {raw_name}");
        };
        if enclosed.as_os_str().is_empty() {
            continue;
        }
        let rel = sanitize_archive_rel_path(&enclosed)?;
        ensure_no_symlink_ancestors(stage, &rel)?;
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            bail!("archive contains unsupported symlink entry: {raw_name}");
        }
        let dest = stage.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&dest).with_context(|| format!("create dir {}", dest.display()))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create dir {}", parent.display()))?;
        }
        let mut out = File::create(&dest).with_context(|| format!("create {}", dest.display()))?;
        io::copy(&mut entry, &mut out).with_context(|| format!("write {}", dest.display()))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(mode & 0o777);
            fs::set_permissions(&dest, perms)
                .with_context(|| format!("chmod {}", dest.display()))?;
        }
    }
    Ok(())
}
