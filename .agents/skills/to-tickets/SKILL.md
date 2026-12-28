---
name: to-tickets
description: >-
  将计划、spec 或当前对话拆分为一组带阻塞边声明的曳光弹工单，并发布到已配置的 tracker（带强校验的原生父子/阻塞链接、ticket:<type> 标签与 Todo 状态）。
disable-model-invocation: true
---

# 拆分为工单（To Tickets）

将一份计划、spec 或对话拆分为一组**工单（tickets）**：纵向的曳光弹切片，每张工单都明确声明**阻塞它**的前置工单。

issue tracker 与标签词汇表应当已经提供给你；如果没有，请提示用户先运行 `/setup-matt-pocock-skills`。

## 流程

### 1. 收集上下文

基于对话中已有的上下文工作。如果用户传入了引用参数（spec 路径、issue 编号或 URL），拉取并阅读其完整正文与评论。

### 2. 探索代码库（可选）

如果尚未探索过代码库，先了解当前代码状态。工单标题与描述应使用项目 `GLOSSARY.md` 领域词汇，并尊重所触及区域的 ADR。

留意可以提前重构（prefactor）让后续实现更顺畅的机会：“先把改动变容易，再做容易的改动。”

### 3. 起草垂直切片

把工作拆成**曳光弹（tracer bullet）**工单。

<vertical-slice-rules>

- 每个切片都要一条窄但**完整**地贯穿每一层（schema、API、UI、测试）：纵向切片，绝不是只切某一层的横向切片
- 完成一个切片后，它本身即可独立演示或验证
- 每个切片的体量应能放进单个全新上下文窗口中完成
- 任何前置重构（prefactoring）应放在最前面

</vertical-slice-rules>

**`go` 模式下的同边界合包规则**：在 `/go`（或多子代理并发编排）模式下，当**同一个 crate**、**同一把巨型文件写锁（`giant_file_locks`）**或**同一类配置文件**中存在多个小缺陷/小改动，且合计体量可轻松装入单个子代理上下文窗口时，**必须合包为 1 张工单**。严禁拆成零碎微工单，避免放大主代理唤醒、冲突变基与合 PR 的步数开销。

**面向多 Agent 并行的适中粒度原则**：合包与并行需保持平衡——在保证每张工单可独立验证、文件边界无写冲突的前提下，优先按真实模块边界与原生 `blocked_by` 依赖边拉宽同层并发度，让 `/go` 或 `/bus` 多 Agent 真正并行跑起来；同时确保工单数量贴合任务真实拓扑，既不把天然独立的轨道压成串行浪费算力，也绝不为了凑并行数把紧密耦合的改动强拆成高冲突碎片。

**纯文档收口合包规则**：纯 ADR 起草/替代或 `GLOSSARY.md` 术语同步等文档收口工作，**默认并入最后一张实现工单**一并交付，不单独拆出纯文档工单（仅当文档改动体量巨大或独立于代码实现周期时才单独拆单）。

为每张工单标出其**阻塞边（blocking edges）**：在它开工前必须先完成的其他工单。没有阻塞项的工单可以立即开工。

**标题规范**：每张工单必须采用 `<type>(<scope>): [i/N] <端到端行为标题>`，其中 `<type>` 取 `feat|fix|refactor|perf|test|docs|chore` 之一，`<scope>` 写简洁小写模块名（仅当 `.pengj-templates/gate.toml` 显式收紧 `commit.scopes` 白名单时按白名单填写）。**严禁**把 `Q1, Q2` 等内部追问编号写进标题。

**`Scope Lock` 标注、粗粒度里程碑归属与 `Drafting` 初始态（Projects V2）**：
- **`Scope Lock` 标注规范**：每张面向并发派发的工单都应显式声明写锁边界 `Scope Lock`（通过 GitHub Projects V2 的 `Scope Lock` 字段，或在正文中标注 `Scope Lock: <模块/目录>`，如 `crates/core` 或 `crates/cli, crates/gate`）。彼此无交集（含无父子路径包含关系）的工单可通过 `gh-issue-ops.mjs frontier --status Frozen --disjoint-scopes --max <N> --json` 无冲突并行派发；存在写锁重叠的工单会自动互斥串行。
- **粗粒度里程碑归属原则**：每个阶段性目标控制在 **3–5 个**粗粒度 Milestone 内（使用 `gh-issue-ops.mjs milestone-create` 与 `set-milestone` 归属），并标注 `Work Type`（`Feature` / `Debt-Refactor` / `Meta-CI` / `Spike`），配合 `milestone-progress --json` 持续观测 80/20 特性与维护产能配比。
- **`Drafting` 初始态与定型缓冲带**：启用 GitHub Projects V2 时，新建工单统一落入 **`Drafting`** 初始态（`project-link --status Drafting`），禁止绕过定型直接领用施工；待验收标准与 `Scope Lock` 就绪后，经 `gh-issue-ops.mjs freeze <issue>` 推进至 `Frozen`，再由执行者通过 `claim <issue>` 领用进入 `In Progress`。

**大范围重构（Wide refactors）是垂直切片的例外。** **大范围重构**是指某个机械性改动（重命名列名、修改共享符号类型），其**爆炸半径**波及整个代码库，导致改一处就会打断成千上万个调用点，没有任何单个垂直切片能绿灯落地。不要硬把它塞进曳光弹；改用**扩展—收缩（expand–contract）**序列安排：先**扩展**：在旧形式旁边新增新形式，保证现有代码不坏；接着按爆炸半径分批迁移调用点（按包或按目录），每批各自建一张被扩展工单阻塞的工单，由于旧形式仍在，每批都能让 CI 保持绿灯；最后**收缩**：当不再有旧形式调用方时，在被所有迁移批次阻塞的工单里删掉旧形式。如果连分批都无法单独保持绿灯，仍保留此序列，但让它们共享同一条集成分支，并共同阻塞最后一张集成与验证工单，只在终点保证全绿。

### 4. 向用户核对拆分方案（`/go` 下重定向为反向请示）

以编号列表展示拟议的拆分方案。在 `/go` 等上层全自动编排器下，**不要**跳过此核对，而是将其重定向为向主代理（Commander）发起**反向请示（Reverse Check-in）**（当 `Planner` 合并执行 `/to-spec` 与 `/to-tickets` 时，将测试接缝、Spec 7 节骨架与本拆分方案表含同边界合包理由合并为**单次合批反向请示**，获批后再发布）。每张工单列出：

- **标题**：`<type>(<scope>): [i/N] <简短描述>`
- **标签**：`ticket:<type>`
- **阻塞项（Blocked by）**：必须先完成的其他工单（若无则写无）
- **交付内容**：这张工单打通的端到端行为

询问用户（或呈报 Commander 批复）：

- 粒度是否合适？（太粗 / 太细）
- 阻塞关系是否准确：每张工单是不是只依赖了真正卡住它的前置工单？
- 有没有需要进一步合并或拆分的工单？

迭代调整，直到用户（或 `/go` 下的 Commander）认可拆分方案。

### 5. 发布工单到已配置的 tracker

将认可后的工单发布出去。**发布方式**取决于 `/setup-matt-pocock-skills` 配置的 tracker；工单内容本身完全一样，只有阻塞边的表达形式不同：

- **本地文件** → 按依赖顺序（阻塞者在前）从 `01` 开始编号，在 `.scratch/<feature-slug>/issues/<NN>-<slug>.md` 下为每张工单写一个独立文件。每个文件中的 `Blocked by` 列出它依赖的编号/标题。使用下方的本地工单模板：每张工单一个文件，绝不合并成单一文件。
- **GitHub issue tracker** → 按依赖顺序（阻塞者在前）逐个创建 issue，优先使用 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs create-issue --title "..." --body-file <path> --labels ticket:<type> --sub-ticket`（写前执行零网络本地 Fail-Fast 预检，硬校验 `[i/N]`、`## Parent`、`## What to build`、`## Acceptance criteria`、至少 1 条 `- [ ]`/`- [x]` 任务项及零具体源码文件路径），然后**必须**调用 `gh-issue-ops.mjs` 完成以下 5 步：
  1. 用 `ensure-labels --issue <child> --labels ticket:<type>` 贴上对应 `ticket:<type>` 标签（**不要**贴 `ready-for-agent` 或 `enhancement`/`documentation` 等默认噪音标签）。
  2. 如果源头是父 spec issue，对每张子工单执行 `link-sub-issue --parent <spec> --child <child>`（若父 spec 挂有 Milestone，脚本会自动继承给未挂 Milestone 的子单；若单份 spec 跨多个施工波次，可在 `create-issue` 或 `set-milestone` 中按波次显式指定 `--milestone "<Wave>"`）。强制读回校验，**禁止静默降级**为正文 `Part of #N`。
  3. 对每条依赖边执行 `link-blocked-by --child <child> --blocker <b1,b2>`。强制读回校验，**禁止退化**为仅写正文 `## Blocked by`。
  4. 全部工单创建并挂链校验通过后，执行 `set-status --issue <spec,t1,t2,...> --status "Todo"` 将 **父 spec 与所有子工单** 统一转为 `Todo`（**严禁**提前批量设为 `In progress`）。
  5. 结束前执行 `verify-spec --spec <spec>` 确认 100% 完整：Spec 7 节与编号用户故事、非 `Backlog` 父单必含子单、子单 `[i/N]` 序号与分母 `N` 一致、工单 3 节与 `- [ ]`/`- [x]` 验收项、正文零具体源码路径、原生父子/阻塞关系、Milestone 完整性（父 spec 有 Milestone 时子单不可漏挂）、标签与 `Todo` 状态全部通过。

按**前沿（frontier）**推进：运行 `gh-issue-ops.mjs frontier --spec <spec>`（或 `--milestone "<Wave>"`）直接获取所有阻塞者已完成的工单（`blocked_by == 0`）。对于纯线性链条，就是从上到下依次推进。

**不要**关闭父 issue 或改写其正文（状态按上文转为 `Todo` 除外）。

<local-ticket-template>

# <NN>：<工单标题>

**要构建什么：** 从用户视角描述这张工单打通的端到端行为，而不是按层罗列实现清单。

**阻塞项：** 卡住本工单的前置工单编号/标题，或写“无（可立即开始）”。

**状态：** Todo

- [ ] 验收标准 1
- [ ] 验收标准 2

</local-ticket-template>

<issue-template>

## Parent

指向 tracker 上父 issue 的引用（若源头是已有 issue 则保留，否则省略本节）。

## What to build

从用户视角描述这张工单打通的端到端行为，而不是按层罗列实现细节。

## Acceptance criteria

- [ ] 验收标准 1
- [ ] 验收标准 2

</issue-template>

无论哪种形式，都避免写入具体文件路径或代码片段：它们很快会过时。例外：如果原型产出了某个比散文更精确地编码了某项决策的片段（状态机、reducer、schema、类型形态），将其内联并简要注明来自原型。只保留富含决策信息的核心部分，不要贴完整 demo，只留关键片段。