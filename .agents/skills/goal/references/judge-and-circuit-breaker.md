<!-- PENGJ_TEMPLATE_START -->
# 分级独立裁判、适应度评估与熔断细则

## 1. 分级验收（把每一分 Token 花在刀刃上）

凡确定性脚本能证伪/证实的指标，绝不额外花 LLM 裁判 Token：

| 适应度指标类型 | 裁判机制 | Token 成本 |
| :--- | :--- | :--- |
| **机械 / 量化指标**（单测全绿、Lint 零告警、基准耗时 `<=` 目标、覆盖率 `>=` 目标） | 直接在最新 `main` 跑确定性验证脚本/CI；退出码 + 结构化 JSON 即终裁 | **0 额外 LLM Token** |
| **主观 / 体验 / 架构权衡**（UI 视觉打磨、交互手感、Parity QA、模块深化质量） | 拉起全新上下文 **`Independent Judge`**（`--weight small`），仅投喂 Goal 契约 + 实测数据/截图 + 精简 diff 摘要 | 极低有界 Token |

## 2. 独立裁判隔离铁律

确需启用 LLM `Independent Judge` 时：
1. **严格全新上下文**：严禁复用任何 `Track Commander`、`Discovery Scout` 或 `Racer` 会话充当裁判。
2. **只看一手证据**：只给 Goal Issue 适应度表、上轮基线数据、最新 `main` 实测输出或截图 URL，屏蔽施工过程中的辩解与聊天记录。
3. **反作弊核查（防 Goodhart 刷分）**：一旦发现通过删减测试、放宽 lint、硬编码特例或破坏不可变红线来换取指标达标，一律直接判 `REGRESS`。

## 3. 四态唯一裁决契约

每轮 Step 3 必须且只能产出以下 4 种裁决之一：

- **`CONVERGED`（达标收敛）**：适应度表全部目标均有实证达标且零红线违规 → 输出面向人、说人话的终局总结，清理 Watchdog 并注销 Parent，收工。
- **`PROGRESS`（有效推进）**：至少一项核心指标实质逼近目标且无红线倒退 → 追加轮次账本，命中进化信号则异步甩出 `skill-evolver`，自动进入下一轮。
- **`REGRESS`（指标倒退）**：核心指标变差或破坏红线 → 跳过广度发现，下一轮直接单点派发 P0 修复/回滚轨道。
- **`STALLED`（停滞空转）**：指标无实质提升（如无意义重构、反复撞墙）→ `stalled_rounds += 1`。

## 4. 硬熔断红线（杜绝失控烧 Token）

命中以下任一条件时，**立即停止自动循环**，为 Goal Issue 贴 `ready-for-human` 标签并向人类输出精炼阻塞报告：
1. **连续停滞**：`stalled_rounds >= max_stalled_rounds`（默认 `2` 轮）。
2. **轮次预算耗尽**：`current_round >= max_rounds`（默认 `10` 轮）。
3. **连续倒退**：同一红线或核心指标连续 `2` 轮判 `REGRESS`。
4. **外部硬阻塞**：缺凭据/权限、外部服务不可用，或遇到超出 Goal Contract 授权的颠覆性产品定位抉择。
<!-- PENGJ_TEMPLATE_END -->