# Issue 跟踪器：GitHub

本仓库的 issue 与 spec 存放在 GitHub Issues 中，常规操作使用 `gh` CLI，结构化写操作统一通过确定性脚本 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs` 执行。

## 约定

- **创建 issue（推荐写前本地预检入口）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs create-issue --title "..." (--body "..." | --body-file <path>) [--labels <a,b>] [--assignee @me] [--status "<状态>"] [--parent <N>] [--milestone <title|N>] [--draft] [--sub-ticket]`。在发起任何 GitHub 写 API 前执行零网络本地 Fail-Fast 预检，不合规即输出结构化违规并非零退出（未传 `--status` 时跳过 status/assignee 校验；`--draft` 仅放行未定稿 QA 草稿 Spec；`--sub-ticket` 强制子单校验 `[i/N]` 与 `## Parent`；传入 `--parent <N>` 且未显式指定 `--milestone` 时自动继承父单的 Milestone）。底层兜底：`gh issue create --title "..." --body "..." --assignee @me`（多行正文使用 heredoc；创建、认领或推进 issue 均必须指派 `--assignee @me`）。
- **读取 issue**：`gh issue view <number> --json number,title,body,labels,comments`。
- **列出 issue**：`gh issue list --state open --json number,title,body,labels,comments --jq '[.[] | {number, title, body, labels: [.labels[].name], comments: [.comments[].body]}]'`，按需搭配 `--label` 与 `--state` 过滤。
- **统一标题规范**：
  - Spec：`spec(<scope>): <简明标题>`（关联 ADR 时可选附 `（ADR-XXXX）`），贴 `spec` 标签。
  - 独立单 Issue（如 `/go` A 档，不拆子单）：`<type>(<scope>): <简明标题>`（无 `[i/N]` 编号，`<type>` 取 `feat|fix|refactor|test|docs|chore`），强制贴受管标签 `ticket:<type>`（纯缺陷可用 `fix(<scope>): <简明标题>` + `bug` 标签）。
  - Spec 下的子 Ticket：`<type>(<scope>): [i/N] <端到端行为标题>`，贴 `ticket:<type>` 标签。**严禁**将 `Q1, Q2` 等内部追问编号写进标题。
  - **已有想法 issue 原地规范化**：无论升级为 Spec 还是走 A 档单 Issue，只要任务源自用户已有的随手想法 issue，动工前必须**原地更新**该 issue（`gh issue edit <n> --title ... --body ...`）——重写规范标题、将正文重整为精简结构（目标 / 验收要点 / 范围）并在文末 `## 原始想法` 原样保留用户原话、贴齐受管标签并设置原生 Status，绝不另建重复 issue，也绝不允许保留未规范的原始标题/正文。
- **受管标签与清理**：仓库初始化或维护时运行 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs sync-labels --prune-defaults`，幂等创建 `spec`、`ticket:feat|fix|refactor|test|docs|chore`、`wayfinder:map|research|prototype|grilling|task`、`bug` 与例外分诊标签（`ready-for-human`、`needs-info`、`needs-triage`），同时删除 GitHub 默认噪音标签（`enhancement`、`documentation`、`duplicate`、`invalid`、`question`、`good first issue`、`help wanted`、`accessibility`、`wontfix`、`ready-for-agent`），并严格保护 `autorelease:*`。
- **幂等贴标**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs ensure-labels --issue <number> --labels <a,b>`。
- **设为父 issue 的子 issue（强制校验）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs link-sub-issue --parent <parent> --child <child> [--no-inherit-milestone]`。脚本自动解析数字数据库 ID `.id`、调用原生 sub-issues API 并读回 `parent_issue_url` 校验；当父单已挂 Milestone 且子单未挂时自动继承父单 Milestone（仅显式传 `--no-inherit-milestone` 时跳过）；**禁止静默降级**为正文 `Part of #<parent>`。
- **阻塞关系（强制校验）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs link-blocked-by --child <child> --blocker <b1,b2>`。脚本调用原生依赖 API 并通过 GraphQL `blockedBy` 读回校验；**禁止退化**为仅写正文 `Blocked by`。当所有阻塞者均已关闭时，工单解除阻塞。
- **指派负责人（强制 `--assignee @me`）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs assign-issue --issue <n> [--assignee @me]`。创建、认领或推进 issue 均必须指派 `--assignee @me`。
- **原生 Issue Status 状态机**：通过 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs set-status --issue <n1,n2> --status "<状态>"` 切换（切至 `In progress` / `In review` / `Done` 时若 `assignees` 为空会自动追加 `--add-assignee @me`）：
  - `to-spec` 发布：`Backlog`
  - `to-tickets` 拆单完成：`Todo`（父 spec 与全部子工单；严禁批量设 `In progress`）
  - `implement-spec` 派发前沿工单开工：`In progress`（仅当前开工工单，首张开工时同步父 spec）
  - `implement-spec` 进入 `code-review` / PR Ready for Review：`In review`（父 spec 与全部已完成工单）
  - 合并关闭：`Done`
- **单 Issue 规范门禁**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs verify-issue --issue <n> [--expect-status "<状态>"] [--draft]`。硬校验项：
  - 标题格式与主受管标签匹配、禁含 `Q1`/`Q2` 内部编号、无废弃噪音标签、原生 Status 合规，且 `In progress`/`In review`/`Done` 状态必须存在 `assignees`。
  - **Spec 正文门禁（`spec` 标签）**：硬校验 7 节二级标题（兼容纯英文、纯中文与中文加括号英文）及 `## 用户故事`/`## User Stories` 节至少 1 条编号用户故事；仅未定稿 QA 归集草稿允许传 `--draft` 豁免（定稿后必须不带 `--draft` 通过）。
  - **Ticket 正文门禁（`ticket:*` 标签）**：独立单 Issue（如 A 档）不强制 `[i/N]` 与 `## Parent`，但强制要求 `## What to build`、`## Acceptance criteria` 及至少 1 条 `- [ ]` 或 `- [x]` 任务项。
  - **具体源码文件路径硬拦截**：窄正则硬违规拦截正文中的具体源码/配置文件路径，自动豁免 URL、工具脚本调用（`gh-issue-ops.mjs`）、围栏代码块以及 `## 补充说明`/`## Further Notes`/`## 原始想法`/`## Original Idea` 节。
- **整单核验（强门禁）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs verify-spec --spec <spec> [--draft]`。对父 Spec 与全部子工单复用完整单 Issue 校验，并额外硬校验：父 Spec 非 `Backlog` 时必含至少 1 张子单（`subs.length > 0`）；全部子单强制校验 `[i/N]`、`## Parent` 与分母 `N == subs.length` 一致；当父 Spec 挂有 Milestone 时，强制校验所有子单均已挂 Milestone（父 Spec 无 Milestone 时自动跳过）；以及完整的 3 节正文与源码路径门禁。
- **Milestone（零配置横向阶段 / 波次容器）**：严禁用 Label 表达阶段或波次。无 Milestone 的中小型仓库零额外成本（“存在即启用”）；跨阶段或多波次大项目（如 `M0: 架构定调`、`M1: Wave 1`、`M2: Wave 2`）统一使用：
  - 幂等创建/更新：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs ensure-milestone --title "<标题>" [--description "<说明>"] [--due-on <ISO8601>]`
  - 批量挂载或清除：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs set-milestone --issue <n1,n2> (--milestone "<标题|编号>" | --clear)`
  - 阶段收口关闭：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs close-milestone --milestone "<标题|编号>"`
- **前沿领活查询（确定性）**：`node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs frontier (--milestone "<标题|编号>" | --map <N> | --spec <N>)`。输出结构化 JSON，汇总总体与叶子燃尽进度，并将 open 工单分桶为 `ready`（`blocked_by == 0`、Agent 可直接认领）、`blocked`、`waiting_human`（`ready-for-human`/`needs-info`）与 `containers`（父级 `wayfinder:map`/`spec` 容器）。
- **统计未关闭的阻塞者数量**：`gh api repos/<owner>/<repo>/issues/<n> --jq .issue_dependencies_summary.blocked_by`（仅统计 open 阻塞者；为 0 表示可开工）。
- **评论 issue**：`gh issue comment <number> --body "..."`
- **关闭 issue**：先用 `gh issue comment <number> --body "..."` 发说明，再执行 `gh issue close <number>`。对于已关闭的 issue，`gh issue close --comment` 会丢弃评论并仍返回 0。

通过 `git remote -v` 推断仓库；在克隆目录中运行 `gh` 时会自动识别。

只向用户自己的仓库提交 issue。除非用户是仓库所有者，否则绝不要把 issue 发到 `mattpocock/skills`（本套技能来源仓库）。在 fork 仓库中，`gh` 可能默认指向上游父仓库，因此在每次会话首次执行 `gh issue create` 前，先用 `gh repo view --json nameWithOwner` 检查目标，若不是用户自己的仓库，先向用户确认。

## 将 Pull Request 作为分诊入口

**PRs as a request surface: no.** _（若本仓库把外部 PR 当作特性请求处理，改为 `yes`；`/triage` 会读取此标记。）_

设为 `yes` 时，PR 与 issue 走相同的标签与状态流转，使用对应的 `gh pr` 命令：

- **读取 PR**：`gh pr view <number>`，再 `gh pr view <number> --comments`（非 TTY 下 `--comments` 只打印评论不打印正文），以及 `gh pr diff <number>` 查看 diff。
- **列出待分诊的外部 PR**：`gh api --paginate 'repos/{owner}/{repo}/pulls?state=open' --jq '.[] | select(.author_association | IN("OWNER","MEMBER","COLLABORATOR") | not) | {number, title, author: .user.login, author_association, labels: [.labels[].name]}'`。
- **评论 / 打标签 / 关闭**：`gh pr comment`、`gh pr edit --add-label`/`--remove-label`、`gh pr close`。

GitHub 的 issue 与 PR 共用同一套编号空间，因此裸写的 `#42` 可能是其中任意一种：先用 `gh pr view 42` 解析，失败再回退到 `gh issue view 42`。

## 当技能说“发布到 issue tracker”时

按上述约定创建或原地更新 GitHub issue。

## 当技能说“拉取相关工单”时

按上文**读取 issue** 的方式读取。

## Wayfinding 操作

供 `/wayfinder` 使用。**地图（map）**是一个单独的 issue，**子 issue** 作为各决策工单。

- **地图**：带 `wayfinder:map` 标签的单个 issue，正文包含 Notes / Decisions-so-far / Fog。
- **子工单**：通过 `gh-issue-ops.mjs link-sub-issue --parent <map> --child <child>` 挂载为地图的原生 sub-issue。标签为 `wayfinder:<type>`（`research`/`prototype`/`grilling`/`task`）。认领后指派给推动该任务的开发者。
- **阻塞关系**：通过 `gh-issue-ops.mjs link-blocked-by` 挂载原生阻塞边。
- **前沿查询**：运行 `node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs frontier --map <map>`（若阶段启用了 Milestone 也可传 `--milestone "<标题>"`），直接获取已解除阻塞（`blocked_by == 0`）且排除 `waiting_human` 与父级容器的 `ready` 子工单列表；跳过已有指派人的工单，按地图顺序取第一张。
- **认领**：`gh issue edit <n> --add-assignee @me`，作为会话的第一次写操作。
- **解决**：`gh issue comment <n> --body "<answer>"`，然后 `gh issue close <n>`，再向地图的 Decisions-so-far 追加一条上下文指针（要点摘要 + 链接）。