---
name: pr
description: >-
  在撰写 Pull Request（PR）正文时使用。
metadata:
  credits:
    skill: show-me
    author: Dex Horthy
    organisation: Humanlayer
    url: "https://github.com/humanlayer/skills/blob/main/plugins/show-me/skills/show-me/SKILL.md"
---

撰写 PR 正文时使用以下模板：

```markdown
## Summary

<示意图、diff 草图或树状图>

## Evidence

- **Before:** <截图 / 输出 / 失败的测试运行记录>
  **After:** <截图 / 输出 / 通过的测试运行记录>

## Merge Danger

**Door:** <单向门（one-way）或双向门（two-way）>

<可选：补充说明>

**Blast Radius:** <用一个词描述爆炸半径>

<可选：合并可能带来的影响>
```

## 各小节规范

跳过所有铺垫寒暄，文字保持简短。统一使用项目 `GLOSSARY.md` 中的领域语言。

### Summary（摘要）

选择能把核心要点讲清楚的最小化视图。

- 用伪代码展示逻辑或算法：

```text
on(save)
  if content is unchanged
    return cached result
  write new content
  return fresh result
```

- 用调用树展示运行时控制流：

```text
submitForm
  createSession
    persistPrompt
    launchAgent
  navigateToSession
```

- 用组件树展示 UI 结构，带上关键的状态与模块边界：

```text
<SessionPage> (apps/example/src/routes/session.tsx)
  useSessionEvents()
  <SessionToolbar>
    <RunSkillButton> (packages/ui)
```

- 用浅层文件树展示文件职责或大范围重构：

```text
src/
├── commands/       # parses user actions
├── sessions/       # owns session state
└── transport/      # sends API requests
```

- 用 Mermaid 展示组件交互、控制流或数据流：

```mermaid
sequenceDiagram
    participant User
    participant UI
    participant Daemon
    User->>UI: choose command
    UI->>Daemon: send expanded prompt
    Daemon-->>UI: stream result
```

- 当重点在于“改动了什么”且周围结构原本就存在时使用 `diff`，并让 diff 形态贴合主题。

组件变更示例：

```diff
 <SessionPage>
   useSessionEvents()
   <SessionToolbar>
+    <RunSkillButton />
   <SessionTimeline>
+    <SkillResultCard />
```

文件布局变更示例：

```diff
 src/
 ├── commands/
+│   └── show-me.ts       # expands the slash command
 ├── sessions/
-└── transport.ts
+└── transport/
+    ├── client.ts
+    └── stream.ts
```

调用树或调用栈变更示例：

```diff
 submitForm
   createSession
     persistPrompt
+    expandSkillMention
     launchAgent
-  navigateToSession
+  navigateToSession
+    subscribeToEvents
```

状态或控制流变更示例：

```diff
 on(save)
-  write content
+  if content is unchanged
+    return cached result
+  write new content
+  invalidate cache
```

- 当大部分内容都是新增的、省略上下文会掩盖归属或顺序关系、或者用户需要一个可直接复制的目标形状时，直接展示完整代码块：

```ts
function expandSkill(command: string): string {
  const skillName = command.slice(1);
  return `use the ${skillName} skill`;
}
```

#### 选用建议

把每个可视化片段紧挨着它所支撑的短文本放置。只保留回答当前问题或当前讨论分支决策所需的调用、文件、props、状态与边界。

可以只用一种，也可以组合几种，但不太可能全用上。凭判断取舍，不要让评审者信息过载。

### Evidence（验证证据）

证明改动确实生效的具体证据，展示改动前后对比。

- **UI / 布局 / 渲染 / 交互类 PR（命中 `.github/visual-manifest.toml` `ui_paths` 时强制）**：
  - 通过 `gh >= v2.107.0 --attach` 交付 **1–3 个精选省流量 GitHub 原生 `user-attachments` 视觉证据**以通过 `gate.yml`——静态 Before/After 对比图统一使用 **WebP（`q=82–85`，目标 `< 300 KB`、硬上限 `1 MiB`）**，动态交互统一使用**高压缩 H.264 MP4（`libx264`、`yuv420p`、`CRF 28`、`15–20fps`、`-movflags +faststart`，无声加 `-an`，`<= 20s`，目标 `< 1.5 MiB`、硬上限 `4 MiB`，裸链接独占一行，严禁 `#alt`、严禁进 Markdown 表格，禁 WebM/GIF）**；严禁使用草稿 Release `untagged-*` 链接。
  - 热区、焦点、拖拽或避让改动额外附 **1 张“干净成品图 + 半透明轨迹/热区叠加”双帧诊断图**（默认 WebP；仅在明确要求无损像素级比对时可特例附 PNG）。
  - 在**云端桌面热机（软光栅实机 / Live DevBox）**采集并严格执行采集前脱敏（清屏且仅留目标窗口，禁令牌入镜）及 6 项采图即 QA 门禁；仅涉及物理 GPU 驱动/解码/高刷等硬件项时才标注**物理显卡实机（L4 硬件实机）**待验项。
  - **四技能职责边界**：`pr` 仅负责在 PR 正文或评论交付 1–3 个精选省流量视觉证据以通过门禁，**不维护**主干常驻视觉画廊（常驻画廊更新委派 `visual-boards`，热机巡检/采图/缺陷分流归 `qa-accept`，端到端编排与父 Spec 视觉收口归 `go`）。
  - 命中 `ui_paths` 的纯重构无视觉变化改动须显式声明 `[skip-visual: <理由>]`；同 PR 多轮迭代原地编辑更新唯一视觉评论（`--edit-last`），禁止盖楼。
- **迁移账本与水位线门禁（命中 `[migration]` 或 `.pengj-templates/migrations.toml` 时强制）**：
  - **上游仓库**：凡改动公开 API、引入新子系统或命中 `.pengj-templates/gate.toml` 中 `[migration].watch_paths`，必须同步提交分片迁移条目 `docs/migrations/YYYY-MM-DD-<slug>.md` 并在 PR 正文注明；若确无下游迁移影响（纯内部重构、测试补充或纯打包变更），须在 PR 正文显式填写 `[skip-migration: <具体理由>]`（严禁留空理由）。
  - **下游仓库**：凡改动升级了 `.pengj-templates/migrations.toml` 登记的依赖指针，须确认已运行 `dependency-migrate` 并推进 `last_migrated_ref`，并在 PR 正文简要说明已应用的 `applied_ids` 或显式忽略的 `dismissed_ids` 理由。
- **非视觉改动**使用基于执行的 A 级证据：测试结果、控制台输出，用伪代码或真实片段展示原本失败、如今通过的具体测试。

### Merge Danger（合并风险）

说明这次合入是**单向门**还是**双向门**。双向门可以退回，单向门不能。回滚成本低的 PR 风险更低；涉及破坏性操作或难以逆转决策的改动属于单向门。

**Blast Radius（爆炸半径）**指本次 PR 引入改动的潜在影响面。综合考虑各种可能性，例如布局偏移、对下游调用方的破坏、移动端响应式适配等。