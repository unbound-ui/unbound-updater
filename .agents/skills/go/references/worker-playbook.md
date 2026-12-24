# 执行子代理操作手册（Worker Playbook，子代理专读）

> **阅读对象**：仅限受派执行子代理（`Scout`、`Planner`、`Implementer`、`Integrator / Ops`、`Merger`、`Verifier`、`Visual Verifier`、`Downstream Propagator`）按角色自读。**`Go Commander` 严禁亲自读取本手册执行其中命令**——派单时仅传本文件路径指针。

## 1. `Scout` / `Integrator / Ops` — 仓库卫生与下游拓扑扫描

- **仓库卫生 / 停滞 PR / `ci:main-red` 巡检**：运行 `repo-hygiene-scan.mjs --json`，完整结果落盘至 `~/.cache/go/<run-slug>/`，仅回传 `<= 15` 行回执。
- **联邦下游发现**：运行 `node .agents/skills/go/scripts/discover-dependents.mjs --upstream <owner/repo> --markdown` 并按 `references/cross-repo-topology.md` 执行派前过滤。

## 2. `Planner` / `Integrator / Ops` — Issue 规范化与写前预检

- 动工建分支前，一律通过 `gh-issue-ops.mjs create-issue`（或 `create-ticket`，**严禁**裸调 `gh issue create`）完成零网络本地 Fail-Fast 预检与建单（子单传 `--sub-ticket`，未定稿 QA 草稿才传 `--draft`）。
- 建单后立即执行 `verify-spec --spec <N>` 或 `verify-issue --issue <N> --expect-status "In progress"`，或对既有裸 Issue 原地规范化（保留 `## 原始想法`、禁含具体源码路径、主受管标签、`--assignee @me` 与状态 `In progress`）。
- 批量建 Spec + 子工单、原生挂链、状态流转（`In progress` / `In review` / `Done`）与 `verify-spec` 必须在**单次带 `set -e` 的聚合脚本**中一步完成，严禁串行调 `gh`。跨阶段/多波次项目通过 `ensure-milestone` 与父单 `--milestone` 划分波次（子单经 `create-issue --parent` / `link-sub-issue` 自动继承），并通过 `gh-issue-ops.mjs frontier --milestone "<标题>"`（或 `--spec <N>`）确定性拉取可领前沿工单。

## 3. `Implementer` / `Fixer` — 并发纯写码与推前强制 Rebase

- 严格在独立 git worktree 与无交集文件边界内施工。
- 多子代理并发写码期，`Implementer` 必须保持**纯写码**（仅做本地写码与零编译静态检查；**严禁**各自申请热机或跑编译/测试）。
- 每次 `git push` 前必须先执行 `git fetch && git rebase` 对齐目标分支最新 tip。

## 4. `Integrator / Ops` — 集成分支合拢、Draft PR 与热机全程长持

- 将无冲突切片分支合拢至集成分支（遇合并冲突时回传 `Go Commander` 派发 `Merger` 或回派原 `Implementer` 变基）。
- 首次合并后开 Draft PR（关联关闭父 Spec 与全部子工单；改动命中 `.github/visual-manifest.toml` `ui_paths` 时在初始 PR 正文即附视觉证据或 `[skip-visual: <理由>]`）。
- 统一执行 `devbox acquire --owner <run-owner> ...` 拿下 **1 台热机**，将 `run_id` 与 `owner` 回传 `Go Commander` 状态面板。
- 整个 `Verify ↔ Fix` 循环期间持续持有租约；仅在终验全绿收尾、波次边界 `【自动续跑】` 交棒或用户主动 `handoff` 时执行 `devbox release` 归还。

## 5. `Verifier` — 远程验证、锁文件与变基复验门禁

- 接收 `Go Commander` 透传的 `run_id` 与 `owner`，**严禁**在多轮测修循环中途调用 `devbox release`。
- 按 `verify-routing` 执行编译、clippy/fmt（`devbox fmt-diff`）与定向/全量远程测试（已配 Dagu 时走 Windows + WSL2 Linux，仅硬分支保护时补云端 CI；否则走热机池 / 公开仓 Actions CI 或私有仓 `ci-worker`）。
- **Rust `Cargo.lock` 门禁**：凡变更涉及 `Cargo.toml`、`*/Cargo.toml` 或 `submodules/*` 的 Rust 仓库 PR，合并前必须在热机通过 `cargo metadata --locked --format-version 1 >/dev/null`（或 `devbox lock-sync --check`）校验。
- **变基后复验门禁**：凡 PR 执行了 `git rebase origin/<default_branch>` 且上游存在新提交，合并前必须在热机上重新验证受影响测试子集。

## 6. `Visual Verifier` — UI 冻结后实机视觉验收门禁

- 必须**待 UI 代码彻底冻结**（无在途 UI `Fixer` 改动）后再执行，确保视觉证据严格对应最终合入的 HEAD SHA。
- 在非 Draft PR 上确认 `gate.yml` `check-visual` 绿灯（或本地跑通 `pengj-templates-cli gate check-visual`）。
- PR **必须贴本次分支真实编译产物的实机像素截图（`user-attachments`）**，Stage 1/2 原型图链接或裸 Issue 编号一律不算数，不得借“非阻塞”自豁免实机验收。
- 将裸 `user-attachments` URL 写入 `visual-evidence.md` 作为唯一真源（严禁从自然语言回执复制链接）；UI 父 `spec` 关单前发布 4 段式《视觉收口简报》并委派 `visual-boards` 更新画廊（细则见 `references/tier-workflows.md` 第 3 节）。

## 7. `Integrator / Ops` — 强制直合默认分支、二次核验与分支清理

- 将 PR 转为 Ready for Review 并按仓库线性策略（优先 `rebase`/`squash`）合并进默认分支（多 PR 波次走带 `set -e` 的单次聚合脚本）。
- **合后强核验**：必须先确认 `gh pr view <N> --json state,mergedAt -q '.state == "MERGED"'`（或 REST `.merged == true`），再关闭主 Issue 与切 `Done`。
- 执行 `gh-issue-ops.mjs cleanup-merged-branches --pr <N>` 清理已合并子工单远端分支，并确认 `verify-issue --issue <N> --expect-status Done`（或 `verify-spec --spec <N>`）通过。若所在阶段/波次 Milestone 的 open Issue 已清零，顺手执行 `gh-issue-ops.mjs close-milestone --milestone "<标题>"` 收口。