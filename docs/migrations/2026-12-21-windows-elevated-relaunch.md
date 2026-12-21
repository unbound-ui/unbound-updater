---
id: 2026-12-21-windows-elevated-relaunch
kind: behavior-change
crates:
  - unbound-updater-core
  - unbound-updater
adrs: []
summary: 修复 Windows 平台上外部更新器重拉声明 requireAdministrator 清单的宿主程序时因 CreateProcessW 触发 ERROR_ELEVATION_REQUIRED (740) 导致无法自动重启的问题。在 unbound-updater-core 新增零外部依赖的 launch_executable 与 format_windows_command_line，Windows 侧统一经 ShellExecuteExW("open")（附带 SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI）由 Shell 自动触发 UAC 提权并隔离 stdio 句柄；同步为 ExternalUpdaterHandoff::spawn 与 SystemProcessLauncher::launch 补齐 ERROR_ELEVATION_REQUIRED 回退。全部既有公共 API 保持零破坏向后兼容。
verification:
  - cargo fmt --check
  - cargo clippy --workspace --all-targets -- -D warnings
  - cargo test --workspace
  - 在 Windows 实机验证外部更新器重拉行为（working_dir 透传、缺失目标文件不弹窗报错、含空格与末尾反斜杠参数转义）。
---

## 变更摘要

1. **Windows 提权主程序自动重拉修复（零破坏向后兼容）**：
   - `unbound_updater_core::launch_executable(exe, args, working_dir)`：Windows 平台改为通过 `ShellExecuteExW`（`"open"` 动词、`SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI`、`SW_SHOWNORMAL`）启动目标可执行文件，自动交由 Windows Shell 处理目标清单中的 `requireAdministrator` UAC 提权、隔离 stdio 句柄并尽可能通过 `GetProcessId` 提取新进程 PID；非 Windows 平台保持 `std::process::Command::new`。
   - `SystemExternalUpdaterRuntime::relaunch` 切换至 `launch_executable`，彻底消除非提权外部更新器重拉提权宿主程序时的 Win32 `ERROR_ELEVATION_REQUIRED (740)` 失败。
   - `unbound_updater_core::format_windows_command_line`：提供遵循 Win32 `CommandLineToArgvW` 完整引号与连续/末尾反斜杠规则的统一参数转义实现，`unbound_updater::handoff::format_windows_command_line` 改为复用该实现。
2. **外部更新器交接启动回退保护**：
   - `ExternalUpdaterHandoff::spawn` 与 `SystemProcessLauncher::launch` 在 Windows 侧遇到 `ERROR_ELEVATION_REQUIRED (740)` 时自动回退至 `launch_executable`（经 `ShellExecuteExW("open")` 触发 UAC）。

## 迁移步骤

1. **直接升级锁定版本（零破坏）**：
   - 将下游 `Cargo.toml` 中 `unbound-updater` 与 `unbound-updater-core` 的 `rev` 推进至包含本变更的提交，并同步刷新 `Cargo.lock`。
2. **宿主进程内自重启路径（推荐）**：
   - 若下游桌面应用（例如声明 `requireAdministrator` 的应用）自身也存在「重启当前进程」逻辑且此前直接调用 `std::process::Command::new(current_exe)`，推荐改为调用 `unbound_updater_core::launch_executable(&exe, &args, exe.parent())`。

## 验证要点

- 远程 Windows + Linux 运行 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --workspace`。
- 校验迁移账本：`node .agents/skills/dependency-migrate/scripts/migration-ledger.mjs lint --dir docs/migrations`。
