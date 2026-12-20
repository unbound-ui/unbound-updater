---
name: handoff
description: >-
  可自动触发的 PR 优先会话交接工作流：每当用户说“交接”、“handoff”、“让下一个 agent 接手”或希望移交当前进度时自动激活。按序停止子代理并归还热机、将未落盘改动提交推送至 Draft PR、把结构化交接文档以评论发布到 PR 或主 Issue，并输出可直接复制的 3–5 行超短接棒提示词。
argument-hint: "What will the next session focus on?"
---

# PR 优先会话交接工作流

当需要向下一任 Agent 交接当前进度时，严格按以下 4 步执行，确保零上下文丢失、零孤儿改动、零热机泄露：

1. **停止子代理并归还热机**：
   - 立即停止派发新子代理，记录/收束全部活跃子代理状态。
   - 立即归还已租用的远程热机（`devbox --run-id <ID> release --owner <owner>`），避免租约泄露。

2. **提交并推送未落盘代码到 PR**：
   - 检查所有已改动的仓库与 worktree（`git status`）。
   - 将有效 WIP 或已完成改动提交到当前特性分支（若当前在默认分支，先切出 `wip/<slug>` 分支）并 `git push -u origin <branch>`。
   - 若该分支尚无 PR，立即创建 **Draft PR**（`gh pr create --draft`），绝不在本地遗留孤儿改动。

3. **交接文档以评论发布到 PR（或主 Issue）**：
   - 将结构化交接文档作为评论发布到当前 PR（若无代码 PR 则发到主 Issue；仅当两者均不存在时才以 `$TMPDIR` / `%TEMP%` 作为最后兜底）。
   - 向 GitHub 写入含反引号的 Markdown 时，一律使用单引号 heredoc（`cat <<'EOF'`），防止反引号被 Shell 展开。
   - 交接评论需包含：
     - **目标**（若用户传入参数，据此聚焦下一轮会话方向）
     - **已完成项与 Commit SHA**（纯文本 `owner/repo#N` 与短 SHA）
     - **未完成待办与精确入口**（文件路径、命令或下一波次动作）
     - **关键决策与已排除踩坑**（已有 Spec/ADR/diff 仅附路径或 URL，不重复粘贴）
     - **建议加载的技能（Suggested Skills）**（列出下一个 Agent 应调用的技能名）
   - 严格脱敏，剔除所有 API 密钥、Token、密码与敏感信息。

4. **输出 3–5 行可直接复制的接棒提示词**：
   - 回复末尾提供一段 3–5 行超短提示词供用户直接粘贴给下一个 Agent，包含：
     - 纯文本仓库与 PR/Issue 编号（如 `owner/repo#123`，避免平台改写 Markdown 链接）
     - 交接评论 URL
     - 一句话续跑目标
     - 建议触发词（如 `/go`）