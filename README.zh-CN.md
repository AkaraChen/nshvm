<div align="center">

# nshvm

**使用 Rust 编写的轻量、高速 [`nsh`](https://github.com/longbridge/nsh) 版本管理器。**

[![Release](https://img.shields.io/github/v/release/AkaraChen/nshvm?style=flat-square&logo=github)](https://github.com/AkaraChen/nshvm/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/AkaraChen/nshvm/ci.yml?branch=main&style=flat-square&logo=githubactions&label=CI)](https://github.com/AkaraChen/nshvm/actions)
[![Rust](https://img.shields.io/badge/Rust-2021-orange?style=flat-square&logo=rust)](https://www.rust-lang.org/)

[English](./README.md) | 简体中文

设计灵感来自 [`fnm`](https://github.com/Schniz/fnm) —— 单个静态二进制、跨平台、支持每个 Shell 会话独立隔离版本与进入目录自动切换。

[快速安装](#-快速安装) · [Shell 集成](#-shell-集成) · [命令参考](#-命令参考) · [版本解析](#-版本解析与别名) · [配置与环境变量](#️-配置与环境变量)

</div>

---

## ✨ 核心特性

- **多版本并发管理** — 轻松安装、切换、卸载多个 `nsh` 版本；单条命令支持同时安装多个版本（最高 4 路并发），TTY 终端下自动展示实时下载进度条。
- **灵活的版本规范** — 全面支持精确版本号（可带 `v` 前缀）、semver range（`^0.9`、`~0.8.0`、`0.9`、`>=0.8.0 <0.9.0`）、`latest`、`lts`、自定义持久化别名及 `.nsh_version` 文件。
- **`use` 自动安装** — 运行 `nshvm use` 时若目标版本尚未安装，自动拉取远端发布包、完成校验并直接激活。
- **全主流 Shell 与 `cd` 自动切换** — 原生支持 **Bash**、**Zsh**、**Fish**、**PowerShell**，通过 per-shell `multishell` 符号链接实现会话隔离；一行 `nshvm init --use-on-cd` 即可启用进入目录自动切换版本。若 `.nsh_version` 指向未安装版本或需联网解析的规范（`latest`/`lts`/本地无匹配 range），`cd` hook 仅输出 `warning` 提示而绝不阻塞 `cd` 自动下载。
- **强制 SHA-256 校验** — 安装 `nsh` 与 `nshvm self-update` 均强制比对发布包对应的 `.sha256` 校验和，不匹配立即中止并清理临时文件。
- **智能 GitHub Token 与 Rate Limit 回退** — 支持 `--token`、`GITHUB_TOKEN` / `GH_TOKEN` 与 `config.toml`；匿名请求触发 GitHub API 限流（HTTP 403/429）时，自动调用 `gh auth token` 获取凭据并无感重试。
- **完整代理与系统代理支持** — 支持 `--proxy`、`config.toml`、标准 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` 环境变量，并自动读取操作系统 System Proxy（macOS SystemConfiguration、Windows Internet Settings、Linux 环境代理），同时支持 HTTP/HTTPS 与 SOCKS5 代理。
- **内置自更新** — 通过 `nshvm self-update` 检查更新或一键切换至指定版本的 `nshvm`，支持原子替换。

---

## 🚀 快速安装

支持 **macOS**、**Linux**、**Windows**（`x86_64` 与 `arm64` / `aarch64`）。安装脚本会自动识别操作系统与架构、拉取对应 GitHub Release 归档并在安装前强制校验 `.sha256` 校验和。

### macOS / Linux

```sh
curl -fsSL https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.sh | sh
```

默认安装至 `~/.local/bin/nshvm`。若 `~/.local/bin` 尚未加入 `PATH`，请将其添加到你的 Shell 配置文件（如 `~/.bashrc` 或 `~/.zshrc`）：

```sh
export PATH="$HOME/.local/bin:$PATH"
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.ps1 | iex
```

默认安装至 `%LOCALAPPDATA%\nshvm\bin\nshvm.exe`。若该目录尚未加入 `PATH`，可添加到用户 `Path` 并在当前会话立即生效：

```powershell
[Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ";$env:LOCALAPPDATA\nshvm\bin", 'User')
$env:Path = "$env:LOCALAPPDATA\nshvm\bin;$env:Path"
```

### 安装脚本环境变量

`install.sh` 与 `install.ps1` 均支持通过以下环境变量自定义安装行为：

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `NSHVM_VERSION` | 最新 GitHub Release | 指定安装的 `nshvm` 版本（如 `0.1.0` 或 `v0.1.0`） |
| `NSHVM_INSTALL_DIR` | macOS/Linux: `~/.local/bin`<br>Windows: `%LOCALAPPDATA%\nshvm\bin` | 自定义 `nshvm` 可执行文件的安装目录 |
| `NSHVM_RELEASE_BASE` | `AkaraChen/nshvm` GitHub Releases | 自定义发布源镜像地址或本地目录路径 |
| `GITHUB_TOKEN` / `GH_TOKEN` | — | 可选 GitHub Token，查询 `releases/latest` 时避免 API 限流 |

示例：

```sh
# macOS / Linux：安装指定版本到自定义目录
curl -fsSL https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.sh \
  | NSHVM_VERSION=0.1.0 NSHVM_INSTALL_DIR="$HOME/.local/bin" sh
```

```powershell
# Windows (PowerShell)：安装指定版本到自定义目录
$env:NSHVM_VERSION = '0.1.0'
$env:NSHVM_INSTALL_DIR = "$env:LOCALAPPDATA\nshvm\bin"
irm https://raw.githubusercontent.com/AkaraChen/nshvm/main/install.ps1 | iex
```

### 从源码安装 (Cargo)

```sh
cargo install --git https://github.com/AkaraChen/nshvm
```

### 验证安装

```sh
nshvm --version
nshvm self-update --check
```

---

## 🐚 Shell 集成

`nshvm` 通过为每个 Shell 会话创建独立的 `multishell` 符号链接并注入 `PATH` 来切换 `nsh` 版本，不同终端窗口互不干扰。

### 方式一：自动配置（推荐）

运行一条命令即可自动检测当前 Shell，并幂等地将初始化块写入对应的 rc / profile 文件：

```sh
# 启用 PATH 注入 + 切换目录自动读取 .nsh_version
nshvm init --use-on-cd
```

常用选项（`nshvm setup` 为 `nshvm init` 的等价别名）：

```sh
nshvm init --use-on-cd --dry-run                # 仅预览变更，不修改文件
nshvm init --shell zsh --use-on-cd              # 手动指定目标 shell
nshvm init --shell powershell --use-on-cd       # 手动指定 PowerShell
nshvm init --uninstall                          # 干净移除 nshvm 初始化块
```

配置完成后请重启终端或重新加载配置文件（如 `source ~/.bashrc`、`source ~/.zshrc` 或 `. $PROFILE`）以使 Shell 集成生效。

### 方式二：手动配置

如果不希望修改 rc 文件结构，可将对应命令手动添加到你的 Shell 配置文件中（去掉 `--use-on-cd` 则仅配置 `PATH`，不注册 `cd` hook）：

<details open>
<summary><strong>Bash</strong> (<code>~/.bashrc</code>)</summary>

```bash
eval "$(nshvm env --shell bash --use-on-cd)"
```

</details>

<details>
<summary><strong>Zsh</strong> (<code>~/.zshrc</code> 或 <code>$ZDOTDIR/.zshrc</code>)</summary>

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
> `--shell` 可选值为 `bash`、`zsh`、`fish`、`powershell`（也接受 `pwsh` 别名）；省略时 `nshvm` 会根据 `$SHELL` / `$PSModulePath` 自动检测。配置完成后重启终端或 `source` 配置文件即可生效。
>
> 启用 `--use-on-cd` 后，`cd` hook 会调用 `nshvm use --silent-if-unchanged --no-install`，确保切换目录严格零网络、毫秒级返回：遇到未安装版本或需联网解析的规范（`latest`、`lts` 或本地无匹配的 semver range）时，会在 `stderr` 输出 `warning:` 提示手动执行 `nshvm install ...` 或 `nshvm use`，不会阻塞 `cd` 自动下载。

---

## ⚡ 快速上手

```sh
# 安装最新稳定版，或一次并发安装多个版本
nshvm install --latest
nshvm install 0.9.1 ^0.8 lts

# 设置全局默认版本
nshvm default 0.9.1

# 在当前会话切换版本（若未安装会自动下载并校验 SHA-256）
nshvm use 0.9.1
nshvm use ^0.9

# 为项目固定版本
echo "^0.9" > .nsh_version
nshvm use                      # 自动读取 .nsh_version

# 查看已安装版本与当前生效版本
nshvm list
nshvm current
```

---

## 📖 命令参考

### 全局选项

以下选项可用于任意子命令：

| 选项 | 说明 |
| --- | --- |
| `--token <TOKEN>` | 指定 GitHub Personal Access Token（用于 API 查询与资产下载） |
| `--proxy <PROXY>` | 指定 HTTP/HTTPS/SOCKS5 代理 URL（例如 `http://127.0.0.1:7890`、`socks5://127.0.0.1:7891`） |
| `-h, --help` | 查看帮助信息 |
| `-V, --version` | 查看 `nshvm` 版本号 |

### 子命令速查

| 命令 | 说明 |
| --- | --- |
| `nshvm install [VERSIONS]... [--latest]` | 安装一个或多个版本（支持版本号、semver range、别名、`lts`、`latest`），多版本时最高 4 路并发；`--latest` 安装最新稳定版 |
| `nshvm use [VERSION] [--silent-if-unchanged] [--no-install]` | 在当前会话激活指定版本（省略时按优先级解析）；默认在本地缺失时自动安装；`--no-install` 严格不联网，遇未安装或需联网解析的版本时输出 `warning:` 并正常退出；`--silent-if-unchanged` 在版本未变化时静默输出 |
| `nshvm env [--shell <SHELL>] [--use-on-cd]` | 输出 Shell 初始化脚本（配置 `PATH`、`NSHVM_MULTISHELL_PATH` 与可选 `cd` hook） |
| `nshvm init [--shell <SHELL>] [--use-on-cd] [--dry-run] [--uninstall]` | 自动配置或清理 Shell rc 文件（别名：`nshvm setup`） |
| `nshvm list` | 列出本地已安装的所有版本及其关联别名 |
| `nshvm list-remote [--limit <LIMIT>]` | 列出 GitHub Releases 中的可用稳定版本（默认 `--limit 20`，自动过滤 draft 与 prerelease） |
| `nshvm current` | 显示当前解析出的版本、来源、别名链路及是否已安装 |
| `nshvm default [VERSION]` | 查看或设置全局默认版本（目标版本须已安装） |
| `nshvm alias [NAME] [VERSION]` | 列出所有别名、查看指定别名或创建/更新别名 |
| `nshvm unalias <NAME>` | 删除指定别名（也可用于清除 `default`） |
| `nshvm uninstall <VERSION>` | 卸载本地已安装的版本（支持精确版本、semver range 或别名） |
| `nshvm self-update [--check] [--version <VERSION>]` | 检查或更新 `nshvm` 自身；`--check` 仅检查不安装，`--version` 指定目标版本 |

---

## 🧭 版本解析与别名

### 解析优先级

当不带版本参数运行 `nshvm use`、`nshvm current` 或启动新的 Shell 会话时，`nshvm` 按以下优先级从高到低解析目标版本：

```mermaid
flowchart LR
    A["1. NSH_VERSION 环境变量"] -->|未设置| B["2. 向上查找 .nsh_version"]
    B -->|未找到| C["3. default 别名 (~/.config/nshvm/default)"]
    C --> D["解析别名链 / Semver / 关键字"]
    A -->|已设置| D
    B -->|已找到| D
```

1. **`NSH_VERSION` 环境变量**（最高优先级，适合临时覆盖或 CI 脚本）
2. **`.nsh_version` 文件**（从当前工作目录逐级向上查找最近的 `.nsh_version`）
3. **`default` 别名**（位于 `~/.config/nshvm/default`，通过 `nshvm default <version>` 或 `nshvm alias default <spec>` 设置）

### 支持的版本规范

CLI 参数、`NSH_VERSION`、`.nsh_version` 文件以及别名目标均支持以下写法：

| 类型 | 示例 | 解析行为 |
| --- | --- | --- |
| 精确版本 | `0.9.1`、`v0.9.1` | 匹配对应的 `MAJOR.MINOR.PATCH` |
| Semver Range | `^0.9`、`~0.8.0`、`0.9`、`>=0.8.0 <0.9.0` | 优先选择本地已安装的最高满足版本；本地无匹配时再查询远端发布列表 |
| `latest` | `latest` | 解析为远端最新稳定版（离线执行 `use`/`current` 时回退到本地最高版本） |
| `lts` | `lts` | 解析为远端最新 LTS 稳定版（若远端未标记 LTS，则回退到最新稳定版） |
| 自定义别名 | `prod`、`stable`、`default` | 递归展开别名链并自动检测循环引用 |

### 别名管理示例

```sh
# 创建别名（可指向精确版本、semver range、lts/latest 或其他别名）
nshvm alias stable ^0.9
nshvm alias prod stable

# 查看与使用别名
nshvm alias                # 列出所有别名（包含 default）
nshvm alias prod           # 查看单个别名
nshvm use prod             # 按别名链解析并激活

# 删除别名
nshvm unalias prod
```

> [!NOTE]
> 别名名称须以字母开头（不能以 `v<数字>` 开头），仅允许 `[A-Za-z0-9._-]`，不能为 `latest` 或 `lts`，且不可包含 `..` 或以 `.` 结尾。

---

## ⚙️ 配置与环境变量

### 配置文件 (`config.toml`)

默认路径为 `~/.config/nshvm/config.toml`（Windows 为 `%USERPROFILE%\.config\nshvm\config.toml`，可通过 `NSHVM_CONFIG_DIR` 覆盖）：

```toml
# GitHub Personal Access Token（也支持写作 github_token）
token = "ghp_xxxxxxxxxxxxxxxxxxxx"

# HTTP / HTTPS / SOCKS5 代理地址
proxy = "http://127.0.0.1:7890"
```

**优先级规则：**

- **Token**：`--token` > `GITHUB_TOKEN` > `GH_TOKEN` > `config.toml`（`token` / `github_token`）> 触发限流时自动调用 `gh auth token` 回退重试
- **Proxy**：`--proxy` > `config.toml`（`proxy`）> `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY`（兼容小写）> **操作系统 System Proxy**（基于 `reqwest` 的 `system-proxy`：macOS SystemConfiguration、Windows `Internet Settings` 注册表、Linux 环境代理）。环境变量与系统代理均支持 HTTP/HTTPS 与 SOCKS5（`socks5://` / `socks5h://`），并严格遵循 `NO_PROXY` 及系统 bypass 列表；可通过设置 `NSHVM_NO_SYSTEM_PROXY=1` 显式关闭系统代理探测。

### 环境变量清单

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `NSH_VERSION` | — | 指定当前解析的 `nsh` 版本规范，优先级最高 |
| `NSHVM_DATA_DIR` | Linux: `~/.local/share/nshvm`<br>macOS: `~/Library/Application Support/nshvm`<br>Windows: `%LOCALAPPDATA%\nshvm` | 数据目录，存放已安装版本、multishell 软链与 `current` |
| `NSHVM_CONFIG_DIR` | macOS/Linux: `~/.config/nshvm`<br>Windows: `%USERPROFILE%\.config\nshvm` | 配置目录，存放 `config.toml`、`default` 与 `aliases/` |
| `NSHVM_MULTISHELL_PATH` | 由 `nshvm env` 自动设置 | 当前 Shell 会话的 multishell 符号链接路径 |
| `GITHUB_TOKEN` / `GH_TOKEN` | — | GitHub API 与下载鉴权 Token |
| `NSHVM_NO_GH_AUTH` | `false` | 设为 `1` / `true` / `yes` / `on` 时禁用限流后的 `gh auth token` 自动回退 |
| `NSHVM_GH_BIN` | `gh` | 自定义 `gh` CLI 可执行文件路径 |
| `NSHVM_GH_TIMEOUT_MS` | `3000` | 调用 `gh auth token` 的超时时间（毫秒） |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | — | 标准网络代理环境变量（支持 HTTP/HTTPS/SOCKS5，同时支持小写形式） |
| `NSHVM_NO_SYSTEM_PROXY` | `false` | 设为 `1` / `true` / `yes` / `on` 时禁用自动读取操作系统 System Proxy |
| `NSHVM_RELEASES_BASE` | `longbridge/nsh` GitHub Releases | 自定义 `nsh` 发布源（HTTP/HTTPS 镜像 URL 或本地目录路径） |
| `NSHVM_SELF_UPDATE_BASE` | `AkaraChen/nshvm` GitHub Releases | 自定义 `nshvm self-update` 发布源 |
| `NSHVM_SELF_UPDATE_TARGET` | 当前 `nshvm` 可执行文件路径 | 覆盖 `self-update` 替换的目标路径 |

### 目录布局

```text
~/.local/share/nshvm/          # $NSHVM_DATA_DIR（Linux；macOS 为 ~/Library/Application Support/nshvm/）
├── versions/
│   ├── 0.8.4/                 # 已安装的各版本 nsh
│   └── 0.9.1/
├── multishells/               # 每个 Shell 会话独立的符号链接
└── current -> versions/0.9.1  # 默认/无 multishell 环境下的符号链接

~/.config/nshvm/               # $NSHVM_CONFIG_DIR
├── config.toml                # token / proxy 配置
├── default                    # 默认版本（与 alias 机制统一）
└── aliases/                   # 自定义持久化别名
```

---

## 🛠️ 本地开发

```sh
git clone https://github.com/AkaraChen/nshvm.git
cd nshvm
cargo test
```
