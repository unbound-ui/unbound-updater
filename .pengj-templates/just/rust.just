# .pengj-templates/just/rust.just — Rust 单 crate 常用任务（rust 层托管，模板更新整页覆盖）
# 由 justfile 主入口按层条件 import；项目若有自己的编排，请在 manifest 里设
# options["just_recipes"] = "none"，把这些配方留给项目专属区。

# 构建（Windows 走全局排队 + Idle 优先级）
[windows]
build *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; bque run -- cargo build {{ARGS}}
    @if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli target prune --auto --dir . }
[unix]
build *ARGS:
    CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" cargo build {{ARGS}}
    @command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli target prune --auto --dir . || true

# 检查（clippy 全开，warnings 视为错误）
[windows]
check *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; bque run -- cargo clippy --no-deps --all-targets --all-features -- -D warnings {{ARGS}}
    @if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli target prune --auto --dir . }
[unix]
check *ARGS:
    CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" cargo clippy --no-deps --all-targets --all-features -- -D warnings {{ARGS}}
    @command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli target prune --auto --dir . || true

# 测试（cargo-nextest）
[windows]
test *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; bque run -- cargo nextest run --all-features {{ARGS}}
    @if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli target prune --auto --dir . }
[unix]
test *ARGS:
    CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" cargo nextest run --all-features {{ARGS}}
    @command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli target prune --auto --dir . || true

# 文档测试（仅用于 doctest；cargo-nextest 不执行文档测试）
[windows]
test-doc *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; bque run -- cargo test --doc --all-features {{ARGS}}
[unix]
test-doc *ARGS:
    CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" cargo test --doc --all-features {{ARGS}}

# 专项基准测试（自动挂起后台编译，提供纯净 CPU 环境）
[windows]
bench *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; bque bench -- cargo bench {{ARGS}}
[unix]
bench *ARGS:
    CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" cargo bench {{ARGS}}


# 代码就地格式化（轻量，不排队）
fmt:
    cargo fmt

# 格式化检查（CI 校验用，不修改文件）
fmt-check:
    cargo fmt --check

# 仅格式化相对 origin/main 变动的 Rust 文件（存在 rustfmt.toml 时显式指定）
[windows]
fmt-diff:
    @$files = @(git diff --name-only --diff-filter=ACMR origin/main..HEAD -- '*.rs' | Where-Object { $_ -and (Test-Path $_) }); if ($files.Count -eq 0) { exit 0 }; if (Test-Path rustfmt.toml) { rustfmt --config-path rustfmt.toml @files } else { rustfmt @files }
[unix]
fmt-diff:
    @files=$(git diff --name-only --diff-filter=ACMR origin/main..HEAD -- '*.rs'); if [ -z "$files" ]; then exit 0; fi; if [ -f rustfmt.toml ]; then printf '%s\n' "$files" | xargs rustfmt --config-path rustfmt.toml; else printf '%s\n' "$files" | xargs rustfmt; fi

# 仅校验相对 origin/main 变动 Rust 文件的格式（存在 rustfmt.toml 时显式指定）
[windows]
fmt-diff-check:
    @$files = @(git diff --name-only --diff-filter=ACMR origin/main..HEAD -- '*.rs' | Where-Object { $_ -and (Test-Path $_) }); if ($files.Count -eq 0) { exit 0 }; if (Test-Path rustfmt.toml) { rustfmt --check --config-path rustfmt.toml @files } else { rustfmt --check @files }
[unix]
fmt-diff-check:
    @files=$(git diff --name-only --diff-filter=ACMR origin/main..HEAD -- '*.rs'); if [ -z "$files" ]; then exit 0; fi; if [ -f rustfmt.toml ]; then printf '%s\n' "$files" | xargs rustfmt --check --config-path rustfmt.toml; else printf '%s\n' "$files" | xargs rustfmt --check; fi

# 修剪陈旧的 target/ 编译产物（保留近期已编译依赖；支持 --dry-run / --keep-days / --max-size）
clean-stale *ARGS:
    pengj-templates-cli target prune --dir . {{ARGS}}

# 一键全检查（CI 用；各子命令各自取锁，bque 原生防重入穿透）
ci: fmt-check check test