#!/usr/bin/env python3
"""Cross-platform repository creation and bootstrap script for pengj-templates.

Creates a GitHub repository (personal or organization), scaffolds it with
pengj-templates-cli using Project Archetype Presets (rust-cli,
rust-lib-workspace, rust-desktop-app) x visibility (public / private) with
optional extra overlay layers or explicit layer overrides, configures GitHub
settings (Issues + delete_branch_on_merge), applies Matt Pocock engineering
skills setup (docs/agents/*, GLOSSARY.md, docs/adr/, AGENTS.md section, and
managed labels), optionally writes a clean comment-free minimal
`hello pengj-templates` Rust entrypoint, commits, and pushes.

Zero third-party dependencies (Python 3 standard library only).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

BASE_LAYERS = ("common", "just", "gate", "ci", "agent", "vscode")
RUST_DEFAULT_LAYERS = ("worktree", "bque")

ARCHETYPE_CHOICES = ("rust-cli", "rust-lib-workspace", "rust-desktop-app")

ARCHETYPE_LAYERS: dict[str, dict[str, tuple[str, ...]]] = {
    "rust-cli": {
        "public": BASE_LAYERS + RUST_DEFAULT_LAYERS + ("rust", "rust-ci", "release", "auto-release"),
        "private": BASE_LAYERS + RUST_DEFAULT_LAYERS + ("rust", "ci-worker", "auto-release"),
    },
    "rust-lib-workspace": {
        "public": BASE_LAYERS + RUST_DEFAULT_LAYERS + ("rust-workspace", "rust-ci", "release", "auto-release"),
        "private": BASE_LAYERS + RUST_DEFAULT_LAYERS + ("rust-workspace", "ci-worker", "auto-release"),
    },
    "rust-desktop-app": {
        "public": BASE_LAYERS
        + RUST_DEFAULT_LAYERS
        + ("rust-workspace", "visual-delivery", "delta-release", "rust-ci", "release", "auto-release"),
        "private": BASE_LAYERS
        + RUST_DEFAULT_LAYERS
        + ("rust-workspace", "visual-delivery", "delta-release", "ci-worker", "auto-release"),
    },
}

MANAGED_LABELS = [
    ("spec", "5319e7", "Parent specification issue", "\u7236\u7ea7\u89c4\u683c\u8bf4\u660e\uff08Spec\uff09issue"),
    ("ticket:feat", "0e8a16", "Implementation ticket: new feature", "\u5b9e\u65bd\u5de5\u5355\uff1a\u65b0\u7279\u6027"),
    ("ticket:fix", "d93f0b", "Implementation ticket: bug fix", "\u5b9e\u65bd\u5de5\u5355\uff1a\u7f3a\u9677\u4fee\u590d"),
    ("ticket:refactor", "1d76db", "Implementation ticket: refactoring", "\u5b9e\u65bd\u5de5\u5355\uff1a\u91cd\u6784"),
    ("ticket:perf", "0052cc", "Implementation ticket: performance optimization", "\u5b9e\u65bd\u5de5\u5355\uff1a\u6027\u80fd\u4f18\u5316"),
    ("ticket:test", "006b75", "Implementation ticket: testing and verification", "\u5b9e\u65bd\u5de5\u5355\uff1a\u6d4b\u8bd5\u4e0e\u95e8\u7981\u9a8c\u6536"),
    ("ticket:docs", "0075ca", "Implementation ticket: documentation and ADR", "\u5b9e\u65bd\u5de5\u5355\uff1a\u6587\u6863\u3001\u672f\u8bed\u8868\u4e0e ADR"),
    ("ticket:chore", "cfd3d7", "Implementation ticket: build, CI, or maintenance", "\u5b9e\u65bd\u5de5\u5355\uff1a\u6784\u5efa\u3001CI \u6216\u7ef4\u62a4"),
    ("wayfinder:map", "5319e7", "Wayfinder decision map", "Wayfinder \u51b3\u7b56\u4e3b\u5730\u56fe"),
    ("wayfinder:research", "0075ca", "Wayfinder research ticket", "Wayfinder \u8c03\u7814\u5de5\u5355"),
    ("wayfinder:prototype", "fbca04", "Wayfinder prototype ticket", "Wayfinder \u539f\u578b\u5de5\u5355"),
    ("wayfinder:grilling", "d876e3", "Wayfinder grilling ticket", "Wayfinder \u8ffd\u95ee\u51b3\u7b56\u5de5\u5355"),
    ("wayfinder:task", "0e8a16", "Wayfinder prerequisite task", "Wayfinder \u524d\u7f6e\u4efb\u52a1\u5de5\u5355"),
    ("bug", "d73a4a", "Standalone bug report", "\u72ec\u7acb\u7f3a\u9677\u62a5\u544a"),
    ("ready-for-human", "fbca04", "Requires human implementation or decision", "\u9700\u4eba\u7c7b\u4eb2\u81ea\u5b9e\u73b0\u6216\u62cd\u677f\uff08\u9ed8\u8ba4\u5de5\u5355\u5f52 Agent\uff09"),
    ("needs-info", "d876e3", "Waiting for more information", "\u4fe1\u606f\u4e0d\u8db3\uff0c\u7b49\u5f85\u8865\u5145"),
    ("needs-triage", "ededed", "Needs maintainer triage", "\u5916\u90e8\u6216\u672a\u6574\u7406 issue\uff0c\u7b49\u5f85\u7ef4\u62a4\u8005\u8bc4\u4f30"),
]

DEPRECATED_LABELS = {
    "enhancement",
    "documentation",
    "duplicate",
    "invalid",
    "question",
    "good first issue",
    "help wanted",
    "accessibility",
    "wontfix",
    "ready-for-agent",
}


def parse_csv_layers(raw: str) -> list[str]:
    result: list[str] = []
    seen: set[str] = set()
    for part in raw.split(","):
        item = part.strip()
        if item and item not in seen:
            seen.add(item)
            result.append(item)
    return result


def resolve_layer_plan(args: argparse.Namespace) -> dict:
    explicit_layers = parse_csv_layers(args.layers)
    extra_layers = parse_csv_layers(args.extra_layers)
    use_ci_worker = (args.visibility == "private") if args.ci_worker is None else bool(args.ci_worker)

    if args.archetype:
        archetype: str | None = args.archetype
        overlay_layers = list(dict.fromkeys(explicit_layers + extra_layers))
    elif explicit_layers:
        archetype = None
        overlay_layers = list(dict.fromkeys(explicit_layers + extra_layers))
    else:
        archetype = "rust-lib-workspace" if args.workspace else "rust-cli"
        overlay_layers = extra_layers

    if archetype is not None:
        base = list(ARCHETYPE_LAYERS[archetype][args.visibility])
        resolved = list(base)
        for layer in overlay_layers:
            if layer not in resolved:
                resolved.append(layer)
        if use_ci_worker and "ci-worker" not in resolved:
            resolved.append("ci-worker")
            if "ci-worker" not in overlay_layers:
                overlay_layers.append("ci-worker")
        return {
            "mode": "archetype",
            "archetype": archetype,
            "extra_layers": overlay_layers,
            "resolved_layers": resolved,
            "use_ci_worker": use_ci_worker,
        }

    resolved = list(overlay_layers)
    if use_ci_worker and "ci-worker" not in resolved:
        resolved.append("ci-worker")
    return {
        "mode": "explicit-layers",
        "archetype": None,
        "extra_layers": [],
        "resolved_layers": resolved,
        "use_ci_worker": use_ci_worker,
    }


def load_token() -> str:
    for env_key in ("GH_TOKEN", "GITHUB_TOKEN"):
        val = os.environ.get(env_key, "").strip()
        if val:
            return val
    token_file = Path.home() / ".config" / "gh_token"
    if token_file.is_file():
        val = token_file.read_text(encoding="utf-8").strip()
        if val:
            return val
    gh_bin = shutil.which("gh")
    if gh_bin:
        res = subprocess.run([gh_bin, "auth", "token"], capture_output=True, text=True)
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip()
    raise RuntimeError(
        "No GitHub token found. Set GH_TOKEN / GITHUB_TOKEN, run `gh auth login`, "
        "or store a token in ~/.config/gh_token."
    )


def github_api(
    method: str,
    path: str,
    token: str,
    payload: dict | None = None,
    allow_status: tuple[int, ...] = (),
) -> tuple[int, dict | list | None]:
    url = f"https://api.github.com{path}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "pengj-templates-repo-create",
    }
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req) as resp:
            body = resp.read().decode("utf-8")
            return resp.status, json.loads(body) if body else None
    except urllib.error.HTTPError as err:
        body = err.read().decode("utf-8", errors="replace")
        if err.code in allow_status:
            try:
                return err.code, json.loads(body) if body else None
            except json.JSONDecodeError:
                return err.code, {"raw": body}
        raise RuntimeError(f"GitHub API {method} {path} failed ({err.code}): {body}") from err


def ensure_github_repo(
    owner: str,
    name: str,
    visibility: str,
    description: str,
    has_issues: bool,
    delete_branch_on_merge: bool,
    token: str,
) -> dict:
    code, existing = github_api("GET", f"/repos/{owner}/{name}", token, allow_status=(404,))
    if code == 200 and isinstance(existing, dict):
        print(f"[repo-create] Repository {owner}/{name} already exists; updating settings.")
    else:
        _, me = github_api("GET", "/user", token)
        assert isinstance(me, dict)
        is_user = me.get("login", "").lower() == owner.lower()
        create_path = "/user/repos" if is_user else f"/orgs/{owner}/repos"
        payload = {
            "name": name,
            "description": description,
            "private": visibility == "private",
            "has_issues": has_issues,
            "auto_init": False,
            "delete_branch_on_merge": delete_branch_on_merge,
        }
        _, existing = github_api("POST", create_path, token, payload=payload)
        assert isinstance(existing, dict)
        print(f"[repo-create] Created GitHub repository: {existing.get('html_url')}")

    patch_payload = {
        "has_issues": has_issues,
        "delete_branch_on_merge": delete_branch_on_merge,
    }
    if description:
        patch_payload["description"] = description
    _, updated = github_api("PATCH", f"/repos/{owner}/{name}", token, payload=patch_payload)
    assert isinstance(updated, dict)
    return updated


def ensure_triage_labels(owner: str, name: str, token: str, repo_lang: str = "zh") -> None:
    for label_name, color, desc_en, desc_zh in MANAGED_LABELS:
        desc = desc_zh if repo_lang == "zh" else desc_en
        code, _ = github_api(
            "POST",
            f"/repos/{owner}/{name}/labels",
            token,
            payload={"name": label_name, "color": color, "description": desc},
            allow_status=(422,),
        )
        if code == 422:
            github_api(
                "PATCH",
                f"/repos/{owner}/{name}/labels/{label_name}",
                token,
                payload={"color": color, "description": desc},
                allow_status=(404,),
            )
    _, existing = github_api("GET", f"/repos/{owner}/{name}/labels?per_page=100", token)
    if isinstance(existing, list):
        for lb in existing:
            lb_name = lb.get("name", "")
            lower = lb_name.lower()
            if lower.startswith("autorelease:"):
                continue
            if lower in DEPRECATED_LABELS:
                github_api(
                    "DELETE",
                    f"/repos/{owner}/{name}/labels/{urllib.request.quote(lb_name, safe='')}",
                    token,
                    allow_status=(404,),
                )
    print(f"[repo-create] Ensured {len(MANAGED_LABELS)} managed labels ({repo_lang}) on {owner}/{name}.")


def resolve_ci_worker_repo(owner: str, override: str = "") -> str:
    if override.strip():
        return override.strip()
    return f"{owner}/ci-worker"


def ensure_ci_worker_registration(
    owner: str,
    name: str,
    token: str,
    ci_worker_repo: str = "",
) -> str:
    """Ensure `<owner>/ci-worker` exists (forking upstream for new orgs) and
    register `<owner>/<name>` in its `TARGET_REPOS` Actions variable."""
    worker_repo = resolve_ci_worker_repo(owner, ci_worker_repo)
    target_full = f"{owner}/{name}"

    code, _ = github_api("GET", f"/repos/{worker_repo}", token, allow_status=(404,))
    forked_new = False
    if code == 404:
        worker_owner, worker_name = worker_repo.split("/", 1)
        if worker_owner.lower() != "pengjiaxusz":
            print(f"[repo-create] Forking pengjiaxusz/ci-worker into {worker_repo}...")
            github_api(
                "POST",
                "/repos/pengjiaxusz/ci-worker/forks",
                token,
                payload={"organization": worker_owner, "name": worker_name},
                allow_status=(202, 422),
            )
            forked_new = True
            for _ in range(10):
                rc, _ = github_api("GET", f"/repos/{worker_repo}", token, allow_status=(404,))
                if rc == 200:
                    break
                time.sleep(2)
        else:
            raise RuntimeError(f"Expected upstream ci-worker repository {worker_repo} to exist.")

    var_path = f"/repos/{worker_repo}/actions/variables/TARGET_REPOS"
    vcode, vdata = github_api("GET", var_path, token, allow_status=(404,))
    existing: list[str] = []
    if vcode == 200 and isinstance(vdata, dict):
        raw_val = str(vdata.get("value") or "")
        for line in raw_val.splitlines():
            for item in line.replace(",", " ").split():
                item = item.strip()
                if item and item.lower() not in {e.lower() for e in existing}:
                    existing.append(item)

    if target_full.lower() not in {e.lower() for e in existing}:
        existing.append(target_full)
        new_value = "\n".join(existing)
        if vcode == 404:
            github_api(
                "POST",
                f"/repos/{worker_repo}/actions/variables",
                token,
                payload={"name": "TARGET_REPOS", "value": new_value},
            )
        else:
            github_api(
                "PATCH",
                var_path,
                token,
                payload={"name": "TARGET_REPOS", "value": new_value},
            )
        print(f"[repo-create] Registered {target_full} in {worker_repo} variable TARGET_REPOS.")
    else:
        print(f"[repo-create] {target_full} is already registered in {worker_repo} variable TARGET_REPOS.")

    if forked_new:
        print(
            f"[repo-create] Note: {worker_repo} was newly forked. Complete one-time org setup:\n"
            f"  1. Install the pengj-ci-worker-bot GitHub App on {worker_repo.split('/', 1)[0]} (grant access to private repos).\n"
            f"  2. Configure CI_APP_ID and CI_APP_PRIVATE_KEY secrets on {worker_repo} (or org secrets).\n"
            f"  3. Add {worker_repo} to pengjiaxusz/ci-worker/.github/workflows/sync-forks.yml for upstream sync."
        )
    return worker_repo


def remove_local_workflows(repo_dir: Path, worker_repo: str) -> list[str]:
    """Remove local .github/workflows/*.yml(yaml) in private repos proxied via ci-worker.

    Preserves .github/pull_request_template.md, .github/rulesets/,
    .pengj-templates/test-partitions.toml, and .pengj-templates/ci-worker.toml.
    """
    workflows_dir = repo_dir / ".github" / "workflows"
    if not workflows_dir.is_dir():
        return []
    removed: list[str] = []
    for wf in sorted(workflows_dir.iterdir()):
        if wf.is_file() and wf.suffix.lower() in (".yml", ".yaml"):
            rel = str(wf.relative_to(repo_dir)).replace("\\", "/")
            wf.unlink()
            removed.append(rel)
    if removed:
        print(
            f"[repo-create] Removed {len(removed)} local workflow(s) "
            f"(proxied via {worker_repo}): {', '.join(removed)}"
        )
    try:
        if not any(workflows_dir.iterdir()):
            workflows_dir.rmdir()
    except OSError:
        pass
    return removed


def apply_matt_setup(repo_dir: Path, owner: str, name: str, repo_lang: str) -> None:
    docs_agents = repo_dir / "docs" / "agents"
    docs_adr = repo_dir / "docs" / "adr"
    docs_agents.mkdir(parents=True, exist_ok=True)
    docs_adr.mkdir(parents=True, exist_ok=True)

    full_name = f"{owner}/{name}"
    if repo_lang == "en":
        issue_tracker_md = (
            f"# Issue Tracker\n\n"
            f"- **Backend**: GitHub Issues (`{full_name}`)\n"
            f"- **CLI**: `gh issue list|view|create|edit|comment|close`\n"
            f"- **Treat PRs as incoming requests**: no\n"
        )
        triage_labels_md = (
            "# Triage Labels\n\n"
            "| Role | Label |\n"
            "| :--- | :--- |\n"
            "| `needs-triage` | `needs-triage` |\n"
            "| `needs-info` | `needs-info` |\n"
            "| `ready-for-human` | `ready-for-human` |\n"
        )
        domain_md = (
            "# Domain Docs\n\n"
            "- **Layout**: `single-context`\n"
            "- **Glossary**: `GLOSSARY.md`\n"
            "- **ADRs**: `docs/adr/`\n"
        )
        glossary_md = (
            f"# {name} Glossary\n\n"
            "Canonical domain terminology and invariants for this repository.\n"
        )
        agent_skills_block = (
            "\n## Agent skills\n\n"
            "### Issue tracker\n\n"
            f"Issues live in GitHub Issues (`{full_name}`), managed via `gh` CLI. See `docs/agents/issue-tracker.md`.\n\n"
            "### Triage labels\n\n"
            "Workflow readiness uses GitHub native Issue Status (`Backlog` / `Todo` / `In progress` / `In review`); exception triage labels are `needs-triage` / `needs-info` / `ready-for-human`. See `docs/agents/triage-labels.md`.\n\n"
            "### Domain docs\n\n"
            "single-context layout: `GLOSSARY.md` at repository root + `docs/adr/`. See `docs/agents/domain.md`.\n"
        )
    else:
        issue_tracker_md = (
            f"# Issue \u8ddf\u8e2a\u5668\n\n"
            f"- **\u540e\u7aef**\uff1aGitHub Issues\uff08`{full_name}`\uff09\n"
            f"- **CLI**\uff1a\u7edf\u4e00\u4f7f\u7528 `gh issue list|view|create|edit|comment|close` \u64cd\u4f5c\n"
            f"- **\u5c06 PR \u4f5c\u4e3a\u8bf7\u6c42\u5165\u53e3**\uff1ano\n"
        )
        triage_labels_md = (
            "# \u5206\u8bca\u6807\u7b7e\u8bcd\u6c47\u8868\n\n"
            "| \u89c4\u8303\u89d2\u8272 | \u5b9e\u9645\u6807\u7b7e\u540d |\n"
            "| :--- | :--- |\n"
            "| `needs-triage` | `needs-triage` |\n"
            "| `needs-info` | `needs-info` |\n"
            "| `ready-for-human` | `ready-for-human` |\n"
        )
        domain_md = (
            "# \u9886\u57df\u6587\u6863\u5e03\u5c40\n\n"
            "- **\u5e03\u5c40**\uff1a`single-context`\uff08\u5355\u4e0a\u4e0b\u6587\uff09\n"
            "- **\u672f\u8bed\u8868**\uff1a\u4ed3\u5e93\u6839\u76ee\u5f55 `GLOSSARY.md`\n"
            "- **\u67b6\u6784\u51b3\u7b56\u8bb0\u5f55\uff08ADR\uff09**\uff1a`docs/adr/`\n"
        )
        glossary_md = (
            f"# {name} \u672f\u8bed\u8868\n\n"
            "\u8bb0\u5f55\u672c\u4ed3\u5e93\u6838\u5fc3\u9886\u57df\u672f\u8bed\u4e0e\u4e0d\u53d8\u91cf\u5b9a\u4e49\u3002\n"
        )
        agent_skills_block = (
            "\n## Agent skills\n\n"
            "### Issue tracker\n\n"
            f"Issue \u5b58\u653e\u5728\u672c\u4ed3\u5e93\u7684 GitHub Issues\uff08`{full_name}`\uff09\uff0c\u7edf\u4e00\u7528 `gh` CLI \u64cd\u4f5c\u3002\u8be6\u89c1 `docs/agents/issue-tracker.md`\u3002\n\n"
            "### Triage labels\n\n"
            "\u5de5\u4f5c\u6d41\u72b6\u6001\u7531 GitHub \u539f\u751f Issue Status\uff08`Backlog` / `Todo` / `In progress` / `In review`\uff09\u627f\u8f7d\uff0c\u4f8b\u5916\u5206\u8bca\u6807\u7b7e\u4e3a `needs-triage` / `needs-info` / `ready-for-human`\u3002\u8be6\u89c1 `docs/agents/triage-labels.md`\u3002\n\n"
            "### Domain docs\n\n"
            "single-context \u5e03\u5c40\uff1a\u4ed3\u5e93\u6839\u76ee\u5f55 `GLOSSARY.md` + `docs/adr/`\u3002\u8be6\u89c1 `docs/agents/domain.md`\u3002\n"
        )

    (docs_agents / "issue-tracker.md").write_text(issue_tracker_md, encoding="utf-8")
    (docs_agents / "triage-labels.md").write_text(triage_labels_md, encoding="utf-8")
    (docs_agents / "domain.md").write_text(domain_md, encoding="utf-8")
    gitkeep = docs_adr / ".gitkeep"
    if not any(docs_adr.iterdir()):
        gitkeep.write_text("", encoding="utf-8")
    glossary_path = repo_dir / "GLOSSARY.md"
    if not glossary_path.exists():
        glossary_path.write_text(glossary_md, encoding="utf-8")

    agents_md = repo_dir / "AGENTS.md"
    if agents_md.exists():
        content = agents_md.read_text(encoding="utf-8")
        if "## Agent skills" not in content:
            agents_md.write_text(content.rstrip() + "\n" + agent_skills_block, encoding="utf-8")


def write_blank_hello_main(repo_dir: Path) -> None:
    main_rs = repo_dir / "src" / "main.rs"
    if not main_rs.parent.exists():
        return
    source = (
        "fn greeting() -> &'static str {\n"
        "    \"hello pengj-templates\"\n"
        "}\n\n"
        "fn main() {\n"
        "    println!(\"{}\", greeting());\n"
        "}\n\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::greeting;\n\n"
        "    #[test]\n"
        "    fn greeting_returns_expected_message() {\n"
        "        assert_eq!(greeting(), \"hello pengj-templates\");\n"
        "    }\n"
        "}\n"
    )
    main_rs.write_text(source, encoding="utf-8")


def run_cmd(cmd: list[str], cwd: Path | None = None) -> None:
    print(f"[repo-create] $ {' '.join(cmd)}")
    subprocess.run(cmd, cwd=cwd, check=True)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Create and bootstrap a new GitHub repository with pengj-templates."
    )
    parser.add_argument("--owner", required=True, help="GitHub user or organization login")
    parser.add_argument("--name", required=True, help="Repository name (kebab-case recommended)")
    parser.add_argument(
        "--archetype",
        choices=ARCHETYPE_CHOICES,
        default=None,
        help=(
            "Rust project archetype preset (rust-cli / rust-lib-workspace / rust-desktop-app), "
            "orthogonally combined with --visibility; defaults to rust-cli when neither "
            "--archetype nor --layers is given"
        ),
    )
    parser.add_argument(
        "--visibility",
        choices=["public", "private"],
        default="public",
        help="Repository visibility track (default: public)",
    )
    parser.add_argument("--description", default="", help="Short GitHub repository description")
    parser.add_argument(
        "--extra-layers",
        default="",
        help="Comma-separated extra atomic layers overlaid onto --archetype (e.g. unbound-ui,subrepo)",
    )
    parser.add_argument(
        "--layers",
        default="",
        help=(
            "Explicit comma-separated atomic layer override (when --archetype is omitted, e.g. for "
            "non-Rust repos), or extra overlay layers when combined with --archetype"
        ),
    )
    parser.add_argument(
        "--workspace",
        action="store_true",
        help="Legacy shorthand: select --archetype rust-lib-workspace when --archetype and --layers are omitted",
    )
    parser.add_argument("--edition", default="2024", help="Rust edition (default: 2024)")
    parser.add_argument("--channel", default="nightly-2026-12-15", help="Rust toolchain channel (default: nightly-2026-12-15)")
    parser.add_argument("--chinese", action="store_true", help="Enable Chinese programming mode")
    parser.add_argument(
        "--repo-lang",
        "--skill-lang",
        dest="repo_lang",
        choices=["zh", "en"],
        default=None,
        help="Primary repository language for docs, commit subjects, and CI workflow gate (default: zh)",
    )
    parser.add_argument(
        "--no-commit-zh",
        action="store_true",
        help="Legacy flag: switch primary repository language to en when --repo-lang is omitted",
    )
    parser.add_argument(
        "--commit-and-push",
        action="store_true",
        help="Enable pre-response commit-and-push gate in AGENTS.md",
    )
    parser.add_argument(
        "--matt-setup",
        action="store_true",
        default=True,
        help="Apply Matt Pocock engineering skills setup (default: enabled)",
    )
    parser.add_argument(
        "--no-matt-setup",
        dest="matt_setup",
        action="store_false",
        help="Skip Matt Pocock engineering skills setup",
    )
    parser.add_argument(
        "--delete-branch-on-merge",
        action="store_true",
        default=True,
        help="Enable automatic head branch deletion after PR merge (default: enabled)",
    )
    parser.add_argument(
        "--no-delete-branch-on-merge",
        dest="delete_branch_on_merge",
        action="store_false",
        help="Disable automatic branch deletion on merge",
    )
    parser.add_argument(
        "--blank-hello",
        action="store_true",
        default=True,
        help="Write a minimal comment-free `hello pengj-templates` src/main.rs with a unit test (default: enabled)",
    )
    parser.add_argument(
        "--no-blank-hello",
        dest="blank_hello",
        action="store_false",
        help="Keep default template src/main.rs",
    )
    parser.add_argument(
        "--ci-worker",
        action="store_true",
        default=None,
        help="Include ci-worker layer and register in owner's ci-worker TARGET_REPOS (default: auto for private repos)",
    )
    parser.add_argument(
        "--no-ci-worker",
        dest="ci_worker",
        action="store_false",
        help="Disable automatic ci-worker layer and registration for private repos",
    )
    parser.add_argument(
        "--ci-worker-repo",
        default="",
        help="Optional explicit ci-worker repository (defaults to <owner>/ci-worker)",
    )
    parser.add_argument(
        "--keep-local-workflows",
        "--keep-local-gate",
        dest="keep_local_workflows",
        action="store_true",
        help="Keep local .github/workflows/*.yml in private repos even when ci-worker is enabled",
    )
    parser.add_argument(
        "--register-ci-worker-only",
        action="store_true",
        help="Skip repo creation and scaffolding; only register <owner>/<name> in <owner>/ci-worker TARGET_REPOS",
    )
    parser.add_argument("--output", default=".", help="Parent directory for the new local repository")
    parser.add_argument("--cli", default="pengj-templates-cli", help="Path to pengj-templates-cli binary")
    parser.add_argument("--templates-dir", default="", help="Optional explicit templates directory")
    parser.add_argument("--push", action="store_true", help="Initialize git, commit, and push to origin/main")
    parser.add_argument("--skip-github", action="store_true", help="Skip GitHub remote creation/API calls")
    parser.add_argument("--dry-run", action="store_true", help="Print planned actions without making changes")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.register_ci_worker_only:
        worker_repo = resolve_ci_worker_repo(args.owner, args.ci_worker_repo)
        if args.dry_run:
            print(json.dumps(
                {
                    "mode": "register-ci-worker-only",
                    "repo": f"{args.owner}/{args.name}",
                    "ci_worker_repo": worker_repo,
                },
                indent=2,
            ))
            return 0
        if args.skip_github:
            raise RuntimeError("--register-ci-worker-only requires GitHub API access (cannot combine with --skip-github).")
        token = load_token()
        ensure_ci_worker_registration(
            owner=args.owner,
            name=args.name,
            token=token,
            ci_worker_repo=args.ci_worker_repo,
        )
        return 0

    repo_lang = args.repo_lang or ("en" if args.no_commit_zh else "zh")
    plan = resolve_layer_plan(args)
    use_ci_worker = plan["use_ci_worker"]
    worker_repo = resolve_ci_worker_repo(args.owner, args.ci_worker_repo) if use_ci_worker else ""
    output_dir = Path(args.output).resolve()
    repo_dir = output_dir / args.name

    cli_cmd = [args.cli]
    if args.templates_dir:
        cli_cmd.extend(["--templates", args.templates_dir])
    cli_cmd.extend(["create", args.name])
    if plan["mode"] == "archetype":
        cli_cmd.extend(["--archetype", plan["archetype"], "--visibility", args.visibility])
        if plan["extra_layers"]:
            cli_cmd.extend(["--layers", ",".join(plan["extra_layers"])])
    else:
        cli_cmd.extend(["--layers", ",".join(plan["resolved_layers"])])

    cli_cmd.extend(
        [
            "--edition",
            args.edition,
            "--channel",
            args.channel,
            "--repo-lang",
            repo_lang,
            "--output",
            str(output_dir),
        ]
    )
    if args.chinese:
        cli_cmd.append("--chinese")
    if args.commit_and_push:
        cli_cmd.append("--commit-and-push")

    if args.dry_run:
        print(json.dumps(
            {
                "mode": plan["mode"],
                "repo": f"{args.owner}/{args.name}",
                "archetype": plan["archetype"],
                "visibility": args.visibility,
                "extra_layers": plan["extra_layers"],
                "layers": plan["resolved_layers"],
                "edition": args.edition,
                "channel": args.channel,
                "repo_lang": repo_lang,
                "matt_setup": args.matt_setup,
                "delete_branch_on_merge": args.delete_branch_on_merge,
                "blank_hello": args.blank_hello,
                "ci_worker_enabled": use_ci_worker,
                "ci_worker_repo": worker_repo,
                "remove_local_workflows": use_ci_worker and args.visibility == "private" and not args.keep_local_workflows,
                "repo_dir": str(repo_dir),
                "cli_cmd": cli_cmd,
                "push": args.push,
            },
            indent=2,
        ))
        return 0

    token = ""
    if not args.skip_github:
        token = load_token()
        ensure_github_repo(
            owner=args.owner,
            name=args.name,
            visibility=args.visibility,
            description=args.description,
            has_issues=True,
            delete_branch_on_merge=args.delete_branch_on_merge,
            token=token,
        )

    output_dir.mkdir(parents=True, exist_ok=True)
    run_cmd(cli_cmd)

    if args.matt_setup:
        apply_matt_setup(repo_dir, args.owner, args.name, repo_lang)
        if not args.skip_github:
            ensure_triage_labels(args.owner, args.name, token, repo_lang)

    if args.blank_hello:
        write_blank_hello_main(repo_dir)

    if use_ci_worker and args.visibility == "private" and not args.keep_local_workflows:
        remove_local_workflows(repo_dir, worker_repo)

    if use_ci_worker and not args.skip_github:
        ensure_ci_worker_registration(
            owner=args.owner,
            name=args.name,
            token=token,
            ci_worker_repo=args.ci_worker_repo,
        )

    if args.push:
        if not (repo_dir / ".git").exists():
            run_cmd(["git", "init", "-b", "main"], cwd=repo_dir)
        remote_url = f"https://github.com/{args.owner}/{args.name}.git"
        res = subprocess.run(["git", "remote", "get-url", "origin"], cwd=repo_dir, capture_output=True)
        if res.returncode != 0:
            run_cmd(["git", "remote", "add", "origin", remote_url], cwd=repo_dir)
        else:
            run_cmd(["git", "remote", "set-url", "origin", remote_url], cwd=repo_dir)
        run_cmd(["git", "add", "-A"], cwd=repo_dir)
        commit_msg = (
            "chore(repo): initialize repository from pengj-templates"
            if repo_lang == "en"
            else "chore(repo): \u57fa\u4e8e pengj-templates \u521d\u59cb\u5316\u4ed3\u5e93"
        )
        run_cmd(["git", "commit", "-m", commit_msg], cwd=repo_dir)
        run_cmd(["git", "push", "-u", "origin", "main"], cwd=repo_dir)

    print(f"[repo-create] Completed: {repo_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())