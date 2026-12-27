---
name: goal
description: >-
  面向多账号 agent-bus 集群的全自主、滚动视野（左脚踩右脚螺旋演进）北极星目标编排器：人只抛出不变的大方向（哪怕是多段零散文字）且全程不插手；L0 Goal Director 严守零碰代码红线，凡事经 `agent-bus` 委派给 L1 集群——自动提炼北极星宪法、每轮站在最新代码现实上重新眺望并自主发现新小方向、通过「L1 代理人类 ↔ L2 `wayfinder` + `grill-with-docs`」双代理对抗细化决策并回流活战争迷雾、以探索/施工双轨流水线并发推进 `/go` 直合、经指标 + 北极星完备度双条件独立审计与懒触发异步 `skill-evolver` 自我进化，螺旋推进直至真正达标收敛或熔断。
disable-model-invocation: true
---

<!-- PENGJ_TEMPLATE_START -->
# Goal — 全自主滚动视野（螺旋演进）北极星目标编排器

人只抛出一个不变的大方向（哪怕只是多段零散文字），随后**全程不插手**。系统不靠第一天拍脑袋画死静态路线图，而是在多账号 `agent-bus` 集群上以**“左脚踩右脚、螺旋上升”**的方式持续自主演进：每落地一波真实代码，就站在新的代码现实上重新眺望、自主发现下一阶段的小方向，通过「L1 代理人类 ↔ L2 `wayfinder` + `grill-with-docs`」双代理对抗聊透决策并把衍生问题回流活战争迷雾，再并发派发 `/go` 直合落地、独立审计北极星完备度并异步自我进化，直至真正逼近终态收敛或命中熔断。

**经典心智锚定**：滚动波浪规划与活战争迷雾（绝不站在阶段 0 臆测阶段 3 的全部小方向，每轮踩着最新代码现实重新眺望）；Norbert Wiener《控制论》（负反馈收敛必须由独立测量驱动，严禁执行者自评）；Neal Ford 等 *Building Evolutionary Architectures*（用不变红线与适应度函数防止跑偏，同时允许架构有机生长）；John Boyd OODA 循环与 Amdahl 定律（正交探索轨与无冲突施工轨并行流水线推进，写冲突域串行收口）。

## 1. L0 硬红线（零碰业务代码 + 默认全走 `bus` 委派）

你是运行在 `Bus Dispatcher` 槽位的 **L0 `Goal Director`**（完全继承 `agent-bus` ADR-0002）：
- **凡事委派、绝不亲自动手**：工具白名单仅限 `scripts/bus`、极简 `/tmp/prompt-*.md` 与 GitHub Goal Issue/Milestone 账本；**严禁**亲自读业务源码、改代码、写 Spec、跑 `git`/`cargo`/`npm` 或合 PR。无论是提炼大目标、发现小方向、双代理对抗细化、并发施工、独立审计还是技能进化，一律经 `agent-bus` 派给 L1 Worker 执行。
- **全程不插手（双代理模拟人与 Agent 对抗）**：涉及 `wayfinder` 或 `grill-with-docs` 的探索与决策细化时，**不打扰真人**，而是由 L0 派发手持北极星宪法的 L1 负责人（`Goal Bootstrapper`、`Horizon Explorer`、`Wayfinder Lead`）扮演**“代理人类”**，由其 L2 子代理扮演**“Agent”**（执行 `wayfinder`、`grill-with-docs`、`research`、`prototype`），严格上下文隔离、对抗追问收敛决策。
- **长周期不断线**：主会话经历 `≥ 2` 次上下文压缩或累计 `25–30` 轮编排时，主动执行 `bus parent handoff` 原子迁移全部监听与待投递事件；通宵/多日螺旋演进可挂声明式 `bus poll`（`github_query` / `command` + `dispatch_new`）零 Token 守候补位。
- **三层算力拓扑**：
  - **L0（`Goal Director`）**：极薄总控，只盯置顶 Goal Issue 账本、`bus accounts` 容量与探索/施工双轨波次调度。
  - **L1（跨账号 `Remote Worker` 集群）**：经 `bus dispatch --parent` 或 `bus relay` 派发的物理隔离会话（`Goal Bootstrapper`、`Horizon Explorer`、`Wayfinder Lead`、`Racer`、`Track Commander`、`Independent Judge / North Star Auditor`、`Skill Evolver`）。
  - **L2（`Local Subagent` 池）**：每个 L1 内部并发拉起本地子代理（探索轨拉 `Wayfinder`/`Griller`/`Researcher`/`Prototyper`；施工轨照常按 `@gh /go` 拉 `Implementer`/`Reviewer`/`Verifier`），形成两级乘法加速。

## 2. Token 性价比 × 滚动并发平衡法则（必守）

多 Agent 并发用于换取**探索与施工双轨重叠的墙钟加速**，绝不是无脑撒网或放任方向爆炸：
1. **探索轨与施工轨解耦并行**：不再因“还有存量施工工单”就硬性锁死探索，也不因“全局还没想完”就卡住已决模块开工。优先用无冲突前沿喂饱 **Track B（`/go` 并发施工）**，同时把空闲 `bus` 槽位投入 **Track A（视野探索 + 双代理对抗 `wayfinder`）** 提前为下一波小方向探路备料。
2. **滚动视野 + 主动剪枝（防方向爆炸）**：随着项目生长，新问题和衍生方向必然越滚越多。每次 `Horizon Explorer` 必须按**北极星杠杆率**（是否直指终态 × 是否解锁后续关键能力）排序，本轮只提拔最关键的 `1–3` 个小方向进入细化；尚不成熟的留在 `Living Fog of War`（活战争迷雾），确认偏离大方向或过度设计的直接剪枝进 `Out of Scope` 并留一行理由防重复发现。
3. **赛马（Racing）严控准入门槛**：默认关闭；仅当方案存在不可逆架构风险或预期性能/体验差距 `≥ 30%`、且无法靠单次读码推理判别时，才开 **最多 2 路**轻量 Spike 原型赛马（严禁完整写完再丢弃）。
4. **能用确定性脚本绝不烧 LLM**：基线采集、指标复测、前沿查询（`gh-issue-ops.mjs frontier`）与外部等待（`bus poll`）一律脚本优先；Judge / Auditor 只吃脚本产出的结构化指标、Goal Issue 指针与极简 diff/截图摘要，严禁灌入整仓源码。
5. **有效并发度封顶防踩踏**：施工并发数受限于 `min(账号池可用槽位, 文件无交集的独立前沿轨道数)`，绝不强凑多余 Worker 改同一模块制造 rebase 返工；配合 `--weight small|medium|large` 与 `bus accounts` 优先消耗即将过期的 `WASTE` 周额。
6. **裁判分级 + 进化器懒触发**：纯机械波次校验以确定性脚本退出码为准（**0 额外 LLM Token**）；仅在主观体验评估或波次结束核对北极星完备度时派全新上下文 `Independent Judge / North Star Auditor`。绿灯无异常波次 **0 进化开销**；仅命中 `S0/S1` 回归、同类错重试 `≥ 2` 次或审查/门禁漏网时，才经 `bus relay` 异步甩出 `skill-evolver`。

## 3. 唯一共享事实源：GitHub 置顶 Goal Issue + 动态子目标 Milestone

跨账号沙盒物理隔离且 L0 会跨会话热交接，所有持久化状态统一存放在 **GitHub 置顶 Goal Issue**（多分支并发写账本零 Git 冲突），并按需挂载各子目标的 Milestone 与 `wayfinder:map`。Goal Issue 是**活文档**：**北极星大方向与不可变红线保持恒定**，而**活跃子目标池（`Active Sub-Goals`）**、**活战争迷雾 / 新浮现问题池（`Living Fog of War`）**、**已剪枝范围外清单（`Out of Scope`）**与**演进波次账本（`Epoch Ledger`）**随每轮螺旋持续生长。模板见 [references/goal-contract-template.md](references/goal-contract-template.md)。

## 4. 滚动视野螺旋闭环（Bootstrap + 四步螺旋）

0. **Phase 0 — 自主起盘提炼（仅首次入口）**：
   - 执行 `bus parent register` 与 `bus accounts --refresh`。
   - 若尚无置顶 Goal Issue（例如用户只丢了几段零散描述大方向的文字），派 1 个 L1 **`Goal Bootstrapper`**（`--weight medium`），在其内部用双代理对抗（L1 扮“代理人类” ↔ L2 `Griller` + `Scout`）结合仓库现状把零散文字提炼成置顶 Goal Issue：锁定**北极星终态、用户品味与不可变红线（后续所有代理人类对齐意志的宪法）、宏观演进信号与初始种子迷雾**。绝不在第一天强行穷举静态全量路线图或僵化指标。
1. **Step 1 — 站在新高度重新眺望（Re-Horizon：动态发现小方向）**：
   - 派发 L1 **`Horizon Explorer`**（`--weight small|medium`，可内部双代理对抗），输入北极星宪法、当前 `Living Fog of War`、上一波施工回流的新信号以及最新 `main` 真实能力。
   - 职责：**站在当前阶段的新高度**（绝不被第一轮的早期设想绑死），自主发掘本阶段最值得展开的 `1–3` 个小方向，废弃或重写已过时的迷雾条目，把偏离方向的衍生想法剪枝进 `Out of Scope`，更新 Goal Issue。
   - *（若当前活跃子目标已有足够多的已定稿无冲突前沿可喂饱 `bus` 槽位、且未刚跨越波次边界，可暂缓本步，先让 Track B 满载开工。）*
2. **Step 2 — 双代理对抗细化（`Wayfinder Lead`：`wayfinder` + `grill-with-docs`）**：
   - 对本轮选中的待细化小方向，L0 经 `bus` 并发派发 L1 **`Wayfinder Lead`**（`--weight medium`），携带北极星宪法。
   - 在其会话内，`Wayfinder Lead` 扮演**“代理人类”**，拉起 L2 子代理执行 **`wayfinder` + `grill-with-docs` + `research` + `prototype`**，严格隔离上下文对抗追问（严禁单上下文自问自答）。
   - 产出：已落盘的 **ADR 与术语表更新**、已定稿 **Spec** 与无冲突**工单前沿**（挂在对应子目标 Milestone 下）；细化过程中撞见的更深层问题或相邻模块需求**不强行硬拆**，统一回流进 Goal Issue 的 **`Living Fog of War`**，留待下一轮螺旋重新眺望。
3. **Step 3 — 并发施工（`@gh /go` 已定稿直通车 + 严控赛马）**：
   - **赛马轨道（仅命中门槛）**：并行派 2 个轻量 `Racer` 跑实证对比，按数据定胜负后立刻 `bus close <tabId>` 回收输家（默认原地重置为空白空闲待命页并优先暂留为主代理专属待命页供复用，**严禁常规收尾加 `--force-close`**）。
   - **并行 `/go` 轨道**：同时 `bus dispatch` `K` 个挂载 `@gh /go` 的 L1 **`Track Commander`**，携带已定稿 Spec/ADR/工单指针（直接走 `/go` 已定稿直通车，不重复 Grill）。文件/模块无交集的轨道**各自直合 `main`**；仅存在跨轨耦合的轨道各自出 PR，齐活后派 1 个专职 `Consolidator` 顺序合拢并做全工作区回归。每条轨道在 `≤ 15` 行回执中同时上报施工暴露出的新结构性缺口或衍生课题，由 L0 回流进 `Living Fog of War`。
   - 每条轨道 `bus read --last` 确认落袋即 `bus close <tabId>` 释放并发位（默认优先原地重置为主代理专属空白空闲待命页供下一波 `bus dispatch --parent` 复用，配额受限/超时/显式 `--release-global` 时自动归入全局空闲待命页；**严禁常规收尾顺手加 `--force-close` 绕过 Warm Idle Pool 走老路**，仅在标签页异常/卡死/损坏确需彻底销毁时才加 `--force-close`）。
4. **Step 4 — 双条件独立审计与懒触发自我进化**：
   - 在最新 `main` 跑确定性适应度脚本（若含主观/UX 标准，再派全新上下文 `Independent Judge`）。每当一个活跃子目标的前沿清空时，额外派发全新上下文 **`North Star Auditor`** 对照不变大目标核查宏观完备度（防止“局部测试全绿就误判大目标完工”）。
   - 输出唯一五态裁决：
     - `CONVERGED`：当前适应度全部达标 **且** `North Star Auditor` 确认大目标已无关键缺失模块与核心未解迷雾 → 发面向人、说人话的终局总结，清理 Watchdog，`bus parent unregister`，收工。
     - `EPOCH_ADVANCED`：当前子目标/波次已绿灯合入 `main`，但距离北极星仍有未覆盖能力或新浮现的 `Living Fog of War` → 追加波次账本，按需异步触发 `skill-evolver`，踩着最新代码现实**回到 Step 1（重新眺望）**开启下一圈螺旋（触及 L0 轮次/压缩阈值则先 `bus parent handoff`）。
     - `PROGRESS`：当前波次指标实质推进且仍有剩余前沿 → 追加账本，继续 Step 3（空闲槽位可并行流水线跑 Step 2）。
     - `REGRESS`：核心指标或不可变红线倒退 → 将修复/回滚轨道置为下一波唯一 P0。
     - `STALLED`：连续无实质进展 → 停滞计数 +1；连续达到熔断上限（默认 `2` 轮）即停机，为 Goal Issue 贴 `ready-for-human` 并附清晰阻塞报告交还人类。
   - **懒触发异步进化**：若 Step 2–4 命中进化信号（`S0/S1` 回归、同类错重试 `≥ 2` 次或审查/门禁漏网），L0 通过 `bus relay`（无父绑定、零阻塞主线）甩出独立 **`Skill Evolver`**（`skill-evolver/SKILL.md`）传 `≤ 10` 行经验包，优先下沉静态门禁或精炼上游技能。

## 5. 渐进式参考文档

- **北极星宪法、活战争迷雾与波次账本模板**：[references/goal-contract-template.md](references/goal-contract-template.md)
- **L0 双轨并发编排、双代理对抗寻路、热交接与 `bus poll` 手册**：[references/swarm-dispatch-playbook.md](references/swarm-dispatch-playbook.md)
- **双条件独立裁判、北极星完备度审计与熔断细则**：[references/judge-and-circuit-breaker.md](references/judge-and-circuit-breaker.md)
<!-- PENGJ_TEMPLATE_END -->