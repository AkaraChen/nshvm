use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use clap::ValueEnum;

use crate::paths::{env_dir, home_dir};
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

pub struct ShellSpec {
    pub name: &'static str,
    pub quote: fn(&str) -> String,
    pub env_body: fn(&str) -> String,
    pub cd_hook: &'static str,
    pub init_cmd: fn(&str) -> String,
    pub rc_path: fn(&Path, &Path) -> PathBuf,
}

fn export_posix(q: &str) -> String {
    format!("export PATH={q}:\"$PATH\"\nexport NSHVM_MULTISHELL_PATH={q}")
}

const BASH_SPEC: ShellSpec = ShellSpec {
    name: "bash",
    quote: quote_posix,
    env_body: export_posix,
    cd_hook: "\n__nshvm_use_on_cd() {\n  if [[ -f .nsh_version ]]; then\n    nshvm use --silent-if-unchanged --no-install\n  fi\n}\ncd() {\n  builtin cd \"$@\" || return $?\n  __nshvm_use_on_cd\n}",
    init_cmd: |f| format!("eval \"$(nshvm env --shell bash{f})\""),
    rc_path: |home, _| home.join(".bashrc"),
};

const ZSH_SPEC: ShellSpec = ShellSpec {
    name: "zsh",
    quote: quote_posix,
    env_body: export_posix,
    cd_hook: "\n_nshvm_autoload_hook() {\n  if [[ -f .nsh_version ]]; then\n    nshvm use --silent-if-unchanged --no-install\n  fi\n}\n(( ${chpwd_functions[(I)_nshvm_autoload_hook]} )) || chpwd_functions+=(_nshvm_autoload_hook)",
    init_cmd: |f| format!("eval \"$(nshvm env --shell zsh{f})\""),
    rc_path: |home, _| env_dir("ZDOTDIR").unwrap_or_else(|| home.to_path_buf()).join(".zshrc"),
};

const FISH_SPEC: ShellSpec = ShellSpec {
    name: "fish",
    quote: quote_fish,
    env_body: |q| format!("set -gx PATH {q} $PATH;\nset -gx NSHVM_MULTISHELL_PATH {q};"),
    cd_hook: "\nfunction _nshvm_autoload_hook --on-variable PWD --description 'Change nsh version on directory change'\n    status --is-command-substitution; and return\n    if test -f .nsh_version\n        nshvm use --silent-if-unchanged --no-install\n    end\nend",
    init_cmd: |f| format!("nshvm env --shell fish{f} | source"),
    rc_path: |_, cfg| cfg.join("fish/config.fish"),
};

const POWERSHELL_SPEC: ShellSpec = ShellSpec {
    name: "powershell",
    quote: quote_powershell,
    env_body: |q| format!("$env:PATH = {q} + [System.IO.Path]::PathSeparator + $env:PATH\n$env:NSHVM_MULTISHELL_PATH = {q}"),
    cd_hook: "\nfunction Set-LocationWithNshvm {\n    param($path)\n    if ($null -eq $path) {\n        Microsoft.PowerShell.Management\\Set-Location\n    } else {\n        Microsoft.PowerShell.Management\\Set-Location $path\n    }\n    if (Test-Path -Path \".nsh_version\" -PathType Leaf) {\n        nshvm use --silent-if-unchanged --no-install\n    }\n}\nSet-Alias -Name cd -Value Set-LocationWithNshvm -Option AllScope -Force",
    init_cmd: |f| format!("nshvm env --shell powershell{f} | Out-String | Invoke-Expression"),
    rc_path: |home, cfg| {
        if cfg!(windows) {
            home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1")
        } else {
            cfg.join("powershell/Microsoft.PowerShell_profile.ps1")
        }
    },
};

impl Shell {
    pub const fn spec(self) -> &'static ShellSpec {
        match self {
            Self::Bash => &BASH_SPEC,
            Self::Zsh => &ZSH_SPEC,
            Self::Fish => &FISH_SPEC,
            Self::PowerShell => &POWERSHELL_SPEC,
        }
    }

    pub const fn as_str(self) -> &'static str {
        self.spec().name
    }

    pub fn parse_name(raw: &str) -> Option<Self> {
        let base = raw.trim().rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        match base.strip_suffix(".exe").unwrap_or(&base) {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "powershell" | "pwsh" => Some(Self::PowerShell),
            _ => None,
        }
    }

    pub fn detect_from_env() -> Result<Self> {
        if let Some(sh) = env::var("SHELL").ok().and_then(|s| Self::parse_name(&s)) {
            return Ok(sh);
        }
        if env_dir("PSModulePath").is_some() {
            return Ok(Self::PowerShell);
        }
        bail!("could not detect current shell from environment; pass --shell <bash|zsh|fish|powershell>")
    }

    pub fn env_script(self, multishell_path: &Path, use_on_cd: bool) -> String {
        let spec = self.spec();
        let mut out = (spec.env_body)(&(spec.quote)(&multishell_path.display().to_string()));
        if use_on_cd {
            out.push_str(spec.cd_hook);
        }
        out
    }

    pub fn init_line(self, use_on_cd: bool) -> String {
        (self.spec().init_cmd)(if use_on_cd { " --use-on-cd" } else { "" })
    }

    pub fn rc_path(self) -> Result<PathBuf> {
        let home = home_dir().context("could not determine home directory")?;
        let cfg = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        Ok((self.spec().rc_path)(&home, &cfg))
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

fn find_rc_block(lines: &[&str]) -> Result<Option<(usize, usize)>> {
    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| (l.trim_end_matches('\r') == BLOCK_START).then_some(i))
        .collect();
    let ends: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| (l.trim_end_matches('\r') == BLOCK_END).then_some(i))
        .collect();
    match (starts.as_slice(), ends.as_slice()) {
        ([s], [e]) if s < e => Ok(Some((*s, *e))),
        ([], []) => Ok(None),
        _ => bail!("found malformed nshvm block markers ({BLOCK_START} / {BLOCK_END}); please fix the rc file manually"),
    }
}

pub fn upsert_rc_block(existing: &str, block: &str) -> Result<String> {
    let lines: Vec<&str> = existing.lines().collect();
    if let Some((s, e)) = find_rc_block(&lines)? {
        let mut out = lines[..s].to_vec();
        out.extend(block.lines());
        out.extend_from_slice(&lines[e + 1..]);
        return Ok(format!("{}\n", out.join("\n")));
    }
    let sep = if existing.is_empty() || existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Ok(format!("{existing}{sep}{block}\n"))
}

pub fn remove_rc_block(existing: &str) -> Result<(String, bool)> {
    let lines: Vec<&str> = existing.lines().collect();
    let Some((s, e)) = find_rc_block(&lines)? else {
        return Ok((existing.to_string(), false));
    };
    let mut before = lines[..s].to_vec();
    let after = &lines[e + 1..];
    if before.last().is_some_and(|l| l.is_empty())
        && (after.is_empty() || after.first().is_some_and(|l| l.is_empty()))
    {
        before.pop();
    }
    before.extend_from_slice(after);
    Ok((
        if before.is_empty() {
            String::new()
        } else {
            format!("{}\n", before.join("\n"))
        },
        true,
    ))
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
        fs::read_to_string(rc_path).with_context(|| format!("read {}", rc_path.display()))?
    } else {
        String::new()
    };
    let p = rc_path.display();
    let tag = if dry_run { "[dry-run] " } else { "" };

    let (updated, msg) = if uninstall {
        let (u, removed) = remove_rc_block(&existing)?;
        if !removed {
            return Ok(format!("No nshvm block found in {p} (shell: {shell})."));
        }
        let verb = if dry_run { "Would remove" } else { "Removed" };
        (
            u,
            format!("{tag}{verb} nshvm block from {p} (shell: {shell})."),
        )
    } else {
        let block = render_rc_block(shell, use_on_cd);
        let u = upsert_rc_block(&existing, &block)?;
        if exists && u == existing {
            return Ok(format!("{tag}{p} is already up to date (shell: {shell})."));
        }
        let msg = if dry_run {
            format!("[dry-run] Would update {p} (shell: {shell}) with:\n{block}")
        } else {
            format!("Configured nshvm for {shell} in {p}.")
        };
        (u, msg)
    };

    if !dry_run {
        if let Some(parent) = rc_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        fs::write(rc_path, updated).with_context(|| format!("write {p}"))?;
    }
    Ok(msg)
}

fn quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn quote_fish(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}
fn quote_powershell(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
