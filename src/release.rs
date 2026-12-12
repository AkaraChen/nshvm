use std::env;
use std::fs::{self, File};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{anyhow, bail, Context};
use indicatif::MultiProgress;
use semver::VersionReq;
use serde::Deserialize;
use serde_json::Value;

use crate::archive::{
    asset_name_for_prefix, ensure_executable, fetch_and_unpack, progress_draw_target, status_log,
    AssetStream,
};
use crate::net::{HttpClient, NetworkConfig};
use crate::paths::Paths;
use crate::version::Version;
use crate::Result;

pub use crate::archive::{parse_sha256, sha256_file};

const GH_MAX_PAGES: usize = 20;
const GH_ACCEPT: &str = "application/vnd.github+json";
const MAX_INSTALL_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: Version,
    pub is_lts: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed(PathBuf),
    AlreadyInstalled(PathBuf),
}

/// OCP extension point for release providers (GitHub API, HTTP mirrors, local directories).
pub trait ReleaseBackend: Send + Sync {
    fn fetch_release_infos(&self, limit: usize) -> Result<Vec<ReleaseInfo>>;
    fn open_asset(&self, version: &Version, file: &str) -> Result<AssetStream>;

    fn fetch_releases(&self, limit: usize) -> Result<Vec<Version>> {
        Ok(self
            .fetch_release_infos(limit)?
            .into_iter()
            .map(|r| r.version)
            .collect())
    }
    fn fetch_latest(&self) -> Result<Version> {
        self.fetch_releases(usize::MAX)?
            .into_iter()
            .max()
            .context("no valid releases found")
    }
    fn fetch_lts(&self) -> Result<Version> {
        let infos = self.fetch_release_infos(usize::MAX)?;
        infos
            .iter()
            .filter(|r| r.is_lts)
            .map(|r| r.version.clone())
            .max()
            .or_else(|| infos.into_iter().map(|r| r.version).max())
            .context("no valid releases found")
    }
    fn fetch_matching(&self, req: &VersionReq) -> Result<Option<Version>> {
        Ok(self
            .fetch_releases(usize::MAX)?
            .into_iter()
            .filter(|v| req.matches(v.as_semver()))
            .max())
    }
}

pub struct GitHubBackend {
    api: String,
    dl: String,
    paginated: bool,
    client: Arc<HttpClient>,
}

impl ReleaseBackend for GitHubBackend {
    fn fetch_release_infos(&self, limit: usize) -> Result<Vec<ReleaseInfo>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if !self.paginated {
            let body = self
                .client
                .get_text(&format!("{}/releases.json", self.api), Some(GH_ACCEPT))?;
            return parse_stable_releases(&body, limit);
        }
        let per_page = limit.clamp(30, 100);
        let mut out = Vec::new();
        for page in 1..=GH_MAX_PAGES {
            let url = format!("{}/releases?per_page={per_page}&page={page}", self.api);
            let list: Vec<ReleaseEntry> =
                serde_json::from_str(&self.client.get_text(&url, Some(GH_ACCEPT))?)
                    .context("releases JSON")?;
            let raw_len = list.len();
            out.extend(extract_stable(list));
            if out.len() >= limit || raw_len < per_page {
                out.truncate(limit);
                break;
            }
        }
        Ok(out)
    }

    fn fetch_latest(&self) -> Result<Version> {
        if !self.paginated {
            return self
                .fetch_releases(usize::MAX)?
                .into_iter()
                .max()
                .context("no valid releases found");
        }
        let body = self
            .client
            .get_text(&format!("{}/releases/latest", self.api), Some(GH_ACCEPT))?;
        let e: ReleaseEntry = serde_json::from_str(&body).context("latest JSON")?;
        Version::parse(&e.tag_name)
    }

    fn open_asset(&self, v: &Version, file: &str) -> Result<AssetStream> {
        let body = self
            .client
            .get_reader(&format!("{}/v{v}/{file}", self.dl))?;
        Ok(AssetStream {
            reader: body.reader,
            len: body.content_length,
        })
    }
}

pub struct LocalDirBackend {
    root: PathBuf,
}

impl ReleaseBackend for LocalDirBackend {
    fn fetch_release_infos(&self, limit: usize) -> Result<Vec<ReleaseInfo>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        parse_stable_releases(
            &fs::read_to_string(self.root.join("releases.json")).context("releases.json")?,
            limit,
        )
    }

    fn open_asset(&self, v: &Version, file: &str) -> Result<AssetStream> {
        let p = self.root.join("download").join(format!("v{v}")).join(file);
        let f = File::open(&p).with_context(|| p.display().to_string())?;
        let len = f.metadata().ok().map(|m| m.len());
        Ok(AssetStream {
            reader: Box::new(f),
            len,
        })
    }
}

#[derive(Clone)]
pub struct ReleaseSource {
    backend: Arc<dyn ReleaseBackend>,
    client: Arc<HttpClient>,
}

impl Deref for ReleaseSource {
    type Target = dyn ReleaseBackend;
    fn deref(&self) -> &Self::Target {
        self.backend.as_ref()
    }
}

impl ReleaseSource {
    pub fn from_backend(backend: Arc<dyn ReleaseBackend>, client: Arc<HttpClient>) -> Self {
        Self { backend, client }
    }

    pub fn local_dir(root: PathBuf) -> Self {
        Self::from_backend(
            Arc::new(LocalDirBackend { root }),
            Arc::new(HttpClient::default()),
        )
    }

    pub fn http(
        api: impl Into<String>,
        dl: impl Into<String>,
        paginated: bool,
        client: Arc<HttpClient>,
    ) -> Self {
        let backend = Arc::new(GitHubBackend {
            api: api.into(),
            dl: dl.into(),
            paginated,
            client: Arc::clone(&client),
        });
        Self::from_backend(backend, client)
    }

    pub fn from_env_or_github(
        env_key: &str,
        owner: &str,
        repo: &str,
        client: Arc<HttpClient>,
    ) -> Self {
        if let Some(base) = env::var(env_key)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return if base.starts_with("http://") || base.starts_with("https://") {
                let b = base.trim_end_matches('/');
                Self::http(b, format!("{b}/download"), false, client)
            } else {
                let root = PathBuf::from(base.strip_prefix("file://").unwrap_or(&base));
                Self::from_backend(Arc::new(LocalDirBackend { root }), client)
            };
        }
        Self::http(
            format!("https://api.github.com/repos/{owner}/{repo}"),
            format!("https://github.com/{owner}/{repo}/releases/download"),
            true,
            client,
        )
    }

    pub fn from_env_with_network(net: NetworkConfig) -> Self {
        Self::from_env_or_github(
            "NSHVM_RELEASES_BASE",
            "longbridge",
            "nsh",
            Arc::new(HttpClient::new(net)),
        )
    }

    pub fn self_update_source(&self) -> Self {
        Self::from_env_or_github(
            "NSHVM_SELF_UPDATE_BASE",
            "AkaraChen",
            "nshvm",
            Arc::clone(&self.client),
        )
    }
}

pub fn asset_name_for(os: &str, arch: &str) -> Result<String> {
    asset_name_for_prefix("nsh", os, arch)
}

pub fn download_and_install(
    source: &dyn ReleaseBackend,
    version: &Version,
    paths: &Paths,
    os: &str,
    arch: &str,
    multi: Option<&MultiProgress>,
) -> Result<PathBuf> {
    let asset = asset_name_for(os, arch)?;
    let staged = fetch_and_unpack(
        |file| source.open_asset(version, file),
        Some(&format!("v{version}")),
        &asset,
        &paths.versions_dir(),
        &format!(".tmp-{version}-"),
        multi,
    )?;
    let dest = paths.version_dir(version);
    status_log(multi, &format!("v{version}: Installing..."));
    if dest.exists() {
        fs::remove_dir_all(&dest).context("replace")?;
    }
    fs::rename(&staged.root, &dest).context("install")?;
    let Some(bin_dir) = paths.installed_bin_dir(version) else {
        let _ = fs::remove_dir_all(&dest);
        bail!("archive {asset} missing '{}' executable", Paths::bin_name());
    };
    ensure_executable(&bin_dir.join(Paths::bin_name()))?;
    Ok(bin_dir)
}

pub fn install_versions(
    source: &dyn ReleaseBackend,
    versions: &[Version],
    paths: &Paths,
    os: &str,
    arch: &str,
) -> Vec<(Version, Result<InstallOutcome>)> {
    let install_one = |v: &Version, mp: Option<&MultiProgress>| match paths.installed_bin_dir(v) {
        Some(dir) => Ok(InstallOutcome::AlreadyInstalled(dir)),
        None => Ok(InstallOutcome::Installed(download_and_install(
            source, v, paths, os, arch, mp,
        )?)),
    };
    if versions.len() <= 1 {
        return versions
            .iter()
            .map(|v| (v.clone(), install_one(v, None)))
            .collect();
    }
    if let Err(e) = fs::create_dir_all(paths.versions_dir()) {
        return versions
            .iter()
            .cloned()
            .map(|v| (v, Err(anyhow!("versions dir: {e}"))))
            .collect();
    }

    let multi = MultiProgress::with_draw_target(progress_draw_target());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(versions.len()));
    thread::scope(|s| {
        for _ in 0..versions.len().min(MAX_INSTALL_CONCURRENCY) {
            s.spawn(|| loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= versions.len() {
                    break;
                }
                let res = install_one(&versions[idx], Some(&multi));
                results
                    .lock()
                    .unwrap()
                    .push((idx, versions[idx].clone(), res));
            });
        }
    });
    let mut out = results.into_inner().unwrap();
    out.sort_by_key(|(idx, _, _)| *idx);
    out.into_iter().map(|(_, v, r)| (v, r)).collect()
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
    lts: Option<Value>,
}

fn extract_stable(list: Vec<ReleaseEntry>) -> impl Iterator<Item = ReleaseInfo> {
    list.into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let is_lts = matches!(&r.lts, Some(Value::Bool(true)))
                || matches!(&r.lts, Some(Value::String(s)) if !s.trim().is_empty())
                || r.name.as_deref().is_some_and(|n| {
                    n.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|t| t.eq_ignore_ascii_case("lts"))
                });
            Version::parse(&r.tag_name)
                .ok()
                .map(|version| ReleaseInfo { version, is_lts })
        })
}

fn parse_stable_releases(body: &str, limit: usize) -> Result<Vec<ReleaseInfo>> {
    Ok(
        extract_stable(serde_json::from_str(body).context("releases JSON")?)
            .take(limit)
            .collect(),
    )
}
