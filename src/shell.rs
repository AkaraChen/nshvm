use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

use crate::Result;

pub const BLOCK_START: &str = "# >>> nshvm initialize >>>";
pub const BLOCK_END: &str = "# <<< nshvm initialize <<<";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
}

impl Shell {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "powershell",
        }
    }

    pub fn parse_name(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let base = trimmed
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        let name = base.strip_suffix(".exe").unwrap_or(&base);
        match name {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "powershell" | "pwsh" => Some(Self::PowerShell),
            _ => None,
        }
    }

    pub fn detect_from_env() -> Result<Self> {
        if let Ok(shell) = env::var("SHELL") {
            if let Some(detected) = Self::parse_name(&shell) {
                return Ok(detected);
            }
        }
        if env::var_os("PSModulePath")
            .filter(|v| !v.is_empty())
            .is_some()
        {
            return Ok(Self::PowerShell);
        }
        Err("could not detect current shell from environment; pass --shell <bash|zsh|fish|powershell>".to_string())
    }

    pub fn env_script(&self, multishell_path: &Path, use_on_cd: bool) -> String {
        let path_str = multishell_path.display().to_string();
        match self {
            Self::Bash => {
                let q = quote_posix(&path_str);
                let mut out =
                    format!("export PATH={q}:\"$PATH\"\nexport NSHVM_MULTISHELL_PATH={q}");
                if use_on_cd {
                    out.push_str(
                        "\n__nshvm_use_on_cd() {\n  if [[ -f .nsh_version ]]; then\n    nshvm use --silent-if-unchanged\n  fi\n}\ncd() {\n  builtin cd \"$@\" || return $?\n  __nshvm_use_on_cd\n}",
                    );
                }
                out
            }
            Self::Zsh => {
                let q = quote_posix(&path_str);
                let mut out =
                    format!("export PATH={q}:\"$PATH\"\nexport NSHVM_MULTISHELL_PATH={q}");
                if use_on_cd {
                    out.push_str(
                        "\n_nshvm_autoload_hook() {\n  if [[ -f .nsh_version ]]; then\n    nshvm use --silent-if-unchanged\n  fi\n}\n(( ${chpwd_functions[(I)_nshvm_autoload_hook]} )) || chpwd_functions+=(_nshvm_autoload_hook)",
                    );
                }
                out
            }
            Self::Fish => {
                let q = quote_fish(&path_str);
                let mut out =
                    format!("set -gx PATH {q} $PATH;\nset -gx NSHVM_MULTISHELL_PATH {q};");
                if use_on_cd {
                    out.push_str(
                        "\nfunction _nshvm_autoload_hook --on-variable PWD --description 'Change nsh version on directory change'\n    status --is-command-substitution; and return\n    if test -f .nsh_version\n        nshvm use --silent-if-unchanged\n    end\nend",
                    );
                }
                out
            }
            Self::PowerShell => {
                let q = quote_powershell(&path_str);
                let mut out = format!(
                    "$env:PATH = {q} + [System.IO.Path]::PathSeparator + $env:PATH\n$env:NSHVM_MULTISHELL_PATH = {q}"
                );
                if use_on_cd {
                    out.push_str(
                        "\nfunction Set-LocationWithNshvm {\n    param($path)\n    if ($null -eq $path) {\n        Microsoft.PowerShell.Management\\Set-Location\n    } else {\n        Microsoft.PowerShell.Management\\Set-Location $path\n    }\n    if (Test-Path -Path \".nsh_version\" -PathType Leaf) {\n        nshvm use --silent-if-unchanged\n    }\n}\nSet-Alias -Name cd -Value Set-LocationWithNshvm -Option AllScope -Force",
                    );
                }
                out
            }
        }
    }

    pub fn init_line(&self, use_on_cd: bool) -> String {
        let cd_flag = if use_on_cd { " --use-on-cd" } else { "" };
        match self {
            Self::Bash => format!("eval \"$(nshvm env --shell bash{cd_flag})\""),
            Self::Zsh => format!("eval \"$(nshvm env --shell zsh{cd_flag})\""),
            Self::Fish => format!("nshvm env --shell fish{cd_flag} | source"),
            Self::PowerShell => {
                format!("nshvm env --shell powershell{cd_flag} | Out-String | Invoke-Expression")
            }
        }
    }

    pub fn rc_path(&self) -> Result<PathBuf> {
        let home = home_dir()?;
        let xdg = non_empty_env("XDG_CONFIG_HOME");
        Ok(match self {
            Self::Bash => home.join(".bashrc"),
            Self::Zsh => non_empty_env("ZDOTDIR").unwrap_or(home).join(".zshrc"),
            Self::Fish => xdg
                .unwrap_or_else(|| home.join(".config"))
                .join("fish/config.fish"),
            Self::PowerShell => {
                if cfg!(windows) {
                    home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1")
                } else {
                    xdg.unwrap_or_else(|| home.join(".config"))
                        .join("powershell/Microsoft.PowerShell_profile.ps1")
                }
            }
        })
    }
}

impl fmt::Display for Shell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn render_rc_block(shell: Shell, use_on_cd: bool) -> String {
    format!("{BLOCK_START}\n{}\n{BLOCK_END}", shell.init_line(use_on_cd))
}

pub fn upsert_rc_block(existing: &str, block: &str) -> Result<String> {
    let lines: Vec<&str> = existing.lines().collect();
    let start_idx = lines
        .iter()
        .position(|l| l.trim_end_matches('\r') == BLOCK_START);
    let end_idx = lines
        .iter()
        .position(|l| l.trim_end_matches('\r') == BLOCK_END);

    match (start_idx, end_idx) {
        (Some(s), Some(e)) if s < e => {
            let mut out_lines: Vec<&str> = Vec::with_capacity(lines.len() + 3);
            out_lines.extend_from_slice(&lines[..s]);
            out_lines.extend(block.lines());
            out_lines.extend_from_slice(&lines[e + 1..]);
            let mut joined = out_lines.join("\n");
            joined.push('\n');
            Ok(joined)
        }
        (None, None) => {
            if existing.is_empty() {
                return Ok(format!("{block}\n"));
            }
            let mut out = existing.to_string();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(block);
            out.push('\n');
            Ok(out)
        }
        _ => Err(format!(
            "found malformed nshvm block markers ({BLOCK_START} / {BLOCK_END}); please fix the rc file manually"
        )),
    }
}

pub fn remove_rc_block(existing: &str) -> Result<(String, bool)> {
    let lines: Vec<&str> = existing.lines().collect();
    let start_idx = lines
        .iter()
        .position(|l| l.trim_end_matches('\r') == BLOCK_START);
    let end_idx = lines
        .iter()
        .position(|l| l.trim_end_matches('\r') == BLOCK_END);

    match (start_idx, end_idx) {
        (Some(s), Some(e)) if s < e => {
            let mut before = lines[..s].to_vec();
            let after = &lines[e + 1..];

            // Remove one separator blank line we inserted before the block, if appropriate.
            if before.last().is_some_and(|l| l.is_empty())
                && (after.is_empty() || after.first().is_some_and(|l| l.is_empty()))
            {
                before.pop();
            }

            let mut out_lines = before;
            out_lines.extend_from_slice(after);
            if out_lines.is_empty() {
                return Ok((String::new(), true));
            }
            let mut joined = out_lines.join("\n");
            joined.push('\n');
            Ok((joined, true))
        }
        (None, None) => Ok((existing.to_string(), false)),
        _ => Err(format!(
            "found malformed nshvm block markers ({BLOCK_START} / {BLOCK_END}); please fix the rc file manually"
        )),
    }
}

pub fn configure_rc(
    shell: Shell,
    rc_path: &Path,
    use_on_cd: bool,
    dry_run: bool,
    uninstall: bool,
) -> Result<String> {
    let exists = rc_path.is_file();
    let existing = if exists {
        fs::read_to_string(rc_path).map_err(|e| format!("read {}: {e}", rc_path.display()))?
    } else {
        String::new()
    };

    if uninstall {
        let (updated, removed) = remove_rc_block(&existing)?;
        if !removed {
            return Ok(format!(
                "No nshvm block found in {} (shell: {shell}).",
                rc_path.display()
            ));
        }
        if dry_run {
            return Ok(format!(
                "[dry-run] Would remove nshvm block from {} (shell: {shell}).",
                rc_path.display()
            ));
        }
        fs::write(rc_path, updated).map_err(|e| format!("write {}: {e}", rc_path.display()))?;
        return Ok(format!(
            "Removed nshvm block from {} (shell: {shell}).",
            rc_path.display()
        ));
    }

    let block = render_rc_block(shell, use_on_cd);
    let updated = upsert_rc_block(&existing, &block)?;
    let unchanged = exists && updated == existing;

    if dry_run {
        if unchanged {
            return Ok(format!(
                "[dry-run] {} is already up to date (shell: {shell}).",
                rc_path.display()
            ));
        }
        return Ok(format!(
            "[dry-run] Would update {} (shell: {shell}) with:\n{block}",
            rc_path.display()
        ));
    }

    if unchanged {
        return Ok(format!(
            "{} is already up to date (shell: {shell}).",
            rc_path.display()
        ));
    }

    if let Some(parent) = rc_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(rc_path, updated).map_err(|e| format!("write {}: {e}", rc_path.display()))?;
    Ok(format!(
        "Configured nshvm for {shell} in {}.",
        rc_path.display()
    ))
}

fn non_empty_env(k: &str) -> Option<PathBuf> {
    env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn home_dir() -> Result<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    non_empty_env(key).ok_or_else(|| format!("{key} is not set"))
}

fn quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn quote_fish(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn quote_powershell(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
