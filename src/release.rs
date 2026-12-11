use std::collections::VecDeque;
use std::env;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use flate2::read::GzDecoder;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use semver::VersionReq;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::Builder;
use zip::ZipArchive;

use crate::config::Config;
use crate::net::{HttpClient, NetworkConfig};
use crate::paths::Paths;
use crate::version::Version;
use crate::Result;

const GH_MAX_PAGES: usize = 20;
const GH_ACCEPT: &str = "application/vnd.github+json";
const MAX_INSTALL_CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
pub enum ReleaseSource {
    Http {
        api: String,
        dl: String,
        github: bool,
        client: Arc<HttpClient>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed(PathBuf),
    AlreadyInstalled(PathBuf),
}

pub(crate) struct AssetStream {
    pub(crate) reader: Box<dyn Read + Send + Sync>,
    pub(crate) len: Option<u64>,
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
        let net = NetworkConfig::from_env_and_cli(None, None, &Config::default());
        Self::github_with_client(owner, repo, Arc::new(HttpClient::new(net)))
    }

    pub fn github_with_client(owner: &str, repo: &str, client: Arc<HttpClient>) -> Self {
        Self::Http {
            api: format!("https://api.github.com/repos/{owner}/{repo}"),
            dl: format!("https://github.com/{owner}/{repo}/releases/download"),
            github: true,
            client,
        }
    }

    pub fn from_env_or_github_with_client(
        env_key: &str,
        owner: &str,
        repo: &str,
        client: Arc<HttpClient>,
    ) -> Self {
        match env::var(env_key) {
            Ok(b) if !b.trim().is_empty() => Self::parse_with_client(b.trim(), client),
            _ => Self::github_with_client(owner, repo, client),
        }
    }

    pub fn from_env_or_github(env_key: &str, owner: &str, repo: &str) -> Self {
        let net = NetworkConfig::from_env_and_cli(None, None, &Config::default());
        Self::from_env_or_github_with_client(env_key, owner, repo, Arc::new(HttpClient::new(net)))
    }

    pub fn from_env() -> Self {
        let net = NetworkConfig::from_env_and_cli(None, None, &Config::default());
        Self::from_env_with_network(net)
    }

    pub fn from_env_with_network(net: NetworkConfig) -> Self {
        let client = Arc::new(HttpClient::new(net));
        Self::from_env_or_github_with_client("NSHVM_RELEASES_BASE", "longbridge", "nsh", client)
    }

    pub fn self_update_from_env() -> Self {
        Self::from_env_or_github("NSHVM_SELF_UPDATE_BASE", "AkaraChen", "nshvm")
    }

    pub fn self_update_source(&self, paths: &Paths) -> Self {
        let client = match self {
            Self::Http { client, .. } => Arc::clone(client),
            Self::LocalDir(_) => {
                let config = Config::load(&paths.config_file()).unwrap_or_default();
                let net = NetworkConfig::from_env_and_cli(None, None, &config);
                Arc::new(HttpClient::new(net))
            }
        };
        Self::from_env_or_github_with_client("NSHVM_SELF_UPDATE_BASE", "AkaraChen", "nshvm", client)
    }

    pub fn http(
        api: impl Into<String>,
        dl: impl Into<String>,
        github: bool,
        client: Arc<HttpClient>,
    ) -> Self {
        Self::Http {
            api: api.into(),
            dl: dl.into(),
            github,
            client,
        }
    }
    pub fn parse(base: &str) -> Self {
        let net = NetworkConfig::from_env_and_cli(None, None, &Config::default());
        Self::parse_with_client(base, Arc::new(HttpClient::new(net)))
    }

    pub fn parse_with_client(base: &str, client: Arc<HttpClient>) -> Self {
        if base.starts_with("http://") || base.starts_with("https://") {
            let b = base.trim_end_matches('/');
            Self::Http {
                api: b.into(),
                dl: format!("{b}/download"),
                github: false,
                client,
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
                api,
                github: true,
                client,
                ..
            } => {
                let per_page = limit.clamp(30, 100);
                let mut versions = Vec::new();
                for page in 1..=GH_MAX_PAGES {
                    let url = format!("{api}/releases?per_page={per_page}&page={page}");
                    let body = client.get_text(&url, Some(GH_ACCEPT))?;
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
            Self::Http { api, client, .. } => {
                let body = client.get_text(&format!("{api}/releases.json"), Some(GH_ACCEPT))?;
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
            api,
            github: true,
            client,
            ..
        } = self
        {
            let body = client.get_text(&format!("{api}/releases/latest"), Some(GH_ACCEPT))?;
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

    pub(crate) fn open_asset(&self, v: &Version, file: &str) -> Result<AssetStream> {
        match self {
            Self::Http { dl, client, .. } => {
                let body = client.get_reader(&format!("{dl}/v{v}/{file}"))?;
                Ok(AssetStream {
                    reader: body.reader,
                    len: body.content_length,
                })
            }
            Self::LocalDir(d) => {
                let p = d.join("download").join(format!("v{v}")).join(file);
                let file = File::open(&p).map_err(err(&p.display().to_string()))?;
                let len = file.metadata().ok().map(|m| m.len());
                Ok(AssetStream {
                    reader: Box::new(file),
                    len,
                })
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
    download_and_install_with_progress(source, version, paths, os, arch, None)
}

pub fn download_and_install_with_progress(
    source: &ReleaseSource,
    version: &Version,
    paths: &Paths,
    os: &str,
    arch: &str,
    multi: Option<&MultiProgress>,
) -> Result<PathBuf> {
    let asset = asset_name_for(os, arch)?;
    let sha_stream = source.open_asset(version, &format!("{asset}.sha256"))?;
    let sha = io::read_to_string(sha_stream.reader).map_err(err("read sha256"))?;
    let expected = parse_sha256(&sha)?;

    let vdir = paths.versions_dir();
    fs::create_dir_all(&vdir).map_err(err("versions dir"))?;
    let tmp = Builder::new()
        .prefix(&format!(".tmp-{version}-"))
        .tempdir_in(&vdir)
        .map_err(err("tempdir"))?;
    let archive = tmp.path().join(&asset);

    let asset_stream = source.open_asset(version, &asset)?;
    let pb = create_progress_bar(version, asset_stream.len, multi);

    let download_res = (|| -> Result<()> {
        let mut out = File::create(&archive).map_err(err("create archive"))?;
        let mut wrapped = pb.wrap_read(asset_stream.reader);
        io::copy(&mut wrapped, &mut out).map_err(err("download"))?;
        out.flush().map_err(err("flush"))?;
        Ok(())
    })();
    pb.finish_and_clear();
    download_res?;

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

pub fn install_versions(
    source: &ReleaseSource,
    versions: &[Version],
    paths: &Paths,
    os: &str,
    arch: &str,
) -> Vec<(Version, Result<InstallOutcome>)> {
    if versions.is_empty() {
        return Vec::new();
    }
    if versions.len() == 1 {
        let v = versions[0];
        let res = install_one(source, &v, paths, os, arch, None);
        return vec![(v, res)];
    }

    if let Err(e) = fs::create_dir_all(paths.versions_dir()) {
        let msg = format!("versions dir: {e}");
        return versions.iter().map(|&v| (v, Err(msg.clone()))).collect();
    }

    let multi = MultiProgress::with_draw_target(progress_draw_target());
    let queue: Mutex<VecDeque<(usize, Version)>> =
        Mutex::new(versions.iter().copied().enumerate().collect());
    let results: Mutex<Vec<Option<Result<InstallOutcome>>>> =
        Mutex::new((0..versions.len()).map(|_| None).collect());

    let workers = versions.len().min(MAX_INSTALL_CONCURRENCY);
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let next = {
                    let mut guard = queue.lock().unwrap();
                    guard.pop_front()
                };
                let Some((idx, v)) = next else {
                    break;
                };
                let outcome = install_one(source, &v, paths, os, arch, Some(&multi));
                results.lock().unwrap()[idx] = Some(outcome);
            });
        }
    });

    let collected = results.into_inner().unwrap();
    versions
        .iter()
        .copied()
        .zip(collected)
        .map(|(v, r)| {
            (
                v,
                r.unwrap_or_else(|| Err("install task did not run".into())),
            )
        })
        .collect()
}

fn install_one(
    source: &ReleaseSource,
    version: &Version,
    paths: &Paths,
    os: &str,
    arch: &str,
    multi: Option<&MultiProgress>,
) -> Result<InstallOutcome> {
    if let Some(dir) = paths.installed_bin_dir(version) {
        return Ok(InstallOutcome::AlreadyInstalled(dir));
    }
    let dir = download_and_install_with_progress(source, version, paths, os, arch, multi)?;
    Ok(InstallOutcome::Installed(dir))
}

fn progress_draw_target() -> ProgressDrawTarget {
    if io::stderr().is_terminal() {
        ProgressDrawTarget::stderr_with_hz(15)
    } else {
        ProgressDrawTarget::hidden()
    }
}

fn create_progress_bar(
    version: &Version,
    total: Option<u64>,
    multi: Option<&MultiProgress>,
) -> ProgressBar {
    let pb = match total {
        Some(len) => {
            let pb = match multi {
                Some(mp) => mp.add(ProgressBar::new(len)),
                None => ProgressBar::with_draw_target(Some(len), progress_draw_target()),
            };
            let style = ProgressStyle::with_template(
                "{prefix:<10} [{bar:30.cyan/blue}] {percent:>3}% {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=>-");
            pb.set_style(style);
            pb
        }
        None => {
            let pb = match multi {
                Some(mp) => mp.add(ProgressBar::new_spinner()),
                None => ProgressBar::with_draw_target(None, progress_draw_target()),
            };
            let style =
                ProgressStyle::with_template("{prefix:<10} {spinner} {bytes} ({bytes_per_sec})")
                    .unwrap_or_else(|_| ProgressStyle::default_spinner());
            pb.set_style(style);
            pb
        }
    };
    pb.set_prefix(format!("v{version}"));
    pb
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
