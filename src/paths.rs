use std::env;
use std::fs;
use std::path::PathBuf;

use crate::version::Version;
use crate::Result;

#[derive(Debug, Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let data_dir = match env_dir("NSHVM_DATA_DIR") {
            Some(d) => d,
            None if cfg!(windows) => req_env("LOCALAPPDATA")?.join("nshvm"),
            None => req_env("HOME")?.join(".local/share/nshvm"),
        };
        let config_dir = match env_dir("NSHVM_CONFIG_DIR") {
            Some(d) => d,
            None => {
                req_env(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?.join(".config/nshvm")
            }
        };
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

    pub fn bin_name() -> &'static str {
        if cfg!(windows) {
            "nsh.exe"
        } else {
            "nsh"
        }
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
            .map_err(|e| format!("{}: {e}", root.display()))?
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

fn env_dir(k: &str) -> Option<PathBuf> {
    env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn req_env(k: &str) -> Result<PathBuf> {
    env_dir(k).ok_or_else(|| format!("{k} is not set"))
}
