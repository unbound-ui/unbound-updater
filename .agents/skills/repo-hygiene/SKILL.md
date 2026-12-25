---
name: repo-hygiene
description: >-
  一次性巡检仓库 `ci:main-red` 红灯单以及超过 12 小时无动静的分支、PR 与 Issue。当用户顺口提到整理分支/PR/Issue、检查有没有忘关或做了一半的遗留项、或处理定时全量巡检红灯时自动触发；也支持被 `go` 调用以快速获取全仓状态并端到端自愈。
---

# 仓库卫生巡检（Repo Hygiene Patrol）

通过代码层一次性批量扫描脚本，快速捕获 `ci:main-red` 主干红灯单以及超过 12 小时无动静的分支、PR 与 Issue——严禁逐条人工翻查。

## 第 1 步：运行一次性批量扫描脚本（必做）

启动后第一步直接运行内置零依赖脚本，一次抓全：

```bash
# 扫描当前仓库（默认 12 小时停滞阈值）
node .agents/skills/repo-hygiene/scripts/repo-hygiene-scan.mjs

# 多仓并发扫描或输出结构化 JSON（供 `/go` 消费）
node .agents/skills/repo-hygiene/scripts/repo-hygiene-scan.mjs --repos owner/repo1,owner/repo2 --stale-hours 12 --json
```

脚本内置硬过滤规则（除非用户显式要求，否则不改动）：
- **默认停滞阈值**：`12` 小时（`--stale-hours 12`）。
- **分支剔除白名单**：默认分支、`prototype/*`、`research/*`、`archive/*`、`assets/*`，以及 `.pengj-templates/hygiene.toml` 中追加的前缀。
- **静默忽略的 Issue**：无托管标签且未指派的纯用户想法/备忘录（无评论、无关联 PR），以及长期状态看板（如 `[Visual Status]`）。

## 第 2 步：按优先级分桶处理

| 分桶 | 含义 | 默认独立模式 | 搭配 `go` / 授权全自动模式 |
| :--- | :--- | :--- | :--- |
| **P0：`ci:main-red`** | 主分支定时全量巡检红灯单（**不受 12 小时限制**，只要 open 立即上报） | 第一时间置顶展示失败运行链接与嫌疑提交区间，给出修复方案或建议拉起 `/go` | 直接调用 `/go` 诊断、修复、远程 CI 验收、合入主干并关闭红灯单 |
| **P1：确定性自动清理** | 超过 12 小时且已合入默认分支（`ahead=0`）或关联 PR 已关/已合的残留分支；关联 PR 已合但忘关的 Issue；所有 Issue 均已关闭（`open=0, closed>0`）但忘关的僵尸 Milestone | 核实无误后直接清理（删分支、关遗忘 Issue、调 `gh-issue-ops.mjs close-milestone` 关完结 Milestone）或汇总供一键确认 | 自动删除已合残留远端分支，核实后关闭已合 PR 对应的遗忘 Issue 与已清零的僵尸 Milestone |
| **P2：12h 停滞半成品** | 超过 12 小时无动静的 Open PR（草稿/红灯/冲突/绿灯忘合）、有未合提交的孤立分支、或带 `spec`/`ticket:*`/`bug`/已指派/`In progress` 的工程 Issue | 输出精简分级表与建议动作，请用户拍板或一键交由 `/go` | 直接交由 `/go` 接力闭环：绿灯 PR 核验直合、红灯/冲突 PR 修复合入、半截工程工单续做或合规收口 |
| **P3：待用户决策** | 超过 12 小时、无托管标签且无指派，但含讨论评论或交接备注的模糊 Issue | 精简列出并请用户决策（保留为想法 / 转为工单 / 关闭） | **严禁擅自猜测或关闭**，保留在最终汇报中交由用户决策 |
| **已忽略（Ignored）** | `prototype/*`、`research/*` 等排除分支，以及纯用户想法/状态看板 | 完全不管，仅在末尾一行注明忽略数量 | 完全不管 |

## 可选仓库级配置（`.pengj-templates/hygiene.toml`）

```toml
stale_hours = 12
exclude_branch_prefixes = ["prototype/", "research/", "archive/", "assets/"]
ignore_issue_title_prefixes = ["[Visual Status]"]
```

## 与 `go` 协同约定

- `go` 可在 Phase 0 直接调用 `repo-hygiene-scan.mjs --json` 一次性获取全仓红灯与停滞清单，无需逐个查询。
- 当用户同时提及本技能与 `go`（或明确授权“自动全处理”）时，自动执行 `P0_ci_red`、`P1_auto_clean`、`P2_stalled_wip` 闭环，始终保留 `P3_needs_decision` 给用户拍板，绝不触碰 `ignored` 项。