<!-- PENGJ_TEMPLATE_START -->

# unbound-updater 编码规范

- **云端沙盒前置门禁**：在云端沙盒（非 CI 虚拟机且未检测到 `PENGJ_CLOUD_SANDBOX=1` 或 `~/.config/pengj-cloud-env.sh`）中，**严禁**直接改码、跑构建/检查或提 PR——必须先回到技能远端入口完成 `bootstrap.sh` 初始化。进仓首步运行 `repo-skills .` 扫描 `.agents/skills/`；凡用户消息含 `/<name>` 指令或命中 `[AUTO]` 技能，必须先实读对应 `SKILL.md` 再动工。
- **构建与测试**：统一走 `just check` / `just test`；定向测试一律用 `cargo nextest run`（禁用 `cargo test`，`--doc` 除外）。在云端沙盒或免编译环境下，所有构建、检查与测试一律按 `verify-routing` 技能路由至远程执行，不在本地运行。
- **Rust 风格与静态检查**：编写地道 Rust，默认满足 `clippy::all`（`-D warnings` 零告警）并保持 `clippy::pedantic` 意识，遵循官方 Rust API Guidelines、Microsoft Pragmatic Rust Guidelines 与 Google Rust Style Guide（禁用 glob import、库代码避免 `unwrap`/`expect`、优先 `#[expect]` 替代 `#[allow]`）；与项目自身约定（含中文编程及本块外规则）冲突时以项目约定为准。
- **三拍验证、常驻热机与测试布局**：日常开发严格按三拍提速节奏——内循环（5–15 秒）跑 `cargo nextest run --no-tests=fail --profile fast -p <crate> -E 'test(<module>)'`；PR 合并前快测门禁（30–90 秒）优先跑 `just test-affected-closure`（或 `just test-pr` / `just test-affected`）+ `just clippy-affected` + `just fmt-diff-check` + `just gate-check`；全量回归交由每 30 分钟 `scheduled-full-sweep.yml` 异步兜底（避免小改动反复跑全量编测）。云端迭代通过 `devbox acquire` 租用 1 台热机并用 `devbox sync-exec` 单往返增量验证，`Verify ↔ Fix` 循环全程长持租约、收尾统一 `devbox release`。已有 `tests/integration/main.rs` 或分片 `tests/integration_*/main.rs` 的 crate 新增集成测试时，一律并入既有分片（`mod foo;`），禁止在 `tests/` 根目录新增散落 `.rs` 测试二进制。
- **零“人肉定时器”红线（异步等待自主闭环）**：严禁让用户“等 CI / 远端任务 / 预热测试跑完再告诉我或提醒我”。凡由 Agent 触发或依赖的异步任务，必须自行等待（优先带 ETag 的 `ci-ctl.py` 轮询）并自动衔接下一步；若受单回合时长限制，使用 `【等待子任务：...】` / `【自动续跑：...】` 或脚本/CI 链式续接，**严禁**把异步等待标为 `【待人工】`。
- **默认 `go` 与免点名仓库定位**：用户发送开发、修复、重构或流程优化需求且未显式调用任何 `/<skill>` 时，默认读取并执行 `.agents/skills/go/SKILL.md`（用户显式指定 `/<other>` 时优先服从，纯只读查询保持轻量直答）。用户未点名仓库时，先结合界面截图、需求语义与仓库配置元数据自主推断目标仓库并直接推进，仅在证据确实无法消歧时才询问。
- **依赖迁移静默自动升级**：只要仓库存在 `.pengj-templates/migrations.toml` 且任一已登记上游满足 `current_ref != last_migrated_ref`，无需人工提醒或二次请示，静默运行 `dependency-migrate` 消化 `(old_ref, new_ref]` 区间内的全部 `docs/migrations/*.md` 账本条目、完成适配并推进 `.pengj-templates/migrations.toml` 水位线；同时，在普通无关功能或修 bug PR 中**严禁**擅自拉取远端新版本 bump 上游依赖。
- **仓库主语言与 CI 语言门禁**：由 `.pengj-templates/manifest.json` 与 `.pengj-templates/gate.toml` 的 `repo_lang`（`zh` | `en`）统一驱动文档文案、提交主题与 GitHub Actions 工作流语言（`pengj-templates-cli gate check-ci-lang`）。
- **UI 文案防泄露红线**：禁止面向用户的 UI 文案泄露开发态内部信息（ADR/Issue/PR 编号、内部文件路径、数据库/引擎名与架构工程黑话），调试细节仅限日志或开发者工具（`pengj-templates-cli gate check-ui-copy`）。
- **代码注释**：注释强制中文，专有名词保留英文。
- **代码语言守卫**：代码与字符串一律英文（中文仅限注释）；例外标 `lang-ok` / `lang-allow`，自检跑 `just gate-check`。
<!-- PENGJ_TEMPLATE_END -->


<!-- 项目专属规范写在下方（块外，模板更新时保留）。 -->
