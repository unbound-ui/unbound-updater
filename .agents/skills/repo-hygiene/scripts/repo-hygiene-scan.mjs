#!/usr/bin/env node
/**
 * One-shot GitHub repository hygiene scanner for issues, PRs, branches, and ci:main-red alerts.
 * Zero external dependencies (Node.js 18+ ESM).
 */

import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const DEFAULT_STALE_HOURS = 12;
export const DEFAULT_EXCLUDE_BRANCH_PREFIXES = [
  "prototype/",
  "research/",
  "archive/",
  "assets/",
];
export const DEFAULT_EXCLUDE_BRANCH_NAMES = ["prototype", "research"];
export const DEFAULT_IGNORE_ISSUE_TITLE_PREFIXES = [
  "[Visual Status]",
  "[Visual Board]",
];
export const DEFAULT_IGNORE_ISSUE_LABELS = ["visual-board"];
export const CI_RED_LABEL = "ci:main-red";

const MANAGED_EXACT_LABELS = new Set([
  "spec",
  "bug",
  "ready-for-agent",
  "ready-for-human",
  "needs-triage",
  "needs-info",
]);

const ACTIVE_PROJECT_STATUSES = new Set([
  "in progress",
  "in review",
  "todo",
]);

const HANDOFF_KEYWORDS = [
  "handoff",
  "blocked",
  "wip",
  "follow-up",
  "followup",
  "remaining",
];

/**
 * Minimal TOML parser for optional `.pengj-templates/hygiene.toml`.
 * Supports scalar numbers and string arrays without external dependencies.
 */
export function parseHygieneToml(tomlText) {
  const result = {};
  if (!tomlText || typeof tomlText !== "string") return result;

  const lines = tomlText.split(/\r?\n/);
  let currentKey = null;
  let arrayBuffer = "";

  const stripQuotedStrings = (text) =>
    text.replace(/"(?:[^"\\]|\\.)*"|'[^']*'/g, '""');

  const stripCommentOutsideQuotes = (text) => {
    let inSingle = false;
    let inDouble = false;
    let escaped = false;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (escaped) {
        escaped = false;
        continue;
      }
      if (inDouble && ch === "\\") {
        escaped = true;
        continue;
      }
      if (!inSingle && ch === '"') inDouble = !inDouble;
      else if (!inDouble && ch === "'") inSingle = !inSingle;
      else if (!inSingle && !inDouble && ch === "#") return text.slice(0, i);
    }
    return text;
  };

  const hasClosingBracket = (text) => stripQuotedStrings(text).includes("]");

  const flushArray = (key, raw) => {
    const matches = [...raw.matchAll(/"([^"\\]*(?:\\.[^"\\]*)*)"|'([^']*)'/g)];
    const values = matches.map((m) => (m[1] !== undefined ? m[1] : m[2]));
    result[key] = values;
  };

  for (const rawLine of lines) {
    const line = stripCommentOutsideQuotes(rawLine).trim();
    if (!line) continue;

    if (currentKey) {
      arrayBuffer += " " + line;
      if (hasClosingBracket(line)) {
        flushArray(currentKey, arrayBuffer);
        currentKey = null;
        arrayBuffer = "";
      }
      continue;
    }

    if (line.startsWith("[")) continue;

    const eqIdx = line.indexOf("=");
    if (eqIdx === -1) continue;
    const key = line.slice(0, eqIdx).trim();
    const val = line.slice(eqIdx + 1).trim();

    if (val.startsWith("[")) {
      if (hasClosingBracket(val)) {
        flushArray(key, val);
      } else {
        currentKey = key;
        arrayBuffer = val;
      }
    } else if (/^\d+(\.\d+)?$/.test(val)) {
      result[key] = Number(val);
    } else if (
      (val.startsWith('"') && val.endsWith('"')) ||
      (val.startsWith("'") && val.endsWith("'"))
    ) {
      result[key] = val.slice(1, -1);
    }
  }

  return result;
}

export function mergeHygieneConfig(cliOptions = {}, tomlConfig = {}) {
  const staleHours =
    cliOptions.staleHours !== undefined
      ? Number(cliOptions.staleHours)
      : tomlConfig.stale_hours !== undefined
        ? Number(tomlConfig.stale_hours)
        : DEFAULT_STALE_HOURS;

  const excludeBranchPrefixes = Array.from(
    new Set([
      ...DEFAULT_EXCLUDE_BRANCH_PREFIXES,
      ...(Array.isArray(tomlConfig.exclude_branch_prefixes)
        ? tomlConfig.exclude_branch_prefixes
        : []),
      ...(Array.isArray(cliOptions.excludeBranchPrefixes)
        ? cliOptions.excludeBranchPrefixes
        : []),
    ])
  );

  const excludeBranchNames = Array.from(
    new Set([
      ...DEFAULT_EXCLUDE_BRANCH_NAMES,
      ...(Array.isArray(tomlConfig.exclude_branch_names)
        ? tomlConfig.exclude_branch_names
        : []),
      ...(Array.isArray(cliOptions.excludeBranchNames)
        ? cliOptions.excludeBranchNames
        : []),
    ])
  );

  const ignoreIssueTitlePrefixes = Array.from(
    new Set([
      ...DEFAULT_IGNORE_ISSUE_TITLE_PREFIXES,
      ...(Array.isArray(tomlConfig.ignore_issue_title_prefixes)
        ? tomlConfig.ignore_issue_title_prefixes
        : []),
      ...(Array.isArray(cliOptions.ignoreIssueTitlePrefixes)
        ? cliOptions.ignoreIssueTitlePrefixes
        : []),
    ])
  );

  return {
    staleHours: Number.isFinite(staleHours) && staleHours >= 0 ? staleHours : DEFAULT_STALE_HOURS,
    excludeBranchPrefixes,
    excludeBranchNames,
    ignoreIssueTitlePrefixes,
  };
}

export function computeAgeHours(isoTimestamp, nowMs = Date.now()) {
  if (!isoTimestamp) return 0;
  const parsed = Date.parse(isoTimestamp);
  if (Number.isNaN(parsed)) return 0;
  return Math.max(0, (nowMs - parsed) / 3_600_000);
}

export function isBranchExcluded(branchName, defaultBranch, config) {
  if (!branchName) return { excluded: true, reason: "empty_branch" };
  if (branchName === defaultBranch) {
    return { excluded: true, reason: "default_branch" };
  }
  const lower = branchName.toLowerCase();
  for (const exact of config.excludeBranchNames || DEFAULT_EXCLUDE_BRANCH_NAMES) {
    if (lower === exact.toLowerCase()) {
      return { excluded: true, reason: `excluded_branch_name:${exact}` };
    }
  }
  for (const prefix of config.excludeBranchPrefixes || DEFAULT_EXCLUDE_BRANCH_PREFIXES) {
    const norm = prefix.toLowerCase();
    if (lower.startsWith(norm) || lower === norm.replace(/\/+$/, "")) {
      return { excluded: true, reason: `excluded_branch_prefix:${prefix}` };
    }
  }
  return { excluded: false, reason: null };
}

export function hasManagedLabel(labels = []) {
  for (const raw of labels) {
    const name = (typeof raw === "string" ? raw : raw?.name || "").toLowerCase();
    if (MANAGED_EXACT_LABELS.has(name) || name.startsWith("ticket:")) {
      return true;
    }
  }
  return false;
}

export function extractIssueNumberFromBranchName(branchName) {
  const name = String(branchName || "").trim();
  if (!name) return null;
  const prefixed = name.match(/(?:^|[/_.-])(?:dt|uui|dunting)-(\d+)(?:$|[/_.-])/i);
  if (prefixed) {
    const n = Number(prefixed[1]);
    return Number.isInteger(n) && n > 0 ? n : null;
  }
  const trailing = name.match(/(?:^|[/_.-])(\d+)$/);
  if (trailing) {
    const n = Number(trailing[1]);
    return Number.isInteger(n) && n > 0 ? n : null;
  }
  return null;
}

export function buildBatchIssuesQuery(issueNumbers) {
  const unique = Array.from(
    new Set(
      (issueNumbers || []).filter((n) => Number.isInteger(n) && n > 0)
    )
  ).sort((a, b) => a - b);
  if (unique.length === 0) return null;
  const fields = unique
    .map(
      (n) =>
        `    i_${n}: issue(number: ${n}) { number state stateReason url }`
    )
    .join("\n");
  return `query BatchIssueStates($owner: String!, $name: String!) {\n  repository(owner: $owner, name: $name) {\n${fields}\n  }\n}`;
}

export function classifyIssue(issue, ctx) {
  const nowMs = ctx.nowMs ?? Date.now();
  const staleHours = ctx.config?.staleHours ?? DEFAULT_STALE_HOURS;
  const ignorePrefixes =
    ctx.config?.ignoreIssueTitlePrefixes ?? DEFAULT_IGNORE_ISSUE_TITLE_PREFIXES;

  const labels = (issue.labels || []).map((l) =>
    typeof l === "string" ? l : l?.name || ""
  );
  const lowerLabels = labels.map((l) => l.toLowerCase());
  const assignees = (issue.assignees || []).map((a) =>
    typeof a === "string" ? a : a?.login || ""
  );
  const title = issue.title || "";
  const ageHours = Number(computeAgeHours(issue.updatedAt, nowMs).toFixed(2));
  const projectStatus = (issue.projectStatus || "").trim();
  const linkedMergedPrs = issue.linkedMergedPrs || [];

  const base = {
    kind: "issue",
    number: issue.number,
    title,
    url: issue.url || "",
    labels,
    assignees,
    projectStatus,
    updatedAt: issue.updatedAt || "",
    ageHours,
    commentsCount: issue.commentsCount ?? 0,
    linkedMergedPrs,
    parent: issue.parent || null,
  };

  // P0: ci:main-red is ALWAYS urgent regardless of staleness threshold.
  if (lowerLabels.includes(CI_RED_LABEL)) {
    return {
      ...base,
      bucket: "P0_ci_red",
      reason: "scheduled_full_sweep_red",
      suggestedAction: "diagnose_and_fix_main_red",
    };
  }

  // Persistent status boards (e.g. [Visual Status], [Visual Board], or visual-board label) are never stale work items.
  const ignoreLabels =
    ctx.config?.ignoreIssueLabels ?? DEFAULT_IGNORE_ISSUE_LABELS;
  const ignoreLabelSet = new Set(ignoreLabels.map((l) => l.toLowerCase()));
  if (lowerLabels.some((l) => ignoreLabelSet.has(l))) {
    return {
      ...base,
      bucket: "ignored",
      reason: "status_board",
      suggestedAction: "ignore",
    };
  }
  for (const prefix of ignorePrefixes) {
    if (title.toLowerCase().startsWith(prefix.toLowerCase())) {
      return {
        ...base,
        bucket: "ignored",
        reason: "status_board",
        suggestedAction: "ignore",
      };
    }
  }

  // Optional --top-level-only filter skips sub-issues that have a parent issue.
  if (ctx.topLevelOnly && issue.parent && issue.parent.number) {
    return {
      ...base,
      bucket: "ignored",
      reason: "sub_issue_filtered",
      suggestedAction: "ignore",
    };
  }

  // Not stale yet.
  if (ageHours < staleHours) {
    return {
      ...base,
      bucket: "active",
      reason: "within_stale_window",
      suggestedAction: "none",
    };
  }

  // P1: Open issue whose linked PR is already merged -> likely forgotten to close.
  if (linkedMergedPrs.length > 0) {
    return {
      ...base,
      bucket: "P1_auto_clean",
      reason: "linked_pr_already_merged",
      suggestedAction: "verify_and_close_issue",
    };
  }

  const managed = hasManagedLabel(labels);
  const hasAssignee = assignees.length > 0;
  const activeProjectStatus = ACTIVE_PROJECT_STATUSES.has(
    projectStatus.toLowerCase()
  );

  // P2: Active engineering work (managed label, assigned, or active project status).
  if (managed || hasAssignee || activeProjectStatus) {
    return {
      ...base,
      bucket: "P2_stalled_wip",
      reason: "stalled_engineering_issue",
      suggestedAction: "resume_or_close_via_go",
    };
  }

  // Check whether unlabeled, unassigned stale issue is a pure user idea or needs decision.
  const lowerTitle = title.toLowerCase();
  const hasHandoffSignal =
    HANDOFF_KEYWORDS.some((kw) => lowerTitle.includes(kw)) ||
    (issue.commentsCount ?? 0) > 0 ||
    (issue.linkedOpenPrs && issue.linkedOpenPrs.length > 0);

  if (hasHandoffSignal) {
    return {
      ...base,
      bucket: "P3_needs_decision",
      reason: "ambiguous_unlabeled_stale_issue",
      suggestedAction: "ask_user_decision",
    };
  }

  // Pure user idea / memo: unlabeled, unassigned, no comments, no PRs -> ignore.
  return {
    ...base,
    bucket: "ignored",
    reason: "user_idea_or_memo",
    suggestedAction: "ignore",
  };
}

export function classifyPr(pr, ctx) {
  const nowMs = ctx.nowMs ?? Date.now();
  const staleHours = ctx.config?.staleHours ?? DEFAULT_STALE_HOURS;
  const ageHours = Number(computeAgeHours(pr.updatedAt, nowMs).toFixed(2));

  const base = {
    kind: "pr",
    number: pr.number,
    title: pr.title || "",
    url: pr.url || "",
    headRefName: pr.headRefName || "",
    baseRefName: pr.baseRefName || "",
    isDraft: Boolean(pr.isDraft),
    mergeable: pr.mergeable || "UNKNOWN",
    ciState: pr.ciState || "UNKNOWN",
    updatedAt: pr.updatedAt || "",
    ageHours,
  };

  if (ageHours < staleHours) {
    return {
      ...base,
      bucket: "active",
      reason: "within_stale_window",
      suggestedAction: "none",
    };
  }

  let reason = "stalled_open_pr";
  let suggestedAction = "review_verify_and_merge";

  if (base.isDraft) {
    reason = "stalled_draft_pr";
    suggestedAction = "complete_or_close_draft_pr";
  } else if (base.mergeable === "CONFLICTING") {
    reason = "pr_has_merge_conflicts";
    suggestedAction = "rebase_and_verify_pr";
  } else if (base.ciState === "FAILURE" || base.ciState === "ERROR") {
    reason = "pr_ci_failing";
    suggestedAction = "fix_ci_and_merge_pr";
  } else if (base.ciState === "SUCCESS") {
    reason = "pr_green_forgotten_merge";
    suggestedAction = "verify_and_squash_merge";
  }

  return {
    ...base,
    bucket: "P2_stalled_wip",
    reason,
    suggestedAction,
  };
}

export function classifyBranch(branch, ctx) {
  const nowMs = ctx.nowMs ?? Date.now();
  const staleHours = ctx.config?.staleHours ?? DEFAULT_STALE_HOURS;
  const defaultBranch = ctx.defaultBranch || "main";
  const exclusion = isBranchExcluded(branch.name, defaultBranch, ctx.config || {});
  const ageHours = Number(computeAgeHours(branch.committedDate, nowMs).toFixed(2));

  const base = {
    kind: "branch",
    name: branch.name,
    sha: branch.sha || "",
    committedDate: branch.committedDate || "",
    ageHours,
    aheadBy: branch.aheadBy ?? null,
    behindBy: branch.behindBy ?? null,
    associatedPr: branch.associatedPr || null,
    referencedIssue: branch.referencedIssue || null,
  };

  if (exclusion.excluded) {
    return {
      ...base,
      bucket: "ignored",
      reason: exclusion.reason,
      suggestedAction: "ignore",
    };
  }

  if (ageHours < staleHours) {
    return {
      ...base,
      bucket: "active",
      reason: "within_stale_window",
      suggestedAction: "none",
    };
  }

  // Already merged into default branch (aheadBy === 0) or PR already merged/closed.
  const prClosedOrMerged =
    branch.associatedPr &&
    (branch.associatedPr.state === "MERGED" ||
      branch.associatedPr.state === "CLOSED");

  if (branch.aheadBy === 0 || prClosedOrMerged) {
    return {
      ...base,
      bucket: "P1_auto_clean",
      reason:
        branch.aheadBy === 0
          ? "branch_fully_merged_into_default"
          : `branch_pr_${branch.associatedPr.state.toLowerCase()}`,
      suggestedAction: "delete_remote_branch",
    };
  }

  // Stale branch with no PR whose referenced issue is already CLOSED (COMPLETED) -> squash remnant.
  if (
    !branch.associatedPr &&
    branch.referencedIssue &&
    branch.referencedIssue.state === "CLOSED" &&
    (!branch.referencedIssue.stateReason ||
      branch.referencedIssue.stateReason === "COMPLETED")
  ) {
    return {
      ...base,
      bucket: "P1_auto_clean",
      reason: "branch_issue_completed_squash_remnant",
      suggestedAction: "delete_remote_branch",
    };
  }

  return {
    ...base,
    bucket: "P2_stalled_wip",
    reason: branch.associatedPr
      ? "stalled_branch_with_open_pr"
      : "stalled_orphan_branch_no_pr",
    suggestedAction: branch.associatedPr
      ? "handle_via_open_pr"
      : "inspect_open_pr_or_delete",
  };
}

export function classifyMilestone(milestone, ctx) {
  const nowMs = ctx.nowMs ?? Date.now();
  const staleHours = ctx.config?.staleHours ?? DEFAULT_STALE_HOURS;
  const ageHours = Number(computeAgeHours(milestone.updatedAt, nowMs).toFixed(2));
  const openIssues = Number(milestone.openIssues ?? 0);
  const closedIssues = Number(milestone.closedIssues ?? 0);

  const base = {
    kind: "milestone",
    number: milestone.number,
    title: milestone.title || "",
    url: milestone.url || "",
    openIssues,
    closedIssues,
    updatedAt: milestone.updatedAt || "",
    ageHours,
  };

  if (openIssues === 0 && closedIssues > 0) {
    if (ageHours < staleHours) {
      return {
        ...base,
        bucket: "active",
        reason: "within_stale_window",
        suggestedAction: "none",
      };
    }
    return {
      ...base,
      bucket: "P1_auto_clean",
      reason: "milestone_all_issues_closed",
      suggestedAction: "close_milestone",
    };
  }

  return {
    ...base,
    bucket: "active",
    reason: openIssues > 0 ? "milestone_has_open_issues" : "milestone_empty_new",
    suggestedAction: "none",
  };
}

export function scanRepoData(rawRepoData, options = {}) {
  const nowMs = options.nowMs ?? Date.now();
  const config = mergeHygieneConfig(options, rawRepoData.hygieneConfig || {});
  const defaultBranch = rawRepoData.defaultBranch || "main";
  const ctx = { nowMs, config, defaultBranch, topLevelOnly: Boolean(options.topLevelOnly) };

  const buckets = {
    P0_ci_red: [],
    P1_auto_clean: [],
    P2_stalled_wip: [],
    P3_needs_decision: [],
    ignored: [],
    active: [],
  };

  for (const issue of rawRepoData.issues || []) {
    const classified = classifyIssue(issue, ctx);
    buckets[classified.bucket].push(classified);
  }
  for (const pr of rawRepoData.prs || []) {
    const classified = classifyPr(pr, ctx);
    buckets[classified.bucket].push(classified);
  }
  for (const branch of rawRepoData.branches || []) {
    const classified = classifyBranch(branch, ctx);
    buckets[classified.bucket].push(classified);
  }
  for (const milestone of rawRepoData.milestones || []) {
    const classified = classifyMilestone(milestone, ctx);
    buckets[classified.bucket].push(classified);
  }

  return {
    repo: rawRepoData.repo,
    defaultBranch,
    scannedAt: new Date(nowMs).toISOString(),
    staleHours: config.staleHours,
    excludeBranchPrefixes: config.excludeBranchPrefixes,
    counts: {
      P0_ci_red: buckets.P0_ci_red.length,
      P1_auto_clean: buckets.P1_auto_clean.length,
      P2_stalled_wip: buckets.P2_stalled_wip.length,
      P3_needs_decision: buckets.P3_needs_decision.length,
      ignored: buckets.ignored.length,
      active: buckets.active.length,
    },
    buckets,
  };
}

export function formatMarkdownReport(reports) {
  const list = Array.isArray(reports) ? reports : [reports];
  const lines = [];

  for (const r of list) {
    lines.push(
      `## ${r.repo} (default: \`${r.defaultBranch}\`, stale >= ${r.staleHours}h)`
    );
    lines.push(
      `- Summary: P0 CI Red=${r.counts.P0_ci_red} | P1 Auto-Clean=${r.counts.P1_auto_clean} | P2 Stalled WIP=${r.counts.P2_stalled_wip} | P3 Needs Decision=${r.counts.P3_needs_decision} | Ignored=${r.counts.ignored} | Active(<${r.staleHours}h)=${r.counts.active}`
    );

    if (r.buckets.P0_ci_red.length > 0) {
      lines.push("### P0: CI Main Red (`ci:main-red`)");
      for (const item of r.buckets.P0_ci_red) {
        lines.push(
          `- Issue #${item.number}: ${item.title} (${item.ageHours}h ago) ${item.url}`
        );
      }
    }

    if (r.buckets.P1_auto_clean.length > 0) {
      lines.push("### P1: Deterministic Auto-Clean");
      for (const item of r.buckets.P1_auto_clean) {
        if (item.kind === "branch") {
          lines.push(
            `- Branch \`${item.name}\` (${item.ageHours}h, ahead=${item.aheadBy ?? "?"}) — ${item.reason} -> \`${item.suggestedAction}\``
          );
        } else if (item.kind === "milestone") {
          lines.push(
            `- Milestone #${item.number}: ${item.title} (open=0, closed=${item.closedIssues}, ${item.ageHours}h) — ${item.reason} -> \`${item.suggestedAction}\``
          );
        } else {
          lines.push(
            `- Issue #${item.number}: ${item.title} (${item.ageHours}h) — ${item.reason} -> \`${item.suggestedAction}\``
          );
        }
      }
    }

    if (r.buckets.P2_stalled_wip.length > 0) {
      lines.push("### P2: Stalled WIP (>= threshold)");
      for (const item of r.buckets.P2_stalled_wip) {
        if (item.kind === "pr") {
          lines.push(
            `- PR #${item.number} (${item.isDraft ? "draft" : "ready"}, CI=${item.ciState}, mergeable=${item.mergeable}, ${item.ageHours}h): ${item.title} -> \`${item.suggestedAction}\``
          );
        } else if (item.kind === "branch") {
          lines.push(
            `- Branch \`${item.name}\` (ahead=${item.aheadBy ?? "?"}, behind=${item.behindBy ?? "?"}, ${item.ageHours}h) — ${item.reason} -> \`${item.suggestedAction}\``
          );
        } else {
          lines.push(
            `- Issue #${item.number} [${item.labels.join(", ") || "assigned"}] (${item.ageHours}h): ${item.title} -> \`${item.suggestedAction}\``
          );
        }
      }
    }

    if (r.buckets.P3_needs_decision.length > 0) {
      lines.push("### P3: Needs Human Decision");
      for (const item of r.buckets.P3_needs_decision) {
        lines.push(
          `- Issue #${item.number} (comments=${item.commentsCount}, ${item.ageHours}h): ${item.title} ${item.url}`
        );
      }
    }

    if (r.buckets.ignored.length > 0) {
      const ignoredBranches = r.buckets.ignored
        .filter((i) => i.kind === "branch")
        .map((i) => `\`${i.name}\``);
      const ignoredIssues = r.buckets.ignored
        .filter((i) => i.kind === "issue")
        .map((i) => `#${i.number}(${i.reason})`);
      const parts = [];
      if (ignoredBranches.length) parts.push(`branches: ${ignoredBranches.join(", ")}`);
      if (ignoredIssues.length) parts.push(`issues: ${ignoredIssues.join(", ")}`);
      lines.push(`- Ignored: ${parts.join(" | ")}`);
    }

    lines.push("");
  }

  return lines.join("\n").trim() + "\n";
}

function resolveGitHubToken() {
  if (process.env.GH_TOKEN) return process.env.GH_TOKEN;
  if (process.env.GITHUB_TOKEN) return process.env.GITHUB_TOKEN;
  try {
    return execFileSync("gh", ["auth", "token"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  } catch {
    throw new Error(
      "Missing GitHub authentication. Set GH_TOKEN or run `gh auth login`."
    );
  }
}

function detectRepoFromGit(cwd = process.cwd()) {
  try {
    const remote = execFileSync("git", ["remote", "get-url", "origin"], {
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    const match = remote.match(/github\.com[:/]([^/]+\/[^/.]+?)(?:\.git)?$/i);
    if (match) return match[1];
  } catch {
    // Fall through
  }
  throw new Error("Could not infer GitHub repo from git origin; pass --repo owner/name.");
}

async function ghRest(path, token) {
  const url = path.startsWith("http") ? path : `https://api.github.com${path}`;
  const resp = await fetch(url, {
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json",
      "User-Agent":
        "Mozilla/5.0 (compatible; Google-Agent; +https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)",
      "X-GitHub-Api-Version": "2022-11-28",
    },
  });
  if (resp.status === 404) return null;
  if (!resp.ok) {
    const body = await resp.text();
    throw new Error(`GitHub REST ${resp.status} for ${path}: ${body.slice(0, 200)}`);
  }
  return resp.json();
}

async function ghGraphql(query, variables, token) {
  const resp = await fetch("https://api.github.com/graphql", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Content-Type": "application/json",
      "GraphQL-Features": "sub_issues",
      "User-Agent":
        "Mozilla/5.0 (compatible; Google-Agent; +https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)",
    },
    body: JSON.stringify({ query, variables }),
  });
  if (!resp.ok) {
    const body = await resp.text();
    throw new Error(`GitHub GraphQL ${resp.status}: ${body.slice(0, 200)}`);
  }
  const data = await resp.json();
  if (data.errors?.length) {
    // Non-fatal partial errors (e.g., missing read:project scope) can still return data.
    if (!data.data) {
      throw new Error(`GitHub GraphQL error: ${data.errors[0].message}`);
    }
  }
  return data.data;
}

const REPO_SNAPSHOT_QUERY = `
query RepoHygieneSnapshot($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    hygieneFile: object(expression: "HEAD:.pengj-templates/hygiene.toml") {
      ... on Blob { text }
    }
    issues(states: OPEN, first: 100, orderBy: { field: UPDATED_AT, direction: DESC }) {
      nodes {
        number
        title
        url
        updatedAt
        parent { number state }
        comments { totalCount }
        labels(first: 20) { nodes { name } }
        assignees(first: 10) { nodes { login } }
        timelineItems(itemTypes: [CROSS_REFERENCED_EVENT], first: 15) {
          nodes {
            ... on CrossReferencedEvent {
              source {
                ... on PullRequest {
                  number
                  state
                  merged
                  url
                }
              }
            }
          }
        }
      }
    }
    pullRequests(states: OPEN, first: 50, orderBy: { field: UPDATED_AT, direction: DESC }) {
      nodes {
        number
        title
        url
        isDraft
        mergeable
        headRefName
        baseRefName
        updatedAt
        commits(last: 1) {
          nodes {
            commit {
              statusCheckRollup { state }
            }
          }
        }
      }
    }
    milestones(states: [OPEN], first: 50, orderBy: { field: UPDATED_AT, direction: DESC }) {
      nodes {
        number
        title
        url
        updatedAt
        openIssues: issues(states: [OPEN]) { totalCount }
        closedIssues: issues(states: [CLOSED]) { totalCount }
      }
    }
    refs(refPrefix: "refs/heads/", first: 100) {
      nodes {
        name
        target {
          ... on Commit {
            oid
            committedDate
          }
        }
        associatedPullRequests(first: 3, orderBy: { field: UPDATED_AT, direction: DESC }) {
          nodes {
            number
            state
            url
          }
        }
      }
    }
  }
}
`;

export async function fetchRepoData(repo, token, cliOptions = {}) {
  const [owner, name] = repo.split("/");
  if (!owner || !name) {
    throw new Error(`Invalid repository format "${repo}". Expected "owner/name".`);
  }

  const gql = await ghGraphql(REPO_SNAPSHOT_QUERY, { owner, name }, token);
  const r = gql?.repository;
  if (!r) {
    throw new Error(`Repository not found or inaccessible: ${repo}`);
  }

  const defaultBranch = r.defaultBranchRef?.name || "main";
  const hygieneConfig = parseHygieneToml(r.hygieneFile?.text || "");
  const effectiveConfig = mergeHygieneConfig(cliOptions, hygieneConfig);

  const issues = (r.issues?.nodes || []).map((node) => {
    const linkedMergedPrs = [];
    const linkedOpenPrs = [];
    for (const ev of node.timelineItems?.nodes || []) {
      const src = ev?.source;
      if (!src || !src.number) continue;
      if (src.merged || src.state === "MERGED") {
        linkedMergedPrs.push({ number: src.number, url: src.url });
      } else if (src.state === "OPEN") {
        linkedOpenPrs.push({ number: src.number, url: src.url });
      }
    }
    return {
      number: node.number,
      title: node.title,
      url: node.url,
      updatedAt: node.updatedAt,
      commentsCount: node.comments?.totalCount ?? 0,
      labels: (node.labels?.nodes || []).map((l) => l.name),
      assignees: (node.assignees?.nodes || []).map((a) => a.login),
      linkedMergedPrs,
      linkedOpenPrs,
      parent: node.parent
        ? { number: node.parent.number, state: node.parent.state }
        : null,
    };
  });

  const prs = (r.pullRequests?.nodes || []).map((node) => {
    const lastCommit = node.commits?.nodes?.[0]?.commit;
    return {
      number: node.number,
      title: node.title,
      url: node.url,
      isDraft: node.isDraft,
      mergeable: node.mergeable,
      headRefName: node.headRefName,
      baseRefName: node.baseRefName,
      updatedAt: node.updatedAt,
      ciState: lastCommit?.statusCheckRollup?.state || "UNKNOWN",
    };
  });

  const rawBranches = (r.refs?.nodes || []).map((node) => ({
    name: node.name,
    sha: node.target?.oid || "",
    committedDate: node.target?.committedDate || "",
    associatedPr: node.associatedPullRequests?.nodes?.[0] || null,
    aheadBy: null,
    behindBy: null,
  }));

  // Only call REST compare for non-excluded, stale branches to save API quota.
  const nowMs = cliOptions.nowMs ?? Date.now();
  const branchesToCompare = rawBranches.filter((b) => {
    const ex = isBranchExcluded(b.name, defaultBranch, effectiveConfig);
    if (ex.excluded) return false;
    return computeAgeHours(b.committedDate, nowMs) >= effectiveConfig.staleHours;
  });

  await Promise.all(
    branchesToCompare.map(async (b) => {
      try {
        const cmp = await ghRest(
          `/repos/${repo}/compare/${encodeURIComponent(defaultBranch)}...${encodeURIComponent(b.name)}`,
          token
        );
        if (cmp) {
          b.aheadBy = cmp.ahead_by;
          b.behindBy = cmp.behind_by;
        }
      } catch {
        // Leave aheadBy/behindBy null if compare fails (e.g. unrelated history).
      }
    })
  );

  // Batch-query referenced issues for stale branches with no PR (squash-remnant check).
  const branchIssueCandidates = [];
  for (const b of branchesToCompare) {
    if (!b.associatedPr && b.aheadBy !== 0) {
      const issueNum = extractIssueNumberFromBranchName(b.name);
      if (issueNum) {
        branchIssueCandidates.push({ branch: b, issueNum });
      }
    }
  }
  if (branchIssueCandidates.length > 0) {
    const batchQuery = buildBatchIssuesQuery(
      branchIssueCandidates.map((c) => c.issueNum)
    );
    if (batchQuery) {
      try {
        const batchData = await ghGraphql(batchQuery, { owner, name }, token);
        const repoNode = batchData?.repository || {};
        for (const { branch, issueNum } of branchIssueCandidates) {
          const info = repoNode[`i_${issueNum}`];
          if (info && info.number) {
            branch.referencedIssue = {
              number: info.number,
              state: info.state,
              stateReason: info.stateReason || null,
              url: info.url || "",
            };
          }
        }
      } catch {
        // Non-fatal: leave referencedIssue unset if batch lookup fails.
      }
    }
  }

  const milestones = (r.milestones?.nodes || []).map((node) => ({
    number: node.number,
    title: node.title || "",
    url: node.url || "",
    updatedAt: node.updatedAt || "",
    openIssues: node.openIssues?.totalCount ?? 0,
    closedIssues: node.closedIssues?.totalCount ?? 0,
  }));

  return {
    repo,
    defaultBranch,
    hygieneConfig,
    issues,
    prs,
    branches: rawBranches,
    milestones,
  };
}

export function parseCliArgs(argv) {
  const args = {
    repos: [],
    staleHours: undefined,
    excludeBranchPrefixes: [],
    topLevelOnly: false,
    format: "markdown",
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      args.help = true;
    } else if (arg === "--repo" && argv[i + 1]) {
      args.repos.push(argv[++i]);
    } else if (arg === "--repos" && argv[i + 1]) {
      args.repos.push(
        ...argv[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (arg === "--stale-hours" && argv[i + 1]) {
      args.staleHours = Number(argv[++i]);
    } else if (arg === "--exclude-prefixes" && argv[i + 1]) {
      args.excludeBranchPrefixes.push(
        ...argv[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (arg === "--top-level-only") {
      args.topLevelOnly = true;
    } else if (arg === "--json") {
      args.format = "json";
    } else if (arg === "--markdown") {
      args.format = "markdown";
    } else if (arg === "--format" && argv[i + 1]) {
      args.format = argv[++i];
    }
  }

  return args;
}

async function main() {
  const args = parseCliArgs(process.argv.slice(2));
  if (args.help) {
    console.log(
      [
        "Usage: node repo-hygiene-scan.mjs [options]",
        "",
        "Options:",
        "  --repo <owner/name>            Repository to scan (repeatable; defaults to git origin)",
        "  --repos <r1,r2,...>            Comma-separated list of repositories to scan in parallel",
        "  --stale-hours <hours>          Staleness threshold in hours (default: 12)",
        "  --exclude-prefixes <p1,p2,...> Additional branch prefixes to exclude",
        "  --top-level-only               Ignore sub-issues that have a parent issue",
        "  --json                         Output structured JSON",
        "  --markdown                     Output concise Markdown (default)",
      ].join("\n")
    );
    return;
  }

  const token = resolveGitHubToken();
  const targetRepos = args.repos.length > 0 ? args.repos : [detectRepoFromGit()];

  const reports = await Promise.all(
    targetRepos.map(async (repo) => {
      const raw = await fetchRepoData(repo, token, args);
      return scanRepoData(raw, args);
    })
  );

  if (args.format === "json") {
    console.log(JSON.stringify(reports.length === 1 ? reports[0] : reports, null, 2));
  } else {
    process.stdout.write(formatMarkdownReport(reports));
  }
}

function isDirectEntry() {
  if (!process.argv[1]) return false;
  try {
    const selfReal = realpathSync(fileURLToPath(import.meta.url));
    const entryReal = realpathSync(resolve(process.argv[1]));
    return selfReal === entryReal;
  } catch {
    return false;
  }
}

if (isDirectEntry()) {
  main().catch((err) => {
    console.error(`[repo-hygiene-scan] ${err.message}`);
    process.exitCode = 1;
  });
}