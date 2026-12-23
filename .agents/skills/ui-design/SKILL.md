---
name: ui-design
description: >-
  分层渐进式 UI 设计规范（真源合并自 refactoring-ui 通用原则、fluent-control-design 与 win11-settings-design）：涵盖 L0 通用视觉与排版原则、L1 Fluent 2 / WinUI 3 控件风格规律与 L2 Windows 11 设置页像素级契约（含 17px / 45px 右侧双基线）。当涉及界面设计、布局优化、Fluent 风格规律或设置页布局契约时强制加载命中层；严禁整包通读。`unbound-ui` 框架专属设计规范已拆出至可选 `unbound-ui` 模板层的 `unbound-ui-design` 技能。
  Triggers: /ui-design, ui-design, UI 设计, 界面设计, 视觉规范, 排版间距, 设置页规范.
---

# ui-design — 分层渐进式 UI 设计技能

本技能是通用 UI 设计规范合并收敛后的单一真源，采用 **L0 → L1 → L2 严格分层架构**，按任务需要按需读取，杜绝跨层污染与上下文膨胀。`unbound-ui` 框架专属内容已迁出至独立可选模板层 `unbound-ui`（技能 `unbound-ui-design`）。

## 分层架构与边界铁律

| 层级 | 目录 | 职责与边界 | 禁止混入 |
| :--- | :--- | :--- | :--- |
| **L0** | `references/L0-fundamentals/` | 完全解耦的通用 UI 设计原则（从零开始、层级、间距、排版、色彩、深度、图像、收尾、审计量表、反模式） | **严禁**出现 Fluent、WinUI 3、`unbound-ui` 词汇，**严禁**依赖任何脚本、资产模板或 Tailwind 映射 |
| **L1** | `references/L1-fluent-style/` | 风格化、框架无关的 Fluent 2 / WinUI 3 控件视觉规律、材质阶梯、24 态不变量与校准基准 | **不绑死**具体 Rust API 或某业务仓内部类型（`unbound-ui` 代码级选型见可选 `unbound-ui-design` 技能） |
| **L2** | `references/L2-scenarios/` | 场景特化的 Windows 11 设置页像素级契约（含 `#2264` / `a23fe2a4` 恢复的普通卡 `17px` / 折叠卡与展开子行 `45px` 右侧双基线） | 仅用于设置页/设置卡片/偏好设置弹窗场景，普通工作台严禁盲套 |

## 强制按需加载铁律

1. **按任务路由，只读命中层**：凡改动触及 UI 布局、控件、样式或视觉验收时，动工前必须对照下表加载「必读层」并在自检中核对，**未命中的层与分片严禁加载**。
2. **禁止跨层越界**：通用网页/视觉评审不得加载 L1–L2；非设置页任务不得加载 L2；`unbound-ui` 项目在启用 `unbound-ui` 模板层后改读 `unbound-ui-design` 技能。
3. **正交协作与自我迭代入口**：
   - **成体系 UI 重构 / 原型保真**：调用 **`ui-refactor`**（净室多 Agent 重构、Playwright 交互评审、三态控件映射门禁与实机对比 QA）。
   - **规则沉淀与自我迭代**：**严禁就地修改下游仓 `.agents/skills/ui-design/`**；凡用户提出 UI 批评或评审/QA 复现共性缺陷，派发独立全新上下文子代理执行 **`ui-skill-evolver`** 按第一性原理更新上游真源并热同步回当前工作区。

## 任务 → 必读层 / 跳过层 硬路由表

| 任务场景 | 必读层 / 入口文件 | 跳过层（严禁加载） |
| :--- | :--- | :--- |
| 通用 UI 视觉评审、排版/配色/留白/层级优化、反模式排查（框架无关） | **L0**：`references/L0-fundamentals/` 下对应主题分片（评审优先读 `13-audit-rubric.md`、`14-antipatterns.md`） | L1, L2 |
| 理解或校验 Fluent 2 / WinUI 3 控件视觉规律、圆角描边阶梯、双主题亮度方向 | **L1**：`references/L1-fluent-style/fluent-control-design.md`（需要精确 Token/对照表时再读 `REFERENCE.md`） | L0（按需）, L2 |
| 设计、修改或审查 Windows 11 风格设置页、设置卡、折叠展开体、`17px / 45px` 右侧双基线 | **L2**：`references/L2-scenarios/win11-settings-design.md`（按需读 `references/*.md` 子分片） | L0, L1（仅在查控件通用规律时补读） |
| 在 `unbound-ui` 项目中选控件、规划三档密度、浮层、通知/进度反馈或 Badge 去噪 | 改读可选 `unbound-ui` 模板层注入的 **`unbound-ui-design`** 技能（`unbound-ui-design-guide.md` 及 `references/*.md`） | 未启用 `unbound-ui` 层时忽略 |

## 各层文件索引

- **L0 (`references/L0-fundamentals/`)**：`01-starting-from-scratch.md`、`02-hierarchy.md`、`03-layout-spacing.md`、`04-typography.md`、`05-color.md`、`06-depth.md`、`07-images.md`、`08-finishing-touches.md`、`13-audit-rubric.md`、`14-antipatterns.md`
- **L1 (`references/L1-fluent-style/`)**：`fluent-control-design.md`、`REFERENCE.md`
- **L2 (`references/L2-scenarios/`)**：`win11-settings-design.md`、`references/layout-metrics.md`、`references/interaction-states.md`、`references/component-patterns.md`、`references/iconography.md`、`references/page-archetypes.md`