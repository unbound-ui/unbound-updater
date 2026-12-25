<!-- PENGJ_TEMPLATE_START -->
# Goal 契约与轮次账本模板

每个活跃 `/goal` 的唯一事实源均存放在 **GitHub 置顶 Goal Issue**（绑定同名 **Milestone**），让跨账号 `Remote Worker` 沙盒与热交接后的新 L0 会话零 Git 冲突地共享全部状态。

## 1. Goal Issue 正文模板

```markdown
# [GOAL] <简短北极星标题>

## 1. 北极星终态（Outcome）
<描述达成后的可观测状态，不写死具体实现步骤。>

## 2. 客观适应度函数（Fitness Function）
| 指标 | 基线 | 目标 | 校验命令 / 一手证据 | 裁判模式 |
| :--- | :--- | :--- | :--- | :--- |
| 示例：单测与集成测试 | 12 个失败 | 0 失败 | `just ci`（退出码 0） | `script` |
| 示例：渲染帧耗时 p95 | 24.5 ms | <= 16.0 ms | `just bench-frame --json` | `script` |
| 示例：UI 视觉与可用性 QA | 3 个 S1 缺陷 | 0 个 S0/S1 | `/qa-accept` 截图 + 裁判 | `llm_judge` |

## 3. 不可变红线与禁止范围（Invariants & Out-of-Scope）
- **绝不能破坏**：<公开 API、持久化数据迁移、既有绿灯测试等>
- **禁止擅动范围**：<未经人类批准不得触碰的产品定位或模块>

## 4. 算力与并发预算护栏
- `milestone`: `<M-goal-slug>`
- `max_rounds`: `10`
- `max_parallel_tracks`: `auto`（严格受限于 `min(账号池可用槽位, 文件无交集的独立前沿轨道数)`）
- `allow_racing`: `false`（或 `gated` — 仅不可逆架构/预期差距 ≥ 30% 时最多 2 路轻量 Spike）
- `max_stalled_rounds`: `2`
- `merge_policy`: `direct_if_disjoint`（无交集轨道各自直合 `main`；跨轨耦合走 1 个专职 `Consolidator`）
- `overnight_poll`: `disabled`（或 `enabled`，挂载 `bus poll` 零 Token 守候）

## 5. 熔断与升级条件（停机并贴 `ready-for-human`）
- 连续 2 轮 `STALLED` 或无法自愈的 `REGRESS`。
- 需要人类拍板的颠覆性产品定位或外部密钥/账号权限变更。
```

## 2. 轮次账本评论模板（每轮 Step 3 追加）

```markdown
### Round N — `<CONVERGED | PROGRESS | REGRESS | STALLED>`
- **本轮并发轨道**：`K` 条（`track-a` PR #101 MERGED；`track-b` PR #102 MERGED）
- **适应度指标变化**：
  - `tests`：12 失败 -> 0 失败
  - `frame_time_p95`：24.5 ms -> 18.2 ms
- **裁判一手证据**：`<CI 运行链接 / 基准 JSON 摘要 / 视觉证据链接>`
- **技能进化信号**：`NONE`（或 `已通过 bus relay 甩出 skill-evolver` + 一句话原因）
- **下一步动作**：`<进入 Round N+1 | 执行 bus parent handoff 热交接 | 熔断标 ready-for-human | 达标收工>`
```
<!-- PENGJ_TEMPLATE_END -->