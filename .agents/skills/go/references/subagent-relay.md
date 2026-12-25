# 子 Agent 编排与有界上下文接力协议（Go 参考文档）

## 1. 极薄主指挥官纪律

上下文越长，模型越容易分心与退化。**主编排 Agent（Commander）**全程必须保持极薄上下文：
- **主上下文仅允许（严格动作白名单）**：① 精简状态面板（当前档位/阶段、工单 DAG 状态、活跃 Worker Pool 槽位表、`devbox` 的 `run_id`/`owner` 指针、Spec/检查点/交接文件/PR 的路径与 URL 指针）；② 整波并发纯指针派单、回复与回收（`invoke_subagent` / `send_message` / `conversations:read`，**只传目标 `SKILL.md` 路径与上下文指针**）；③ 读取精简检查点/回执/视觉真源 URL 指针文件、落盘外置检查点、对 `Griller` 轮次裁决作答以及批复 `Planner` 反向请示；④ 输出阶段 4 人话总结与二态哨兵。
- **主上下文严禁（零亲自动手红线）**：直接读源码（无论长短，含为回答 `Griller` 读源码）、修改任何仓库文件、亲自执行任何 `git` / `gh` / `devbox` / `cargo` / `node` / 测试 / 静态检查 / 扫描脚本（哪怕是 A 档或极小顺手检查）、在主上下文直接撰写 `wayfinder:map`/Spec/工单、在派单提示词中复述技能细则、在主循环排错，或亲自下场手解 PR 合并冲突——全部仓库读写、git、PR/Issue 运维、热机租约、验证、规划与编码工作一律委派给有界上下文子 Agent（将 `references/worker-playbook.md` 作为子代理专读指针传入）。
- **执行层回退协议（`Local Subagent` → `Remote Worker`）**：宿主 `Local Subagent`（`invoke_subagent`）具备完整读写与提交权限时优先并发派发（**通道约定**：在 Gemini Web 等不向子代理继承 `@gh` MCP 的宿主中，`Local Subagent` 统一直接使用内置虚拟机命令行 `execute_bash` 与本地文件工具操作 `~/workspace`，跑 `git` / `gh` / 改码及 `devbox` 远程验证，派单**严禁**要求子代理调用 `@gh` MCP，也不得因未挂载 `@gh` 误判子代理为只读）；仅当实测宿主 `Local Subagent` 连内置虚拟机命令行也无法完成写码、推送或合并 PR 时，**`Go Commander` 严禁亲自顶上动手**，必须立即通过 `bus`（`pengjiaxusz/agent-bus`）将施工、验证或集成波次下沉派发给具备完整权限的 **`Remote Worker`**。
- **子 → 主汇报精炼度硬约束与固定 5 态回执协议（双向薄主控）**：
  - **硬长度红线（≤ 15 行）**：除**唯一两类结构化对话豁免**——① `Planner` 的单次合批反向请示（测试接缝 + Spec 7 节骨架 + 拟拆工单表）与 ② `Griller` 的对抗拷打轮次（每轮 3–5 题 + 源码实证 + 推荐选项）——外，所有子代理返回 Commander 的最终消息**严格不超过 15 行**（精简要点或紧凑表格）。
  - **详细产物外置指针**：`Scout`/`Researcher`、`Evaluator`、`QA Shard Inspector`、`Prototyper`、`Reviewer`、`Implementer`、`Merger`、`Fixer`、`Downstream Propagator` 的完整排查日志、评估报告、审查清单或 diff 分析一律落盘至 `~/.cache/go/<run-slug>/`（Windows 为 `%LOCALAPPDATA%\go\<run-slug>\`；跨回合持久化、零仓库污染）或 PR/Issue 评论，返回 Commander 的最终消息仅保留结构化回执与路径/URL 指针。
  - **固定 5 态回执枚举**：
    - `OK`：任务完成且验收通过；
    - `NEED_DECISION`：执行中遇未决边界/歧义，发起反向请示；
    - `HANDOFF`：命中内部 `subagent-relay` 事中接力阈值，已按规范落盘接力文件至 `~/.cache/go/<run-slug>/` 待换新槽位接力（仅限内部子代理接力，严禁与用户主动 `.agents/skills/handoff/SKILL.md` 混用）；
    - `SPEC_INVALIDATED`：一手代码实证推翻 Spec 核心前提或并行契约，触发计划级硬回退；
    - `BLOCKED`：命中外部硬阻断或安全红线。
  - **固定回执字段**：状态码（`OK | NEED_DECISION | HANDOFF | SPEC_INVALIDATED | BLOCKED`）、以**纯文本标识符**书写的 Commit/PR/Issue 指针（如 `owner/repo#2132`，严禁使用可能被平台链接改写器损坏为 `[invalid URL]` 的 Markdown 链接语法 `[#2132](...)`）、验证结果一句话、阻塞或需决策点（无则省略）、详细产物/交接落盘路径或纯文本 URL。向 GitHub 写入含反引号的 Markdown（PR/Issue 正文或评论）时，一律使用单引号 heredoc（`cat <<'EOF'`），防止反引号被 Shell 展开。视觉收口阶段涉及 `user-attachments` 媒体链接时，Commander 必须直接从磁盘 `visual-evidence.md` 文件或原始 `visual-attach` CLI stdout 读取裸 URL 作为唯一真源（严禁从子代理自然语言回执复制链接）。

## 2. 子 Agent 角色矩阵与反向请示协议

每个子 Agent **槽位首次启动及换新时**必须以**全新上下文窗口**启动，仅通过**指针**（目标 `SKILL.md` 路径、文件路径、Issue/PR URL、Commit SHA）传递上下文，绝不整段复制粘贴原文或在派单提示词中复述技能细则（同角色跨波次复用严格受第 3 节无报错老化上限、禁复用角色清单与强制接力线约束）。子 Agent 首步必须完整实读目标 `SKILL.md`：

- **规划/决策类技能（`wayfinder:map`、`to-spec`、`to-tickets`）**：面向人类的确认点统一重定向为向 Commander 发起**反向请示（Reverse Check-in）**。`Planner` 合并执行 `to-spec` + `to-tickets` 时采用**单次合批反向请示**（呈报测试接缝 + Spec 7 节骨架含 Grill/Prototype 产出的 `### 硬约束与不变量` 与 `### 已否决方案及原因` + 拟拆工单表含标题/标签/阻塞边/同边界合包理由），获批后再发布。
- **执行类技能（`implement-spec`、`tdd`、`code-review`、`qa-accept` 等）**：首步完整实读对应 `SKILL.md` 后自主执行，仅在遇未决边界或歧义时向主代理发起反向请示。

| 角色 | 职责边界 | 隔离方式 |
| :--- | :--- | :--- |
| **Scout / Researcher（侦察/调研）** | 读取仓库规范、问题路径、CI/拓扑或一手官方文档（按独立模块/维度/仓库并发派发 1–4 个），沉淀精简带引用的 Markdown 笔记 | 只读 / `~/.cache/go/<run-slug>/` 笔记 |
| **Griller（对抗拷打官）** | 首步自读 `grilling` / `grill-with-docs`，以严苛 Staff Engineer 视角每轮打包向 Commander 抛出 3–5 个最尖锐未决问题（严禁逐题单问），经 `send_message` 最多 2–3 轮收敛至 `GRILL_CONVERGED` 并产出《拷打裁决纪要》 | 只读全新上下文（严禁与 `Planner` 混用） |
| **Evaluator（独立评估官）** | **条件触发**（阶段 0→1 承接 `improve-codebase-architecture` 等开放式审计/优化候选清单的前置筛选，或结案前存在未决后续建议/ADR 冲突时拉起）：以独立视角评估候选与冲突 ADR 是否值得做/修订替代，输出三向裁决（直接采纳实施 / 驳回舍弃 / 仅真正大规模或颠覆核心定位者留给人类参考），杜绝发现者沉没成本偏见 | 只读全新上下文（与发现者 / `Planner` 严格隔离） |
| **QA Shard Inspector（QA 分片巡检员）** | 首步自读 `qa-accept`，在隔离 worktree/验证环境中执行 1 个 QA 批次（总计 3–5 批；无硬件冲突的静态/逻辑/无头/独立云端批次并发执行，仅争抢共享物理显卡/本机 Dagu 批次串行），回传结构化缺陷实证 | 独立 QA worktree / DAG |
| **Prototyper（原型/基准）** | 构建一次性 Spike 或性能基准对比多方案，输出量化结论 | 临时目录或 `prototype/<slug>` 分支 |
| **Planner（规划）** | 首步自读 `wayfinder` / `to-spec` / `to-tickets`，向 Commander 发起**单次合批反向请示**（测试接缝 + Spec 7 节骨架含 Grill/Prototype 产出的负向实现决策子节 + 拟拆工单表），获批后以单次聚合脚本完成建单（`gh-issue-ops.mjs create-issue` 写前预检、原生挂链、`verify-spec`）并同步 `GLOSSARY.md` 与 ADR | 与 `Griller` 严格隔离的全新上下文 + GitHub Issue 操作 |
| **Implementer（实现）** | 首步自读目标技能（`implement-spec`、`tdd`、`git-workflow`、`pr`），严格在无交集文件边界内完成 **1 张垂直切片工单**（或 1 张同边界合包工单 / A 档改动）；`git push` 前强制 `git fetch && git rebase` 至目标分支最新 tip。CI 失败日志拉取与根因诊断一律由当前子代理承担，仅向 Commander 回传精炼根因摘要；遇疑难或非确定性故障按指针自读 `diagnosing-bugs/SKILL.md`，若日志阅读饱和则按事中接力规则 3 落盘 `handoff` 换新再改写 | 独立 git worktree + 分支 |
| **Integrator / Ops（集成与运维）** | 代表 Commander 承担全部 git/PR/Issue/热机/拓扑批处理操作：批量 `gh-issue-ops.mjs` 状态流转与 A 档建单建分支、无冲突分支合拢、Draft/Ready PR 全生命周期、`devbox acquire/release` 热机租约管理、`git merge-tree` 冲突预判、`gh pr merge` + `MERGED` 二次核验 + 分支清理，以及 `discover-dependents.mjs` 与派前过滤 | 短生命周期全新上下文（单波/单门禁完成后即退） |
| **Merger（冲突合并）** | **按需触发（冲突消解）**：解决多分支合并冲突、协调合并顺序并保持集成分支与 Draft PR 干净（单波合并后即退） | 集成分支 worktree |
| **Verifier（远程验证）** | 在长持热机上统一执行编译、clippy/fmt（`devbox fmt-diff`）、`cargo metadata --locked` 与定向/全量远程测试（接收 Commander 透传的 `run_id` 与 `owner`，**严禁**中途 `devbox release`）；日志外置并回传 ≤ 15 行摘要 | 远程热机 / CI（同 PR 复用 ≤ 3 轮 `sync-exec`） |
| **Visual Verifier（视觉验收）** | 待 UI 代码彻底冻结后执行 L3.5/L4 实机截录与 6 项视觉 QA 门禁，通过 `gh --attach` 上传 WebP/MP4，将裸 `user-attachments` URL 写入 `visual-evidence.md` 并委派 `visual-boards` 更新画廊 | 独立云端桌面热机 / 采图 worktree |
| **Reviewer（独立审查）** | 首步自读 `code-review`，对集成分支 diff 执行独立审查与架构健康度门禁（中大型 PR 按维度并发派发 2–3 个只读 Reviewer，如架构/逻辑 vs 测试/门禁/UI 规范）；完整审查清单落盘并回传 ≤ 15 行回执 | 集成分支只读全新上下文 |
| **Fixer（集中修复）** | 一次性清零 Reviewer 提出的全部问题；推送前强制 `git fetch && git rebase`。CI 失败日志拉取与根因诊断一律由当前子代理承担，仅向 Commander 回传精炼根因摘要；遇疑难或非确定性故障按指针自读 `diagnosing-bugs/SKILL.md`，若日志阅读饱和则按事中接力规则 3 落盘 `handoff` 换新再改写 | 集成分支 worktree |
| **Intent Extractor / UX Critic / Feasibility Mapper / Parity QA（净室 UI 重构专员）** | 自读 `ui-refactor`，各自独立承担净室需求提炼、Playwright 交互评审、三态控件映射（含异步 `ui-gap` 留单）或实机保真 QA | 严格每阶段/每轮全新上下文（严禁复用） |
| **Skill Evolver（上游技能进化专员）** | 自读 `ui-skill-evolver`，接收 `≤ 10` 行经验包，按第一性原理更新上游真源/静态门禁并热同步当前活跃下游仓，仅回传 `≤ 5` 行回执 | 独立全新上下文（与主工作区彻底隔离） |
| **Downstream Propagator（下游传播）** | 负责 **1 个下游仓库** 的同步、破坏性适配、CI 验收与直合主分支（格式化修正统一执行 `devbox --run-id <ID> fmt-diff --workdir <repo>`，自动拉取并本地应用，勿手写 stdout 正则解析） | 严格 1 仓 1 全新上下文（严禁跨仓复用） |

## 3. 步数压缩、固定槽位池、跨技能槽位隔离与强制接力触发线

在保持每个子 Agent 有界上下文且 Commander 严格零亲自动手的前提下，**最大化每波安全并发度**。绝不允许为了省槽位而把可并行的工作压成串行或让 Commander 亲自下场干活；逼近单回合子代理软上限时，干净收口当前波次并走 `【自动续跑：...】` 换新回合继续满并发推进：

- **并行优先 + 子代理侧聚合脚本**：
  - 凡存在 ≥2 个独立的只读侦察/调研维度、文件无交集的 `Implementer`、多维 `Reviewer` 或同拓扑层 `Downstream Propagator`，必须**同回合并发全部派发**，并同回合并发 `conversations:read` 回收结果。
  - `Planner` 获批后批量建 Spec + N 张工单/挂链/切状态/`verify-spec`，以及 `Integrator / Ops` 整波合并 PR + 核验 `MERGED` + 关单，必须在其各自子代理内写成**单次聚合脚本（带 `set -e`）一步完成**，严禁串行调 `gh`，更严禁在 Commander 主上下文执行。所有 `gh-issue-ops.mjs` 状态流转（`In progress` / `In review` / `Done`）统一由 `Integrator / Ops` / `Planner` 负责，`Implementer` 仅专注代码与测试。
- **固定 4–5 槽位复用子代理池与跨技能槽位隔离**：
  - **跨技能槽位隔离铁律**：跨技能角色——尤其是 **`Griller` 与 `Planner`**——**严禁混用同一上下文槽位**。`Planner` 必须以全新上下文启动，防止前序对抗辩论上下文污染 Spec 与工单结构判断。
  - **默认短生命周期全新子代理与职责拆薄（杜绝百步上下文滚雪球）**：严禁把「改代码 + 多轮热机 `sync-exec` 编译/排错 + 冲突 rebase + PR 合并」全塞进同一个 100+ 步重型子代理。将**编码（`Implementer`）**、**热机验证（`Verifier`）**与**PR 变基/合并（`Merger`）**彻底拆开，默认 **1 张工单 / 1 轮验证 / 1 轮修复 = 1 个全新上下文**：
    - **默认 `send_message` 槽位复用规则**：以下三类场景默认通过 `send_message` 复用同角色既有槽位：(a) 同 PR 多轮 `Fixer` 修复，(b) 同 PR 多轮 `Verifier` 验证（≤ 3 轮 `sync-exec`），(c) 同仓库线性依赖切片（`[1/2] -> [2/2]`）；
    - `Implementer`：**1 张工单 = 1 个全新上下文**（完成本单代码/PR 即退休；同仓库线性依赖切片 `[1/2] -> [2/2]` 或对本人当前 PR 做轻量 `rebase`/补测时默认经 `send_message` 复用）；
    - `Verifier`（热机验证）：**同 PR 多轮默认经 `send_message` 复用，单个全新上下文硬上限 ≤ 3 轮 `sync-exec` 往返**；超限未收敛即落盘精简失败摘要至 `~/.cache/go/<run-slug>/` 并换新上下文接力；
    - `Fixer`：**同 PR 多轮审查/CI 修复与轻量 `rebase`/补测默认经 `send_message` 复用**（直至本 PR 合并或命中强制接力触发线后退休）；
    - `QA Shard Inspector`：连续完成 **≤ 2 个轻量 QA 分片批次**后退休（若单批触发深度排错或大日志则 `1/1` 即退）；
    - 每波常规并发槽位目标 **4–5 个**（如 `Worker-1..5`）——凡本波有 2–5 个独立任务，一律同回合并发全部派发，不人为拆成串行。
    - **单回合子代理数软预警（8–9 个子代理）与波次边界交棒（绝不因此压低并发）**：主代理持续计数本回合累计拉起的子代理总数；一旦达到 **8–9 个**——或上游合入后本回合已派发 **>= 7 个子代理**且仍有 **>= 2 个下游仓库**待级联——**严禁**借口省槽位把并行压成串行或让 Commander 亲自顶上干活，而是立刻干净收口当前波次、外置检查点并输出 `【自动续跑：<步骤指纹>】`，让下一波在新回合满并发执行（避开 10 个子代理硬上限）。仅允许原 `Implementer` / `Downstream Propagator` 通过 `send_message` 承接本人 PR 的审查/变基修复（全新槽位留给 `Griller`、`Planner`、`Reviewer` 及所有独立并行任务）。
    - **严禁跨任务/跨仓复用角色（每次全新上下文）**：`Scout`/`Researcher`、`Griller`、`Evaluator`、`Prototyper`、`Intent Extractor`、`UX Critic`、`Feasibility Mapper`、`Parity QA`、`Skill Evolver`、`Planner`、`Reviewer`、`Integrator / Ops`（单波/单门禁后即退）、`Merger`（单波合并后即退），以及 **`Downstream Propagator`（严格 1 仓 1 全新上下文，杜绝公私仓上下文串台与隐私泄露）**。
  - QA 分片控制在 **3–5 批**（无硬件冲突的静态/逻辑/无头/独立云端批次并发执行，仅争抢共享物理显卡/本机 Dagu 批次串行）；仅当多处微改动触及**重叠文件**、同一 `giant_file_locks` 或同一配置文件时合包为 1 张工单，严禁把同一 crate 内文件无交集的独立模块粗粒度合包成串行大单。
- **推送前强制 `rebase` 与主干漂移冲突回派**：
  - 每个实现/修复子代理在 `git push` 开 PR 前必须先执行 `git fetch && git rebase` 对齐目标分支最新 tip，从源头消除大部分合并漂移冲突。
  - 合并期间若 `main` 仍漂移导致后续 PR 冲突，主代理必须直接向对应修复/实现槽位发送 `send_message` 回溯消息执行变基、复验与推送；**严禁主代理在主上下文里拉代码手解冲突**。
- **事前切分铁律**：单次子 Agent 派单 = 1 个原子阶段，或 1 个 QA 分片批次，或 1 张切片/同边界合包工单，或 1 个下游仓库。严禁把「调研 + 编码 + 审查 + 下游同步」塞进同一个连续提示词。
- **事中强制接力触发条件**（命中任意一条立即停手、落盘交接文件、退休当前槽位并拉起全新继任者）：
  1. **重试封顶**：同一个构建/测试/CI 报错连续修复达 **2 轮**仍未收敛；
  2. **任务膨胀**：做到一半发现需要额外前置重构或改动面明显超出单窗口预算；
  3. **阶段切换 / 日志饱和**：子 Agent 已阅读大量源码或失败日志，即将从“深度排查”转入“大规模改写”。
- **工具经济性与编辑前预检（低 Token 高速执行）**：
  - **编辑前查准签名 + 本地零编译秒检前置**：新增测试或跨 crate 改动前，先做 1 次精准 `grep` 核对枚举/结构体/方法签名；提交热机编译前，纯编码 Worker 必须在本地跑完所有零编译秒级门禁（如 `dep-guard.py`、行数棘轮、静态脚本检查），0.5 秒内前置拦截。
  - **远程复合命令、日志重定向与 `rustfmt` 一次回传**：把远程 clippy + 定向 nextest + smoke 合并为单条复合 `sync-exec` 命令；冗长日志重定向至远端 `/tmp/*.log`，stdout 仅回传失败摘要（配合 `--tail 80` 与 `cargo clippy --message-format=short`）。严禁 Agent 肉眼手改空格多轮重跑 `rustfmt`——**Verifier `rustfmt` 失败规则**：格式化修正统一执行 `devbox --run-id <ID> fmt-diff --workdir <repo>`（自动拉取并本地应用，勿手写 stdout 正则解析，严禁肉眼手改空格）。
  - **本地单一真值改码与 REST API 省配额**：严禁通过 `devbox exec` 注入 `python3 -c` / `sed` 在热机侧原地改仓库源码（易转义出错、造成本地/热机漂移，在 `github-relay` 降级通道下会成倍消耗 GitHub REST API 限额）；所有持久化改码必须在本地批量完成后走单次复合 `devbox sync-exec` 验证。
  - **严禁 LLM 亲自轮询编译**：严禁后台启动远程编译后再由模型发起多轮 `sleep` + 查日志回合；所有编译等待与心跳保活一律在客户端同步完成（如 `devbox sync-exec`），做到等待零模型回合、零额外 Token。
  - **写测分离（并发多子代理严禁各自跑测试）**：多子代理并发写码期间，`Implementer` **严禁**各自申请热机或跑编译/测试（只写业务与测试代码，并在本地跑 `rg` 符号核验与零编译静态脚本检查）；全部切片合拢到集成分支后，再由主代理统一派专职 `Verifier` 集中编译测试，测出问题即进入 `Verifier → Fixer → Verifier`（经 `send_message` 复用槽位）闭环循环直至全绿。（仅单切片 A 档允许在合前跑最小定向增量检查 + 单次终检。）
  - **单测优先下沉至 L1/L2 子 crate**：增量实现阶段优先将单测下沉至 L1/L2 子 crate（`cargo nextest run -p <子crate>`），保持编译链接轻快，避开巨型根 crate 链接超时。
  - **子模块指针升级必跑宿主全量 lib 回归**：凡 PR 升级 git submodule 指针，`FinalVerify` 必跑宿主全量 `--lib` 回归测试（如 `cargo nextest run --lib`），拦截跨边界破坏。
  - **先 Review 后终检（严禁抢跑 FinalVerify）**：先由 2–7 分钟的只读 `Reviewer` 出结论、`Fixer` 一次性修完并 `rebase` 后，再启动唯一一次 `FinalVerify`，杜绝审查打回导致重型编译作废。
  - **经 `Integrator / Ops` 全程长持热机租约（严禁测一次释放一次）**：进入集成 PR 统一测试阶段前，Commander 委派 **`Integrator / Ops`** 执行一次 `devbox acquire --owner <run-owner> ...` 拿下热机，将 `run_id` 与 `owner` 记入状态面板并透传给 `Verifier`。**`Verifier` 在整个 `Verify ↔ Fix` 多轮循环期间严禁中途调用 `devbox release`**，确保同一台热机与温热 `target/` 缓存一直握在手里不被抢走；仅在终验全绿收尾、波次边界 `【自动续跑】` 交棒或用户主动 `handoff` 时，再委派 **`Integrator / Ops`** 统一 `devbox release` 归还（跨回合续跑通过 `devbox acquire --prefer-run-id <ID>` 优先抢回原机）。
  - **`gh pr ready` 后 Check-Run 创建竞态防护**：在启用 GitHub Actions 的仓库执行 `gh pr ready` 后，先用 `gh run list --branch <branch>`（或预留 15 秒初始探测窗口）再判定 `no checks reported`，避免因 check-run 创建延迟而误判无检查（GitHub Actions 已禁用的私有仓直接跳过）。
  - **含子模块工作树安全清理**：清理临时工作树一律使用 `git worktree remove --force <path> || (rm -rf <path> && git worktree prune)`，避免工作树内存在已初始化子模块时移除失败。
  - **冲突变基后走极速复验通道直合**：因 `main` 漂移触发的纯变基同步，只跑 `cargo check --lib --bins` + 本 Spec 专属回归测试，推完立刻 `gh pr merge`，把二次撞车窗口压到最低。
  - **静态门禁与重型 `--test integration` 严格分离执行**：终检必须将零编译/轻量静态门禁（`fmt` / `gate-check` / Python 门禁）与重型 `--test integration` 分开独立执行；常规路径优先 `--lib` + 精确单测，仅改动触及集成测试覆盖面时才编译运行 `--test integration`，杜绝复合命令 600s 超时连带跳过静态门禁。
  - **高并发主干 `git merge-tree` 毫秒级冲突预判闭环**：触发终检或执行合并前，先运行 `git fetch origin <base> && git merge-tree --write-tree origin/<base> HEAD` 并检查输出是否包含 `CONFLICT`（**严禁**把任意非零退出码直接误判为合并冲突）做毫秒级冲突预判；若输出含 `CONFLICT`，先变基对齐再跑唯一一次极速复验并立即合并，避免白跑重型终检。
  - **纯指针派单**：只传 Issue 号、文件路径与行号范围，严禁在子代理提示词里内联整篇 Spec 或大段源码。
- **计划级硬伤硬回退（`SPEC_INVALIDATED`）与波次挂起流程**：
  1. 当一手代码实证推翻 Spec 核心前提、外部 API/类型不变量或并行工单文件/接口边界（二分边界见 `references/decision-and-evidence.md` 第 4 节）时，`Implementer` 必须立即停手（严禁就地魔改或静默绕过 Spec），将代码实证与失效前提落盘 `~/.cache/go/<run-slug>/`，并回传 `≤ 15` 行 `SPEC_INVALIDATED` 精炼回执。
  2. Commander 复核属实后**挂起本波新派单**：同波无冲突的独立在途槽位可等收口，受失效契约污染的在途槽位立即停止合并。
  3. Commander 退回阶段 1：视严重度派发全新 `Griller`（方向重裁）+ 全新 `Planner` **原地修订** Spec（同步更新 `## 实现决策` 及其 `### 已否决方案及原因`）与受影响工单。
  4. **工单与 `verify-spec` 一致性纪律（不改 `gh-issue-ops.mjs`）**：受影响的未完工子单优先**原地改写**标题/正文/阻塞边以维持分母 `N` 不变；确需新增子单时，由 `Planner` 在单次聚合脚本中批量重编号所有挂链子单的 `[i/N]`（满足 `N == subIssues.length`），对彻底作废的子单标记 `Done`、注明“已被修订替代”并保留 `--assignee @me`；最后重跑 `gh-issue-ops.mjs verify-spec` 验绿。
  5. **集成分支清理责任**：恢复阶段 2 前，对集成分支上已被失效前提污染的提交显式 `revert` 或重建干净集成分支，受影响 worktree 按新契约重建或 rebase。

## 4. 外置检查点字段清单（波次边界续跑）

软预算触发线、零活跃子代理边界、末行二态哨兵（`【自动续跑：<步骤指纹>】` / `【自动托管完成】`）及看门狗契约见 `go/SKILL.md`。外置检查点写入主 Spec Issue 评论或 `~/.cache/go/<run-slug>/checkpoint.md`，必须包含以下字段：
- 主 Spec 编号、已合并 PR 与已关工单列表
- 下一波待派工单及阻塞关系
- `spec_invalidated_count: <0|1|2>`（随 `【自动续跑：...】` 跨回合持久化，强制落实 2 次防抖动上限）
- 仅记录尚需对本 PR 做轻量变基/补测或在额度内的 `QA Shard Inspector` 槽位 ID（例如 `Worker-1 (QA Shard, 1/2)`；已退休的单工单槽位及禁复用角色严禁列为可复用）
- 恢复后首步精确动作

## 5. 标准化内部子代理接力载体（`subagent-relay`，零仓库污染）

> **严格边界**：本节**仅适用于** Commander ↔ 内部子代理之间的有界上下文接力（`subagent-relay`）。每当**用户主动要求跨会话交接**（如“交接 / 开始交接 / handoff / 让下一个 agent 接手”）时，**严禁**走本地 `~/.cache/go/` 落盘——必须立即中断并执行 `.agents/skills/handoff/SKILL.md`（PR 优先 + PR/Issue 评论 + 3–5 行接棒提示词），且完成后**禁止**输出 `【自动续跑：...】`。

需要跨子代理消费的内部 `subagent-relay` 接力笔记、审查清单与调研报告，优先写入共享持久化、仓库工作区外的统一临时目录（如 `~/workspace/.agent-tmp/<spec>/` 或 `~/.cache/go/<run-slug>/`；Windows 为 `%LOCALAPPDATA%\go\<run-slug>\`，零仓库污染），或直接作为 Draft PR / Issue 评论发布并传递 URL，确保独立容器/沙箱内的继任者稳定可读（避免独立容器 `/tmp/*.md` 跨沙箱断链），并严格脱敏（零 Token/密钥）：

```markdown
# Subagent Relay: <任务 / 工单 / 仓库名>

## 状态指针
- 仓库与分支：`<org/repo>` @ `<branch>`（HEAD `<sha>`）
- Issue / PR：`<URL>`
- 关联 Spec / 笔记：`<文件路径或 URL>`

## 已验证事实（继任者无需重复排查）
- <精炼事实 + 文件/URL 指针>

## 已完成项
- <具体已完成步骤 / Commit>

## 已排除的死胡同
- <失败方案 + 精确报错原因，防止继任者重踩>

## 剩余精确清单（交由下一棒）
- [ ] <具体待办步骤>

## 建议下一棒调用的技能
- `<skill-1>`、`<skill-2>`
```

主指挥官仅将**该交接文件路径**、目标 `SKILL.md` 路径与简明目标交给新拉起的继任子 Agent。