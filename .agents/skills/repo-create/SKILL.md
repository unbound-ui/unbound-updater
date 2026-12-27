---
name: repo-create
description: >-

  基于 pengj-templates 的新仓库创建与初始化引导技能（自动触发）。优先按「项目原型预设（`rust-cli` / `rust-lib-workspace` / `rust-desktop-app`）× 可见性（`public` / `private`）」一键满配，同时保留显式追加叠加层与自定义覆写原子层入口；内置推荐默认值覆盖归属账号/组织、仓库命名、Rust 工具链（`nightly` + `edition 2024` + `cargo-nextest`）、仓库主语言（`repo_lang`）、GitHub Issues 与合并后自动删除分支、Matt Pocock 工程技能环境以及干净无注释的初始入口，并调用内置脚本一键建仓与推送。
  Triggers: repo-create, 建仓库, 新建仓库, 创建仓库, 开一个项目, 开个新项目, 新建项目, 初始化仓库, 建个仓库, create repo, new repo, bootstrap repo.

---

<!-- PENGJ_TEMPLATE_START -->

# 新建仓库与初始化引导（`repo-create`）

用于引导用户基于 `pengj-templates` 从零创建规范、开箱满配的新 GitHub 仓库。建仓流程优先按「**项目原型预设（Archetype）× 可见性（public / private）**」一键装配全部编译/内存/测试基线、共享工作树编译目录、全局编译排队与双轨发版基建，同时保留显式追加叠加层与完全自定义覆写原子层的灵活入口。

## 1. 建仓引导清单与推荐默认值

开工前对照下表收集或确认配置（用户已在指令中写明的直接采用，无需重复发问）：

| 维度 | 推荐默认值 | 常见可选项 |
| :--- | :--- | :--- |
| **归属账号 / 组织** | 结合上下文推断或询问（个人账号或所属组织） | 个人账号或目标组织（如 `my-org`） |
| **仓库命名** | 全小写 `kebab-case`（如 `my-app`） | 任意合法 GitHub 仓库名 |
| **项目原型预设** | 三类 Rust 原型预设（未显式指定时默认 `rust-cli`）：<br>- `rust-cli`：单仓 Rust 命令行工具<br>- `rust-lib-workspace`：多 Crate Rust 库工作区<br>- `rust-desktop-app`：重型 Rust 桌面应用 | 非 Rust 或高度定制仓可省略 `--archetype` 并直接传 `--layers <层1,层2,...>` 显式覆写 |
| **可见性轨道** | 开源工具/库/应用默认 `public`；闭源业务默认 `private` | `public`（自动装配 `rust-ci` + `release` + `auto-release`）/ `private`（自动装配 `ci-worker` + `auto-release`，登记到 `<owner>/ci-worker` 的 `TARGET_REPOS`，清理本仓所有 `.github/workflows/*.yml` 以免消耗私有仓分钟数并保留 `test-partitions.toml` 与 `ci-worker.toml`） |
| **额外叠加原子层** | 默认无（特定 UI 框架层如 `unbound-ui` 保持显式按需叠加） | 通过 `--extra-layers unbound-ui,subrepo`（或与 `--archetype` 同传 `--layers`）在原型标配之上追加任意原子层 |
| **Rust 工具链与测试** | **`nightly` + `edition = "2024"` + `cargo-nextest`（强制默认）** | 仅在强兼容要求时指定 `stable` 或固定版本号 |
| **仓库主语言（`repo_lang`）** | **`--repo-lang zh`**（统一驱动中文文档、中文提交与 CI 工作流语言门禁） | 纯英文项目用 `--repo-lang en`（零汉字）；中文编程另加 `--chinese` |
| **GitHub 仓库设置** | 开启 GitHub Issues（`has_issues = true`）+ **开启合并后自动删除分支**（`delete_branch_on_merge = true`） | 按仓库需求调整 |
| **Matt Pocock 工程环境** | 默认开启：GitHub Issues tracker + 受管工单与例外分诊标签（`spec`、`ticket:*`、`wayfinder:*`、`bug`、`needs-triage`、`needs-info`、`ready-for-human`）+ `GLOSSARY.md` + `docs/adr/` + `AGENTS.md` 托管块外 `## Agent skills` | 本地 Markdown tracker 或 `--no-matt-setup` |
| **初始代码状态** | 极简无注释空白态：保留最小入口输出 `hello pengj-templates` 与 1 条可通过的单元测试，首提交即可通过全量门禁与无注释守卫 | 传 `--no-blank-hello` 保留模板默认入口 |

### 项目原型预设 × 可见性层展开矩阵

三类 Rust 原型均默认包含 6 个基础层（`common, just, gate, ci, agent, vscode`）及 `worktree`、`bque` 两项 Rust 开发效率标配，并将所属原型写入 `.pengj-templates/manifest.json` 供后续 `doctor` 漂移体检与缺层诊断使用：

| 原型预设 | `public` 开源轨道展开层 | `private` 私有轨道展开层 | 默认选项 |
| :--- | :--- | :--- | :--- |
| `rust-cli` | 基础 6 层 + `worktree, bque, rust, rust-ci, release, auto-release` | 基础 6 层 + `worktree, bque, rust, ci-worker, auto-release` | `desktop_app=false`，开源轨 `release_mode="cli"` |
| `rust-lib-workspace` | 基础 6 层 + `worktree, bque, rust-workspace, rust-ci, release, auto-release` | 基础 6 层 + `worktree, bque, rust-workspace, ci-worker, auto-release` | `desktop_app=false`，开源轨 `release_mode="library"` |
| `rust-desktop-app` | 基础 6 层 + `worktree, bque, rust-workspace, visual-delivery, delta-release, rust-ci, release, auto-release` | 基础 6 层 + `worktree, bque, rust-workspace, visual-delivery, delta-release, ci-worker, auto-release` | `desktop_app=true`，开源轨 `release_mode="desktop"` |

## 2. 一键建仓脚本

直接调用本技能附带的跨平台 Python 3 脚本（`.agents/skills/repo-create/scripts/create-repo.py`，零第三方依赖，自动支持 `gh` CLI 或 `GH_TOKEN` / `~/.config/gh_token`）：

```bash
# 推荐：按「项目原型预设 × 可见性」一键满配
python3 .agents/skills/repo-create/scripts/create-repo.py \
  --owner <组织或用户名> \
  --name <仓库名> \
  --archetype rust-cli \
  --visibility public \
  --edition 2024 \
  --channel nightly-2026-12-15 \
  --repo-lang zh \
  --matt-setup \
  --delete-branch-on-merge \
  --blank-hello \
  --push
```

灵活追加或覆写示例：

```bash
# 桌面应用原型 + 显式叠加可选层（如 unbound-ui、subrepo）
python3 .agents/skills/repo-create/scripts/create-repo.py \
  --owner <组织或用户名> \
  --name <仓库名> \
  --archetype rust-desktop-app \
  --visibility public \
  --extra-layers unbound-ui,subrepo \
  --push

# 显式覆写完整层清单（省略 --archetype，适用于非 Rust 或自定义层组合）
python3 .agents/skills/repo-create/scripts/create-repo.py \
  --owner <组织或用户名> \
  --name <仓库名> \
  --visibility public \
  --layers common,just,gate,ci,agent,vscode \
  --no-blank-hello \
  --push
```

常用参数说明：
- `--archetype <rust-cli|rust-lib-workspace|rust-desktop-app>`：选择 Rust 项目原型预设（`--archetype` 与 `--layers` 均未传时默认 `rust-cli`；旧参数 `--workspace` 兼容映射为 `rust-lib-workspace`）。
- `--extra-layers <层1,层2>`：在 `--archetype` 预设基础上显式追加额外原子层（如 `unbound-ui,subrepo`）；与 `--archetype` 同传 `--layers` 时同样作为追加层处理。
- `--layers <层1,层2,...>`：不传 `--archetype` 时显式覆写完整层清单（适用于非 Rust 或定制仓库）。
- `--repo-lang <zh|en>`（兼容旧别名 `--skill-lang`）：仓库主语言，统一驱动文档文案、提交主题语言与 CI 工作流语言门禁。
- `--chinese`：开启中文编程（关闭非 ASCII 标识符 lint）。
- `--output <父目录>`：本地生成仓库的父目录（默认当前目录）。
- `--templates-dir <目录>` / `--cli <可执行文件路径>`：源码态调试时显式指定模板目录与 `pengj-templates-cli` 路径。
- `--no-ci-worker` / `--ci-worker-repo <owner/repo>` / `--keep-local-workflows`（兼容别名 `--keep-local-gate`）：控制私有仓自动接入 `ci-worker` 行为。
- `--register-ci-worker-only`：面向已有私有老仓，跳过建仓与脚手架，仅将 `<owner>/<name>` 一键注册到 `<owner>/ci-worker` 的 `TARGET_REPOS`。
- `--dry-run`：只打印解析后的原型/层展开计划与 `pengj-templates-cli` 命令，不改动远端与本地文件。

## 3. 建仓后验收

1. 本地核验：`just doctor --fix`（或 `pengj-templates-cli doctor --dir . --fix`，完成钩子激活、工作区链接、共享编译目录及原型/编译基线体检）、`cargo fmt --check`、`pengj-templates-cli gate check`、`pengj-templates-cli gate check-ci-lang`、`pengj-templates-cli check-lang --dir .`，在允许本地编译的环境下跑 `cargo nextest run`。
2. 远端核验：确认 `main` 分支上的 `gate` 变绿；开源 Rust 仓确认 `release.yml`、`cache-warmer.yml`、`scheduled-full-sweep.yml` 与 `live-desktop.yml` 完整保留（`ci.yml` 默认仅 `workflow_dispatch` 按需兜底）。
3. 仓库设置与工作区提速核验：确认 GitHub Issues 与合并后自动删除分支已开启、受管标签已创建；`rust-lib-workspace` / `rust-desktop-app` 原型按需完善 `.config/hakari.toml`（`just hakari`）并在 crate 增多时拆分 `.pengj-templates/test-partitions.toml` 的 `[[partition]]`。

<!-- PENGJ_TEMPLATE_END -->