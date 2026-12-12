use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{anyhow, bail, Context};
use semver::VersionReq;

use crate::Result;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(semver::Version);

impl Version {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim_start_matches('\u{FEFF}').trim();
        let bare = s.strip_prefix('v').unwrap_or(s);
        let v = semver::Version::parse(bare)
            .ok()
            .filter(|v| v.pre.is_empty() && v.build.is_empty())
            .ok_or_else(|| anyhow!("invalid version '{s}': expected MAJOR.MINOR.PATCH"))?;
        Ok(Self(v))
    }

    pub fn as_semver(&self) -> &semver::Version {
        &self.0
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Version {
    type Err = anyhow::Error;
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
        let s = raw.trim_start_matches('\u{FEFF}').trim();
        if s.is_empty() || s.contains(['\n', '\r']) {
            bail!("invalid version spec '{s}'");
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
            let req = VersionReq::parse(&normalize_range(s)?)
                .with_context(|| format!("invalid semver range '{s}'"))?;
            return Ok(Self::Range { raw: s.into(), req });
        }
        if is_valid_alias_name(s) {
            return Ok(Self::Alias(s.into()));
        }
        bail!("invalid version spec '{s}': expected MAJOR.MINOR.PATCH, semver range, latest, lts, or alias name")
    }

    pub fn normalized(&self) -> String {
        match self {
            Self::Exact(v) => v.to_string(),
            Self::Latest => "latest".into(),
            Self::Lts => "lts".into(),
            Self::Range { raw, .. } | Self::Alias(raw) => raw.clone(),
        }
    }
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(v) => write!(f, "v{v}"),
            Self::Latest => f.write_str("latest"),
            Self::Lts => f.write_str("lts"),
            Self::Range { raw, .. } | Self::Alias(raw) => f.write_str(raw),
        }
    }
}

pub fn is_valid_alias_name(name: &str) -> bool {
    let b = name.as_bytes();
    !name.is_empty()
        && !name.eq_ignore_ascii_case("latest")
        && !name.eq_ignore_ascii_case("lts")
        && !name.contains("..")
        && !name.ends_with('.')
        && b[0].is_ascii_alphabetic()
        && !is_v_digit(b)
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

pub fn highest_matching(versions: &[Version], req: &VersionReq) -> Option<Version> {
    versions
        .iter()
        .filter(|v| req.matches(v.as_semver()))
        .max()
        .cloned()
}

fn is_v_digit(b: &[u8]) -> bool {
    matches!(b.first(), Some(b'v' | b'V')) && b.get(1).is_some_and(u8::is_ascii_digit)
}

fn looks_like_range(s: &str) -> bool {
    let b = s.as_bytes();
    matches!(
        b.first(),
        Some(b'^' | b'~' | b'=' | b'<' | b'>' | b'*' | b'0'..=b'9')
    ) || is_v_digit(b)
}

fn strip_v(s: &str) -> &str {
    if is_v_digit(s.as_bytes()) {
        &s[1..]
    } else {
        s
    }
}

fn normalize_range(s: &str) -> Result<String> {
    const OPS: &[&str] = &[">=", "<=", ">", "<", "=", "^", "~"];
    let mut out = Vec::new();
    for seg in s.split(',') {
        let seg = seg.trim();
        if seg.is_empty() {
            bail!("invalid semver range '{s}'");
        }
        let mut tokens = seg.split_whitespace();
        while let Some(tok) = tokens.next() {
            if OPS.contains(&tok) {
                let next = tokens
                    .next()
                    .ok_or_else(|| anyhow!("invalid semver range '{s}'"))?;
                out.push(format!("{tok}{}", strip_v(next)));
            } else if let Some((op, rest)) = OPS
                .iter()
                .find_map(|op| tok.strip_prefix(op).map(|r| (*op, r)))
            {
                out.push(format!("{op}{}", strip_v(rest)));
            } else {
                let bare = strip_v(tok);
                let parts: Vec<&str> = bare.split('.').collect();
                let numeric = !parts.is_empty()
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()));
                out.push(if numeric && parts.len() <= 2 {
                    format!("{bare}.*")
                } else {
                    bare.into()
                });
            }
        }
    }
    if out.is_empty() {
        bail!("invalid semver range '{s}'");
    }
    Ok(out.join(", "))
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
            Self::Env => f.write_str("NSH_VERSION"),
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

pub fn read_version_spec_file(path: &Path) -> Result<VersionSpec> {
    let s = fs::read_to_string(path).with_context(|| path.display().to_string())?;
    VersionSpec::parse(&s).with_context(|| path.display().to_string())
}

pub fn resolve_version_spec(
    env_val: Option<&str>,
    cwd: &Path,
    default_file: &Path,
) -> Result<(VersionSpec, VersionSource)> {
    if let Some(raw) = env_val.filter(|s| !s.trim().is_empty()) {
        return Ok((
            VersionSpec::parse(raw).context("NSH_VERSION")?,
            VersionSource::Env,
        ));
    }
    if let Some(file) = find_version_file(cwd) {
        return Ok((read_version_spec_file(&file)?, VersionSource::File(file)));
    }
    if default_file.is_file() {
        return Ok((
            read_version_spec_file(default_file)?,
            VersionSource::Default(default_file.to_path_buf()),
        ));
    }
    bail!(
        "no nsh version configured. Set one via:\n  \
         1. NSH_VERSION environment variable\n  \
         2. .nsh_version in the current or a parent directory\n  \
         3. `nshvm default <version>` ({})",
        default_file.display()
    )
}
