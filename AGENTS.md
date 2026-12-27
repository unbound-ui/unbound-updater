<!-- PENGJ_TEMPLATE_START -->

# unbound-updater 编码规范
- **构建与测试**：统一走 `just check` / `just test`；定向测试优先用 `cargo nextest run`（除 `--doc` 外尽量不用 `cargo test`）。
- **Rust 风格与静态检查**：编写地道 Rust，默认满足 `clippy::all`（`-D warnings` 零告警）并保持 `clippy::pedantic` 意识，遵循官方 Rust API Guidelines、Microsoft Pragmatic Rust Guidelines 与 Google Rust Style Guide（禁用 glob import、库代码避免 `unwrap`/`expect`、优先 `#[expect]` 替代 `#[allow]`）；与项目自身约定（含中文编程及本块外规则）冲突时以项目约定为准。
- **Rust 测试布局**：迭代期优先跑定向测试（`cargo nextest run --no-tests=fail -p <crate> -E 'test(<module>)'`）。已有 `tests/integration/main.rs` 或分片 `tests/integration_*/main.rs` 的 crate 新增集成测试时，一律并入既有分片（`mod foo;`），禁止在 `tests/` 根目录新增散落 `.rs` 测试二进制。
- **底层根因与防呆设计优先（Pit of Success）**：修复任意缺陷、重构 UI 或排查静默失效（如无声音、点击无响应、框架默认行为泄漏）时，一律优先排查并根治底层框架、引擎或公共模块；即便直接诱因属于“上层调用方用错了”，也将其视为底层设计缺陷——同步加固底层类型/API 契约、防呆不变量或显式报错，使错误用法难以再写出且同类问题不再复发，严禁只在业务调用层打补丁了事。
- **显式优于隐式（拒绝隐式默认值）**：配置、API 契约、状态流转与函数参数一律优先显式声明与必填传参，拒绝模糊的隐式默认值、隐式约定与静默 fallback；缺失必需信息或输入非法时，直接通过类型约束或 Fail-Fast 显式报错，绝不靠猜测或隐式默认值悄悄兜底。
- **项目技能索引**：本仓专属工程与工作流技能位于 `.agents/skills/`，命中对应任务时先阅读对应 `SKILL.md`。
- **仓库主语言**：文档文案、提交主题与 GitHub Actions 工作流统一保持中文。
- **UI 文案防泄露红线**：禁止面向用户的 UI 文案泄露开发态内部信息（ADR/Issue/PR 编号、内部文件路径、数据库/引擎名与架构工程黑话），调试细节仅限日志或开发者工具。
- **禁止代码注释**：禁止在源码中编写任何解释性注释（含 `//`、`/* */` 实现注释及 `///`、`//!` 文档注释），优先通过清晰命名、类型约束与函数拆分让代码自解释；仅允许保留 `// SAFETY:`（含紧随其后同缩进的连续 `//` 续行）、`// ui-copy-ok:`、`// PENGJ_TEMPLATE_START` / `// PENGJ_TEMPLATE_END` 与 `// SPDX-License-Identifier:`。
<!-- PENGJ_TEMPLATE_END -->


<!-- 项目专属规范写在下方（块外，模板更新时保留）。 -->
