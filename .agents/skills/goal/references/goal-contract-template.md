<!-- PENGJ_TEMPLATE_START -->
# 北极星宪法、活战争迷雾与波次账本模板

每个活跃 `/goal` 的唯一事实源均存放在 **GitHub 置顶 Goal Issue**（按子目标挂载各自的 Milestone 与 `wayfinder:map`），让跨账号 `Remote Worker` 沙盒与热交接后的新 L0 会话零 Git 冲突地共享全部状态。

Goal Issue 严格区分**不可变意志（第 1–2 节，作为后续所有“代理人类”的最高宪法）**与**动态螺旋态（第 3–6 节，随每轮落地后的新视野持续生长与剪枝）**。

## 1. Goal Issue 正文模板

```markdown
# [GOAL] <简短北极星标题>

## 1. 北极星大方向（North Star — 保持恒定）
<从用户原始多段文字中提炼的高层终态方向。描述达成后系统能做什么，不写死具体实现步骤，也不在第一天臆测全生命周期静态路线图。>

## 2. 品味、设计哲学与不可变红线（代理人类宪法）
- **核心品味与架构原则**：<如数据驱动、零兼容层、显式优于隐式>
- **绝不能破坏**：<公开 API、持久化数据迁移、既有绿灯测试、目标平台>
- **硬边界**：<未经真人批准不得擅动的颠覆性产品定位或外部密钥/账号权限变更>

## 3. 活跃子目标与动态适应度（滚动视野）
| 子目标 | Milestone / 地图 | 阶段 | 校验命令 / 一手证据 | 裁判模式 |
| :--- | :--- | :--- | :--- | :--- |
| 示例：核心 ECS 与帧循环 | `M1-ecs-loop` (#12) | `executing` | `just ci` + 帧稳态基准 | `script` |
| 示例：资产管线与热重载 | `M2-assets` (#19) | `wayfinding` | ADR + Spec + 垂直切片演示 | `llm_judge` |

## 4. 活战争迷雾 / 新浮现问题池（Living Fog of War）
<!-- 由 Horizon Explorer、Wayfinder Lead 与 /go 施工回执持续回流。
     这里不是死板待办清单，每一轮都会站在最新 `main` 上重新评估、毕业或废弃。 -->
- `[初始种子]` 物理引擎与碰撞检测同 ECS 的集成边界
- `[Epoch 2 浮现]` 场景高频重载下的 GPU 资源生命周期泄漏
- `[Epoch 3 浮现]` 编辑器 Gizmo 与调试覆盖层架构

## 5. 范围之外（已剪枝方向 — Out of Scope）
<!-- 由 Horizon Explorer / Wayfinder Lead 主动剪枝以防方向爆炸，留一行理由防止后续轮次重复发现。 -->
- 联机网络同步：超出当前单机游戏引擎北极星范围。

## 6. 算力与熔断护栏
- `max_epochs`: `unlimited`（长期北极星目标不设短促固定轮次上限，依赖连续停滞/倒退熔断兜底；如需限轮可填整数）
- `max_parallel_tracks`: `auto`（施工轨上限 `min(账号池可用槽位, 文件无交集前沿轨道数)`，空闲槽位自动投入 Track A 探索）
- `allow_racing`: `gated`（仅不可逆架构或预期差距 `≥ 30%` 时最多 2 路轻量 Spike）
- `max_stalled_rounds`: `2`
- `merge_policy`: `direct_if_disjoint`（无交集轨道各自直合 `main`；跨轨耦合走 1 个专职 `Consolidator`）
- `overnight_poll`: `disabled`（或 `enabled`，挂载 `bus poll` 零 Token 守候）
```

## 2. 波次账本评论模板（每轮 Step 4 追加）

```markdown
### Epoch N — `<CONVERGED | EPOCH_ADVANCED | PROGRESS | REGRESS | STALLED>`
- **探索与细化轨（Track A）**：`<新发现的小方向 / 已收敛的 Wayfinder 地图 / 落盘的 ADR 与 Spec>`
- **并发施工轨（Track B）**：`K` 条（`track-a` PR #101 MERGED；`track-b` PR #102 MERGED）
- **适应度与能力增量**：
  - `tests`：100% 绿灯（`just ci`）
  - `new_capability`：<本轮已在 `main` 上生效的可观测能力>
- **回流活战争迷雾的新信号**：
  - <本轮探索或施工中新暴露的模块缺口、瓶颈或架构问题>
- **独立审计一手证据**：`<CI 运行链接 / 基准 JSON 摘要 / North Star Auditor 结论>`
- **技能进化信号**：`NONE`（或 `已通过 bus relay 甩出 skill-evolver` + 一句话原因）
- **下一步动作**：`<进入 Epoch N+1 重新眺望 | 继续 Track B | 执行 bus parent handoff 热交接 | 熔断标 ready-for-human | 达标收工>`
```
<!-- PENGJ_TEMPLATE_END -->