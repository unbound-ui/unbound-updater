---
name: why
description: >-
  结合 git 提交历史、PR 讨论与 ADR 回答“为什么 X 要这样设计”或“当初为什么选了 Y”。引用一手记录、显式区分推断与事实，并标出记录未覆盖的空白。查现状实现请用 /how。
disable-model-invocation: true
metadata:
  credits:
    skill: why
    author: Lauren Tan (@poteto)
    source: "https://github.com/cursor/plugins/blob/main/pstack/skills/why/SKILL.md"
---

# 设计考古（Why）

从历史记录中找答案，而不仅仅是看当前代码脑补：

1. 查阅引入目标代码及后续演进的 git 提交（`git log -S` / `git log -L` / `git blame`）、PR 讨论、Issue 以及 `docs/adr/` 中的架构决策记录。
2. 直接引用作者留下的原始记录（commit SHA、PR/Issue 编号、ADR 路径）。
3. 将你自己的合理推测显式标注为**推断**，严禁与史实混为一谈。
4. 明确说明现有记录**没有回答**的部分，不要编造背景故事。