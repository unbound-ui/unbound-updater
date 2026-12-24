---
name: to-spec
description: >-
  将当前对话整理成一份 spec 并发布到项目 issue tracker：不再追问，直接综合已讨论的内容。
disable-model-invocation: true
---

本技能基于当前对话上下文与代码库理解产出一份 spec。**不要**再向用户提问追问；直接综合你已知的信息即可。

issue tracker 与标签词汇表应当已经提供给你；如果没有，请提示用户先运行 `/setup-matt-pocock-skills`。

## 流程

1. 如果尚未探索过代码库，先了解代码现状。整份 spec 统一使用项目 `GLOSSARY.md` 的领域词汇，并尊重所触及区域的 ADR。

2. 勾勒出你打算用来测试该特性的接缝（seams）。优先复用现有接缝而非新建；尽量使用最高层级的接缝；若确需新接缝，也尽量在最高层提出。全代码库范围的接缝越少越好——理想数量是一个。

与用户核对这些接缝是否符合他的预期。在 `/go` 等上层全自动编排器下，**不要**跳过此核对，而是将其重定向为向主代理（Commander）发起**反向请示（Reverse Check-in）**；当 `Planner` 子代理合并执行 `/to-spec` 与 `/to-tickets` 时，将测试接缝、Spec 7 节骨架（若 Grill/Prototype 有产出，须在 `## 实现决策` 下包含 `### 硬约束与不变量` 与 `### 已否决方案及原因`）与拟拆工单表打包为**单次合批反向请示**，获批后再发布。

3. 使用下方模板撰写 spec，然后发布到项目 issue tracker：
   - **标题规范**：统一使用 `spec(<scope>): <简明标题>`（若关联 ADR 可选附 `（ADR-XXXX）`）；**禁止**把 `Q1, Q2` 等内部追问编号写进标题。
   - **写前本地预检与创建**：优先调用 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs create-issue --title "..." --body-file <path> --labels spec --status "Backlog"`，在写 GitHub 前完成零网络本地预检（硬校验 7 节二级标题、至少 1 条编号用户故事及正文零具体源码文件路径）。仅未定稿的 QA 归集草稿 Spec 允许传 `--draft`；定稿 Spec 必须不带 `--draft` 通过 `verify-issue` / `verify-spec`。
   - **原地升级**：如果本次对话源自一个已有的想法 issue（或用户传入了 issue 编号/URL），必须**原地更新**该 issue（`gh issue edit <n> --title ... --body ...`）——按规范重写标题、替换为标准 spec 正文，并在 `## 补充说明` 中保留原想法要点；**绝不**另建重复 issue。
   - **标签、状态与可选 Milestone**：调用 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs ensure-labels --issue <n> --labels spec` 贴上 `spec` 标签（**不要**贴 `ready-for-agent` 或 `enhancement` 等默认噪音标签），并通过 `gh-issue-ops.mjs set-status --issue <n> --status "Backlog"` 保持原生状态为 `Backlog`，待 `/to-tickets` 拆单后再转为 `Todo`。若项目按阶段/波次启用了 Milestone（如 `M1: Wave 1`），建单时传 `--milestone "<标题>"`（原地升级时用 `set-milestone` 补挂），后续子工单将自动继承；中小型单特性仓库不设 Milestone，零额外负担。

<spec-template>

## 问题陈述（Problem Statement）

从用户视角描述用户当前面临的问题。

## 解决方案（Solution）

从用户视角描述该问题的解决方案。

## 用户故事（User Stories）

一份详尽的编号用户故事列表，每条采用如下格式：

1. 作为 <角色>，我希望拥有 <功能>，以便 <收益>

<user-story-example>
1. 作为手机银行客户，我希望查看各账户余额，以便在消费时做出更明智的决策
</user-story-example>

这份用户故事列表应当非常全面，覆盖该特性的方方面面。

## 实现决策（Implementation Decisions）

已敲定的实现决策清单，可包括：

- 将要新建 / 修改的模块
- 这些模块将被修改的接口
- 开发者的技术澄清
- 架构决策
- Schema 变更
- API 契约
- 具体交互方式

**不要**写入具体文件路径或代码片段——它们很快就会过时。

例外：如果原型产出了某个比散文更精确地编码了某项决策的片段（状态机、reducer、schema、类型形态），将其内联到对应决策中并简要注明来自原型。只保留富含决策信息的核心部分，不要贴完整 demo，只留关键片段。

### 硬约束与不变量（Hard Constraints & Invariants）

不可违背的架构红线、性能/安全/接口不变量（附相关 ADR 引用）。

### 已否决方案及原因（Rejected Alternatives）

已淘汰的备选方案及实证否定理由，防止实现者重踩死胡同。

（说明：手动独立调用 `/to-spec` 处理无明显备选分歧的简单需求时，可省略空子节以避免“无 / N/A”空壳占位；但在 `/go` 经 Grill 或 Prototype 后，`Planner` **必须**将《拷打裁决纪要》中的“残余约束”与“淘汰方案与理由”完整落入这两个 `###` 子节。）

## 测试决策（Testing Decisions）

已敲定的测试决策清单，包括：

- 好测试的标准说明（只测外部行为，不测实现细节）
- 哪些模块将被测试
- 代码库中现有的同类测试先例（prior art）

## 范围之外（Out of Scope）

明确列出不在本次 spec 范围内的事项。

## 补充说明（Further Notes）

关于该特性的其他补充说明。

</spec-template>