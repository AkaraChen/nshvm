use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::paths::Paths;
use crate::version::{is_valid_alias_name, VersionSpec};
use crate::Result;

pub const DEFAULT_ALIAS: &str = "default";

pub fn get_alias(paths: &Paths, name: &str) -> Result<Option<String>> {
    validate_name(name)?;
    if name == DEFAULT_ALIAS {
        if let Some(val) = read_trimmed_if_exists(&paths.default_file())? {
            return Ok(Some(val));
        }
    }
    read_trimmed_if_exists(&paths.alias_file(name))
}

pub fn set_alias(paths: &Paths, name: &str, raw_target: &str) -> Result<String> {
    validate_name(name)?;
    let spec = VersionSpec::parse(raw_target)?;
    if let VersionSpec::Alias(ref target_alias) = spec {
        if target_alias == name {
            return Err(format!("cyclic alias detected: {name} -> {name}"));
        }
        if get_alias(paths, target_alias)?.is_none() {
            return Err(format!(
                "invalid alias target '{target_alias}': not a valid version, range, keyword, or existing alias"
            ));
        }
        let mut chain = vec![name.to_string()];
        follow_alias_chain(paths, target_alias, &mut chain)?;
    }

    let normalized = spec.normalized();
    if name == DEFAULT_ALIAS {
        fs::create_dir_all(&paths.config_dir).map_err(|e| format!("create config dir: {e}"))?;
        fs::write(paths.default_file(), format!("{normalized}\n"))
            .map_err(|e| format!("write default: {e}"))?;
        let legacy = paths.alias_file(DEFAULT_ALIAS);
        if legacy.is_file() {
            let _ = fs::remove_file(legacy);
        }
    } else {
        let dir = paths.aliases_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("create aliases dir: {e}"))?;
        fs::write(paths.alias_file(name), format!("{normalized}\n"))
            .map_err(|e| format!("write alias '{name}': {e}"))?;
    }
    Ok(normalized)
}

pub fn remove_alias(paths: &Paths, name: &str) -> Result<()> {
    validate_name(name)?;
    if name == DEFAULT_ALIAS {
        let mut removed = false;
        for p in [paths.default_file(), paths.alias_file(DEFAULT_ALIAS)] {
            if p.is_file() {
                fs::remove_file(&p).map_err(|e| format!("remove alias '{name}': {e}"))?;
                removed = true;
            }
        }
        if removed {
            return Ok(());
        }
        return Err(format!("alias '{name}' is not set"));
    }

    let path = paths.alias_file(name);
    if !path.is_file() {
        return Err(format!("alias '{name}' is not set"));
    }
    fs::remove_file(&path).map_err(|e| format!("remove alias '{name}': {e}"))
}

pub fn list_aliases(paths: &Paths) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    let dir = paths.aliases_dir();
    if dir.is_dir() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !is_valid_alias_name(&name) {
                continue;
            }
            if let Some(val) = read_trimmed_if_exists(&path)? {
                map.insert(name, val);
            }
        }
    }
    if let Some(val) = read_trimmed_if_exists(&paths.default_file())? {
        map.insert(DEFAULT_ALIAS.to_string(), val);
    }
    Ok(map)
}

pub fn resolve_alias_chain(paths: &Paths, spec: VersionSpec) -> Result<(VersionSpec, Vec<String>)> {
    let mut chain = Vec::new();
    match spec {
        VersionSpec::Alias(name) => {
            let resolved = follow_alias_chain(paths, &name, &mut chain)?;
            Ok((resolved, chain))
        }
        other => Ok((other, chain)),
    }
}

fn follow_alias_chain(paths: &Paths, start: &str, chain: &mut Vec<String>) -> Result<VersionSpec> {
    let mut current_name = start.to_string();
    loop {
        if chain.iter().any(|x| x == &current_name) {
            chain.push(current_name);
            return Err(format!("cyclic alias detected: {}", chain.join(" -> ")));
        }
        let target = get_alias(paths, &current_name)?
            .ok_or_else(|| format!("unknown alias '{current_name}'"))?;
        chain.push(current_name);
        let parsed = VersionSpec::parse(&target).map_err(|e| {
            format!(
                "alias '{}' has invalid target '{target}': {e}",
                chain.last().unwrap()
            )
        })?;
        match parsed {
            VersionSpec::Alias(next) => current_name = next,
            other => return Ok(other),
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if !is_valid_alias_name(name) {
        return Err(format!(
            "invalid alias name '{name}': must start with a letter (not v<digit>), use only [A-Za-z0-9._-], and not be 'latest' or 'lts'"
        ));
    }
    Ok(())
}

fn read_trimmed_if_exists(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let s = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}
