#!/usr/bin/env python3
"""计算变更工作区文件的反向依赖 crate 闭包并执行精准增量 cargo nextest（支持 test-partitions.toml 排除、预构建与全量触发路径）。

Parses root `Cargo.toml` workspace members (and root `[package]` if present)
along with each member's `Cargo.toml` dependencies, maps changed files relative
to `--base` (default: `origin/main`) to their owning crates, computes the
transitive reverse-dependency closure, and prints or runs targeted `cargo`
commands.
"""

from __future__ import annotations

import argparse
from collections import deque
import json
import pathlib
import subprocess
import sys
import tempfile
import tomllib

DEFAULT_ROOT = pathlib.Path(__file__).resolve().parent.parent
ROOT_PACKAGE_TRIGGER_DIRS = ("src", "tests", "benches", "examples")
ROOT_PACKAGE_TRIGGER_FILES = ("Cargo.toml", "build.rs")


def run_git(root: pathlib.Path, args: list[str]) -> list[str]:
    """Run a git command in `root` and return non-empty lines."""
    proc = subprocess.run(
        [
            "git",
            "-c",
            "core.quotePath=false",
            "-c",
            "safe.directory=*",
            *args,
        ],
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        return []
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def resolve_base_ref(root: pathlib.Path, base: str) -> str | None:
    """Return `base` if it resolves to a valid local Git commit, else `None`."""
    commit_spec = base + "^{commit}"
    proc = subprocess.run(
        [
            "git",
            "-c",
            "safe.directory=*",
            "rev-parse",
            "--verify",
            "--quiet",
            commit_spec,
        ],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    return base if proc.returncode == 0 else None


def _expand_patterns(root: pathlib.Path, patterns: list[str]) -> set[pathlib.Path]:
    matched: set[pathlib.Path] = set()
    for pattern in patterns:
        norm = pattern.strip().rstrip("/")
        if not norm:
            continue
        if any(ch in norm for ch in "*?["):
            for p in sorted(root.glob(norm)):
                if p.is_dir():
                    matched.add(p.resolve())
        else:
            candidate = (root / norm).resolve()
            if candidate.is_dir():
                matched.add(candidate)
    return matched


def _is_hakari_crate(pkg_name: str, manifest: dict) -> bool:
    if pkg_name == "workspace-hack" or pkg_name.endswith("-workspace-hack"):
        return True
    meta = manifest.get("package", {}).get("metadata")
    return isinstance(meta, dict) and "hakari" in meta


def load_partition_config(
    root: pathlib.Path,
) -> tuple[set[str], set[str], list[str]]:
    """Read optional `.pengj-templates/test-partitions.toml` hints.

    Returns `(exclude_from_tests, prebuild_packages, full_run_paths)`.
    """
    cfg_path = root / ".pengj-templates" / "test-partitions.toml"
    if not cfg_path.is_file():
        return set(), set(), []
    try:
        with cfg_path.open("rb") as fh:
            data = tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError):
        return set(), set(), []

    excludes = {
        str(item).strip()
        for item in data.get("exclude_from_tests", [])
        if isinstance(item, str) and item.strip()
    }
    full_run_paths = [
        str(item).strip().replace("\\", "/").lstrip("./")
        for item in data.get("full_run_paths", [])
        if isinstance(item, str) and item.strip()
    ]
    prebuilds: set[str] = set()
    for part in data.get("partition", []):
        if not isinstance(part, dict):
            continue
        for pkg in part.get("prebuild_packages", []):
            if isinstance(pkg, str) and pkg.strip():
                prebuilds.add(pkg.strip())
    return excludes, prebuilds, full_run_paths


def load_workspace_graph(
    root: pathlib.Path,
) -> tuple[dict[str, pathlib.Path], dict[str, set[str]], set[str]]:
    """Parse root `Cargo.toml` and member manifests into a reverse-dep graph.

    Returns `(pkg_dirs, reverse_deps, auto_skip_crates)`.
    """
    root_resolved = root.resolve()
    root_manifest = root_resolved / "Cargo.toml"
    with root_manifest.open("rb") as fh:
        root_cfg = tomllib.load(fh)

    ws_cfg = root_cfg.get("workspace", {})
    member_globs: list[str] = (
        ws_cfg.get("members", []) if isinstance(ws_cfg, dict) else []
    )
    exclude_globs: list[str] = (
        ws_cfg.get("exclude", []) if isinstance(ws_cfg, dict) else []
    )

    excluded_dirs = _expand_patterns(root_resolved, exclude_globs)
    member_dirs: list[pathlib.Path] = []
    seen_dirs: set[pathlib.Path] = set()

    if isinstance(root_cfg.get("package"), dict) and root_cfg["package"].get("name"):
        member_dirs.append(root_resolved)
        seen_dirs.add(root_resolved)

    for mdir in sorted(_expand_patterns(root_resolved, member_globs)):
        if mdir in seen_dirs:
            continue
        if any(mdir == ex or ex in mdir.parents for ex in excluded_dirs):
            continue
        member_dirs.append(mdir)
        seen_dirs.add(mdir)

    pkg_dirs: dict[str, pathlib.Path] = {}
    raw_manifests: dict[str, dict] = {}
    auto_skip: set[str] = set()

    for mdir in member_dirs:
        manifest_path = mdir / "Cargo.toml"
        if not manifest_path.is_file():
            continue
        with manifest_path.open("rb") as fh:
            data = tomllib.load(fh)
        pkg_name = data.get("package", {}).get("name")
        if isinstance(pkg_name, str) and pkg_name:
            pkg_dirs[pkg_name] = mdir.relative_to(root_resolved)
            raw_manifests[pkg_name] = data
            if _is_hakari_crate(pkg_name, data):
                auto_skip.add(pkg_name)

    workspace_pkgs = set(pkg_dirs.keys())
    reverse_deps: dict[str, set[str]] = {pkg: set() for pkg in workspace_pkgs}

    def collect_dep_names(table: object) -> set[str]:
        found: set[str] = set()
        if not isinstance(table, dict):
            return found
        for dep_key, dep_val in table.items():
            actual_name = dep_key
            if isinstance(dep_val, dict) and isinstance(dep_val.get("package"), str):
                actual_name = dep_val["package"]
            if actual_name in workspace_pkgs:
                found.add(actual_name)
        return found

    for pkg_name, data in raw_manifests.items():
        deps: set[str] = set()
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            deps.update(collect_dep_names(data.get(section)))
        target_tbl = data.get("target")
        if isinstance(target_tbl, dict):
            for target_cfg in target_tbl.values():
                if isinstance(target_cfg, dict):
                    for section in (
                        "dependencies",
                        "dev-dependencies",
                        "build-dependencies",
                    ):
                        deps.update(collect_dep_names(target_cfg.get(section)))
        deps.discard(pkg_name)
        for dep in deps:
            reverse_deps[dep].add(pkg_name)

    return pkg_dirs, reverse_deps, auto_skip


def collect_changed_files(root: pathlib.Path, base: str) -> list[str]:
    """Collect deduplicated repo-relative changed file paths relative to `base`."""
    changed: set[str] = set()
    resolved = resolve_base_ref(root, base)
    if resolved is not None:
        changed.update(
            run_git(
                root,
                ["diff", "--name-only", "--diff-filter=ACMRD", f"{resolved}...HEAD"],
            )
        )
    else:
        print(
            f"affected_closure: warning: base ref '{base}' not found; "
            "falling back to working-tree and index changes only.",
            file=sys.stderr,
        )

    changed.update(run_git(root, ["diff", "--name-only", "--diff-filter=ACMRD"]))
    changed.update(
        run_git(root, ["diff", "--cached", "--name-only", "--diff-filter=ACMRD"])
    )
    changed.update(run_git(root, ["ls-files", "--others", "--exclude-standard"]))
    return sorted(changed)


def matches_full_run_paths(
    changed_files: list[str], full_run_paths: list[str]
) -> bool:
    """Return True if any changed file matches a configured full-run trigger path."""
    if not full_run_paths:
        return False
    for rel_path in changed_files:
        norm = rel_path.replace("\\", "/").lstrip("./")
        for trigger in full_run_paths:
            if trigger.endswith("/"):
                if norm.startswith(trigger):
                    return True
            elif norm == trigger or norm.startswith(trigger + "/"):
                return True
    return False


def _belongs_to_root_package(norm_path: str) -> bool:
    if norm_path in ROOT_PACKAGE_TRIGGER_FILES:
        return True
    return any(
        norm_path.startswith(d + "/") for d in ROOT_PACKAGE_TRIGGER_DIRS
    )


def map_files_to_crates(
    changed_files: list[str], pkg_dirs: dict[str, pathlib.Path]
) -> set[str]:
    """Map repo-relative file paths to owning workspace crates via longest prefix."""
    non_root: list[tuple[str, str]] = []
    root_pkg: str | None = None
    for pkg, rel in pkg_dirs.items():
        posix = rel.as_posix().rstrip("/")
        if posix in ("", "."):
            root_pkg = pkg
        else:
            non_root.append((pkg, posix))

    non_root.sort(key=lambda item: len(item[1]), reverse=True)

    direct: set[str] = set()
    for rel_path in changed_files:
        norm = rel_path.replace("\\", "/").lstrip("./")
        matched = False
        for pkg, prefix in non_root:
            if norm == prefix or norm.startswith(prefix + "/"):
                direct.add(pkg)
                matched = True
                break
        if not matched and root_pkg is not None and _belongs_to_root_package(norm):
            direct.add(root_pkg)
    return direct


def compute_closure(
    direct_crates: set[str], reverse_deps: dict[str, set[str]]
) -> list[str]:
    """Compute sorted transitive reverse-dependency closure from `direct_crates`."""
    visited: set[str] = set(direct_crates)
    queue: deque[str] = deque(sorted(direct_crates))
    while queue:
        cur = queue.popleft()
        for dependent in sorted(reverse_deps.get(cur, set())):
            if dependent not in visited:
                visited.add(dependent)
                queue.append(dependent)
    return sorted(visited)


def build_commands(
    closure: list[str],
    *,
    use_bque: bool = False,
    skip_crates: set[str] | None = None,
    prebuild_crates: set[str] | None = None,
    check_bin_crates: set[str] | None = None,
    profile: str | None = None,
) -> list[list[str]]:
    """Construct exact cargo commands for the computed reverse-dependency closure."""
    prefix = ["bque", "run", "--"] if use_bque else []
    skip = skip_crates or set()
    prebuild = prebuild_crates or set()
    check_bins = check_bin_crates or set()
    commands: list[list[str]] = []

    for pkg in sorted(p for p in closure if p in prebuild):
        commands.append([*prefix, "cargo", "build", "-p", pkg])

    test_crates = [
        pkg for pkg in closure if pkg not in skip and pkg not in check_bins
    ]
    if test_crates:
        cmd = [*prefix, "cargo", "nextest", "run", "--no-tests=fail"]
        if profile:
            cmd.extend(["--profile", profile])
        cmd.extend(["--lib", "--tests"])
        for pkg in test_crates:
            cmd.extend(["-p", pkg])
        commands.append(cmd)

    for pkg in sorted(p for p in closure if p in check_bins):
        commands.append([*prefix, "cargo", "check", "-p", pkg, "--bin", pkg])

    return commands


def run_self_test() -> None:
    """Offline self-test verifying workspace graph, closure, and config wiring."""
    with tempfile.TemporaryDirectory(prefix="affected-closure-test-") as tmp:
        root = pathlib.Path(tmp)
        (root / "Cargo.toml").write_text(
            '[package]\nname = "demo-app"\nversion = "0.1.0"\n\n'
            "[workspace]\n"
            'members = ["crates/*"]\n'
            'exclude = ["submodules/*"]\n\n'
            "[dependencies]\n"
            'demo-mid = { path = "crates/mid" }\n',
            encoding="utf-8",
        )
        for rel, body in [
            (
                "crates/core/Cargo.toml",
                '[package]\nname = "demo-core"\nversion = "0.1.0"\n',
            ),
            (
                "crates/mid/Cargo.toml",
                '[package]\nname = "demo-mid"\nversion = "0.1.0"\n'
                '[dependencies]\ndemo-core = { path = "../core" }\n',
            ),
            (
                "crates/hack/Cargo.toml",
                '[package]\nname = "demo-workspace-hack"\nversion = "0.1.0"\n'
                '[dependencies]\ndemo-core = { path = "../core" }\n',
            ),
            (
                "crates/guest/Cargo.toml",
                '[package]\nname = "demo-guest"\nversion = "0.1.0"\n'
                '[dependencies]\ndemo-core = { path = "../core" }\n',
            ),
            (
                "submodules/ext/Cargo.toml",
                '[package]\nname = "ext-sub"\nversion = "0.1.0"\n',
            ),
            (
                ".pengj-templates/test-partitions.toml",
                'exclude_from_tests = ["demo-guest"]\n'
                'full_run_paths = ["Cargo.lock"]\n\n'
                "[[partition]]\n"
                'name = "core"\n'
                'packages = ["demo-core", "demo-mid"]\n'
                'prebuild_packages = ["demo-guest"]\n',
            ),
        ]:
            target = root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(body, encoding="utf-8")

        pkg_dirs, rev_deps, auto_skip = load_workspace_graph(root)
        assert "ext-sub" not in pkg_dirs, "excluded submodule must not be indexed"
        assert "demo-workspace-hack" in auto_skip

        excludes, prebuilds, full_paths = load_partition_config(root)
        assert excludes == {"demo-guest"}
        assert prebuilds == {"demo-guest"}
        assert full_paths == ["Cargo.lock"]

        direct = map_files_to_crates(
            ["crates/core/src/lib.rs", "docs/readme.md"], pkg_dirs
        )
        assert direct == {"demo-core"}, f"unexpected direct crates: {direct}"

        closure = compute_closure(direct, rev_deps)
        assert closure == [
            "demo-app",
            "demo-core",
            "demo-guest",
            "demo-mid",
            "demo-workspace-hack",
        ], f"unexpected closure: {closure}"

        cmds = build_commands(
            closure,
            use_bque=False,
            skip_crates=auto_skip | excludes,
            prebuild_crates=prebuilds,
            profile="pr",
        )
        assert cmds[0] == ["cargo", "build", "-p", "demo-guest"]
        assert cmds[1] == [
            "cargo",
            "nextest",
            "run",
            "--no-tests=fail",
            "--profile",
            "pr",
            "--lib",
            "--tests",
            "-p",
            "demo-app",
            "-p",
            "demo-core",
            "-p",
            "demo-mid",
        ]
        assert matches_full_run_paths(["Cargo.lock"], full_paths)
        assert not matches_full_run_paths(["docs/note.md"], full_paths)
    print("[OK] affected_closure.py self-test passed")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Compute reverse-dependency crate closure from git diff and run "
            "targeted cargo nextest."
        )
    )
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=DEFAULT_ROOT,
        help="Repository root directory (default: parent of scripts/).",
    )
    parser.add_argument(
        "--base",
        default="origin/main",
        help="Git base ref for diff calculation (default: origin/main).",
    )
    parser.add_argument(
        "--crates",
        nargs="+",
        help="Explicitly specify seed crate(s) instead of reading git diff.",
    )
    parser.add_argument(
        "--exclude",
        nargs="*",
        default=[],
        help="Additional crate name(s) to exclude from cargo nextest.",
    )
    parser.add_argument(
        "--prebuild",
        nargs="*",
        default=[],
        help="Additional crate name(s) to build via `cargo build -p` before nextest.",
    )
    parser.add_argument(
        "--check-bin",
        nargs="*",
        default=[],
        help="Crate name(s) guarded via `cargo check -p <pkg> --bin <pkg>` instead of nextest.",
    )
    parser.add_argument(
        "--profile",
        default=None,
        help="Optional cargo nextest profile (e.g. pr, fast, default).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print affected crates and commands without executing them.",
    )
    parser.add_argument(
        "--bque",
        action="store_true",
        help="Wrap cargo commands with `bque run --` (for Windows hosts).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Emit machine-readable JSON summary.",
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

    root = args.root.resolve()
    pkg_dirs, reverse_deps, auto_skip = load_workspace_graph(root)
    cfg_excludes, cfg_prebuilds, full_run_paths = load_partition_config(root)

    full_run_triggered = False
    if args.crates:
        unknown = [c for c in args.crates if c not in pkg_dirs]
        if unknown:
            print(
                f"affected_closure: unknown workspace crate(s): {', '.join(unknown)}",
                file=sys.stderr,
            )
            return 2
        direct = set(args.crates)
    else:
        changed_files = collect_changed_files(root, args.base)
        if matches_full_run_paths(changed_files, full_run_paths):
            full_run_triggered = True
            direct = set(pkg_dirs.keys())
        else:
            direct = map_files_to_crates(changed_files, pkg_dirs)

    if not direct:
        if args.as_json:
            print(
                json.dumps(
                    {
                        "direct_crates": [],
                        "affected_closure": [],
                        "full_run_triggered": False,
                        "commands": [],
                    },
                    indent=2,
                )
            )
        else:
            print(
                f"affected_closure: no workspace crates changed relative to {args.base}."
            )
        return 0

    closure = compute_closure(direct, reverse_deps)
    commands = build_commands(
        closure,
        use_bque=args.bque,
        skip_crates=auto_skip | cfg_excludes | set(args.exclude),
        prebuild_crates=cfg_prebuilds | set(args.prebuild),
        check_bin_crates=set(args.check_bin),
        profile=args.profile,
    )

    if args.as_json:
        print(
            json.dumps(
                {
                    "direct_crates": sorted(direct),
                    "affected_closure": closure,
                    "full_run_triggered": full_run_triggered,
                    "commands": commands,
                },
                indent=2,
            )
        )
    else:
        if full_run_triggered:
            print("affected_closure: full-run path matched; expanding to all workspace crates.")
        print(f"direct crates ({len(direct)}): {', '.join(sorted(direct))}")
        print(f"affected closure ({len(closure)}): {', '.join(closure)}")
        for cmd in commands:
            print(f"cmd: {' '.join(cmd)}")

    if args.dry_run:
        return 0

    for cmd in commands:
        proc = subprocess.run(cmd, cwd=root, check=False)
        if proc.returncode != 0:
            return proc.returncode
    return 0


if __name__ == "__main__":
    raise SystemExit(main())