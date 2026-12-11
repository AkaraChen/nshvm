# nshvm

nsh 的版本管理器（nsh = https://github.com/longbridge/nsh），设计参照 fnm，用 Rust 写。

用法：

- `nshvm install <version|range|alias|lts|latest>` / `nshvm install --latest`
- `nshvm use [version|range|alias|lts|latest]`（不带版本时读 `NSH_VERSION`、`.nsh_version`、`default`；若本地未安装则自动下载并校验 SHA-256 后切换）
- `nshvm env [--shell bash|zsh|fish|powershell] [--use-on-cd]`（输出 shell 初始化脚本）
- `nshvm init` / `nshvm setup [--shell ...] [--use-on-cd] [--dry-run] [--uninstall]`（自动配置或清理 shell rc）
- `nshvm alias [name] [version]` / `nshvm unalias <name>`（管理持久化别名，`default` 与别名机制统一）
- `nshvm list` / `nshvm list-remote` / `nshvm current` / `nshvm default [version]` / `nshvm uninstall <version>`
- `nshvm self-update [--check] [--version <ver>]`（检查或更新 `nshvm` 自身）

版本解析顺序：`NSH_VERSION` 环境变量 > 从当前目录向上找最近的 `.nsh_version` > `~/.config/nshvm/default`。
CLI 参数与 `.nsh_version` 均支持精确版本号（可带 `v` 前缀）、semver range（如 `^0.9`、`~0.8.0`、`0.9`、`>=0.8.0 <0.9.0`）、`latest`、`lts` 以及别名；优先匹配本地已安装的最高满足版本，未安装时再按远端发布列表解析。
