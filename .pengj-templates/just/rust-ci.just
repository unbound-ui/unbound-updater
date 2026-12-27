# .pengj-templates/just/rust-ci.just — 本机声明式测试分区配方（rust-ci 层托管）
# 列出所有声明式测试分区及其包含的 crate
list-partitions:
    @pengj-templates-cli test-part list --dir .

# 执行单个声明式测试分区（例如 just test-part core）
[windows]
test-part NAME *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; pengj-templates-cli test-part run --dir . --partition {{NAME}} --profile default --bque -- {{ARGS}}
[unix]
test-part NAME *ARGS:
    @CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" pengj-templates-cli test-part run --dir . --partition {{NAME}} --profile default -- {{ARGS}}

# PR 快测门禁：基于精确受影响 crate 与模块映射运行 [profile.pr] 快测，并自动放行本次 PR 新增/修改的测试
[windows]
test-pr *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; pengj-templates-cli test-part affected --dir . --profile pr --bque {{ARGS}}
[unix]
test-pr *ARGS:
    @CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" pengj-templates-cli test-part affected --dir . --profile pr {{ARGS}}

# 按需测试：基于 Cargo 反向依赖图精确只跑受本地改动影响的 crate（支持 --dry-run / --base <ref> / --partition-level / --with-doc）
[windows]
test-affected *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; pengj-templates-cli test-part affected --dir . --profile pr --bque {{ARGS}}
[unix]
test-affected *ARGS:
    @CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" pengj-templates-cli test-part affected --dir . --profile pr {{ARGS}}

# 跨 crate 反向依赖闭包增量测试：通过 scripts/affected_closure.py 计算受改动影响的反向依赖闭包并运行精准 nextest（支持 --dry-run / --base <ref> / --crates <pkg...> / --profile <name>）
[windows]
test-affected-closure *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; python scripts/affected_closure.py --bque {{ARGS}}
[unix]
test-affected-closure *ARGS:
    @CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" python3 scripts/affected_closure.py {{ARGS}}

# 将 Git 主仓库及已初始化子模块的受控文件 mtime 恢复为各自 HEAD 提交时间戳，消除 build.rs 缓存误触重建
[windows]
restore-git-mtime *ARGS:
    @python scripts/restore-git-mtime.py {{ARGS}}
[unix]
restore-git-mtime *ARGS:
    @python3 scripts/restore-git-mtime.py {{ARGS}}

# 按需静态检查：基于 Cargo 反向依赖图仅对精确受本地改动影响的 crate 执行 clippy --no-deps（支持 --dry-run / --base <ref>）
[windows]
clippy-affected *ARGS:
    @$d = if (Get-Command pengj-templates-cli -ErrorAction SilentlyContinue) { pengj-templates-cli worktree target-dir --dir . 2>$null }; $env:CARGO_TARGET_DIR = if ($LASTEXITCODE -eq 0 -and $d) { $d } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }; pengj-templates-cli test-part clippy-affected --dir . --bque {{ARGS}}
[unix]
clippy-affected *ARGS:
    @CARGO_TARGET_DIR="$(command -v pengj-templates-cli >/dev/null 2>&1 && pengj-templates-cli worktree target-dir --dir . 2>/dev/null || printf '%s' "${CARGO_TARGET_DIR:-target}")" pengj-templates-cli test-part clippy-affected --dir . {{ARGS}}