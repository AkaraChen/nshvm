use std::fs;
use std::path::Path;

use anyhow::Context;
use serde::Deserialize;

use crate::Result;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct Config {
    #[serde(default, alias = "github_token")]
    pub token: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let content =
            fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
        Self::parse(&content).with_context(|| format!("parse config {}", path.display()))
    }

    pub fn parse(content: &str) -> Result<Self> {
        let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
        let mut cfg: Self = toml::from_str(content)?;
        cfg.token = cfg.token.filter(|s| !s.trim().is_empty());
        cfg.proxy = cfg.proxy.filter(|s| !s.trim().is_empty());
        Ok(cfg)
    }
}
