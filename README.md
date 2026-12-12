<div align="center">

# nshvm

**Fast, reliable version manager for [`nsh`](https://github.com/longbridge/nsh), written in Rust.**

[![Release](https://img.shields.io/github/v/release/AkaraChen/nshvm?style=flat-square&logo=github)](https://github.com/AkaraChen/nshvm/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/AkaraChen/nshvm/ci.yml?branch=main&style=flat-square&logo=githubactions&label=CI)](https://github.com/AkaraChen/nshvm/actions)
[![Rust](https://img.shields.io/badge/Rust-2021-orange?style=flat-square&logo=rust)](https://www.rust-lang.org/)

English | [简体中文](./README.zh-CN.md)

Inspired by [`fnm`](https://github.com/Schniz/fnm) — a single cross-platform static binary with per-shell session isolation and automatic version switching on directory change.

[Quick Install](#-quick-install) · [Shell Integration](#-shell-integration) · [Command Reference](#-command-reference) · [Version Resolution](#-version-resolution--aliases) · [Configuration & Env Vars](#️-configuration--environment-variables)

</div>

---

## ✨ Features

- **Multi-Version & Concurrent Management** — Easily install, switch, and uninstall multiple `nsh` versions; install multiple versions in a single command (up to 4 concurrent downloads) with live progress bars in TTY terminals.
- **Flexible Version Specs** — Full support for exact versions (with optional `v` prefix), semver ranges (`^0.9`, `~0.8.0`, `0.9`, `>=0.8.0 <0.9.0`), `latest`, `lts`, custom persistent aliases, and `.nsh_version` files.
- **Auto-Install on `use`** — Running `nshvm use` automatically downloads, verifies, and activates the target version if it is not installed locally.
- **Major Shells & Auto-Switch on `cd`** — Native support for **Bash**, **Zsh**, **Fish**, and **PowerShell** with per-shell `multishell` symlinks for session isolation; enable automatic version switching on directory change with one command (`nshvm init --use-on-cd`). When `.nsh_version` points to an uninstalled version or a spec requiring network resolution (`latest`/`lts`/unmatched range), the `cd` hook prints a warning instead of blocking `cd` with a download.
- **Strict SHA-256 Verification** — Both `nsh` installations and `nshvm self-update` verify the release `.sha256` checksum and abort immediately while cleaning up temporary files on any mismatch.
- **Smart GitHub Token & Rate-Limit Fallback** — Supports `--token`, `GITHUB_TOKEN` / `GH_TOKEN`, and `config.toml`; when an anonymous request hits GitHub API rate limits (HTTP 403/429), `nshvm` automatically fetches a token via `gh auth token` and retries seamlessly.
- **Full Proxy & System Proxy Support** — Supports `--proxy`, `config.toml`, standard `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` environment variables, and automatic OS System Proxy detection (macOS SystemConfiguration, Windows Internet Settings, Linux environment proxies) for both HTTP/HTTPS and SOCKS5 proxies.
- **Built-In Self-Update** — Check for updates or switch `nshvm` itself to a specific version via `nshvm self-update` with atomic binary replacement.

---

## 🚀 Quick Install

Supports **macOS**, **Linux**, and **Windows** (`x86_64` and `arm64` / `aarch64`). Both installer scripts automatically detect your OS/architecture, download the matching GitHub Release archive, and verify its `.sha256` checksum before installing.

### macOS / Linux

```sh
curl -fsSL https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.sh | sh
```

Installs to `~/.local/bin/nshvm` by default. If `~/.local/bin` is not yet in your `PATH`, add it to your shell profile (e.g. `~/.bashrc` or `~/.zshrc`):

```sh
export PATH="$HOME/.local/bin:$PATH"
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.ps1 | iex
```

Installs to `%LOCALAPPDATA%\nshvm\bin\nshvm.exe` by default. If that directory is not yet in your `PATH`, add it to your User `Path` and current session:

```powershell
[Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ";$env:LOCALAPPDATA\nshvm\bin", 'User')
$env:Path = "$env:LOCALAPPDATA\nshvm\bin;$env:Path"
```

### Installer Environment Variables

Both `install.sh` and `install.ps1` support the following environment variables for custom installations:

| Variable | Default | Description |
| --- | --- | --- |
| `NSHVM_VERSION` | Latest GitHub Release | Pin a specific `nshvm` release version (e.g. `0.1.0` or `v0.1.0`) |
| `NSHVM_INSTALL_DIR` | macOS/Linux: `~/.local/bin`<br>Windows: `%LOCALAPPDATA%\nshvm\bin` | Custom installation directory for the `nshvm` binary |
| `NSHVM_RELEASE_BASE` | `AkaraChen/nshvm` GitHub Releases | Custom release mirror base URL or local directory path |
| `GITHUB_TOKEN` / `GH_TOKEN` | — | Optional GitHub token used when querying `releases/latest` to avoid API rate limits |

Examples:

```sh
# macOS / Linux: install a specific version into a custom directory
curl -fsSL https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.sh \
  | NSHVM_VERSION=0.1.0 NSHVM_INSTALL_DIR="$HOME/.local/bin" sh
```

```powershell
# Windows (PowerShell): install a specific version into a custom directory
$env:NSHVM_VERSION = '0.1.0'
$env:NSHVM_INSTALL_DIR = "$env:LOCALAPPDATA\nshvm\bin"
irm https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.ps1 | iex
```

### From Source (Cargo)

```sh
cargo install --git https://github.com/AkaraChen/nshvm
```

### Verify the Installation

```sh
nshvm --version
nshvm self-update --check
```

---

## 🐚 Shell Integration

`nshvm` switches `nsh` versions by creating an isolated `multishell` symlink per shell session and prepending it to `PATH`, keeping different terminal windows independent.

### Option 1: Automatic Setup (Recommended)

Run a single command to auto-detect your current shell and idempotently add the initialization block to its rc / profile file:

```sh
# Configure PATH and auto-switch versions from .nsh_version on cd
nshvm init --use-on-cd
```

Common flags (`nshvm setup` is an alias for `nshvm init`):

```sh
nshvm init --use-on-cd --dry-run                # Preview changes without modifying files
nshvm init --shell zsh --use-on-cd              # Explicitly target a specific shell
nshvm init --shell powershell --use-on-cd       # Explicitly target PowerShell
nshvm init --uninstall                          # Cleanly remove the nshvm init block
```

Restart your terminal or reload your shell profile (e.g. `source ~/.bashrc`, `source ~/.zshrc`, or `. $PROFILE`) for the changes to take effect.

### Option 2: Manual Setup

If you prefer managing your rc file manually, add the snippet for your shell below (omit `--use-on-cd` to configure `PATH` only without registering a `cd` hook):

<details open>
<summary><strong>Bash</strong> (<code>~/.bashrc</code>)</summary>

```bash
eval "$(nshvm env --shell bash --use-on-cd)"
```

</details>

<details>
<summary><strong>Zsh</strong> (<code>~/.zshrc</code> or <code>$ZDOTDIR/.zshrc</code>)</summary>

```zsh
eval "$(nshvm env --shell zsh --use-on-cd)"
```

</details>

<details>
<summary><strong>Fish</strong> (<code>~/.config/fish/config.fish</code>)</summary>

```fish
nshvm env --shell fish --use-on-cd | source
```

</details>

<details>
<summary><strong>PowerShell</strong> (<code>$PROFILE</code>)</summary>

```powershell
nshvm env --shell powershell --use-on-cd | Out-String | Invoke-Expression
```

</details>

> [!TIP]
> `--shell` accepts `bash`, `zsh`, `fish`, and `powershell` (or the `pwsh` alias). When omitted, `nshvm` auto-detects the shell from `$SHELL` / `$PSModulePath`. Restart your terminal or `source` the profile file for changes to take effect.
>
> With `--use-on-cd`, the `cd` hook runs `nshvm use --silent-if-unchanged --no-install` so directory changes stay instant and strictly offline: if `.nsh_version` references an uninstalled version or a spec requiring network resolution (`latest`, `lts`, or an unmatched semver range), `nshvm` prints a `warning:` to `stderr` prompting you to run `nshvm install ...` or `nshvm use` manually.

---

## ⚡ Quick Start

```sh
# Install the latest stable version, or install multiple versions concurrently
nshvm install --latest
nshvm install 0.9.1 ^0.8 lts

# Set the global default version
nshvm default 0.9.1

# Switch versions in the current session (auto-downloads & verifies SHA-256 if missing)
nshvm use 0.9.1
nshvm use ^0.9

# Pin a version for a project
echo "^0.9" > .nsh_version
nshvm use                      # Automatically reads .nsh_version

# List installed versions and inspect the active version
nshvm list
nshvm current
```

---

## 📖 Command Reference

### Global Options

These options can be passed to any subcommand:

| Option | Description |
| --- | --- |
| `--token <TOKEN>` | GitHub Personal Access Token for API requests and asset downloads |
| `--proxy <PROXY>` | HTTP/HTTPS/SOCKS5 proxy URL (e.g. `http://127.0.0.1:7890`, `socks5://127.0.0.1:7891`) |
| `-h, --help` | Print help information |
| `-V, --version` | Print `nshvm` version |

### Subcommands

| Command | Description |
| --- | --- |
| `nshvm install [VERSIONS]... [--latest]` | Install one or more versions (exact version, semver range, alias, `lts`, `latest`) with up to 4 concurrent downloads; `--latest` installs the latest stable release |
| `nshvm use [VERSION] [--silent-if-unchanged] [--no-install]` | Activate the target version in the current session (resolves by priority if omitted); auto-installs if missing locally unless `--no-install` is passed (which stays strictly offline and prints a `warning:` instead); `--silent-if-unchanged` suppresses output when unchanged |
| `nshvm env [--shell <SHELL>] [--use-on-cd]` | Print shell initialization script (sets `PATH`, `NSHVM_MULTISHELL_PATH`, and optional `cd` hook) |
| `nshvm init [--shell <SHELL>] [--use-on-cd] [--dry-run] [--uninstall]` | Automatically configure or remove shell rc integration (alias: `nshvm setup`) |
| `nshvm list` | List all locally installed versions and their associated aliases |
| `nshvm list-remote [--limit <LIMIT>]` | List available stable releases from GitHub Releases (default `--limit 20`; drafts and prereleases are filtered out) |
| `nshvm current` | Show the resolved version, resolution source, alias chain, and installation status |
| `nshvm default [VERSION]` | Show or set the global default version (target version must be installed) |
| `nshvm alias [NAME] [VERSION]` | List all aliases, inspect an alias, or create/update an alias |
| `nshvm unalias <NAME>` | Remove an alias (can also be used to clear `default`) |
| `nshvm uninstall <VERSION>` | Uninstall a locally installed version (accepts exact version, semver range, or alias) |
| `nshvm self-update [--check] [--version <VERSION>]` | Check for updates or update `nshvm` itself; `--check` checks without installing, `--version` targets a specific release |

---

## 🧭 Version Resolution & Aliases

### Resolution Priority

When running `nshvm use` or `nshvm current` without an explicit version argument, or when starting a new shell session, `nshvm` resolves the version from highest to lowest priority:

```mermaid
flowchart LR
    A["1. NSH_VERSION env var"] -->|unset| B["2. Walk up for .nsh_version"]
    B -->|not found| C["3. default alias (~/.config/nshvm/default)"]
    C --> D["Resolve alias chain / Semver / keyword"]
    A -->|set| D
    B -->|found| D
```

1. **`NSH_VERSION` environment variable** (highest priority; ideal for temporary overrides or CI scripts)
2. **`.nsh_version` file** (walks upward from the current working directory to find the nearest `.nsh_version`)
3. **`default` alias** (stored at `~/.config/nshvm/default`, configured via `nshvm default <version>` or `nshvm alias default <spec>`)

### Supported Version Specs

CLI arguments, `NSH_VERSION`, `.nsh_version` files, and alias targets all support the following specs:

| Type | Examples | Resolution Behavior |
| --- | --- | --- |
| Exact version | `0.9.1`, `v0.9.1` | Matches the exact `MAJOR.MINOR.PATCH` release |
| Semver range | `^0.9`, `~0.8.0`, `0.9`, `>=0.8.0 <0.9.0` | Picks the highest matching locally installed version first; falls back to remote releases if none matches locally |
| `latest` | `latest` | Resolves to the latest remote stable release (falls back to the highest local version when offline for `use`/`current`) |
| `lts` | `lts` | Resolves to the latest remote LTS stable release (falls back to the latest stable release if no LTS tag exists) |
| Custom alias | `prod`, `stable`, `default` | Recursively expands alias chains with automatic cycle detection |

### Alias Examples

```sh
# Create aliases (can point to exact versions, semver ranges, lts/latest, or other aliases)
nshvm alias stable ^0.9
nshvm alias prod stable

# Inspect and use aliases
nshvm alias                # List all aliases (including default)
nshvm alias prod           # Show a single alias
nshvm use prod             # Resolve alias chain and activate

# Remove an alias
nshvm unalias prod
```

> [!NOTE]
> Alias names must start with a letter (cannot start with `v<digit>`), contain only `[A-Za-z0-9._-]`, cannot be `latest` or `lts`, and cannot contain `..` or end with `.`.

---

## ⚙️ Configuration & Environment Variables

### Configuration File (`config.toml`)

Default path: `~/.config/nshvm/config.toml` (`%USERPROFILE%\.config\nshvm\config.toml` on Windows; overridable via `NSHVM_CONFIG_DIR`):

```toml
# GitHub Personal Access Token (also accepts github_token)
token = "ghp_xxxxxxxxxxxxxxxxxxxx"

# HTTP / HTTPS / SOCKS5 proxy URL
proxy = "http://127.0.0.1:7890"
```

**Precedence rules:**

- **Token**: `--token` > `GITHUB_TOKEN` > `GH_TOKEN` > `config.toml` (`token` / `github_token`) > automatic `gh auth token` fallback on rate limit
- **Proxy**: `--proxy` > `config.toml` (`proxy`) > `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` (lowercase supported) > **OS System Proxy** (powered by `reqwest`'s `system-proxy`: macOS SystemConfiguration, Windows `Internet Settings` registry, Linux environment proxies). Both environment and OS system proxies support HTTP/HTTPS and SOCKS5 (`socks5://` / `socks5h://`) and respect `NO_PROXY` as well as OS bypass lists. Set `NSHVM_NO_SYSTEM_PROXY=1` to disable OS system proxy detection.

### Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `NSH_VERSION` | — | Overrides the resolved `nsh` version spec with highest priority |
| `NSHVM_DATA_DIR` | Linux: `~/.local/share/nshvm`<br>macOS: `~/Library/Application Support/nshvm`<br>Windows: `%LOCALAPPDATA%\nshvm` | Data directory storing installed versions, multishell symlinks, and `current` |
| `NSHVM_CONFIG_DIR` | macOS/Linux: `~/.config/nshvm`<br>Windows: `%USERPROFILE%\.config\nshvm` | Config directory storing `config.toml`, `default`, and `aliases/` |
| `NSHVM_MULTISHELL_PATH` | Set automatically by `nshvm env` | Multishell symlink path for the current shell session |
| `GITHUB_TOKEN` / `GH_TOKEN` | — | Authentication token for GitHub API and asset downloads |
| `NSHVM_NO_GH_AUTH` | `false` | Set to `1` / `true` / `yes` / `on` to disable `gh auth token` fallback on rate limit |
| `NSHVM_GH_BIN` | `gh` | Custom path to the `gh` CLI executable |
| `NSHVM_GH_TIMEOUT_MS` | `3000` | Timeout (in milliseconds) when invoking `gh auth token` |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | — | Standard network proxy environment variables (HTTP/HTTPS/SOCKS5; lowercase also supported) |
| `NSHVM_NO_SYSTEM_PROXY` | `false` | Set to `1` / `true` / `yes` / `on` to disable automatic OS System Proxy detection |
| `NSHVM_RELEASES_BASE` | `longbridge/nsh` GitHub Releases | Custom `nsh` release source (HTTP/HTTPS mirror URL or local directory path) |
| `NSHVM_SELF_UPDATE_BASE` | `AkaraChen/nshvm` GitHub Releases | Custom release source for `nshvm self-update` |
| `NSHVM_SELF_UPDATE_TARGET` | Current `nshvm` executable path | Overrides the target binary path replaced by `self-update` |

### Directory Layout

```text
~/.local/share/nshvm/          # $NSHVM_DATA_DIR (Linux; macOS: ~/Library/Application Support/nshvm/)
├── versions/
│   ├── 0.8.4/                 # Installed nsh versions
│   └── 0.9.1/
├── multishells/               # Per-shell isolated symlinks
└── current -> versions/0.9.1  # Default / non-multishell symlink

~/.config/nshvm/               # $NSHVM_CONFIG_DIR
├── config.toml                # token / proxy settings
├── default                    # Default version (unified with aliases)
└── aliases/                   # Custom persistent aliases
```

---

## 🛠️ Development

```sh
git clone https://github.com/AkaraChen/nshvm.git
cd nshvm
cargo test
```
