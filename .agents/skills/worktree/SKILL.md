---
name: worktree
description: >-

  多工作树并行开发与共享编译目录。涵盖一条命令新建工作树（分支 + 同级目录 + 子模块补齐）、共享目录如何推导并注入为 `CARGO_TARGET_DIR`、如何验证真的生效、产物互相覆盖的红线，以及 `cargo clean` 的波及范围。当需要并行开工作树、发现工作树里编译变慢、磁盘被重复 target 目录撑爆，或怀疑共享目录已静默退化成独立目录时使用。
  Triggers: worktree, git worktree, 工作树, 共享编译目录, 共享 target, CARGO_TARGET_DIR, 重复编译, 磁盘占用, 产物覆盖, wt-create, wt-check, wt-target.

---

<!-- PENGJ_TEMPLATE_START -->

# worktree —— 多工作树共享编译目录

本项目用 git 工作树做并行开发，所有工作树都编译到**主工作树的 `target/`**：依赖只编译一次，不必每个工作树各编一遍；产物仍留在项目自己的目录树里，不会堆到系统级共享目录。

## 新建工作树

```sh
just wt-create feature-a
```

一条命令建分支、建同级目录（`<主仓名>-feature-a`，与主仓同级）、接线共享编译目录，并通过仓库初始化入口把子模块补齐。目录或分支已存在时它直接报错——不复用、不覆盖已有工作树。

在带子模块的仓库中手动使用 `git worktree add` 新建工作树时，先探测主仓子模块是否为浅克隆（`git -C <主仓子模块路径> rev-parse --is-shallow-repository` 为 `true`，或其 git 目录下存在 `shallow` 文件）。非浅克隆时传 `--reference` 指向主仓本地 `.git/modules/<name>` 对象库（或 `<主仓子模块路径>`），避免通过网络重复克隆子模块；主仓子模块为浅克隆时跳过 `--reference`，改用 `--depth 1` 初始化：

```sh
# 非浅克隆子模块：复用主仓本地 .git/modules/ 对象库（免网络重复克隆）
git submodule update --init --reference <主仓路径>/.git/modules/<name> -- <子模块路径>

# 浅克隆子模块（或默认轻量初始化）：跳过 --reference
git submodule update --init --depth 1
```

## 清理工作树

当链接工作树内存在已初始化的子模块时，`git worktree remove` 可能报错失败。清理工作树一律使用子模块安全移除模板：

```sh
git worktree remove --force <path> || (rm -rf <path> && git worktree prune)
```

## 共享目录怎么来的

路径**就是主工作树的 `target/`**。判定方式是比对 `git rev-parse --git-dir` 与 `--git-common-dir`：两者相等说明自己就是主工作树（普通仓库、子模块、`--separate-git-dir` 都属于这态），取 `--show-toplevel`；只有链接工作树才读 `git worktree list --porcelain` 的第一条。因此同一仓库的所有工作树推出同一个值——你站在特性分支的工作树里，算出来的是主工作树的路径，不是它自己的。`just` 构建配方把它注入为 `CARGO_TARGET_DIR`，自检读的是同一个值——推导逻辑只有一份。

别把「`worktree list` 的第一条」当成完整规则：在子模块里那条命令报出来的是 **gitdir**（`.git/modules/<name>`），照它推导会把产物写进仓库的 git 目录。

正因为主工作树的 `target/` 本身就是共享目录，在那里裸跑 `cargo build` 根本不需要注入；被重定向的只有链接工作树。

```sh
just wt-target    # 打印共享目录
just wt-check     # 校验：存在、可写、没有被指向别处的覆盖值
just wt-fix       # 缺失时创建（只补缺、不覆盖）
```

**不要**在 `.cargo/config.toml` 里写 `target-dir`：那个文件由模板做结构化合并，与你自己写的同名表头撞车会让整文件不予写盘。也不要手工建 NTFS Junction 或符号链接——无法被校验的链接正是会静默退化的那一种。

## 红线：最终产物会被覆盖

中间产物可以安全共享（Cargo 的指纹机制保证一致）。**最终二进制在共享目录里路径固定，两个工作树同时构建会互相覆盖产物——主工作树自己的构建同样会覆盖。**

隔离是项目的决定，不是模板的：把产物复制出共享目录，或自己配置输出目录。不要假设 `target/release/<二进制>` 属于你当前所在的工作树。

## 代价：`cargo clean` 会波及所有工作树

共享目录就在主工作树里，所以在那里跑 `cargo clean`（或 `git clean -xdf`）会删掉**所有**工作树的中间产物，每个都得全量重建。请把清理当成仓库级操作；只想重建自己的 crate，就 `touch` 一个源文件。

## 编译变慢时

共享目录悄悄退化成独立目录，表现就是「编译好像慢了一点」。先跑 `just wt-check`：它会报告缺失、不可写与被覆盖三种状态，而不是让你猜。`just doctor --fix` 也会在目录缺失时创建它。

<!-- PENGJ_TEMPLATE_END -->


<!-- 项目专属区域：模板更新只替换上方托管块，本区域归项目所有、完整保留。 -->
## 项目专属工作树说明

> 在此记录：本项目有哪些工作树、各自负责什么，运行产物如何隔离，以及任何无法自动推导的按工作树配置。
