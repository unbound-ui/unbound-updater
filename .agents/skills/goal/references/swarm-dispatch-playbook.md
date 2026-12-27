<!-- PENGJ_TEMPLATE_START -->
# L0 双轨并发编排、双代理对抗寻路、热交接与 `bus poll` 手册

供运行在 `agent-bus`（`scripts/bus`）上的 **L0 `Goal Director`** 按步执行。

## 1. 算力盘点与双轨槽位分配

每波派单前一律只读查容量（严禁用 `dispatch` 探活）：
```bash
bus accounts --refresh --json
```
- **探索/施工双轨配槽**：
  - 优先为 **Track B（`Track Commander` `@gh /go`）** 分配 `K_exec = min(可用槽位, 文件无交集的就绪前沿轨道数)`，确保已定稿方案零冲突极速落地。
  - 若账号池仍有空闲槽位，同步分配 `1–2` 路给 **Track A（`Horizon Explorer` 或 `Wayfinder Lead`）**，提前为下一波小方向探路细化，实现双轨流水线重叠。
- **分级 `--weight` 标注（配合网关渐进配额交接）**：
  - `Horizon Explorer` / `Independent Judge` / `North Star Auditor` / `Skill Evolver`：`--weight small`
  - `Goal Bootstrapper` / `Wayfinder Lead` / 单模块 `/go` 轨道 / 轻量 `Racer`：`--weight medium`
  - 多 crate 重型 `/go` 或 `Consolidator` 收口：`--weight large --timeout 5400 --stall 900 --active-stall 1800`
- **周额防浪费**：交给网关按 `WASTE`（临期必浪费周额）与 `HEAD` 余量自动选号，非必要不硬绑账号。

## 2. L1 角色派单 Prompt 封装规范（`/tmp/prompt-*.md` 极简原则）

严禁向 L0 prompt 塞业务源码。每份 `/tmp/prompt-*.md` 必须包含：
1. **首行技能前缀**：显式挂载目标角色与技能（`@gh`、`@gh /go`、`@gh` + `wayfinder` + `grill-with-docs`、`@gh` + `skill-evolver`）。
2. **唯一事实源指针**：附置顶 Goal Issue URL、对应子目标 Milestone / `wayfinder:map` 与目标仓库/默认分支。
3. **分角色任务契约**：
   - **`Goal Bootstrapper`（Phase 0）**：扮演“代理人类”，在严格上下文隔离下派 L2 `Scout` + `Griller`（`grill-with-docs`）把用户零散文字与仓库现状提炼为置顶 Goal Issue（北极星、品味与红线、Epoch 1 种子迷雾），不画死全生命周期静态路线图。
   - **`Horizon Explorer`（Step 1）**：派 L2 `Scout` 摸底最新 `main` 真实能力，对照北极星、Goal Issue 的 `Living Fog of War` 与上轮施工回流信号（可内部双代理对抗 1–2 轮），提出当前阶段杠杆率最高的 `1–3` 个小方向，废弃过时迷雾、剪枝偏离方向到 `Out of Scope` 并更新 Goal Issue。
   - **`Wayfinder Lead`（Step 2）**：手持北极星宪法扮演**“代理人类”**，拉起 L2 子代理执行 **`wayfinder` + `grill-with-docs` + `research` + `prototype`**（严禁单上下文自问自答），将负责的小方向收敛为已落盘的 ADR、术语表、已定稿 Spec 与无冲突工单前沿；撞见的更深层未成熟问题回流进 `Living Fog of War`，绝不强行硬拆。
   - **`Track Commander`（Step 3）**：挂载 `@gh /go` 并附已定稿 Spec/ADR/工单指针（直入 `/go` 已定稿直通车，跳过重复 Grill）与硬文件作用域围栏（确保并行轨道零交集）；同时要求在回执中上报施工暴露出的新结构性缺口或衍生模块。
4. **精炼回执契约**：要求最终回复仅输出 `≤ 15` 行摘要（PR/Issue 链接、合入态、实测指标/能力增量、**需回流 `Living Fog of War` 的新浮现信号**，以及是否触发进化信号）。

## 3. 合入策略（高吞吐且零连环撞车）

- **文件/模块无交集轨道（默认）**：各 `/go` `Track Commander` 各自走完自验与远程 CI 后**直接线性合入 `main`**，最大化并行吞吐。
- **跨轨耦合轨道**：若 `≥ 2` 条并行轨道不可避免触及公共接口或全局配置，则要求各自停在绿灯 PR；全部齐活后由 L0 派 **1 个专职 `Consolidator` Worker**（`--weight large`）顺序合入并跑全工作区回归测试。

## 4. Watchdog 卫生与 Warm Idle Pool 默认回收

- 信任 Watchdog 15s 零 Token 巡检，**严禁**在 Worker 运行中高频轮询 `bus read`。
- 收到 `stalled` 回调先看 `activity=`：若为 `active_generating` / `subagent_running`，优先 `bus watch extend <tabId> --add 1800` 续期而非误杀。
- 收到 `completed` 回调：`bus read <tabId> --last` 核对产物落袋 → 立刻 `bus close <tabId>` 释放并发位并防孤儿标签页（默认优先原地重置为空白空闲待命页：有父归属时优先暂留为主代理专属待命页供下一波 `bus dispatch --parent` 复用，配额受限/超时/显式 `--release-global` 时自动归入全局空闲待命页；**严禁常规收尾顺手加 `--force-close` 绕过 Warm Idle Pool 走老路**，仅在标签页异常/卡死/损坏确需彻底销毁时才加 `--force-close`）；每轮结束执行 `bus watch prune`。

## 5. L0 主动热交接与通宵 `bus poll`

- **主动热交接**：L0 触发 `≥ 2` 次压缩或累计 `25–30` 轮时，写好标准 4 段式交接简报（L0 红线、Goal Issue 链接、当前波次与双轨快照、在途监听清单），单步原子移交：
  ```bash
  bus parent handoff <oldTabId> --prompt-file /tmp/goal-handoff.md --weight medium --label "goal-director-eN" --json
  ```
- **通宵 / 多日零 Token 守候**：长周期螺旋目标不必让 L0 一直挂窗空等，可配置声明式 `bus poll`（用 `github_query` 盯 Goal Milestone/Issue 或 `command` 跑 `gh-issue-ops.mjs frontier --json`，配合 `maxConcurrent: 1` 与 `dispatch_new`），仅在前沿解冻或波次就绪时零成本唤醒新 L0 接力。
<!-- PENGJ_TEMPLATE_END -->