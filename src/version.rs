use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use semver::VersionReq;

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

    pub fn to_semver(self) -> semver::Version {
        semver::Version::new(self.major, self.minor, self.patch)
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
pub enum VersionSpec {
    Exact(Version),
    Latest,
    Lts,
    Range { raw: String, req: VersionReq },
    Alias(String),
}

impl VersionSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() || s.contains('\n') || s.contains('\r') {
            return Err(format!("invalid version spec '{s}'"));
        }
        if s.eq_ignore_ascii_case("latest") {
            return Ok(Self::Latest);
        }
        if s.eq_ignore_ascii_case("lts") {
            return Ok(Self::Lts);
        }
        if let Ok(v) = Version::parse(s) {
            return Ok(Self::Exact(v));
        }
        if looks_like_range(s) {
            let normalized = normalize_range(s)?;
            let req = VersionReq::parse(&normalized)
                .map_err(|e| format!("invalid semver range '{s}': {e}"))?;
            return Ok(Self::Range {
                raw: s.to_string(),
                req,
            });
        }
        if is_valid_alias_name(s) {
            return Ok(Self::Alias(s.to_string()));
        }
        Err(format!(
            "invalid version spec '{s}': expected MAJOR.MINOR.PATCH, semver range, latest, lts, or alias name"
        ))
    }

    pub fn normalized(&self) -> String {
        match self {
            Self::Exact(v) => v.to_string(),
            Self::Latest => "latest".to_string(),
            Self::Lts => "lts".to_string(),
            Self::Range { raw, .. } => raw.clone(),
            Self::Alias(name) => name.clone(),
        }
    }
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(v) => write!(f, "v{v}"),
            Self::Latest => write!(f, "latest"),
            Self::Lts => write!(f, "lts"),
            Self::Range { raw, .. } => write!(f, "{raw}"),
            Self::Alias(name) => write!(f, "{name}"),
        }
    }
}

pub fn is_valid_alias_name(name: &str) -> bool {
    if name.is_empty()
        || name.eq_ignore_ascii_case("latest")
        || name.eq_ignore_ascii_case("lts")
        || name.contains("..")
        || name.ends_with('.')
    {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    if (bytes[0] == b'v' || bytes[0] == b'V') && bytes.get(1).is_some_and(u8::is_ascii_digit) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'.')
}

pub fn highest_matching(versions: &[Version], req: &VersionReq) -> Option<Version> {
    versions
        .iter()
        .copied()
        .filter(|v| req.matches(&v.to_semver()))
        .max()
}

fn looks_like_range(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'^' | b'~' | b'=' | b'<' | b'>' | b'*') || first.is_ascii_digit() {
        return true;
    }
    (first == b'v' || first == b'V') && bytes.get(1).is_some_and(u8::is_ascii_digit)
}

fn normalize_range(s: &str) -> Result<String> {
    let mut comparators = Vec::new();
    for segment in s.split(',') {
        let seg = segment.trim();
        if seg.is_empty() {
            return Err(format!("invalid semver range '{s}'"));
        }
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i];
            let combined = if is_bare_operator(tok) {
                i += 1;
                if i >= tokens.len() {
                    return Err(format!("invalid semver range '{s}'"));
                }
                format!("{tok}{}", strip_v_prefix(tokens[i]))
            } else {
                normalize_comparator_token(tok)
            };
            comparators.push(combined);
            i += 1;
        }
    }
    if comparators.is_empty() {
        return Err(format!("invalid semver range '{s}'"));
    }
    Ok(comparators.join(", "))
}

fn is_bare_operator(tok: &str) -> bool {
    matches!(tok, ">=" | "<=" | ">" | "<" | "=" | "^" | "~")
}

fn strip_v_prefix(s: &str) -> &str {
    let bytes = s.as_bytes();
    if (bytes.first() == Some(&b'v') || bytes.first() == Some(&b'V'))
        && bytes.get(1).is_some_and(u8::is_ascii_digit)
    {
        &s[1..]
    } else {
        s
    }
}

fn normalize_comparator_token(tok: &str) -> String {
    for op in [">=", "<=", ">", "<", "=", "^", "~"] {
        if let Some(rest) = tok.strip_prefix(op) {
            return format!("{op}{}", strip_v_prefix(rest));
        }
    }
    let bare = strip_v_prefix(tok);
    let parts: Vec<&str> = bare.split('.').collect();
    let all_digits = !parts.is_empty()
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if all_digits && (parts.len() == 1 || parts.len() == 2) {
        format!("{bare}.*")
    } else {
        bare.to_string()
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

pub fn read_version_spec_file(path: &Path) -> Result<VersionSpec> {
    let s = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    VersionSpec::parse(&s).map_err(|e| format!("{}: {e}", path.display()))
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
    Err(no_version_configured_err(default_file))
}

pub fn resolve_version_spec(
    env_val: Option<&str>,
    cwd: &Path,
    default_file: &Path,
) -> Result<(VersionSpec, VersionSource)> {
    if let Some(raw) = env_val.filter(|s| !s.trim().is_empty()) {
        let spec = VersionSpec::parse(raw).map_err(|e| format!("NSH_VERSION: {e}"))?;
        return Ok((spec, VersionSource::Env));
    }
    if let Some(file) = find_version_file(cwd) {
        return Ok((read_version_spec_file(&file)?, VersionSource::File(file)));
    }
    if default_file.is_file() {
        let spec = read_version_spec_file(default_file)?;
        return Ok((spec, VersionSource::Default(default_file.to_path_buf())));
    }
    Err(no_version_configured_err(default_file))
}

fn no_version_configured_err(default_file: &Path) -> String {
    format!(
        "no nsh version configured. Set one via:\n  \
         1. NSH_VERSION environment variable\n  \
         2. .nsh_version in the current or a parent directory\n  \
         3. `nshvm default <version>` ({})",
        default_file.display()
    )
}
