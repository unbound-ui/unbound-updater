---
name: verify-routing
description: >-

  跨本机、低内存免编译虚拟机、高性能 PC Dagu 节点（已配置时默认首选，直替慢速云端 CI 跑 Windows + WSL2 Linux 双环境）、公开仓库 GitHub Actions CI、私有仓库同组织 ci-worker 代理仓及轻量 Ad-hoc / Prototype 临时运行的统一验证路由规范。在免编译环境（总内存 <= 4 GiB 或可用内存 < 3 GiB）下严禁本地跑 cargo check/clippy/test。
  Triggers: verify, check, test, ci, ci-worker, adhoc, prototype, 低内存, 免编译, 沙盒, 远程验证, dagu, pc1, github actions.

---

<!-- PENGJ_TEMPLATE_START -->

# Verify Routing — 环境分级、Dagu 优先与云端 CI 回落路由

按**执行环境资源**、**是否具备高性能 PC Dagu 节点**与**仓库可见性**统一路由构建与测试验证，杜绝轻量云端沙盒 OOM/爆盘，同时用本地高配算力直替慢速云端 CI。

## 1. 环境探针与免编译红线

在陌生或虚拟化环境执行构建/测试前，先探测当前资源（优先 `pengj-templates-cli doctor` / `pengj-templates-cli setup --dry-run`，回退 `free -m` 与 `df -h .`）：

- **云端沙盒 / 免编译环境（No-Build Environment）**（`PENGJ_CLOUD_SANDBOX=1`，或非 CI 运行器且 **CPU `<= 2` 核**、**总物理内存 `<= 4 GiB`** 或**可用内存 `< 3 GiB`**）：
  - **严禁本地执行任何编译、测试与静态检查**：禁止在本地运行 `cargo check`、`cargo clippy`、`cargo test`、`cargo nextest`、`cargo build`、`cargo fmt --check`、`rustfmt`、`rustc`、`just check`、`just test`、`just gate-check` 等一切检查与测试命令（云端中枢沙盒已通过 `PATH` 硬拦截并返回退出码 `126`）。
  - **本地虚拟机仅负责读码、改码与 Git 操作**。
  - **所有检查、编译与测试一律走远程路由**（优先云端热机池 `devbox --run-id <RUN_ID> sync-exec --workdir . "<cmd>"`，或按第 2 节、第 3 节路由）。
- **小磁盘临时受限环境**（内存 > 4 GiB，但磁盘可用空间 `< 20 GiB`）：
  - 通过 `pengj-templates-cli setup` 关闭增量编译（`CARGO_INCREMENTAL=0`）；大型工作区避免在本地做全量编译，优先交由 Dagu 或远程 CI 跑重型测试。
- **标准主力机 / 高配环境**（内存 > 4 GiB 且磁盘充裕）：
  - 按项目常规流程本地运行 `just check` / `just test` / `cargo nextest run`（启用 `bque` 层时统一经 `bque run --` 排队）。

## 2. 首选远程路由：高性能 PC Dagu（已配置时默认直替云端 CI）

- **只要会话或环境已提供高性能 PC Dagu 节点**（如 PC1，凭证位于 `~/.config/dagu_url` 与 `~/.config/dagu_token`），**研发验证与最终验收默认全走 Dagu（Windows + 同机 WSL2 Linux 双环境），直接跳过慢速云端 CI**。
- 严格遵守 `dagu` 技能规范：REST API `/api/v1`、`shell: pwsh` + `script: |` + UTF-8 头 + `working_dir` + 0 秒假绿哨兵、共享 `CARGO_TARGET_DIR` + `sccache` + `bque run --`（满血并发，严禁硬编码 `-j 1/2` 或 `--test-threads=2/4`、严禁篡改共享 `target/` 的 debug/wrapper 指纹、`verify-wsl` 外层走 Windows 侧 `bque`、严禁写入明文 `GH_TOKEN`）、就地 worktree 复用（失败保留，通过再清）与固定 DAG 名复用及收尾清理。
- **硬分支保护例外**：仅当目标仓库存在 GitHub 硬分支保护要求 `ci/*` 状态检查时，才在 **Dagu 全绿之后临合并前** 触发一次云端 CI 拿通行证。

## 3. 回落路由：按仓库可见性的云端 CI（未提供 Dagu 节点时使用）

当未提供 Dagu 节点（或 Dagu 已绿但需满足硬分支保护 `ci/*` 通行证）时，先判定仓库可见性（`gh repo view --json isPrivate -q .isPrivate` 或 GitHub API）：

### A. 公开仓库（Public）—— 走自身 GitHub Actions CI
- 统一零依赖脚本：`python3 .agents/skills/verify-routing/scripts/ci-ctl.py`（支持 `dispatch` / `wait` / `fail-log` / `check-status`，自动读 `GH_TOKEN` 或 `~/.config/gh_token`）。
- 推送工作分支（或创建 Draft PR）触发 `.github/workflows/`。若 `pull_request` 触发遇 `startup_failure` 或排队超 5 分钟且 `jobs=[]`，改用 `workflow_dispatch` 重发（`ci-ctl.py dispatch`）。
- 轮询执行状态**单次不超过 `240s`**（`ci-ctl.py wait --timeout 240`，30s 无任何 run 自动短路不盲等）。
- 失败时优先用 `ci-ctl.py fail-log <job_id>` 抽取摘要（或 `gh run view <run_id> --log-failed`；REST API 下载日志遇 `302` 重定向**务必去掉 `Authorization` 头**）。

### B. 私有仓库（Private）—— 走同组织公开 `ci-worker` 代理仓
- 在**同一 GitHub 组织/账号**下按优先级自动发现公开 CI 代理仓：
  1. `<org>/ci-worker-<repo>`
  2. `<org>/ci-worker`
- 所有代理仓均为上游 `pengjiaxusz/ci-worker` 的**零差异 Fork**，完全由目标仓库内的 `.pengj-templates/ci-worker.toml`（代理作业清单）配置驱动，严禁修改 Fork 内的 workflow 代码。
- **上游 `pengjiaxusz/ci-worker` 合入即自动同步下游 Fork**：每当 `pengjiaxusz/ci-worker` 的 `main` 分支有新合入时，无需等待用户提醒，Agent 必须立即通过 `gh api repos/pengjiaxusz/ci-worker/forks --jq '.[].full_name'` 动态枚举全部下游 Fork，并执行 `gh api -X POST repos/<fork>/merge-upstream -f branch=main` 将其 100% fast-forward 同步至与上游 `main` 完全一致。
- 先推送目标分支，再按阶段选用**两档云端 CI 路由**：
  - **排错 / 迭代档**：迭代期先跑 `jobs=gate` 或受影响分区（`ci-ctl.py dispatch --private --jobs <gate|分区>`，可配 `--test-filter '<nextest_expr>'`，自动跳过全量矩阵且独立并发组不互相取消），避免每轮修改都等待全量 `suite=all`。
  - **合并前全量档**：定向验证全绿后，**先同步 `origin/main` 再跑一次 `suite=all`**（`ci-ctl.py dispatch --private --suite all` 或 `repository_dispatch` `run-ci`），获取全套 `ci/*` Commit Status 通行证。
- 轮询 Commit Status **单次不超过 `240s`**（`ci-ctl.py wait --mode status --timeout 240`）；无原生分支保护的私有仓合并前执行 `ci-ctl.py check-status <sha>` 核验 `ci/*` 全绿，失败时用 `ci-ctl.py fail-log <job_id> --repo <org>/<worker>` 抽取报错摘要。
- **禁用 GitHub Actions 的私有仓（`statusCheckRollup=[]`）**：关闭了 GitHub Actions 的私有仓库查询 PR 状态恒返回 `statusCheckRollup=[]`。严禁在此类仓库上盲等轮询 `check-runs`，一律以 `ci-worker` 热机验证（及 Commit Status）与静态门禁为准。

### C. 轻量 Ad-hoc / Prototype 临时运行
- 实验性原型代码建议放在 `prototypes/` 目录下，常规 `ci.yml`（`paths-ignore`）与 `gate.yml`（`code_changed`）会自动豁免，避免无意义地触发全量工作区编译与门禁检查。
- **公开仓库**：通过 `gh workflow run adhoc.yml --ref <branch> -f cmd='<命令>'` 触发（可选 `-f runner=ubuntu-24.04`、`-f setup_rust=auto`、`-f extra_apt_packages='...'`、`-f upload_paths='...'`）。它调用上游 `adhoc-run-reusable.yml`，强制 `persist-credentials: false`、只读复用主干 `rust-cache`（`save-if: false`）、独立并发组 `adhoc-${{ github.run_id }}` 不打断常规 PR CI，并支持白名单路径校验后的 1 天产物回传。
- **私有仓库**：通过同组织代理仓触发 `gh workflow run adhoc-run.yml --repo <org>/<worker> -f sha=<sha> -f ref=<branch> -f cmd='<命令>'`，并可传入 `-f env_preset=<job.id>` 直接复用目标仓库 `.pengj-templates/ci-worker.toml` 中对应 `[[job]]` 的 Runner、apt 依赖、setup 命令、环境变量与只读缓存，无需改动正式 CI 矩阵，也不回写 Commit Status。

### D. 跨平台云端热机池（Live DevBox Pool）标准开发与验收流
- **首选云端迭代模式**：替代传统按 push/PR 冷启动跑全量矩阵的重型 CI，面向高频“改一点 → 增量重编 → 定向测试 / 真窗口验收”的 Agent 研发闭环。
- **双平台与桌面模式**：
  - `os_mode=linux`、`enable_desktop=false`（无头快编默认，`ubuntu-24.04` 约 25 秒就绪）。
  - `os_mode=linux`、`enable_desktop=true`（自动就绪 `Xvfb` 1920x1080 + `openbox` + Mesa Lavapipe 软件 Vulkan + `xdotool`/`wmctrl`/`scrot`）。
  - `os_mode=windows`、`enable_desktop=true`（`windows-2025` + Lavapipe + VDD 1080p 副屏；`enable_desktop=false` 时跳过桌面驱动仅作纯编译机）。
  - 会话内强制开启 `CARGO_INCREMENTAL=1` 并在构建期停用 `RUSTC_WRAPPER=sccache`，确保连续修改真正走增量编译。
- **Agent 标准四步闭环**（统一使用 `devbox ...`，底层等价于 `live_desktop_client.py --federated ...`；显式传 `--repo <owner/repo>` 时必须为目标业务仓，严禁传代理仓 `<org>/ci-worker`）：
  1. **租用（`acquire`）**：先执行 `pool-list` / `acquire --owner <agent-id> --os <linux|windows> --desktop <true|false>`（同 PR 续跑优先加 `--prefer-run-id <RUN_ID>` 粘性复用已持有热 `target/` 缓存的热机）原子抢租匹配的 `idle` 热机（0 秒冷启动直连开干）。池中无空闲机时再触发扩容（公开仓触发 `live-desktop.yml`，私有仓触发同组织 `<org>/<worker>` 的 `live-desktop.yml`），**单组织并发软上限建议控制在 8–10 台**（为 GitHub Free 20 并发留足余量）。
  2. **单往返增量改错与验收（默认首选）**：直接执行 `devbox --run-id <RUN_ID> sync-exec --workdir . "<检查或测试命令>"`（等价于 `live_desktop_client.py --federated --run-id <RUN_ID> sync-exec --workdir . "<cmd>"`）。客户端自动将本地相对远端基线的改动（含未推送提交、暂存/未暂存改动、二进制 diff 与未跟踪新文件）gzip 压缩打包，复用本地握手与通道粘性缓存（0 GitHub API 查握手），在**单次往返**内完成远端幂等增量同步（仅回退脏文件，100% 保留未改文件 `mtime` 与 `target/` 增量缓存）并立即执行命令，彻底省去每轮 `git push` + `sync git_ref` + `exec` 的多次通信开销；桌面验收继续使用 `fs`、`screenshot`、`burst-shot`、`window`、`input`、`app`。
  3. **原地洁净合并主干终检**：准备合入 `main` 前，在当前活热机上执行 `sync merge_main`（强制校验 `git status --porcelain` 工作区洁净），原地跑通终检后再推送合并。
  4. **循环全程长持、收尾归还（`release`）而非测一次放一次**：同一条集成 PR 的整个 `Verify ↔ Fix` 多轮测修循环期间，必须**持续持有同一台热机租约不释放**（严禁测完一轮就 `release`、修完再重新 `acquire`，防止中途被抢机丢失温热 `target/` 缓存）；仅在终验全绿收尾、波次边界 `【自动续跑】` 交棒或用户主动 `handoff` 时，才统一执行 `release --owner <agent-id>`，洗净源码但**完整保留 `target/`** 并切回 `idle`；仅在主动缩容时调用 `shutdown`。
  5. **薄入口秒启与防退化红线**：`live-desktop.yml` 仅作**极薄快速启动入口**（已彻底移除 `startup_cmd`，严禁将编译、依赖安装或测试放进热机启动流程）；必须先启动热机至 `Session READY`，再由 Agent 在热机内部通过控制桥 `acquire -> git-sync -> exec -> release` 执行一切编译、预热与测试。**严禁**压低 `idle_timeout_minutes`（最低 15 分钟）或在跑完后直接 `gh run cancel` 强杀工作流（`transport=auto` 已支持 `cloudflared` + ETag `github-relay` 双通道无缝回退）。
  6. **本地单一真值改码与 GitHub REST API 省配额纪律**：
     - **本地单一真值与格式化一步回传**：所有入库改动（源码、测试、配置）一律在本地修改并通过 `devbox sync-exec` 同步（底层为 gzip 压缩的 `git diff --binary` + 未跟踪 `.tar.gz`，单次 raw 上限各 8 MiB）；格式化修复直接用 `devbox --run-id <ID> fmt-diff` 回传应用（或落盘 `~/.cache/autopilot/<run-slug>/fmt.patch` 供本地 `git apply`），`devbox exec` 仅用于 `/tmp/` 下不入库的临时排障探针。本地零编译符号核验优先使用 `rg`（未安装 `rg` 时回退 `git grep`）。
     - **压缩往返次数以保护 GitHub REST API 限额**：`cloudflared` 通道命中本地握手缓存时 `devbox sync-exec` 消耗 **0 次 GitHub REST API**；但一旦降级为 `github-relay`，**每一次** `devbox` 往返都会消耗约 3–4 次 REST API（上传 `cmd` + 下载 `resp` + 清理资产）。因此必须先在本地批量改完相关文件，再用 **1 次 `devbox sync-exec`** 执行复合验证命令（`clippy` + 定向 `nextest`），杜绝多文件 `fs write`、拆分 `sync` + `exec` 或远端脚本试错重跑；仅当改动超过 8 MiB 上限，或长链路迭代至阶段绿灯需推进 `@{u}` 基线避免重复打包大 diff 时，才执行 `git push` + `sync git_ref`。
- **生命周期与缓存保鲜**：默认 **20 分钟智能空闲自动关机**（命令执行期间暂停计时，任意控制请求重置计时，支持 `set-idle-timeout` 动态调整）；单机运行至 **330 分钟（5.5 小时）软上限**自动切入 `draining` 等当前命令完成后优雅退场（回执含 `max_duration_reached: true` 供接力）；退出阶段（`if: always()`）仅按 `Cargo.lock` 哈希回写第三方依赖缓存，严禁将工作区 `incremental` 目录写入平台缓存。

### E. Agent 三拍验证节奏（PR 快测门禁 + 30 分钟定时全量巡检）
- **第一拍 · 内循环（5～15 秒）**：改码调错期间在热机内只跑定向单测 `cargo nextest run --no-tests=fail --profile fast -p <crate> -E 'test(<module>)'`，不跑无关用例（定向过滤一律携带 `--no-tests=fail`，杜绝过滤器拼写错误时以 `0 tests run` 静默假绿）。
  - **单工单破坏性符号/常量核验规则**：凡单张工单删除或重命名公开枚举变体，或修改全局计数常量，离开内循环前必须运行 `cargo check -p <crate> --tests` 并配合 `rg`（未安装时回退 `git grep`）做全仓零残留引用核验。
- **第二拍 · PR 快测门禁（30～90 秒）**：合并前优先使用仓库提供的依赖闭包命令（如存在 `just test-affected-closure` 时优先调用）或 `just test-pr`（精确受影响 crate 与可选 `[[module_filter]]`、`[profile.pr]` 跳过 `slow_`/`gui_`/`e2e_`，同时自动以 `default` 档显式放行本次 PR 新增/修改的测试），避免手拼 `-p <crate>` 列表，并配套运行 `just clippy-affected` + `cargo fmt --all -- --check` + `just gate-check`。归还热机前可顺手执行 `pengj-templates-cli target prune --auto --dir .`，清掉陈旧增量会话并保住热依赖缓存。
- **第三拍 · 后台主干定时全量（每 30 分钟，零等待）**：`scheduled-full-sweep.yml` 先比对 `CI_FULL_GREEN_SHA`（无新提交 5 秒退出），有新提交时并行拉满多台热机跑完全量无头 + GUI + E2E 测试；变红时自动维护唯一 `ci:main-red` 追踪 Issue 供后续 Agent 感知。


<!-- PENGJ_TEMPLATE_END -->