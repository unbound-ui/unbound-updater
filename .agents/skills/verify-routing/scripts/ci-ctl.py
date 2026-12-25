#!/usr/bin/env python3
"""Zero-dependency GitHub Actions & Commit Status controller for agent workflows.

Uses only the Python 3 standard library. Reads authentication from GH_TOKEN,
GITHUB_TOKEN, or ~/.config/gh_token. Pure English output to satisfy
pengj-templates bidirectional i18n audit.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

API_BASE = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
USER_AGENT = "pengj-templates-ci-ctl/1.0"
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07")
TS_PREFIX_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z\s?")
ERROR_PATTERNS = [
    re.compile(r"\berror\[[^\]]+\]:"),
    re.compile(r"\bpanicked at\b"),
    re.compile(r"^Diff in\s+"),
    re.compile(r"\bthread '[^']+' panicked\b"),
    re.compile(r"\bFAIL\s+\[|\bFAILED\b"),
    re.compile(r"^error:\s+"),
    re.compile(r"^warning(?:\[[^\]]+\])?:\s+"),
    re.compile(r"^::(?:error|warning)::"),
]
NOISE_PATTERNS = [
    re.compile(r"^\s*(?:Downloading|Downloaded|Compiling|Checking|Locking|Fresh|Updating|Adding|Removing|Packaging|Archiving)\s+"),
    re.compile(r"^\s*Blocking waiting for file lock\b"),
    re.compile(r"^\s*(?:Get:\d+|Hit:\d+|Ign:\d+|Fetched\s+\d+|Reading package lists|Building dependency tree|Reading state information|Selecting previously unselected package|Preparing to unpack|Unpacking\s+|Setting up\s+)"),
]


class StripAuthRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Drop Authorization header on cross-host 302 redirects (e.g. GitHub -> Azure Blob)."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None:
            orig_host = urllib.parse.urlparse(req.full_url).netloc.lower()
            next_host = urllib.parse.urlparse(newurl).netloc.lower()
            if orig_host != next_host:
                new_req.remove_header("Authorization")
                new_req.remove_header("authorization")
                # urllib keeps unredirected_hdrs separately.
                for k in list(new_req.unredirected_hdrs.keys()):
                    if k.lower() == "authorization":
                        del new_req.unredirected_hdrs[k]
        return new_req


_OPENER = urllib.request.build_opener(StripAuthRedirectHandler())


def resolve_token() -> str:
    for env_key in ("GH_TOKEN", "GITHUB_TOKEN"):
        val = os.environ.get(env_key, "").strip()
        if val:
            return val
    token_path = Path.home() / ".config" / "gh_token"
    if token_path.is_file():
        val = token_path.read_text(encoding="utf-8").strip()
        if val:
            return val
    raise SystemExit(
        "GitHub token not found. Set GH_TOKEN / GITHUB_TOKEN or store it in ~/.config/gh_token."
    )


def git_output(args: list[str]) -> str | None:
    try:
        out = subprocess.check_output(
            ["git", *args], stderr=subprocess.DEVNULL, text=True
        )
        return out.strip()
    except Exception:
        return None


def resolve_repo(explicit: str | None) -> str:
    if explicit:
        return explicit.strip()
    remote = git_output(["remote", "get-url", "origin"])
    if remote:
        match = re.search(r"github\.com[:/]([^/\s]+/[^/\s]+?)(?:\.git)?$", remote, re.I)
        if match:
            return match.group(1)
    raise SystemExit("Unable to resolve owner/repo; pass --repo owner/repo explicitly.")


def resolve_sha(explicit: str | None) -> str:
    if explicit and explicit != "HEAD":
        return explicit.strip()
    sha = git_output(["rev-parse", "HEAD"])
    if sha:
        return sha
    raise SystemExit("Unable to resolve commit SHA; pass --sha <sha> explicitly.")


def resolve_branch(explicit: str | None) -> str:
    if explicit:
        return explicit.strip()
    branch = git_output(["rev-parse", "--abbrev-ref", "HEAD"])
    if branch and branch != "HEAD":
        return branch
    return "main"


_ETAG_CACHE: dict[str, tuple[str, Any]] = {}
_RATE_LIMIT_STATE: dict[str, int | None] = {"remaining": None, "reset": None, "retry_after": None}


def _update_rate_limit(headers: Any) -> None:
    if not headers:
        return
    for hdr, key in (
        ("X-RateLimit-Remaining", "remaining"),
        ("X-RateLimit-Reset", "reset"),
        ("Retry-After", "retry_after"),
    ):
        raw = headers.get(hdr)
        if raw is not None:
            try:
                _RATE_LIMIT_STATE[key] = int(str(raw).strip())
            except ValueError:
                pass


def compute_wait_sleep(base_interval: int, elapsed: float) -> float:
    """Adaptive poll sleep with rate-limit throttling."""
    if elapsed >= 120.0:
        interval = max(base_interval, 30)
    elif elapsed >= 60.0:
        interval = max(base_interval, 20)
    else:
        interval = base_interval
    rem = _RATE_LIMIT_STATE.get("remaining")
    if rem is not None:
        if rem < 100:
            interval = max(interval, 60)
        elif rem < 500:
            interval = max(interval, 30)
    return float(interval)


def api_request(
    method: str,
    path: str,
    token: str,
    payload: dict[str, Any] | None = None,
    raw_text: bool = False,
    use_etag: bool = False,
) -> tuple[int, Any]:
    url = path if path.startswith("http") else f"{API_BASE}/{path.lstrip('/')}"
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": USER_AGENT,
    }
    can_cache = use_etag and method.upper() == "GET" and not raw_text
    if can_cache and url in _ETAG_CACHE:
        headers["If-None-Match"] = _ETAG_CACHE[url][0]
    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with _OPENER.open(req, timeout=30) as resp:
            _update_rate_limit(resp.headers)
            status = resp.status
            body_bytes = resp.read()
            if raw_text:
                return status, body_bytes.decode("utf-8", errors="replace")
            if status == 204 or not body_bytes.strip():
                return status, None
            parsed = json.loads(body_bytes.decode("utf-8"))
            if can_cache:
                etag = resp.headers.get("ETag")
                if etag:
                    _ETAG_CACHE[url] = (etag, parsed)
            return status, parsed
    except urllib.error.HTTPError as err:
        _update_rate_limit(err.headers)
        if err.code == 304 and can_cache and url in _ETAG_CACHE:
            return 304, _ETAG_CACHE[url][1]
        err_body = err.read().decode("utf-8", errors="replace")
        raise RuntimeError(
            f"GitHub API {method} {url} failed (HTTP {err.code}): {err_body or err.reason}"
        ) from err


def discover_worker_repo(target_repo: str, token: str) -> str:
    org, repo_name = target_repo.split("/", 1)
    candidates = [f"{org}/ci-worker-{repo_name}", f"{org}/ci-worker"]
    for candidate in candidates:
        try:
            status, _ = api_request("GET", f"repos/{candidate}", token)
            if status == 200:
                return candidate
        except RuntimeError:
            continue
    raise SystemExit(
        f"No same-org ci-worker repository found for {target_repo} (checked: {', '.join(candidates)}). "
        "Pass --worker <org>/<worker> explicitly."
    )


def cmd_dispatch(args: argparse.Namespace) -> int:
    token = resolve_token()
    repo = resolve_repo(args.repo)
    branch = resolve_branch(args.ref)
    sha = resolve_sha(args.sha)

    is_worker = bool(args.worker or args.private)
    if args.private and not args.worker:
        worker_repo = discover_worker_repo(repo, token)
    else:
        worker_repo = args.worker

    dispatch_repo = worker_repo if is_worker else repo
    workflow = args.workflow or ("ci-run.yml" if is_worker else "ci.yml")
    dispatch_ref = args.worker_ref if is_worker else branch

    inputs: dict[str, str] = {}
    if is_worker:
        inputs["sha"] = sha
        inputs["ref"] = branch
        if args.base_sha:
            inputs["base_sha"] = args.base_sha
    if args.jobs:
        inputs["jobs"] = args.jobs
    if args.test_filter:
        inputs["test_filter"] = args.test_filter
    if args.suite:
        inputs["suite"] = args.suite
    for kv in args.input or []:
        if "=" not in kv:
            raise SystemExit(f"Invalid --input '{kv}', expected KEY=VALUE")
        k, v = kv.split("=", 1)
        inputs[k.strip()] = v

    payload: dict[str, Any] = {"ref": dispatch_ref}
    if inputs:
        payload["inputs"] = inputs

    api_request(
        "POST",
        f"repos/{dispatch_repo}/actions/workflows/{urllib.parse.quote(workflow, safe='')}/dispatches",
        token,
        payload=payload,
    )
    print(
        json.dumps(
            {
                "ok": True,
                "mode": "ci-worker" if is_worker else "public",
                "target_repo": repo,
                "dispatch_repo": dispatch_repo,
                "workflow": workflow,
                "dispatch_ref": dispatch_ref,
                "inputs": inputs,
            },
            indent=2,
        )
    )
    return 0


def fetch_runs_for_sha(repo: str, sha: str, token: str, branch: str | None) -> list[dict[str, Any]]:
    query = f"head_sha={urllib.parse.quote(sha)}&per_page=50"
    if branch:
        query += f"&branch={urllib.parse.quote(branch)}"
    _, data = api_request("GET", f"repos/{repo}/actions/runs?{query}", token, use_etag=True)
    return data.get("workflow_runs", []) if isinstance(data, dict) else []


def fetch_check_runs_for_sha(repo: str, sha: str, token: str) -> list[dict[str, Any]]:
    _, data = api_request("GET", f"repos/{repo}/commits/{sha}/check-runs?per_page=100", token, use_etag=True)
    return data.get("check_runs", []) if isinstance(data, dict) else []


def fetch_jobs_for_run(repo: str, run_id: int, token: str) -> list[dict[str, Any]]:
    _, data = api_request("GET", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100", token, use_etag=True)
    return data.get("jobs", []) if isinstance(data, dict) else []


def fetch_commit_statuses(repo: str, sha: str, token: str) -> list[dict[str, Any]]:
    _, data = api_request("GET", f"repos/{repo}/commits/{sha}/status", token, use_etag=True)
    return data.get("statuses", []) if isinstance(data, dict) else []


def cmd_wait(args: argparse.Namespace) -> int:
    token = resolve_token()
    repo = resolve_repo(args.repo)
    sha = resolve_sha(args.sha)
    timeout = min(max(int(args.timeout), 10), 240)
    poll_interval = max(int(args.poll_interval), 3)
    no_run_timeout = max(int(args.no_run_timeout), 10)
    queued_alert_secs = max(int(args.queued_alert_secs), 60)

    start = time.monotonic()
    queued_empty_since: dict[int, float] = {}
    locked_mode: str = args.mode

    while True:
        elapsed = time.monotonic() - start
        runs: list[dict[str, Any]] = []
        check_runs: list[dict[str, Any]] = []
        statuses: list[dict[str, Any]] = []

        if args.run_id:
            _, single = api_request("GET", f"repos/{repo}/actions/runs/{args.run_id}", token, use_etag=True)
            if isinstance(single, dict):
                runs = [single]
        else:
            if locked_mode in ("auto", "actions"):
                runs = fetch_runs_for_sha(repo, sha, token, args.branch)
                check_runs = fetch_check_runs_for_sha(repo, sha, token)
            if locked_mode in ("auto", "status"):
                statuses = [
                    s for s in fetch_commit_statuses(repo, sha, token)
                    if str(s.get("context", "")).startswith(args.status_prefix)
                ]
            # Lock auto mode once a concrete signal source is detected to avoid polling empty endpoints.
            if locked_mode == "auto":
                if statuses and not runs and not check_runs:
                    locked_mode = "status"
                elif (runs or check_runs) and not statuses:
                    locked_mode = "actions"

        has_any = bool(runs or check_runs or statuses)
        if not has_any:
            if elapsed >= no_run_timeout:
                print(
                    json.dumps(
                        {
                            "ok": False,
                            "alert": "no_runs_detected",
                            "repo": repo,
                            "sha": sha,
                            "elapsed_secs": round(elapsed, 1),
                            "hint": (
                                f"No workflow runs, check-runs, or {args.status_prefix}* statuses appeared "
                                f"within {no_run_timeout}s. Check workflow triggers/paths-ignore or trigger "
                                "workflow_dispatch via `ci-ctl.py dispatch`."
                            ),
                        },
                        indent=2,
                    )
                )
                return 2
            print(
                f"[ci-ctl] waiting for runs on {repo}@{sha[:8]} ({int(elapsed)}s/{no_run_timeout}s)...",
                file=sys.stderr,
            )
            time.sleep(min(poll_interval, max(1.0, no_run_timeout - elapsed)))
            continue

        # Detect startup_failure or stuck queued runs with jobs=[].
        now = time.monotonic()
        for run in runs:
            rid = int(run["id"])
            conclusion = run.get("conclusion")
            status = run.get("status")
            if conclusion == "startup_failure":
                print(
                    json.dumps(
                        {
                            "ok": False,
                            "alert": "startup_failure",
                            "repo": repo,
                            "sha": sha,
                            "run_id": rid,
                            "workflow": run.get("name"),
                            "html_url": run.get("html_url"),
                            "hint": (
                                "Workflow failed with startup_failure. Re-trigger via workflow_dispatch "
                                "(`ci-ctl.py dispatch`) or inspect workflow YAML syntax."
                            ),
                        },
                        indent=2,
                    )
                )
                return 2
            if status == "queued":
                jobs = fetch_jobs_for_run(repo, rid, token)
                if not jobs:
                    queued_empty_since.setdefault(rid, now)
                    stuck_for = now - queued_empty_since[rid]
                    if stuck_for >= queued_alert_secs:
                        print(
                            json.dumps(
                                {
                                    "ok": False,
                                    "alert": "queued_with_empty_jobs",
                                    "repo": repo,
                                    "sha": sha,
                                    "run_id": rid,
                                    "workflow": run.get("name"),
                                    "stuck_secs": round(stuck_for, 1),
                                    "html_url": run.get("html_url"),
                                    "hint": (
                                        f"Run {rid} stayed queued with jobs=[] for {int(stuck_for)}s. "
                                        "GitHub pull_request trigger may be stalled; re-dispatch via "
                                        "`ci-ctl.py dispatch` (workflow_dispatch)."
                                    ),
                                },
                                indent=2,
                            )
                        )
                        return 2
                else:
                    queued_empty_since.pop(rid, None)
            else:
                queued_empty_since.pop(rid, None)

        runs_pending = [r for r in runs if r.get("status") != "completed"]
        checks_pending = [c for c in check_runs if c.get("status") != "completed"]
        statuses_pending = [s for s in statuses if s.get("state") == "pending"]

        if not runs_pending and not checks_pending and not statuses_pending:
            failed_jobs: list[dict[str, Any]] = []
            for run in runs:
                if run.get("conclusion") not in ("success", "skipped", "neutral"):
                    for job in fetch_jobs_for_run(repo, int(run["id"]), token):
                        if job.get("conclusion") not in ("success", "skipped", "neutral", None):
                            failed_jobs.append(
                                {
                                    "run_id": run["id"],
                                    "job_id": job["id"],
                                    "name": job.get("name"),
                                    "conclusion": job.get("conclusion"),
                                    "html_url": job.get("html_url"),
                                }
                            )
            bad_runs = [
                {
                    "id": r["id"],
                    "name": r.get("name"),
                    "conclusion": r.get("conclusion"),
                    "html_url": r.get("html_url"),
                }
                for r in runs
                if r.get("conclusion") not in ("success", "skipped", "neutral")
            ]
            bad_checks = [
                {
                    "id": c["id"],
                    "name": c.get("name"),
                    "conclusion": c.get("conclusion"),
                    "html_url": c.get("html_url"),
                }
                for c in check_runs
                if c.get("conclusion") not in ("success", "skipped", "neutral")
            ]
            bad_statuses = [
                {
                    "context": s.get("context"),
                    "state": s.get("state"),
                    "target_url": s.get("target_url"),
                }
                for s in statuses
                if s.get("state") != "success"
            ]
            all_ok = not (bad_runs or bad_checks or bad_statuses)
            report: dict[str, Any] = {
                "ok": all_ok,
                "repo": repo,
                "sha": sha,
                "elapsed_secs": round(elapsed, 1),
                "runs": [
                    {
                        "id": r["id"],
                        "name": r.get("name"),
                        "status": r.get("status"),
                        "conclusion": r.get("conclusion"),
                    }
                    for r in runs
                ],
                "statuses": [
                    {"context": s.get("context"), "state": s.get("state")} for s in statuses
                ],
                "failed_jobs": failed_jobs,
            }
            if failed_jobs:
                report["next_step"] = (
                    f"python3 .agents/skills/verify-routing/scripts/ci-ctl.py fail-log "
                    f"{failed_jobs[0]['job_id']} --repo {repo}"
                )
            print(json.dumps(report, indent=2))
            return 0 if all_ok else 1

        if elapsed >= timeout:
            print(
                json.dumps(
                    {
                        "ok": False,
                        "alert": "wait_timeout",
                        "repo": repo,
                        "sha": sha,
                        "elapsed_secs": round(elapsed, 1),
                        "pending_runs": [
                            {"id": r["id"], "name": r.get("name"), "status": r.get("status")}
                            for r in runs_pending
                        ],
                        "pending_statuses": [s.get("context") for s in statuses_pending],
                        "hint": "Reached single-poll budget (<= 240s). Re-run `ci-ctl.py wait` to continue.",
                    },
                    indent=2,
                )
            )
            return 2

        summary = ", ".join(
            f"{r.get('name')}={r.get('status')}/{r.get('conclusion') or '-'}" for r in runs
        )
        if statuses:
            st_sum = ", ".join(f"{s.get('context')}={s.get('state')}" for s in statuses)
            summary = f"{summary}; {st_sum}" if summary else st_sum
        print(
            f"[ci-ctl] {int(elapsed)}s/{timeout}s: {summary}",
            file=sys.stderr,
        )
        time.sleep(min(compute_wait_sleep(poll_interval, elapsed), max(1.0, timeout - elapsed)))


def strip_ansi_and_ts(line: str) -> str:
    cleaned = ANSI_RE.sub("", line).rstrip("\r\n")
    return TS_PREFIX_RE.sub("", cleaned)


def is_noise_line(line: str) -> bool:
    return any(pat.search(line) for pat in NOISE_PATTERNS)


def extract_failure_summary(lines: list[str], tail: int = 120) -> list[str]:
    filtered = [line for line in lines if not is_noise_line(line)]
    hit_indices: set[int] = set()
    for idx, line in enumerate(filtered):
        if any(pat.search(line) for pat in ERROR_PATTERNS):
            start = max(0, idx - 2)
            end = min(len(filtered), idx + 5)
            for j in range(start, end):
                hit_indices.add(j)

    if not hit_indices:
        return filtered[-tail:] if len(filtered) > tail else filtered

    sorted_idx = sorted(hit_indices)
    out: list[str] = []
    prev = -2
    for idx in sorted_idx:
        if idx > prev + 1 and out:
            out.append("---")
        out.append(filtered[idx])
        prev = idx
    return out


def cmd_fail_log(args: argparse.Namespace) -> int:
    token = resolve_token()
    repo = resolve_repo(args.repo)
    job_id = str(args.job_id).strip()
    _, raw = api_request(
        "GET",
        f"repos/{repo}/actions/jobs/{job_id}/logs",
        token,
        raw_text=True,
    )
    cleaned_lines = [strip_ansi_and_ts(line) for line in raw.splitlines()]
    if args.raw:
        print("\n".join(cleaned_lines))
        return 0
    summary_lines = extract_failure_summary(cleaned_lines, tail=args.tail)
    print("\n".join(summary_lines))
    return 0


def cmd_check_status(args: argparse.Namespace) -> int:
    token = resolve_token()
    repo = resolve_repo(args.repo)
    sha = resolve_sha(args.sha)
    prefix = args.prefix

    statuses = fetch_commit_statuses(repo, sha, token)
    check_runs = fetch_check_runs_for_sha(repo, sha, token)

    matched: dict[str, dict[str, Any]] = {}
    for st in statuses:
        ctx = str(st.get("context", ""))
        if not prefix or ctx.startswith(prefix):
            matched[ctx] = {
                "source": "commit_status",
                "state": st.get("state"),
                "description": st.get("description"),
                "target_url": st.get("target_url"),
            }
    for cr in check_runs:
        ctx = str(cr.get("name", ""))
        if not prefix or ctx.startswith(prefix):
            state = cr.get("conclusion") if cr.get("status") == "completed" else "pending"
            matched.setdefault(
                ctx,
                {
                    "source": "check_run",
                    "state": state,
                    "description": cr.get("status"),
                    "target_url": cr.get("html_url"),
                },
            )

    required = [
        item.strip() for item in (args.require or "").split(",") if item.strip()
    ]
    missing_required = [ctx for ctx in required if ctx not in matched]
    non_green = [
        {"context": ctx, **info}
        for ctx, info in sorted(matched.items())
        if info.get("state") != "success"
    ]
    ok = bool(matched) and not missing_required and not non_green

    report = {
        "ok": ok,
        "repo": repo,
        "sha": sha,
        "prefix": prefix,
        "total_matched": len(matched),
        "contexts": {ctx: matched[ctx]["state"] for ctx in sorted(matched)},
        "missing_required": missing_required,
        "non_green": non_green,
    }
    if not matched:
        report["reason"] = f"No statuses or check-runs matching prefix '{prefix}' found for {sha[:8]}."
    print(json.dumps(report, indent=2))
    return 0 if ok else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ci-ctl.py",
        description="Zero-dependency GitHub Actions & ci-worker controller.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_disp = sub.add_parser(
        "dispatch",
        help="Trigger workflow_dispatch on a public repo or private same-org ci-worker.",
    )
    p_disp.add_argument("--repo", help="Target owner/repo (defaults to git origin).")
    p_disp.add_argument("--worker", help="Explicit ci-worker owner/repo for private repos.")
    p_disp.add_argument(
        "--private",
        action="store_true",
        help="Auto-discover same-org ci-worker (<org>/ci-worker-<repo> or <org>/ci-worker).",
    )
    p_disp.add_argument("--workflow", help="Workflow filename (default: ci.yml or ci-run.yml for worker).")
    p_disp.add_argument("--ref", help="Target branch ref (default: current git branch).")
    p_disp.add_argument("--worker-ref", default="main", help="Worker repo branch (default: main).")
    p_disp.add_argument("--sha", help="Target commit SHA (default: HEAD).")
    p_disp.add_argument("--base-sha", help="Optional base SHA for worker diff calculation.")
    p_disp.add_argument("--jobs", help="Comma-separated job or partition names.")
    p_disp.add_argument("--test-filter", help="Nextest filter expression (-E).")
    p_disp.add_argument("--suite", help="Worker suite selector (e.g. all, fast).")
    p_disp.add_argument(
        "--input",
        action="append",
        help="Additional workflow_dispatch input KEY=VALUE (repeatable).",
    )
    p_disp.set_defaults(func=cmd_dispatch)

    p_wait = sub.add_parser(
        "wait",
        help="Wait for CI runs/statuses with <=240s cap, 30s no-run short-circuit, and stuck-queue detection.",
    )
    p_wait.add_argument("--repo", help="Target owner/repo (defaults to git origin).")
    p_wait.add_argument("--sha", help="Commit SHA to monitor (default: HEAD).")
    p_wait.add_argument("--branch", help="Optional branch filter for workflow runs.")
    p_wait.add_argument("--run-id", type=int, help="Optional specific workflow run ID.")
    p_wait.add_argument(
        "--mode",
        choices=("auto", "actions", "status"),
        default="auto",
        help="Monitoring source (default: auto).",
    )
    p_wait.add_argument(
        "--status-prefix",
        default="ci/",
        help="Commit status context prefix to track (default: ci/).",
    )
    p_wait.add_argument(
        "--timeout",
        type=int,
        default=240,
        help="Max wait seconds per invocation, capped at 240s (default: 240).",
    )
    p_wait.add_argument(
        "--poll-interval",
        type=int,
        default=15,
        help="Base polling interval in seconds with ETag 304 caching and adaptive backoff (default: 15).",
    )
    p_wait.add_argument(
        "--no-run-timeout",
        type=int,
        default=30,
        help="Short-circuit if no run/status appears within N seconds (default: 30).",
    )
    p_wait.add_argument(
        "--queued-alert-secs",
        type=int,
        default=180,
        help="Alert if a run stays queued with jobs=[] for N seconds (default: 180).",
    )
    p_wait.set_defaults(func=cmd_wait)

    p_log = sub.add_parser(
        "fail-log",
        help="Fetch failed job log (stripping Authorization on 302 redirect & ANSI codes) and summarize errors.",
    )
    p_log.add_argument("job_id", help="GitHub Actions numeric job ID.")
    p_log.add_argument("--repo", help="Owner/repo hosting the job (defaults to git origin).")
    p_log.add_argument(
        "--tail",
        type=int,
        default=120,
        help="Fallback tail line count when no known error pattern matches (default: 120).",
    )
    p_log.add_argument("--raw", action="store_true", help="Print full ANSI-cleaned log without filtering.")
    p_log.set_defaults(func=cmd_fail_log)

    p_st = sub.add_parser(
        "check-status",
        help="Verify all ci/* Commit Statuses / Check Runs are green for a commit SHA (pre-merge guard).",
    )
    p_st.add_argument("sha", nargs="?", default="HEAD", help="Commit SHA (default: HEAD).")
    p_st.add_argument("--repo", help="Target owner/repo (defaults to git origin).")
    p_st.add_argument(
        "--prefix",
        default="ci/",
        help="Context prefix to verify (default: ci/; pass '' for all).",
    )
    p_st.add_argument(
        "--require",
        help="Optional comma-separated required context names.",
    )
    p_st.set_defaults(func=cmd_check_status)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except RuntimeError as err:
        print(f"[ci-ctl] error: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())