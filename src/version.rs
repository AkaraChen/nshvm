use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        let bad = || format!("invalid version '{s}': expected MAJOR.MINOR.PATCH");
        if s.is_empty() || s.chars().any(char::is_whitespace) {
            return Err(bad());
        }
        let bare = s.strip_prefix('v').unwrap_or(s);
        let p: Vec<&str> = bare.split('.').collect();
        let valid = p.len() == 3
            && p.iter()
                .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()));
        if !valid {
            return Err(bad());
        }
        Ok(Self {
            major: p[0].parse().map_err(|_| bad())?,
            minor: p[1].parse().map_err(|_| bad())?,
            patch: p[2].parse().map_err(|_| bad())?,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for Version {
    type Err = String;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSource {
    Env,
    File(PathBuf),
    Default(PathBuf),
}

impl fmt::Display for VersionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "NSH_VERSION"),
            Self::File(p) => write!(f, "{}", p.display()),
            Self::Default(p) => write!(f, "default ({})", p.display()),
        }
    }
}

pub fn find_version_file(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|d| d.join(".nsh_version"))
        .find(|p| p.is_file())
}

pub fn read_version_file(path: &Path) -> Result<Version> {
    let s = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Version::parse(&s).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn resolve_version(
    env_val: Option<&str>,
    cwd: &Path,
    default_file: &Path,
) -> Result<(Version, VersionSource)> {
    if let Some(raw) = env_val.filter(|s| !s.trim().is_empty()) {
        let v = Version::parse(raw).map_err(|e| format!("NSH_VERSION: {e}"))?;
        return Ok((v, VersionSource::Env));
    }
    if let Some(file) = find_version_file(cwd) {
        return Ok((read_version_file(&file)?, VersionSource::File(file)));
    }
    if default_file.is_file() {
        let v = read_version_file(default_file)?;
        return Ok((v, VersionSource::Default(default_file.to_path_buf())));
    }
    Err(format!(
        "no nsh version configured. Set one via:\n  \
         1. NSH_VERSION environment variable\n  \
         2. .nsh_version in the current or a parent directory\n  \
         3. `nshvm default <version>` ({})",
        default_file.display()
    ))
}
