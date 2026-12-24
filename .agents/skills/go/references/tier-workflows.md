# 分档工作流与视觉交付细则（Go 参考文档）

## 1. C 档：Wayfinder 全自动不停步接力协议

进入 **C 档**（迷雾/大型架构变更）时，`go` 显式覆写 `wayfinder` 的全部 **4 处停步点**（“只做规划不直接施工”、“制图后停下”、“每次会话绝不解决超过一张工单”、“`grilling`/`prototype` HITL 停步”）：

1. 派发全新上下文 **Planner 子代理**（只传 `wayfinder/SKILL.md` 路径与上下文指针；Planner 首步自读技能并向 Commander 发起反向请示确认后再发布）绘制 `wayfinder:map`（跨阶段项目顺手用 `gh-issue-ops.mjs ensure-milestone` 创建并挂载阶段 Milestone，如 `M0: 架构定调`）与首批子工单，发布后**不停步**，立即基于 `gh-issue-ops.mjs frontier --map <map>`（或 `--milestone "<标题>"`）进入持续前沿循环直至 `Not yet specified` 全部毕业且所有子工单关闭：
   - **`wayfinder:research`** → 并发 **调研子 Agent（Researcher）**（按模块打包为 2–3 个研究包），将带引用结论沉淀至一次性 `research/<name>` 笔记/分支；
   - **`wayfinder:prototype`** → **原型子 Agent（Prototyper）** 构建一次性 Spike / Benchmark（重型编译与基准按 `verify-routing` 路由至 Dagu 或远程 CI）并记录量化证据；
   - **`wayfinder:grilling`** → 触发**对抗式双代理 Grill（`Griller Subagent ↔ Commander`）**（严禁在同一上下文内自问自答）；
   - **`wayfinder:task`** → **AFK 任务子 Agent** 独立完成前置解锁动作并记录产出事实（仅命中硬熔断时暂停上报）。
2. 每完成一张工单即发布解决评论、关闭工单、向 `Decisions so far` 追加指针、毕业新清晰的迷雾，并立刻派发下一波前沿工单。
3. 迷雾清零且全部决策工单关闭后，调用 `gh-issue-ops.mjs close-milestone` 收口阶段 Milestone，随即无缝派发全新 **Planner** 进入 `to-spec` + `to-tickets`（多波次并行施工时按波次挂载 `M1: Wave 1` 等 Milestone）→ `implement-spec` 并发实现与强制直合。

## 2. Q 档：串行分片 QA 巡检、唯一草稿 Spec 归集与合后终验

进入 **Q 档**（`/go /qa-accept` 或 `/qa-accept --auto`）时：

1. 严格执行 `qa-accept` 的 5 段式编排骨架与物理显卡实机零破坏安全红线（隔离 worktree、共享 `CARGO_TARGET_DIR` + `bque` 排队、Windows 共享 target 禁 `sccache`、物理显卡实机 GPU 与云端桌面热机 Lavapipe 自动切换）。
2. 将验收范围切分为 **3–5 个批次**派发给有界 **QA 分片子 Agent**，主上下文保持极薄：**无硬件争抢的批次（静态/逻辑/无头或独立云端热机）同回合并发执行**，仅争抢同一台物理显卡或本机 Dagu 节点的重型批次串行排队。
3. **唯一草稿 Spec 原地归集（禁零散裸 Issue，委派 `Integrator / Ops` / `Planner` 执行）**：首次发现缺陷时委派 `Integrator / Ops`（或 `Planner`）建立**唯一 1 份 `Backlog` 草稿 `spec` Issue**（`gh-issue-ops.mjs create-issue --draft`，`spec(<scope>): ...`），后续每批发现的缺陷与日志/截图证据原地追加至该草稿 `spec`（归集期用 `verify-issue --draft` 校验）——严禁在 Commander 主上下文直接调 `gh`。
4. 全部批次巡检完成后，对归集完成的草稿 `spec` 执行**对抗式双代理 Grill**，锁死根因聚类、无冲突文件边界与验收门禁，随后派发全新 **Planner**（严禁复用 `Griller` 槽位）经单次合批反向请示完成 `to-spec` 定稿与 `to-tickets` 拆单（不带 `--draft` 通过 `verify-spec`）。
5. **合后终验与水位线推进**：全部修复 PR 合并进默认分支后，执行合后终验（优先通过 `send_message` 复用已完成槽位以节约会话额度），清理临时 worktree/DAG，确认 100% 绿灯后再推进 QA 水位线。

## 3. 视觉交付门禁、媒体压缩参数与父 `spec` 视觉收口

1. **PR 视觉交付证据（`ui_paths`）**：凡改动命中 `.github/visual-manifest.toml` `ui_paths` 的 PR，创建初始 PR 正文时即附上原生 GitHub `user-attachments` 媒体链接（纯无视觉变化重构可显式声明 `[skip-visual: <理由>]`），并在合前确认 `gate.yml` 视觉门禁绿灯：
   - **上传方式**：统一使用 `gh >= v2.107.0 --attach`（原生 `user-attachments` 链接）。
   - **静图参数**：省流量 WebP（`q=82–85`，目标 `< 300 KB`，硬上限 `1 MiB`）；PR 诊断图仅在明确要求无损像素级比对时可特例附 PNG。
   - **视频参数**：高压缩 H.264 MP4（`libx264` + `yuv420p` + `CRF 28` + `15–20fps` + `+faststart`，`<= 20s`，目标 `< 1.5 MiB`，硬上限 `4 MiB`），裸链接独占一行。
2. **父 `spec` 关单前强制视觉收口与 `visual-boards` 画廊委派（涉及 UI 时）**：涉及 UI/视觉改动合入默认分支或父 `spec` 关单前，必须发布 1 条 4 段式**《视觉收口简报》**评论：
   - **① 核心效果演示**：1 句话 + 符合上述压缩参数的端到端 MP4 或 WebP 裸链接。
   - **② 观测盲区 / 待物理显卡实机（L4 硬件实机）验证清单**：无物理显卡依赖项时明确写“无”。
   - **③ 已知残余 S2/S3 瑕疵**。
   - **④ 下一步规划候选**（2–3 项）。
   - 若仓库启用了 `visual-delivery` / `visual-boards`，**统一委派 `visual-boards` 原地更新常驻视觉画廊**（经 `sync-visual-board.mjs --qa-checked` 全展开纯展示、零工程元信息噪声）。严禁再手写 `<details>` 折叠面板刷新总览 Issue。