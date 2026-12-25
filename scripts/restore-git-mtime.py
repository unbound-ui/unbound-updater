#!/usr/bin/env python3
"""将 Git 主仓库及所有已初始化子模块的受控文件 mtime 恢复为各自 HEAD 提交时间戳，消除 build.rs 缓存误触重建。

Background:
Cargo's `-Z checksum-freshness` / content fingerprinting only covers `rustc`
source inputs and does not apply to `build.rs` `cargo:rerun-if-changed` checks,
which still compare file mtime against `invoked.timestamp`. Fresh CI checkouts
stamp every tracked file (including submodules) with the current wall-clock
time, causing crates with `build.rs` to rerun and cascade-rebuild downstream
crates even when `target/` is restored from cache.

Normalizing each Git repository's tracked files to its `HEAD` commit timestamp
works even on shallow clones (`fetch-depth: 1`):
- Unchanged repositories/submodules keep mtimes strictly older than the cached
  `invoked.timestamp`, eliminating spurious rebuilds;
- Advancing a repository or submodule to a new commit yields a newer timestamp,
  reliably triggering rebuilds when needed.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def _run_git(repo_dir: Path, args: list[str]) -> bytes:
    res = subprocess.run(
        [
            "git",
            "-c",
            "core.quotePath=false",
            "-c",
            "safe.directory=*",
            "-C",
            str(repo_dir),
            *args,
        ],
        capture_output=True,
        check=True,
    )
    return res.stdout


def discover_submodules(root: Path) -> list[Path]:
    """Discover all initialized submodule directories recursively."""
    if not (root / ".gitmodules").is_file():
        return []
    out = _run_git(root, ["submodule", "status", "--recursive"]).decode(
        "utf-8", errors="replace"
    )
    submodules: list[Path] = []
    for raw_line in out.splitlines():
        line = raw_line.rstrip("\r\n")
        if not line:
            continue
        # Format: `<prefix 1 char><40-hex sha> <path>[ (<describe>)]`
        # Prefix `-` means uninitialized; skip it.
        if line[0] == "-":
            continue
        rest = line[1:].strip()
        parts = rest.split(" ", 1)
        if len(parts) < 2:
            continue
        path_part = parts[1]
        # Strip optional trailing ` (heads/main)` / ` (v1.0)` description.
        if " (" in path_part and path_part.endswith(")"):
            path_part = path_part.rsplit(" (", 1)[0]
        sub_path = (root / path_part).resolve()
        if sub_path.is_dir():
            submodules.append(sub_path)
    return submodules


def restore_repo_mtime(repo_dir: Path) -> tuple[int, int]:
    """Set mtime of all tracked regular files in `repo_dir` to HEAD commit time.

    Returns `(commit_ts, updated_file_count)`.
    """
    ts_raw = _run_git(repo_dir, ["log", "-1", "--format=%ct"]).decode("ascii").strip()
    commit_ts = int(ts_raw)
    tracked_raw = _run_git(repo_dir, ["ls-files", "-z"])
    updated = 0
    for rel_bytes in tracked_raw.split(b"\x00"):
        if not rel_bytes:
            continue
        rel = rel_bytes.decode("utf-8", errors="replace")
        full = repo_dir / rel
        # Skip symlinks and submodule gitlink directories.
        if full.is_symlink() or not full.is_file():
            continue
        try:
            os.utime(full, (commit_ts, commit_ts))
            updated += 1
        except OSError:
            continue
    return commit_ts, updated


def restore_workspace_mtime(root: Path) -> tuple[int, int]:
    repos = [root.resolve(), *discover_submodules(root)]
    total_files = 0
    for repo in repos:
        _, count = restore_repo_mtime(repo)
        total_files += count
    return len(repos), total_files


def run_self_test() -> None:
    with tempfile.TemporaryDirectory(prefix="restore-git-mtime-test-") as tmp:
        repo = Path(tmp) / "repo"
        repo.mkdir()
        env = os.environ.copy()
        env.update(
            {
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
                "GIT_AUTHOR_DATE": "1700000000 +0000",
                "GIT_COMMITTER_DATE": "1700000000 +0000",
            }
        )
        subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True, env=env)
        sample = repo / "hello.txt"
        sample.write_text("hello\n", encoding="utf-8")
        untracked = repo / "scratch.txt"
        untracked.write_text("scratch\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo), "add", "hello.txt"], check=True, env=env)
        subprocess.run(
            ["git", "-C", str(repo), "commit", "-q", "-m", "init"],
            check=True,
            env=env,
        )
        # Simulate checkout stamping current wall-clock time.
        now = time.time()
        os.utime(sample, (now, now))
        assert int(sample.stat().st_mtime) != 1700000000

        repo_count, file_count = restore_workspace_mtime(repo)
        assert repo_count == 1, f"expected 1 repo, got {repo_count}"
        assert file_count == 1, f"expected 1 file, got {file_count}"
        assert int(sample.stat().st_mtime) == 1700000000
        assert int(untracked.stat().st_mtime) != 1700000000
    print("[OK] restore-git-mtime.py self-test passed")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Restore mtime of tracked files in the root Git repository and "
            "initialized submodules to their HEAD commit timestamps."
        )
    )
    parser.add_argument(
        "--root",
        default=".",
        help="Git repository root directory (default: current working directory).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline self-test and exit.",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        run_self_test()
        return 0

    t0 = time.monotonic()
    root = Path(args.root).resolve()
    repo_count, file_count = restore_workspace_mtime(root)
    elapsed = time.monotonic() - t0
    print(
        f"[OK] Restored Git HEAD commit mtime: {repo_count} repo(s), {file_count} file(s) in {elapsed:.2f}s",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())