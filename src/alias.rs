use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{anyhow, bail, Context};

use crate::paths::Paths;
use crate::version::{is_valid_alias_name, VersionSpec};
use crate::Result;

pub const DEFAULT_ALIAS: &str = "default";

pub fn get_alias(paths: &Paths, name: &str) -> Result<Option<String>> {
    validate_name(name)?;
    if name == DEFAULT_ALIAS {
        if let Some(val) = read_trimmed(&paths.default_file())? {
            return Ok(Some(val));
        }
    }
    read_trimmed(&paths.alias_file(name))
}

pub fn set_alias(paths: &Paths, name: &str, raw_target: &str) -> Result<String> {
    validate_name(name)?;
    let spec = VersionSpec::parse(raw_target)?;
    if let VersionSpec::Alias(ref target) = spec {
        if target == name {
            bail!("cyclic alias detected: {name} -> {name}");
        }
        if get_alias(paths, target)?.is_none() {
            bail!("invalid alias target '{target}': not a valid version, range, keyword, or existing alias");
        }
        follow_alias_chain(paths, target, &mut vec![name.to_string()])?;
    }
    let normalized = spec.normalized();
    if name == DEFAULT_ALIAS {
        fs::create_dir_all(&paths.config_dir).context("create config dir")?;
        fs::write(paths.default_file(), format!("{normalized}\n")).context("write default")?;
        let _ = fs::remove_file(paths.alias_file(DEFAULT_ALIAS));
    } else {
        fs::create_dir_all(paths.aliases_dir()).context("create aliases dir")?;
        fs::write(paths.alias_file(name), format!("{normalized}\n"))
            .with_context(|| format!("write alias '{name}'"))?;
    }
    Ok(normalized)
}

pub fn remove_alias(paths: &Paths, name: &str) -> Result<()> {
    validate_name(name)?;
    let candidates: &[std::path::PathBuf] = if name == DEFAULT_ALIAS {
        &[paths.default_file(), paths.alias_file(DEFAULT_ALIAS)]
    } else {
        &[paths.alias_file(name)]
    };
    let mut removed = false;
    for p in candidates.iter().filter(|p| p.is_file()) {
        fs::remove_file(p).with_context(|| format!("remove alias '{name}'"))?;
        removed = true;
    }
    if !removed {
        bail!("alias '{name}' is not set");
    }
    Ok(())
}

pub fn list_aliases(paths: &Paths) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    let dir = paths.aliases_dir();
    if dir.is_dir() {
        for entry in fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
            let entry = entry.with_context(|| dir.display().to_string())?;
            if let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|n| entry.path().is_file() && is_valid_alias_name(n))
            {
                if let Some(val) = read_trimmed(&entry.path())? {
                    map.insert(name.to_string(), val);
                }
            }
        }
    }
    if let Some(val) = read_trimmed(&paths.default_file())? {
        map.insert(DEFAULT_ALIAS.into(), val);
    }
    Ok(map)
}

pub fn resolve_alias_chain(paths: &Paths, spec: VersionSpec) -> Result<(VersionSpec, Vec<String>)> {
    let mut chain = Vec::new();
    match spec {
        VersionSpec::Alias(name) => Ok((follow_alias_chain(paths, &name, &mut chain)?, chain)),
        other => Ok((other, chain)),
    }
}

fn follow_alias_chain(paths: &Paths, start: &str, chain: &mut Vec<String>) -> Result<VersionSpec> {
    let mut current = start.to_string();
    loop {
        if chain.iter().any(|x| x == &current) {
            chain.push(current);
            bail!("cyclic alias detected: {}", chain.join(" -> "));
        }
        let target =
            get_alias(paths, &current)?.ok_or_else(|| anyhow!("unknown alias '{current}'"))?;
        chain.push(current);
        let parsed = VersionSpec::parse(&target).with_context(|| {
            format!(
                "alias '{}' has invalid target '{target}'",
                chain.last().unwrap()
            )
        })?;
        match parsed {
            VersionSpec::Alias(next) => current = next,
            other => return Ok(other),
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if !is_valid_alias_name(name) {
        bail!("invalid alias name '{name}': must start with a letter (not v<digit>), use only [A-Za-z0-9._-], and not be 'latest' or 'lts'");
    }
    Ok(())
}

fn read_trimmed(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let s = fs::read_to_string(path).with_context(|| path.display().to_string())?;
    let trimmed = s.trim_start_matches('\u{FEFF}').trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}
