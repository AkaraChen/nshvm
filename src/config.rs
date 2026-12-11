use std::fs;
use std::path::Path;

use crate::Result;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Config {
    pub token: Option<String>,
    pub proxy: Option<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let content =
            fs::read_to_string(path).map_err(|e| format!("read config {}: {e}", path.display()))?;
        Self::parse(&content).map_err(|e| format!("parse config {}: {e}", path.display()))
    }

    pub fn parse(content: &str) -> Result<Self> {
        let mut cfg = Self::default();
        for (idx, raw_line) in content.lines().enumerate() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() || (line.starts_with('[') && line.ends_with(']')) {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!("line {}: expected 'key = value'", idx + 1));
            };
            let key = raw_key.trim();
            let val = parse_value(raw_val.trim()).map_err(|e| format!("line {}: {e}", idx + 1))?;
            let val = (!val.is_empty()).then_some(val);
            match key {
                "token" | "github_token" => cfg.token = val,
                "proxy" => cfg.proxy = val,
                _ => {}
            }
        }
        Ok(cfg)
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_value(raw: &str) -> Result<String> {
    if let Some(rest) = raw.strip_prefix('"') {
        let Some(inner) = rest.strip_suffix('"') else {
            return Err("unterminated double-quoted string".into());
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err("dangling escape in string".into()),
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if let Some(rest) = raw.strip_prefix('\'') {
        let Some(inner) = rest.strip_suffix('\'') else {
            return Err("unterminated single-quoted string".into());
        };
        Ok(inner.to_string())
    } else {
        Ok(raw.to_string())
    }
}
