use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};

use crate::version::Version;
use crate::Result;

static MULTISHELL_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let data_dir = env_dir("NSHVM_DATA_DIR")
            .or_else(|| dirs::data_local_dir().map(|d| d.join("nshvm")))
            .ok_or_else(|| anyhow!("could not determine data directory"))?;
        let config_dir = env_dir("NSHVM_CONFIG_DIR")
            .or_else(|| dirs::home_dir().map(|h| h.join(".config/nshvm")))
            .ok_or_else(|| anyhow!("could not determine config directory"))?;
        Ok(Self {
            data_dir,
            config_dir,
        })
    }

    pub fn versions_dir(&self) -> PathBuf {
        self.data_dir.join("versions")
    }
    pub fn version_dir(&self, v: &Version) -> PathBuf {
        self.versions_dir().join(v.to_string())
    }
    pub fn default_file(&self) -> PathBuf {
        self.config_dir.join("default")
    }
    pub fn multishells_dir(&self) -> PathBuf {
        self.data_dir.join("multishells")
    }
    pub fn current_link(&self) -> PathBuf {
        self.data_dir.join("current")
    }
    pub fn aliases_dir(&self) -> PathBuf {
        self.config_dir.join("aliases")
    }
    pub fn alias_file(&self, name: &str) -> PathBuf {
        self.aliases_dir().join(name)
    }
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn multishell_path_from_env() -> Option<PathBuf> {
        env_dir("NSHVM_MULTISHELL_PATH")
    }
    pub fn bin_name() -> &'static str {
        if cfg!(windows) {
            "nsh.exe"
        } else {
            "nsh"
        }
    }

    pub fn next_multishell_path(&self) -> Result<PathBuf> {
        let dir = self.multishells_dir();
        fs::create_dir_all(&dir).context("create multishells dir")?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = MULTISHELL_SEQ.fetch_add(1, Ordering::Relaxed);
        Ok(dir.join(format!("{}_{nanos}_{seq}", process::id())))
    }

    pub fn installed_bin_dir(&self, v: &Version) -> Option<PathBuf> {
        let dir = self.version_dir(v);
        if dir.join(Self::bin_name()).is_file() {
            return Some(dir);
        }
        let nested = dir.join("bin");
        nested.join(Self::bin_name()).is_file().then_some(nested)
    }

    pub fn list_installed(&self) -> Result<Vec<Version>> {
        let root = self.versions_dir();
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut out: Vec<Version> = fs::read_dir(&root)
            .with_context(|| root.display().to_string())?
            .filter_map(|e| {
                e.ok()?
                    .file_name()
                    .to_str()
                    .and_then(|n| Version::parse(n).ok())
            })
            .filter(|v| self.installed_bin_dir(v).is_some())
            .collect();
        out.sort();
        Ok(out)
    }
}

pub fn env_dir(k: &str) -> Option<PathBuf> {
    env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn update_symlink(link: &Path, target: &Path) -> Result<()> {
    let parent = link
        .parent()
        .ok_or_else(|| anyhow!("symlink path has no parent: {}", link.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let seq = MULTISHELL_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".nshvm-link-{}-{seq}", process::id()));
        let _ = fs::remove_file(&tmp);
        symlink(target, &tmp)
            .with_context(|| format!("create symlink {} -> {}", tmp.display(), target.display()))?;
        if let Err(e) = fs::rename(&tmp, link) {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| {
                format!("update symlink {} -> {}", link.display(), target.display())
            });
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_dir;
        if let Ok(meta) = fs::symlink_metadata(link) {
            let rm = if meta.is_dir() {
                fs::remove_dir(link)
            } else {
                fs::remove_file(link)
            };
            rm.with_context(|| format!("remove {}", link.display()))?;
        }
        symlink_dir(target, link)
            .with_context(|| format!("create symlink {} -> {}", link.display(), target.display()))
    }
}
