---
name: template-sync
description: >-

  基于 pengj-templates 的分层模板同步、项目纳管与模板漂移巡检技能。针对存量或新项目纳管（adopt），自动诊断技术栈、编程范式与提交习惯并提供推荐方案咨询用户；巡检查验下游受管脚本篡改与托管块漂移（audit）；同步上游模板最新改动到已有项目（update）；裁决更新差异与接管过渡区（needs_review / conflicted / 纳管过渡区）或验证下游项目对齐。
  Triggers: template-sync, 模板同步, 更新模板, 应用模板, 纳管项目, 同步模板, 模板巡检, 模板漂移, 检查模板改动, update-template, apply-template, adopt-project, 模板更新, template-audit, template-diff.

---

<!-- PENGJ_TEMPLATE_START -->

# 模板同步与项目纳管 (Template Sync)

用于将 `pengj-templates` 上游模板更新同步到下游项目，或将分层模板应用/纳管到存量现有项目的工作流。

> **主动级联触发铁律**：每当 `pengjiaxusz/pengj-templates` 的 `templates/` 有新合入时，**无需等待用户提醒**，Agent 必须立即主动触发 `template-sync`（结合 `pengj-templates-cli fleet` 动态发现）级联同步受影响的下游仓库并验绿直合默认分支。

## 快速开始

### 极速流水线通道（推荐）

优先调用技能内置的极速流水线脚本 `sync-template.ps1`。该脚本毫秒级直调预编译二进制产物、支持批量项目目录、原生守护「精准暂存红线（严禁 `git add .`）」、并可在单次工具调用内闭环「扫描 -> 更新 -> 精准暂存 -> 约定提交 -> 推送」：

```powershell
# 快速预检：1 秒内快速诊断单项目或多项目的漂移状态（Dry Run）
pwsh .agents/skills/template-sync/scripts/sync-template.ps1 -Projects @("<项目目录1>", "<项目目录2>")

# 一键流水线：批量更新、精准暂存、生成约定式提交并推送到远端（默认行为，一次调用全自动闭环）
pwsh .agents/skills/template-sync/scripts/sync-template.ps1 -Projects @("<项目目录1>", "<项目目录2>") -Apply
```

### 原生 CLI 命令

在 `pengj-templates` 仓库根目录运行，或确保 `pengj-templates-cli` 在 PATH 中 / 已设置 `PENGJ_TEMPLATES` 环境变量：

```powershell
# -1. 远端全景盘点：自动枚举当前 GitHub 凭证可访问的全部纳管仓库、模板版本漂移、Matt setup 与标签状态
pengj-templates-cli fleet
pengj-templates-cli fleet --only-outdated --json
pengj-templates-cli fleet --only-missing-setup

# 0. 巡检项目模板对齐状态（支持单目录 --dir 或多目录 --dirs，只读排查篡改与漂移）
cargo run -p pengj-templates-cli -- audit --dirs <目录1,目录2> --diff

# 1. 更新已纳管项目（建议带上 --sync-skills 确保纯技能资产平滑对齐覆盖）
cargo run -p pengj-templates-cli -- update --dirs <目录1,目录2> --sync-skills

# 2. 纳管/应用模板到存量项目（尚无 manifest）
cargo run -p pengj-templates-cli -- adopt --dir <目标项目目录> --layers <层1,层2> [选项]
```

## 工作流

### 1. 状态诊断与模式判定

检查目标项目根目录是否存在 `.pengj-templates/manifest.json`：

- **巡检排查**：需检查下游是否出现私自修改脚本或违规漂移，进入 **Audit 模式（步骤 2C）**。
- **存在 manifest**：说明项目已纳管，直接进入 **Update 模式（步骤 2A）**。
- **不存在 manifest**：说明是存量或未受管项目，进入 **Adopt 模式（步骤 2B）**。

### 2A. Update 模式（同步上游更新）

1. 执行极速脚本或更新命令：
   ```powershell
   # 推荐：极速流水线脚本（默认自动提交并推送被应用的项目）
   pwsh .agents/skills/template-sync/scripts/sync-template.ps1 -Projects @("<目标项目目录>") -Apply

   # 或通过 CLI 直接调用（随后按步骤 4 提交被应用的项目）
   cargo run -p pengj-templates-cli -- update --dir <目标项目目录> --sync-skills
   ```
2. 引擎自动从 manifest 读取固化的选项（`edition`、`skills`、`skill_lang` 等）并重渲染比对：
   - **纯受管技能资产（`.agents/skills/`）**：开启 `--sync-skills` 时（极速脚本默认启用），纯工具技能与脚本即使无托管块也会平滑对齐覆盖为最新模板版本，不判定为冲突；
   - **磁盘未改动文件**：直接覆盖为最新模板；
   - **含受管块文本（`PENGJ_TEMPLATE_START/END`）**：受管块内原位替换，块外项目专属内容完整保留；
   - **TOML / JSON（`.cargo/config.toml`、`package.json`）**：结构化并集合并；
   - **无受管块且用户已修改的文件**：标记为 `conflicted` 并跳过（绝不静默覆盖用户改动）。
3. **Rust 标配层缺失检查（Rust 仓库必检）**：
   - 凡受管的 Rust 仓库（存在 `Cargo.toml`），定时全量 CI 巡检与定时自动发版均为默认标配：
     - **公开 Rust 仓**：核查 `.pengj-templates/manifest.json` 是否包含 `rust-ci`、`release`、`auto-release`（确保具备每 30 分钟轮询的 `scheduled-full-sweep.yml`、`cache-warmer.yml`、`release.yml` 与 `scheduled-auto-release.yml`）。若缺失，立即执行 `pengj-templates-cli add-layer --dir <目标项目目录> --layers <缺失层>` 补齐（暂不自动发版的库仓保留骨架并在 `.pengj-templates/auto-release.toml` 将 `enabled = false` 即可）。
     - **私有 Rust 仓**：核查是否包含 `ci-worker` 与 `auto-release` 配置且已在 `<owner>/ci-worker` 的 `TARGET_REPOS` 中登记，由同组织公开代理仓承接定时全量巡检与自动发版。
     - **子模块核查**：若仓库存在 `.gitmodules`，确保 `cache-warmer.yml` 使用 `submodules: "recursive"`、`scheduled-full-sweep.yml` 使用 `submodules: true`，并按需对齐 `extra_apt_packages`。

### 2B. Adopt 模式（存量/新项目纳管与推荐）

面对未受管的存量或新项目，**严禁盲目直接执行 adopt**。AI 必须先自动进行项目深度诊断、生成首选推荐方案，并主动咨询用户进行确认与选择：

#### 1. 自动化技术栈与特征诊断（推导推荐方案）

AI 应首先巡检目标项目的工作区，按以下维度完成自动化诊断：
- **技术栈与适用层判定**：
  - 检查项目根目录与源码：包含 `Cargo.toml` 则命中 Rust 技术栈，推荐 `rust` 或 `rust-workspace` 层；**非 Rust 项目严禁引入 Rust 相关层**。
  - 检查工具链：项目是否需要本地 Git Hook 物理拦截提交？需要则推荐 `gate` 层——纯 Rust 实现，无 Node 依赖，钩子统一调用 `pengj-templates-cli`（装这一个二进制就同时有模板 CLI、MCP 安装器与门禁）；只要文件、不要本地拦截的轻量项目默认不选 `gate`，作为可选附加项提示。
  - 编辑器配置：推荐引入 `vscode` 层，提供文件折叠嵌套规则（`explorer.fileNesting`），现有 `.vscode` 配置会自动并集合并。
  - `common` 与 `agent` 为所有项目的基础与核心层（必选）。
- **编程范式检测（`--chinese` 中文编程）**：
  - 检查是否存在中文目录（如 `源码/`、`配置/`、`动作/`）或代码中大量使用中文类名/函数/变量标识符。
  - 命中时必须**强烈推荐开启 `--chinese`**，为项目注入中文化命名与中英拼接规范。
- **提交习惯检测（`--commit-zh` / `--commit-and-push`）**：
  - 运行 `git log -n 5 --oneline` 检查历史提交信息。
  - 提交使用中文标题与正文时，保持 `--commit-zh`（默认开启）。
  - **强烈推荐开启 `--commit-and-push`**，落实「回复前提交门禁（硬性拦截，禁止堆积）」原则，确保 AI 助手任务完工后自动提交并推送，杜绝改动堆积。
- **存量规范与资产评估**：
  - 若已有 `AGENTS.md` 或 `GEMINI.md`，引擎将以置顶插入（Prepend）方式注入托管块，现有专属规范完整保留在块外，绝不覆盖。
  - 若已有自定义技能（无托管块），引擎会自动接管并将原内容下移至纳管过渡区（`needs_review`）。
- **技能集精选（`--skills`）**：
  - 核心基线：`commit`（约定式提交）、`template-sync`（模板同步更新）。
  - 架构与协作：`write-docs`（文档编写与更新，规则由项目自己决定）、`git-workflow`（通用 Git 操作、约定式提交与线性分支同步）。
  - 辅助增强：`caveman`（token 压缩）、`grill-me` / `grilling`（方案质询）、`subrepo-sync`（子模块/子仓库同步）、`write-a-skill`（技能创建）。
  - 工程与效率技能集（源自 `mattpocock/skills`）：`ask-matt`、`code-review`、`codebase-design`、`diagnosing-bugs`、`domain-modeling`、`grill-with-docs`、`implement`、`implement-spec`、`improve-codebase-architecture`、`pr`、`prototype`、`research`、`retro`、`go`、`setup-matt-pocock-skills`、`tdd`、`to-spec`、`to-tickets`、`triage`、`wayfinder`、`wizard`、`handoff`、`teach`、`to-questionnaire`、`wait-what`、`writing-for-agents`。默认全选或按需勾选。

#### 2. 向用户呈现诊断报告并咨询选择（必须给推荐方案）

必须以结构化格式向用户呈现诊断结论并提供选择方案：
- **项目特征摘要**：技术栈、中文编程范式、提交规范、现有规范保护说明；
- **首选推荐方案（标记为 `(Recommended)`）**：列出最适合该项目的层组合（如 `--layers common,agent,vscode`）、选项参数（如 `--chinese`、`--commit-and-push`）及选型理由；
- **备选/增选方案**：列出其他可行组合（如追加 `gate` 层强化本地 Git 拦截）；
- **完整 CLI 命令预览**：给出对应的执行命令示例；
- **咨询与确认**：通过交互式选择（如 `ask_question` 或结构化提问）征询用户意见，获得用户确认或自定义调整。

#### 3. 执行纳管命令

在用户确认后，执行纳管命令：
```powershell
cargo run -p pengj-templates-cli -- adopt --dir <目标项目目录> --layers <层1,层2> [选项]
```
*(注意：`--dir` 用于指定目标项目目录，请勿使用裸路径位置参数)*

### 2C. Audit 模式（模板巡检与漂移排查治理）

用于检测下游项目是否存在私自篡改模板脚本或越界修改受管块的只读排查工作流：
```powershell
cargo run -p pengj-templates-cli -- audit --dir <目标项目目录> --diff
```

**漂移排查与治理决策树**：
- **`[项目专属定制]`（合规）**：改动完全处于 `PENGJ_TEMPLATE_START/END` 托管块之外的项目专属区（如 `SKILL.md` 门禁与声明、`AGENTS.md` 领域规范），属于标准合规定制。
- **`[上游有更新]`（待同步）**：上游模板已演进，下游未做修改，可直接运行 `update` 安全同步。
- **`[托管块被篡改]` / `[受管文件被改]`（违规严重漂移）**：
  - **判定 1（具通用价值）**：若下游改动解决了某种通用痛点（如分支自适应推导、常见工具链兼容），**必须反馈至上游 `pengj-templates` 进行通用化重构**，在上游发布后一键 `update` 抹平下游 hack。
  - **判定 2（项目特殊环境）**：若为下游独有的特殊构建目录、缓存或环境，**严禁直接修改脚本或受管块**，必须利用模板提供的声明机制（如 `SKILL.md` 的「忽略未追踪路径正则」或项目专属区）进行声明配置，并把受管文件还原为纯净模板版本。
  - **判定 3（严禁私留 Hack）**：下游项目严禁留存对模板托管脚本及托管块内的私自修改，必须时刻保持 audit 违规项为零。

### 3. 结果解析与后处理（关键步骤）

检查 CLI 输出报告中的各项分类：

- **`needs_review`（过渡区合并与审核）**：
  - 若存量自定义技能被模板整页接管，原正文会移至 `<!-- === PENGJ_ADOPT_TRANSITION_ZONE === -->`（纳管过渡区）。
  - 协助用户将过渡区中独有的领域检查项合并入托管块外的「项目专属区」。
  - 合并完成后，**删除过渡区注释及内容**。
- **`conflicted`（无受管块冲突）**：
  - 查看冲突路径与原因，按需手动将模板变更合入对应文件。
- **配置与工具链接线核验**：
  - 检查 `gate` 层是否按预期落地（`.pengj-templates/gate.toml` 与 `.githooks/*`），以及 `.vscode/settings.json`、`.cargo/config.toml` 合并是否符合预期。

### 4. 验证并自动提交被应用的项目

1. 进入目标项目目录，执行对应技术栈的验证检查：
   ```powershell
   # 如 Rust 项目
   cargo check; cargo nextest run
   # 如前端项目
   pnpm build
   ```
2. **自动提交策略与精准暂存红线**：
   - **直接提交并推送，禁止询问**：`update` / `adopt` 成功后，Agent 必须在**被应用的项目**中立即提交本次模板同步并 `git push`，**不要停下来问用户「要不要提交 / 要不要推送」**。这是预先授权、无条件执行的动作——绝不把已应用的模板更新留在工作区等确认；「每次都问」和「每次都不提交」正是本步骤要消除的旧行为。
   - **提交正确的仓库**：上述提交属于下游被应用的项目；上游 `pengj-templates` 仓库自身的改动（模板源、引擎、文档）在该仓库单独提交，两者绝不混在一起。
   - **批量同步逐仓提交**：一次 `update` 多个项目时，**每个被应用的项目都要各自提交并推送**（各按自己的 `commit_zh` 与门禁），一个都不能留在工作区；带 submodule 的项目先提交推送子仓，再提交父仓的指针更新。若某个项目的工作区还有**别人未提交的改动**（并行会话或用户正在改），只暂存本次同步的路径并提交，**跳过该仓的 push**，也不要去格式化或修复那些文件——推送留给正在改它的会话。
   - **精准暂存（红线）**：**只能单独 `git add <file>` 本次同步报告里的 `[更新]` / `[新增]` 路径与 `.pengj-templates/manifest.json`**，**严禁 `git add .` 或 `git commit -a`**，防止误将工作区既有的无关改动或脏文件一并带入提交。
   - **提交信息语言跟随目标项目**：读取目标项目 `.pengj-templates/manifest.json` 的 `options.commit_zh`；为 `true` 时标题必须中文（如 `chore: 同步分层模板更新`），为 `false` 时必须英文（如 `chore: sync layered template updates`），commit-msg 钩子会强制校验。
   - **仅在用户事先明确要求不提交时豁免**：极速脚本传 `-NoCommit` / `-NoPush`，或手动跳过本步骤。没有这种明确指示就直接提交推送，不要询问。
3. **同步后强制验绿直合默认分支门禁（硬门禁）**：
   - **严禁滞留未合并的同步 PR**：下游仓库完成模板同步并推送分支 / 开 PR 后，**严禁只开一个 PR 滞留在那里不合**。
   - **验绿后直接合并进默认分支**：必须等待并确认远程 CI / 门禁（如 `gate`、`ci-worker` 等）全部绿灯，然后**直接执行合并进下游仓库的默认分支**（优先 `squash` / 线性合并），确保其他 Agent 第一时间能用上最新模板与技能。
   - **合并后二次核验与关单闭环**：合并后必须二次核验 `merged == true`、默认分支 `HEAD` 已推进，并关闭对应同步 Issue（原生 Status 切至 `Done`，若适用）。
   - **唯一豁免例外**：仅当遭遇 GitHub 硬分支保护强制要求外部人工审批，或主分支存在与本次模板同步无关的既有阻断性红灯时，才允许暂留 Ready PR 并明确上报具体阻塞原因。

<!-- PENGJ_TEMPLATE_END -->


<!-- 以下为项目专属区域：模板更新只替换上方托管块，本区域归项目所有、完整保留。 -->
## 项目专属同步配置与快捷方式

> 可在此登记本项目常用的上游模板地址、默认层组合、前后置同步脚本等信息。
