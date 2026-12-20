---
name: implement-spec
description: >-
  将 /to-spec 与 /to-tickets 的产出完整实现为代码，并严格同步原生 Issue Status（Todo → In progress → In review）。
disable-model-invocation: true
---

你拿到了一份 spec。这份 spec 应当已经关联了对应的工单，描述了如何实现它。

issue tracker 的配置应当已经提供给你；如果没有，请提示用户先运行 `/setup-matt-pocock-skills`。

目标是把整份 spec 完整实现到同一条**集成分支（integration branch）**上，并按照 issue tracker 的关闭流程结清每个工单。

这些工单不是线性的步骤清单，而是一张带有阻塞关系的**任务图（task graph）**。这意味着图上始终存在一批已就绪、可立即认领的**前沿（frontier）**工单。

每个 subagent 都必须从全新的上下文窗口启动（手动独立调用时逐单全新启动；在 `/go` 等上层编排器下允许按其有界同角色槽位池策略覆写，并受老化上限与禁复用角色清单约束）。

与 subagent 之间的通信应当精简。主要通过**上下文指针（context pointers）**通信：指向 spec、工单、调研笔记和先前的提交记录。不要重复复制通过指针即可读取的信息。

**实现者 subagent（Implementer subagents）**应尽量在后台并发运行，以实现最大并发度。

## 步骤

1. 阅读 spec 与工单，理清任务图依赖关系。使用 GitHub tracker 时，先运行 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs verify-spec --spec <spec>` 确认父子关系与阻塞边完整。

2. （可选）使用一个**探索 subagent** 完成工单所需的背景探索——相关代码文件或外部文档。确保探索 subagent 能够落盘文件：它应把 Markdown 笔记保存在仓库外、且所有后续 subagent 都能访问的目录中。这样**实现者 subagent**就能专注于实现，而不必重复探索。

3. 创建集成分支。如果 issue tracker 是通过 PR 关闭工单的，或者用户明确要求开 PR，在第 5 步完成第一次合并后立即打开一个草稿 PR（还没有领先 main 的提交时无法创建 PR），并标记为关闭对应的 spec 与工单。凡本次改动命中 `.github/visual-manifest.toml` 的 `ui_paths`，在创建初始 PR 正文时即同步附上原生 `user-attachments` 媒体链接或 `[skip-visual: <理由>]`（不要拖到阶段 3 合前再补）。

4. 为每张前沿工单拉起一个全新的**实现者 subagent**，各自运行在独立的 worktree 与独立分支上：
   - **严格 WIP 状态（GitHub）**：仅在某张工单的**实现者 subagent 即将动工时**，调用 `gh-issue-ops.mjs set-status --issue <ticket> --status "In progress"` 将**该张工单**（以及首张开工时的父 spec）转为 `In progress`。严禁提前把尚在排队或被阻塞的工单批量标为 `In progress`。
   - 每个实现者 subagent 需做到：
     - 动工前确认自己的 worktree 基于当前集成分支创建，若不是则 reset 到集成分支；
     - 编写实现代码与配套单测（增量实现阶段优先将单测下沉至 L1/L2 子 crate，避开巨型根 crate 链接超时）。在多子代理并发合批模式（如 `/go` 编排或云端免编译沙盒）下，**严禁单个实现者各自申请热机或跑编译/测试**——只做本地写码与零编译静态检查，待全部工单合拢至集成分支后交由专职 `Verifier` 统一测试并进入 `Verify ↔ Fix` 循环；仅在单工单本地可编译模式下按 `tdd` 本地跑测；
     - **上游迁移账本与下游水位线守卫**：当改动涉及公开 API、引入新子系统或命中 `.pengj-templates/gate.toml` 中 `[migration].watch_paths` 时，强制编写分片迁移条目 `docs/migrations/YYYY-MM-DD-<slug>.md`（遵循 `dependency-migrate` Frontmatter 契约并通过 `migration-ledger.mjs lint` 校验），或仅在无下游迁移影响时于提交/PR 正文显式填写 `[skip-migration: <具体理由>]`；若本仓 `.pengj-templates/migrations.toml` 存在 `current_ref != last_migrated_ref`，静默运行 `dependency-migrate` 完成适配并推进水位线后再汇报完成；
     - 在汇报完成前，先把集成分支最新 tip 合并回自己的分支。

5. 一旦某个**实现者 subagent** 完成，通过一个**合并者 subagent（merger subagent）**将其工作合并到集成分支。

6. 如果这次合并推进了可用工单的**前沿**，立刻拉起更多**实现者 subagent**（同步把新开工的工单切为 `In progress`）处理新解锁的工单，保持最大并发。

7. 所有工单合入集成分支后，先调用 `gh-issue-ops.mjs set-status --issue <spec,t1,t2,...> --status "In review"` 将 **父 spec 与所有已完成工单** 转为 `In review`，再在集成分支上调用 Skill 工具执行 `code-review`。用一个全新的**实现者 subagent** 集中修复 code review 提出的所有问题。确认上游 `docs/migrations/YYYY-MM-DD-<slug>.md`（或 `[skip-migration: <理由>]`）及下游 `.pengj-templates/migrations.toml` 水位线均通过 `gate check-migration`；凡 PR 升级 git submodule 指针，`FinalVerify` 必跑宿主全量 `--lib` 回归测试后再转为 Ready for Review。

8. 如果存在草稿 PR，将其标记为 **Ready for Review**（保持 spec 与工单为 `In review`，待 PR 合并后自动关闭为 `Done`）；否则按 issue tracker 的关闭方式逐一关闭工单，并汇报集成分支情况。

9. 清理所有**实现者 subagent** 的 worktree。