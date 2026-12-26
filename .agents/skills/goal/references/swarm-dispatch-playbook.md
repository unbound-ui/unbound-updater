<!-- PENGJ_TEMPLATE_START -->
# L0 并发编排、防踩踏、热交接与 `bus poll` 手册

供运行在 `agent-bus`（`scripts/bus`）上的 **L0 `Goal Director`** 按步执行。

## 1. 算力盘点与体量标注

每波派单前一律只读查容量（严禁用 `dispatch` 探活）：
```bash
bus accounts --refresh --json
```
- **严守有效并发上限**：`K = min(可用槽位, 文件无交集的独立前沿轨道数)`。绝不为凑并发数把多个 Worker 派到重叠模块或公共锁文件上制造 rebase 返工。
- **分级 `--weight` 标注（配合网关渐进配额交接）**：
  - `Discovery Scout` / `Independent Judge` / `Skill Evolver`：`--weight small`
  - 单模块 `/go` 轨道或轻量 `Racer` 原型：`--weight medium`
  - 多 crate 重型 `/go` 或 `Consolidator` 收口：`--weight large --timeout 5400 --stall 900 --active-stall 1800`
- **周额防浪费**：交给网关按 `WASTE`（临期必浪费周额）与 `HEAD` 余量自动选号，非必要不硬绑账号。

## 2. L1 Worker 派单 Prompt 封装规范

L0 写入 `/tmp/prompt-*.md` 时保持精简（严禁塞业务源码）：
1. **首行技能前缀**：显式挂载目标技能（`@gh /go`、`@gh /go /qa-accept`、`@gh` + `skill-evolver` 等）。
2. **唯一事实源指针**：附置顶 Goal Issue URL、Milestone 名与目标仓库/默认分支。
3. **硬作用域围栏**：明确列出本轨道负责的目录/模块与禁碰路径，确保并行轨道零交集。
4. **鼓励 L2 内部并发**：明确指示对方善用本会话 `Local Subagent` 并发推进、保持自身主上下文精简。
5. **精炼回执契约**：要求最终回复仅输出 `≤ 15` 行摘要（PR 链接、合入态、实测指标变化，以及是否触发 `S0/S1` 或重复报错进化信号）。

## 3. 合入策略（高吞吐且零连环撞车）

- **文件/模块无交集轨道（默认）**：各 `/go` `Track Commander` 各自走完自验与远程 CI 后**直接线性合入 `main`**，最大化并行吞吐。
- **跨轨耦合轨道**：若 `≥ 2` 条并行轨道不可避免触及公共接口或全局配置，则要求各自停在绿灯 PR；全部齐活后由 L0 派 **1 个专职 `Consolidator` Worker**（`--weight large`）顺序合入并跑全工作区双维度回归测试。

## 4. Watchdog 卫生与零空转轮询

- 信任 Watchdog 15s 零 Token 巡检，**严禁**在 Worker 运行中高频轮询 `bus read`。
- 收到 `stalled` 回调先看 `activity=`：若为 `active_generating` / `subagent_running`，优先 `bus watch extend <tabId> --add 1800` 续期而非误杀。
- 收到 `completed` 回调：`bus read <tabId> --last` 核对产物落袋 → 立刻 `bus close <tabId>` 释放并发位并防孤儿标签页（默认优先原地重置为空白空闲待命页：有父归属时优先暂留为主代理专属待命页供下一波 `bus dispatch --parent` 复用，配额受限/超时/显式 `--release-global` 时自动归入全局空闲待命页；**严禁常规收尾顺手加 `--force-close` 绕过 Warm Idle Pool 走老路**，仅在标签页异常/卡死/损坏确需彻底销毁时才加 `--force-close`）；每轮结束执行 `bus watch prune`。

## 5. L0 主动热交接与通宵 `bus poll`

- **主动热交接**：L0 触发 `≥ 2` 次压缩或累计 `25–30` 轮时，写好标准 4 段式交接简报（红线、Goal Issue 链接、当前轮次快照、在途监听清单），单步原子移交：
  ```bash
  bus parent handoff <oldTabId> --prompt-file /tmp/goal-handoff.md --weight medium --label "goal-director-rN" --json
  ```
- **通宵 / 多日零 Token 守候**：长周期目标不必让 L0 一直挂窗空等，可配置声明式 `bus poll`（用 `github_query` 盯 Goal Milestone 或 `command` 跑 `gh-issue-ops.mjs frontier --json`，配合 `maxConcurrent: 1` 与 `dispatch_new`），仅在前沿解冻或轮次就绪时零成本唤醒新 L0 接力。
<!-- PENGJ_TEMPLATE_END -->