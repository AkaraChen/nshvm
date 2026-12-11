use std::env;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use semver::VersionReq;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::Builder;
use zip::ZipArchive;

use crate::paths::Paths;
use crate::version::Version;
use crate::Result;

const GH_MAX_PAGES: usize = 20;
const UA: &str = concat!("nshvm/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone)]
pub enum ReleaseSource {
    Http {
        api: String,
        dl: String,
        github: bool,
    },
    LocalDir(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: Version,
    pub is_lts: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LtsField {
    Bool(bool),
    Name(String),
}

impl LtsField {
    fn is_lts(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Name(s) => !s.trim().is_empty(),
        }
    }
}

#[derive(Deserialize)]
struct ReleaseEntry {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    lts: Option<LtsField>,
}

impl ReleaseEntry {
    fn is_lts(&self) -> bool {
        if self.lts.as_ref().is_some_and(LtsField::is_lts) {
            return true;
        }
        if let Some(name) = &self.name {
            return name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok.eq_ignore_ascii_case("lts"));
        }
        false
    }
}

impl ReleaseSource {
    pub fn github(owner: &str, repo: &str) -> Self {
        Self::Http {
            api: format!("https://api.github.com/repos/{owner}/{repo}"),
            dl: format!("https://github.com/{owner}/{repo}/releases/download"),
            github: true,
        }
    }

    pub fn from_env_or_github(env_key: &str, owner: &str, repo: &str) -> Self {
        match env::var(env_key) {
            Ok(b) if !b.trim().is_empty() => Self::parse(b.trim()),
            _ => Self::github(owner, repo),
        }
    }

    pub fn from_env() -> Self {
        Self::from_env_or_github("NSHVM_RELEASES_BASE", "longbridge", "nsh")
    }

    pub fn self_update_from_env() -> Self {
        Self::from_env_or_github("NSHVM_SELF_UPDATE_BASE", "AkaraChen", "nshvm")
    }

    pub fn parse(base: &str) -> Self {
        if base.starts_with("http://") || base.starts_with("https://") {
            let b = base.trim_end_matches('/');
            Self::Http {
                api: b.into(),
                dl: format!("{b}/download"),
                github: false,
            }
        } else {
            Self::LocalDir(PathBuf::from(base.strip_prefix("file://").unwrap_or(base)))
        }
    }

    pub fn fetch_releases(&self, limit: usize) -> Result<Vec<Version>> {
        Ok(self
            .fetch_release_infos(limit)?
            .into_iter()
            .map(|r| r.version)
            .collect())
    }

    pub fn fetch_release_infos(&self, limit: usize) -> Result<Vec<ReleaseInfo>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        match self {
            Self::Http {
                api, github: true, ..
            } => {
                let per_page = limit.clamp(30, 100);
                let mut versions = Vec::new();
                for page in 1..=GH_MAX_PAGES {
                    let url = format!("{api}/releases?per_page={per_page}&page={page}");
                    let body = http_text(&url)?;
                    let list: Vec<ReleaseEntry> =
                        serde_json::from_str(&body).map_err(err("releases JSON"))?;
                    let raw_len = list.len();
                    for r in list {
                        if !r.draft && !r.prerelease {
                            let is_lts = r.is_lts();
                            if let Ok(version) = Version::parse(&r.tag_name) {
                                versions.push(ReleaseInfo { version, is_lts });
                                if versions.len() >= limit {
                                    return Ok(versions);
                                }
                            }
                        }
                    }
                    if raw_len < per_page {
                        break;
                    }
                }
                Ok(versions)
            }
            Self::Http { api, .. } => {
                let body = http_text(&format!("{api}/releases.json"))?;
                parse_stable_releases(&body, limit)
            }
            Self::LocalDir(d) => {
                let body =
                    fs::read_to_string(d.join("releases.json")).map_err(err("releases.json"))?;
                parse_stable_releases(&body, limit)
            }
        }
    }

    pub fn fetch_all_release_infos(&self) -> Result<Vec<ReleaseInfo>> {
        self.fetch_release_infos(usize::MAX)
    }

    pub fn fetch_latest(&self) -> Result<Version> {
        if let Self::Http {
            api, github: true, ..
        } = self
        {
            let body = http_text(&format!("{api}/releases/latest"))?;
            let e: ReleaseEntry = serde_json::from_str(&body).map_err(err("latest JSON"))?;
            return Version::parse(&e.tag_name);
        }
        self.fetch_all_release_infos()?
            .into_iter()
            .map(|r| r.version)
            .max()
            .ok_or_else(|| "no valid releases found".into())
    }

    pub fn fetch_lts(&self) -> Result<Version> {
        let infos = self.fetch_all_release_infos()?;
        if let Some(v) = infos.iter().filter(|r| r.is_lts).map(|r| r.version).max() {
            return Ok(v);
        }
        infos
            .into_iter()
            .map(|r| r.version)
            .max()
            .ok_or_else(|| "no valid releases found".into())
    }

    pub fn fetch_matching(&self, req: &VersionReq) -> Result<Option<Version>> {
        let infos = self.fetch_all_release_infos()?;
        Ok(infos
            .into_iter()
            .map(|r| r.version)
            .filter(|v| req.matches(&v.to_semver()))
            .max())
    }

    pub(crate) fn open_asset(
        &self,
        v: &Version,
        file: &str,
    ) -> Result<Box<dyn Read + Send + Sync>> {
        match self {
            Self::Http { dl, .. } => http_reader(&format!("{dl}/v{v}/{file}")),
            Self::LocalDir(d) => {
                let p = d.join("download").join(format!("v{v}")).join(file);
                File::open(&p)
                    .map(|f| Box::new(f) as _)
                    .map_err(err(&p.display().to_string()))
            }
        }
    }
}

pub(crate) fn asset_name_for_prefix(prefix: &str, os: &str, arch: &str) -> Result<String> {
    let (os_p, ext) = match os {
        "macos" => ("macos", "tar.gz"),
        "linux" => ("linux", "tar.gz"),
        "windows" => ("windows", "zip"),
        _ => return Err(format!("unsupported platform: {os}/{arch}")),
    };
    let arch_p = match arch {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        _ => return Err(format!("unsupported platform: {os}/{arch}")),
    };
    Ok(format!("{prefix}-{os_p}-{arch_p}.{ext}"))
}

pub fn asset_name_for(os: &str, arch: &str) -> Result<String> {
    asset_name_for_prefix("nsh", os, arch)
}

pub fn parse_sha256(text: &str) -> Result<String> {
    let h = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid sha256 checksum: '{}'", text.trim()));
    }
    Ok(h)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).map_err(err("open"))?;
    let mut hasher = Sha256::new();
    io::copy(&mut f, &mut hasher).map_err(err("hash"))?;
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn download_and_install(
    source: &ReleaseSource,
    version: &Version,
    paths: &Paths,
    os: &str,
    arch: &str,
) -> Result<PathBuf> {
    let asset = asset_name_for(os, arch)?;
    let sha = io::read_to_string(source.open_asset(version, &format!("{asset}.sha256"))?)
        .map_err(err("read sha256"))?;
    let expected = parse_sha256(&sha)?;

    let vdir = paths.versions_dir();
    fs::create_dir_all(&vdir).map_err(err("versions dir"))?;
    let tmp = Builder::new()
        .prefix(".tmp-")
        .tempdir_in(&vdir)
        .map_err(err("tempdir"))?;
    let archive = tmp.path().join(&asset);

    let mut out = File::create(&archive).map_err(err("create archive"))?;
    io::copy(&mut source.open_asset(version, &asset)?, &mut out).map_err(err("download"))?;
    out.flush().map_err(err("flush"))?;
    drop(out);

    let actual = sha256_file(&archive)?;
    if actual != expected {
        let _ = fs::remove_file(&archive);
        return Err(format!(
            "sha256 mismatch for {asset}: expected {expected}, actual {actual}"
        ));
    }

    let stage = tmp.path().join("stage");
    fs::create_dir_all(&stage).map_err(err("stage"))?;
    unpack(&archive, &stage, &asset)?;

    let dest = paths.version_dir(version);
    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(err("replace"))?;
    }
    fs::rename(unwrap_single_dir(&stage)?, &dest).map_err(err("install"))?;

    let Some(bin_dir) = paths.installed_bin_dir(version) else {
        let _ = fs::remove_dir_all(&dest);
        return Err(format!(
            "archive {asset} missing '{}' executable",
            Paths::bin_name()
        ));
    };
    ensure_executable(&bin_dir.join(Paths::bin_name()))?;
    Ok(bin_dir)
}

fn parse_stable_releases(body: &str, limit: usize) -> Result<Vec<ReleaseInfo>> {
    let list: Vec<ReleaseEntry> = serde_json::from_str(body).map_err(err("releases JSON"))?;
    Ok(list
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let is_lts = r.is_lts();
            Version::parse(&r.tag_name)
                .ok()
                .map(|version| ReleaseInfo { version, is_lts })
        })
        .take(limit)
        .collect())
}

fn err<E: Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}

fn http_text(url: &str) -> Result<String> {
    ureq::get(url)
        .set("User-Agent", UA)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(err(url))?
        .into_string()
        .map_err(err(url))
}

fn http_reader(url: &str) -> Result<Box<dyn Read + Send + Sync>> {
    Ok(ureq::get(url)
        .set("User-Agent", UA)
        .call()
        .map_err(err(url))?
        .into_reader())
}

pub(crate) fn unpack(archive: &Path, dest: &Path, asset: &str) -> Result<()> {
    let f = File::open(archive).map_err(err("open archive"))?;
    if asset.ends_with(".tar.gz") {
        Archive::new(GzDecoder::new(f))
            .unpack(dest)
            .map_err(err("unpack tar.gz"))
    } else if asset.ends_with(".zip") {
        ZipArchive::new(f)
            .map_err(err("open zip"))?
            .extract(dest)
            .map_err(err("extract zip"))
    } else {
        Err(format!("unsupported archive format: {asset}"))
    }
}

pub(crate) fn unwrap_single_dir(stage: &Path) -> Result<PathBuf> {
    let entries: Vec<PathBuf> = fs::read_dir(stage)
        .map_err(err("stage"))?
        .filter_map(|e| Some(e.ok()?.path()))
        .collect();
    if entries.len() == 1
        && entries[0].is_dir()
        && entries[0].file_name().is_some_and(|n| n != "bin")
    {
        Ok(entries[0].clone())
    } else {
        Ok(stage.to_path_buf())
    }
}

#[cfg(unix)]
pub(crate) fn ensure_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path).map_err(err("stat"))?.permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p).map_err(err("chmod"))
}

#[cfg(not(unix))]
pub(crate) fn ensure_executable(_path: &Path) -> Result<()> {
    Ok(())
}
