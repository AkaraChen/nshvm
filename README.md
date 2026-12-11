# nshvm

nsh 的版本管理器（nsh = https://github.com/longbridge/nsh），设计参照 fnm，用 Rust 写。

用法：

- nshvm install 0.9.0 / nshvm install --latest
- nshvm use（不带版本时读 .nsh_version、NSH_VERSION、默认版本）
- nshvm env [--shell bash|zsh|fish|powershell] [--use-on-cd]（输出 shell 初始化脚本）
- nshvm init / nshvm setup [--shell ...] [--use-on-cd] [--dry-run] [--uninstall]（自动配置或清理 shell rc）
- nshvm list / nshvm list-remote / nshvm current / nshvm default <version>

版本解析顺序：NSH_VERSION 环境变量 > 从当前目录向上找最近的 .nsh_version > ~/.config/nshvm/default。
.nsh_version 里只放一行裸版本号（可带 v 前缀）。

仓库还没有远程，暂时没有 PR 流程。
