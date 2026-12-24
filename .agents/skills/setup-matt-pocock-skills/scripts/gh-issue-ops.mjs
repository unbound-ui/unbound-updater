#!/usr/bin/env node
// Deterministic GitHub Issue tracker helper for agent skills.
// Requires Node.js 18+ and either authenticated `gh` CLI or GH_TOKEN / GITHUB_TOKEN / ~/.config/gh_token.
// Automatically falls back to native Node fetch (REST + GraphQL) when `gh` is unavailable.
// Pure English output and zero literal Han characters to satisfy pengj-templates bidirectional i18n audit.

import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

export const MANAGED_LABELS = [
  { name: "spec", color: "5319e7", description: "Parent specification issue", descriptionZh: "\u7236\u7ea7\u89c4\u683c\u8bf4\u660e\uff08Spec\uff09issue" },
  { name: "ticket:feat", color: "0e8a16", description: "Implementation ticket: new feature", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u65b0\u7279\u6027" },
  { name: "ticket:fix", color: "d93f0b", description: "Implementation ticket: bug fix", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u7f3a\u9677\u4fee\u590d" },
  { name: "ticket:refactor", color: "1d76db", description: "Implementation ticket: refactoring", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u91cd\u6784" },
  { name: "ticket:perf", color: "0052cc", description: "Implementation ticket: performance optimization", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u6027\u80fd\u4f18\u5316" },
  { name: "ticket:test", color: "006b75", description: "Implementation ticket: testing and verification", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u6d4b\u8bd5\u4e0e\u95e8\u7981\u9a8c\u6536" },
  { name: "ticket:docs", color: "0075ca", description: "Implementation ticket: documentation and ADR", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u6587\u6863\u3001\u672f\u8bed\u8868\u4e0e ADR" },
  { name: "ticket:chore", color: "cfd3d7", description: "Implementation ticket: build, CI, or maintenance", descriptionZh: "\u5b9e\u65bd\u5de5\u5355\uff1a\u6784\u5efa\u3001CI \u6216\u7ef4\u62a4" },
  { name: "wayfinder:map", color: "5319e7", description: "Wayfinder decision map", descriptionZh: "Wayfinder \u51b3\u7b56\u4e3b\u5730\u56fe" },
  { name: "wayfinder:research", color: "0075ca", description: "Wayfinder research ticket", descriptionZh: "Wayfinder \u8c03\u7814\u5de5\u5355" },
  { name: "wayfinder:prototype", color: "fbca04", description: "Wayfinder prototype ticket", descriptionZh: "Wayfinder \u539f\u578b\u5de5\u5355" },
  { name: "wayfinder:grilling", color: "d876e3", description: "Wayfinder grilling ticket", descriptionZh: "Wayfinder \u8ffd\u95ee\u51b3\u7b56\u5de5\u5355" },
  { name: "wayfinder:task", color: "0e8a16", description: "Wayfinder prerequisite task", descriptionZh: "Wayfinder \u524d\u7f6e\u4efb\u52a1\u5de5\u5355" },
  { name: "bug", color: "d73a4a", description: "Standalone bug report", descriptionZh: "\u72ec\u7acb\u7f3a\u9677\u62a5\u544a" },
  { name: "ready-for-human", color: "fbca04", description: "Requires human implementation or decision", descriptionZh: "\u9700\u4eba\u7c7b\u4eb2\u81ea\u5b9e\u73b0\u6216\u62cd\u677f\uff08\u9ed8\u8ba4\u5de5\u5355\u5f52 Agent\uff09" },
  { name: "needs-info", color: "d876e3", description: "Waiting for more information", descriptionZh: "\u4fe1\u606f\u4e0d\u8db3\uff0c\u7b49\u5f85\u8865\u5145" },
  { name: "needs-triage", color: "ededed", description: "Needs maintainer triage", descriptionZh: "\u5916\u90e8\u6216\u672a\u6574\u7406 issue\uff0c\u7b49\u5f85\u7ef4\u62a4\u8005\u8bc4\u4f30" },
];

export const PRIMARY_MANAGED_LABELS = new Set([
  "spec",
  "ticket:feat",
  "ticket:fix",
  "ticket:refactor",
  "ticket:perf",
  "ticket:test",
  "ticket:docs",
  "ticket:chore",
  "bug",
  "wayfinder:map",
  "wayfinder:research",
  "wayfinder:prototype",
  "wayfinder:grilling",
  "wayfinder:task",
]);

export const DEPRECATED_LABELS = new Set([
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
]);

const SCOPE_PATTERN = "[a-z0-9][a-z0-9,._/-]*";
const INTERNAL_QUESTION_RE = /\bQ\d+\b/i;
export const ASSIGNEE_REQUIRED_STATUSES = new Set(["in progress", "in review", "done"]);

// Chinese section titles are encoded via \uXXXX escapes so the script contains zero literal Han characters.
const SPEC_REQUIRED_SECTIONS = [
  { key: "problem", en: "Problem Statement", zh: "\u95ee\u9898\u9648\u8ff0" },
  { key: "solution", en: "Solution", zh: "\u89e3\u51b3\u65b9\u6848" },
  { key: "stories", en: "User Stories", zh: "\u7528\u6237\u6545\u4e8b" },
  { key: "impl", en: "Implementation Decisions", zh: "\u5b9e\u73b0\u51b3\u7b56" },
  { key: "testing", en: "Testing Decisions", zh: "\u6d4b\u8bd5\u51b3\u7b56" },
  { key: "oos", en: "Out of Scope", zh: "\u8303\u56f4\u4e4b\u5916" },
  { key: "notes", en: "Further Notes", zh: "\u8865\u5145\u8bf4\u660e" },
];

const PATH_EXEMPT_SECTIONS = [
  { en: "Further Notes", zh: "\u8865\u5145\u8bf4\u660e" },
  { en: "Original Idea", zh: "\u539f\u59cb\u60f3\u6cd5" },
];

const NUMBERED_STORY_RE = /^\s*\d+[.)\u3001]\s+\S/m;
const CHECKLIST_ITEM_RE = /^\s*[-*]\s+\[[ xX]\]\s+\S/m;
const URL_RE = /https?:\/\/[^\s)>\]"'`]+/gi;
const SKILL_SCRIPT_REF_RE =
  /(?:\.agents\/skills\/[a-z0-9_-]+\/scripts\/[A-Za-z0-9._-]+\.(?:mjs|js|py|sh|ps1))/gi;
const TOOL_SCRIPT_CMD_RE =
  /(?:\bnode\s+|\bpython3?\s+|\bpwsh\s+|\bbash\s+|\bsh\s+)[^\s`"')]*\/(?:gh-issue-ops\.mjs|ci-ctl\.py|ensure-mcp\.mjs|sync-branch\.ps1|show-branch-topology\.ps1|continue-sync\.ps1|create-repo\.py|live_desktop_client\.py)/gi;
const CONCRETE_SOURCE_PATH_RE =
  /(?<![A-Za-z0-9_:/.-])(?:\.{1,2}\/)?(?:[A-Za-z0-9_.-]+\/)+[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|mts|cts|js|jsx|mjs|cjs|py|go|java|kt|c|cc|cpp|h|hpp|cs|rb|php|swift|sh|bash|zsh|ps1|cmd|bat|toml|yml|yaml|json|jsonc|md|mdx|sql|css|scss|less|html|htm|xml|vue|svelte|just|lock)(?![A-Za-z0-9_/-])/gi;

export const DEFAULT_PRIVATE_REPO_KEYWORDS = [];
export const PRIVATE_KEYWORDS_CONFIG_PATH = join(homedir(), ".config", "pengj-private-keywords");
export const KNOWN_PUBLIC_OWNERS = new Set(["unbound-ui", "pengjiaxusz"]);
export const KNOWN_PUBLIC_REPOS = new Set([
  "unbound-ui/unbound-ui",
  "unbound-ui/unbound-3d",
  "pengjiaxusz/pengj-templates",
  "pengjiaxusz/bque",
  "pengjiaxusz/ci-worker",
]);

export function isKnownPublicRepo(repo) {
  if (typeof repo !== "string") {
    return null;
  }
  const normalized = repo.trim().toLowerCase();
  if (!normalized || !normalized.includes("/")) {
    return null;
  }
  const [owner] = normalized.split("/");
  if (KNOWN_PUBLIC_REPOS.has(normalized) || KNOWN_PUBLIC_OWNERS.has(owner)) {
    return true;
  }
  return null;
}

function parseKeywordList(raw) {
  if (Array.isArray(raw)) {
    return raw.map((item) => String(item || "").trim()).filter(Boolean);
  }
  if (typeof raw !== "string") {
    return [];
  }
  return raw
    .split(/[\r\n,|]+/)
    .map((token) => token.trim())
    .filter(Boolean);
}

export function loadPrivateRepoKeywords({
  privateRepoKeywords = undefined,
  keywordsFilePath = PRIVATE_KEYWORDS_CONFIG_PATH,
} = {}) {
  if (privateRepoKeywords !== undefined && privateRepoKeywords !== null) {
    return parseKeywordList(privateRepoKeywords);
  }
  const envRaw = (process.env.PENGJ_PRIVATE_REPO_KEYWORDS || "").trim();
  if (envRaw) {
    return parseKeywordList(envRaw);
  }
  if (keywordsFilePath && existsSync(keywordsFilePath)) {
    try {
      const lines = readFileSync(keywordsFilePath, "utf8")
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter((line) => line && !line.startsWith("#"));
      const parsed = [];
      for (const line of lines) {
        parsed.push(...parseKeywordList(line));
      }
      if (parsed.length > 0) {
        return parsed;
      }
    } catch {
      // Ignore unreadable optional local config file.
    }
  }
  return [...DEFAULT_PRIVATE_REPO_KEYWORDS];
}

export function findPrivateRefMatches(text, options = {}) {
  const keywords = loadPrivateRepoKeywords(options);
  if (keywords.length === 0) {
    return [];
  }
  const rawPattern = keywords.join("|");
  let re;
  try {
    re = new RegExp(rawPattern, "gi");
  } catch (err) {
    throw new Error(`Invalid private keyword regex "${rawPattern}": ${err.message}`);
  }
  const found = [];
  const seen = new Set();
  const content = String(text || "");
  let match;
  while ((match = re.exec(content)) !== null) {
    const token = match[0];
    if (!token) {
      re.lastIndex += 1;
      continue;
    }
    const key = token.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      found.push(token);
    }
  }
  return found;
}

const GITHUB_API_BASE = (process.env.GITHUB_API_URL || "https://api.github.com").replace(/\/+$/, "");

let cachedGhAvailable = null;
let cachedToken = null;
let cachedViewerLogin = null;

function escapeRegex(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function normalizeHeadingText(raw) {
  return raw.replace(/\s+#+\s*$/, "").trim();
}

function matchesBilingualHeading(headingText, { en, zh }) {
  const norm = normalizeHeadingText(headingText);
  const enEsc = escapeRegex(en);
  const zhEsc = zh ? escapeRegex(zh) : null;
  if (new RegExp(`^${enEsc}$`, "i").test(norm)) {
    return true;
  }
  if (!zhEsc) {
    return false;
  }
  const patterns = [
    new RegExp(`^${zhEsc}$`),
    new RegExp(`^${zhEsc}\\s*[(\\uff08]\\s*${enEsc}\\s*[)\\uff09]$`, "i"),
    new RegExp(`^${enEsc}\\s*[(\\uff08]\\s*${zhEsc}\\s*[)\\uff09]$`, "i"),
  ];
  return patterns.some((re) => re.test(norm));
}

function parseMarkdownSections(body) {
  const lines = String(body || "").split(/\r?\n/);
  const preamble = [];
  const sections = [];
  let current = null;
  let inFence = false;
  let fenceMarker = "";

  for (const line of lines) {
    const fenceMatch = line.match(/^\s*(`{3,}|~{3,})/);
    if (fenceMatch) {
      const marker = fenceMatch[1][0];
      if (!inFence) {
        inFence = true;
        fenceMarker = marker;
      } else if (marker === fenceMarker) {
        inFence = false;
        fenceMarker = "";
      }
      continue;
    }
    if (inFence) {
      continue;
    }

    const headingMatch = line.match(/^##\s+(.+?)\s*$/);
    if (headingMatch) {
      current = {
        heading: normalizeHeadingText(headingMatch[1]),
        nonFenceLines: [],
      };
      sections.push(current);
      continue;
    }

    if (current) {
      current.nonFenceLines.push(line);
    } else {
      preamble.push(line);
    }
  }

  return { preamble, sections };
}

function findConcreteSourcePaths(body) {
  const { preamble, sections } = parseMarkdownSections(body);
  const candidateLines = [...preamble];

  for (const sec of sections) {
    const isExempt = PATH_EXEMPT_SECTIONS.some((rule) => matchesBilingualHeading(sec.heading, rule));
    if (!isExempt) {
      candidateLines.push(...sec.nonFenceLines);
    }
  }

  const found = [];
  const seen = new Set();
  for (const rawLine of candidateLines) {
    const sanitized = rawLine
      .replace(URL_RE, " ")
      .replace(TOOL_SCRIPT_CMD_RE, " ")
      .replace(SKILL_SCRIPT_REF_RE, " ");
    CONCRETE_SOURCE_PATH_RE.lastIndex = 0;
    let match;
    while ((match = CONCRETE_SOURCE_PATH_RE.exec(sanitized)) !== null) {
      const pathToken = match[0];
      if (!seen.has(pathToken)) {
        seen.add(pathToken);
        found.push(pathToken);
      }
    }
  }

  return found;
}

export function validateIssueRecord(issue, options = {}) {
  const violations = [];
  const title = typeof issue?.title === "string" ? issue.title.trim() : "";
  const body = typeof issue?.body === "string" ? issue.body.trim() : "";
  const labels = (issue?.labels || [])
    .map((l) => (typeof l === "string" ? l : l?.name))
    .filter(Boolean);
  const lowerLabels = labels.map((l) => l.toLowerCase());
  const status =
    typeof issue?.status === "string"
      ? issue.status.trim()
      : typeof issue?.status?.name === "string"
        ? issue.status.name.trim()
        : "";

  const requireStatus = options.requireStatus !== false;
  const isDraft = Boolean(options.draft);
  const requireSubTicketIndex = Boolean(options.requireSubTicketIndex);
  const expectedSubTicketTotal =
    Number.isInteger(options.expectedSubTicketTotal) && options.expectedSubTicketTotal > 0
      ? options.expectedSubTicketTotal
      : null;

  if (!body) {
    violations.push("Issue body must not be empty");
  }

  for (const label of labels) {
    if (DEPRECATED_LABELS.has(label.toLowerCase())) {
      violations.push(`Deprecated noise label present: ${label}`);
    }
  }

  const primaryLabels = lowerLabels.filter((l) => PRIMARY_MANAGED_LABELS.has(l));
  if (primaryLabels.length === 0) {
    violations.push(
      "Missing primary managed label (expected spec, ticket:<type>, bug, or wayfinder:*)"
    );
  }

  const ticketLabel = primaryLabels.find((l) => l.startsWith("ticket:"));
  const hasSpec = primaryLabels.includes("spec");
  const hasBug = primaryLabels.includes("bug");

  if (!title) {
    violations.push("Issue title must not be empty");
  } else {
    if (INTERNAL_QUESTION_RE.test(title)) {
      violations.push("Title must not contain internal grilling question numbers (e.g., Q1, Q2)");
    }

    if (hasSpec) {
      const specRe = new RegExp(`^spec\\(${SCOPE_PATTERN}\\):\\s+\\S`);
      if (!specRe.test(title)) {
        violations.push('Title must match "spec(<scope>): <concise title>" for spec issues');
      }
    } else if (ticketLabel) {
      const type = ticketLabel.slice("ticket:".length);
      const indexPart = requireSubTicketIndex ? "\\[(\\d+)\\/(\\d+)\\]\\s+" : "(?:\\[(\\d+)\\/(\\d+)\\]\\s+)?";
      const ticketRe = new RegExp(`^${type}\\(${SCOPE_PATTERN}\\):\\s+${indexPart}\\S`);
      const match = title.match(ticketRe);
      if (!match) {
        const fmt = requireSubTicketIndex
          ? `${type}(<scope>): [i/N] <concise title>`
          : `${type}(<scope>): <concise title> (or with [i/N])`;
        violations.push(`Title must match "${fmt}" for ${ticketLabel} issues`);
      } else if (match[1] && match[2]) {
        const idx = Number(match[1]);
        const denom = Number(match[2]);
        if (idx < 1 || denom < 1 || idx > denom) {
          violations.push(`Sub-ticket index [${idx}/${denom}] is out of range`);
        }
        if (expectedSubTicketTotal !== null && denom !== expectedSubTicketTotal) {
          violations.push(
            `Sub-ticket index denominator [${idx}/${denom}] has N=${denom}, expected ${expectedSubTicketTotal}`
          );
        }
      }
    } else if (hasBug) {
      const bugRe = new RegExp(`^(?:fix|bug)\\(${SCOPE_PATTERN}\\):\\s+\\S`);
      if (!bugRe.test(title)) {
        violations.push('Title must match "fix(<scope>): <concise title>" for bug issues');
      }
    }
  }

  if (body) {
    const { sections } = parseMarkdownSections(body);

    if (hasSpec && !isDraft) {
      let storiesSection = null;
      for (const reqSec of SPEC_REQUIRED_SECTIONS) {
        const matched = sections.find((s) => matchesBilingualHeading(s.heading, reqSec));
        if (!matched) {
          violations.push(`Spec body is missing required section "## ${reqSec.en}"`);
        } else if (reqSec.key === "stories") {
          storiesSection = matched;
        }
      }
      if (storiesSection && !NUMBERED_STORY_RE.test(storiesSection.nonFenceLines.join("\n"))) {
        violations.push(
          'Spec section "## User Stories" must contain at least one numbered user story (e.g., "1. ...")'
        );
      }
    }

    if (ticketLabel) {
      const requiredTicketSections = requireSubTicketIndex
        ? ["Parent", "What to build", "Acceptance criteria"]
        : ["What to build", "Acceptance criteria"];

      let acceptanceSection = null;
      for (const secName of requiredTicketSections) {
        const matched = sections.find((s) => matchesBilingualHeading(s.heading, { en: secName }));
        if (!matched) {
          violations.push(`Ticket body is missing required section "## ${secName}"`);
        } else if (secName === "Acceptance criteria") {
          acceptanceSection = matched;
        }
      }

      if (acceptanceSection && !CHECKLIST_ITEM_RE.test(acceptanceSection.nonFenceLines.join("\n"))) {
        violations.push(
          'Ticket section "## Acceptance criteria" must contain at least one checklist item ("- [ ] ..." or "- [x] ...")'
        );
      }
    }

    if (hasSpec || Boolean(ticketLabel)) {
      const concretePaths = findConcreteSourcePaths(body);
      if (concretePaths.length > 0) {
        violations.push(
          `Body must not reference concrete source file paths (found: ${concretePaths.join(", ")})`
        );
      }
    }
  }

  const assignees = (issue?.assignees || [])
    .map((a) => (typeof a === "string" ? a.trim() : a?.login?.trim()))
    .filter(Boolean);

  if (requireStatus) {
    if (!status) {
      violations.push("Native Issue Status must be set (Backlog, Todo, In progress, In review, or Done)");
    } else {
      if (
        options.expectStatus &&
        status.toLowerCase() !== String(options.expectStatus).trim().toLowerCase()
      ) {
        violations.push(
          `Native Issue Status is "${status}", expected "${options.expectStatus}"`
        );
      }
      if (ASSIGNEE_REQUIRED_STATUSES.has(status.toLowerCase()) && assignees.length === 0) {
        const issueHint = issue?.number ? ` --issue ${issue.number}` : " --issue <N>";
        violations.push(
          `Issue with status "${status}" must have at least one assignee (run: node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs assign-issue${issueHint} --assignee @me)`
        );
      }
    }
  }

  const allowPrivateRef = Boolean(options.allowPrivateRef);
  let isPublicRepo = false;
  if (typeof options.isPublicRepo === "boolean") {
    isPublicRepo = options.isPublicRepo;
  } else if (typeof options.repo === "string" && options.repo.trim()) {
    isPublicRepo = isKnownPublicRepo(options.repo) === true;
  }

  if (isPublicRepo && !allowPrivateRef) {
    const matchedPrivateRefs = findPrivateRefMatches(`${title}\n${body}`, {
      privateRepoKeywords: options.privateRepoKeywords,
      keywordsFilePath: options.keywordsFilePath,
    });
    if (matchedPrivateRefs.length > 0) {
      violations.push(
        `Public repository privacy guard: title/body references private project keyword(s) (${matchedPrivateRefs.join(", ")}). Remove private references or pass --allow-private-ref explicitly.`
      );
    }
  }

  return {
    ok: violations.length === 0,
    violations,
  };
}

export function normalizeMilestone(milestone) {
  if (!milestone) {
    return null;
  }
  if (typeof milestone === "number" && Number.isInteger(milestone) && milestone > 0) {
    return { number: milestone, title: null };
  }
  if (typeof milestone === "string" && milestone.trim()) {
    const trimmed = milestone.trim();
    const asNum = Number(trimmed);
    if (Number.isInteger(asNum) && asNum > 0) {
      return { number: asNum, title: null };
    }
    return { number: null, title: trimmed };
  }
  if (typeof milestone === "object") {
    const num = Number(milestone.number);
    const title = typeof milestone.title === "string" && milestone.title.trim() ? milestone.title.trim() : null;
    if (Number.isInteger(num) && num > 0) {
      return { number: num, title };
    }
    if (title) {
      return { number: null, title };
    }
  }
  return null;
}

export function matchMilestoneRef(milestones = [], ref) {
  if (ref === null || ref === undefined) {
    return null;
  }
  const raw = String(ref).trim();
  if (!raw || raw.toLowerCase() === "none" || raw.toLowerCase() === "null") {
    return null;
  }
  if (/^\d+$/.test(raw)) {
    const num = Number(raw);
    const byNum = milestones.find((m) => Number(m?.number) === num);
    if (byNum) {
      return byNum;
    }
  }
  const lower = raw.toLowerCase();
  return milestones.find((m) => String(m?.title || "").trim().toLowerCase() === lower) || null;
}

export function resolveEffectiveMilestoneNumber({
  explicitMilestone = null,
  parentMilestone = null,
  noInheritMilestone = false,
} = {}) {
  if (explicitMilestone !== null && explicitMilestone !== undefined) {
    const num = Number(explicitMilestone);
    return Number.isInteger(num) && num > 0 ? num : null;
  }
  if (!noInheritMilestone) {
    const normParent = normalizeMilestone(parentMilestone);
    if (normParent && Number.isInteger(normParent.number) && normParent.number > 0) {
      return normParent.number;
    }
  }
  return null;
}

export function computeFrontier(issues = [], { scope = null } = {}) {
  const realIssues = (issues || []).filter((item) => item && !item.pull_request);
  const containers = [];
  const ready = [];
  const blocked = [];
  const waitingHuman = [];
  let openTotal = 0;
  let closedTotal = 0;
  let leafOpen = 0;
  let leafClosed = 0;

  for (const item of realIssues) {
    const labels = (item.labels || [])
      .map((l) => (typeof l === "string" ? l : l?.name))
      .filter(Boolean);
    const lowerLabels = labels.map((l) => l.toLowerCase());
    const state = String(item.state || "open").toLowerCase();
    const isOpen = state === "open";
    const subTotal = item.sub_issues_summary?.total ?? 0;
    const isContainer =
      (lowerLabels.includes("wayfinder:map") || lowerLabels.includes("spec")) && subTotal > 0;

    if (isOpen) {
      openTotal += 1;
      if (!isContainer) leafOpen += 1;
    } else {
      closedTotal += 1;
      if (!isContainer) leafClosed += 1;
      continue;
    }

    const blockedByOpen =
      item.issue_dependencies_summary?.blocked_by ?? item.blocked_by_open ?? 0;
    const blockedByTotal =
      item.issue_dependencies_summary?.total_blocked_by ?? item.blocked_by_total ?? 0;
    const assignees = (item.assignees || [])
      .map((a) => (typeof a === "string" ? a : a?.login))
      .filter(Boolean);
    const entry = {
      number: item.number,
      title: item.title || "",
      url: item.html_url || item.url || "",
      labels,
      assignees,
      milestone: normalizeMilestone(item.milestone),
      blocked_by_open: blockedByOpen,
      blocked_by_total: blockedByTotal,
      ...(subTotal > 0
        ? {
            sub_issues: {
              total: subTotal,
              completed: item.sub_issues_summary?.completed ?? 0,
              percent_completed: item.sub_issues_summary?.percent_completed ?? 0,
            },
          }
        : {}),
    };

    if (isContainer) {
      containers.push(entry);
    } else if (blockedByOpen > 0) {
      blocked.push(entry);
    } else if (lowerLabels.includes("ready-for-human") || lowerLabels.includes("needs-info")) {
      waitingHuman.push(entry);
    } else {
      ready.push(entry);
    }
  }

  const byNum = (a, b) => (a.number || 0) - (b.number || 0);
  containers.sort(byNum);
  ready.sort(byNum);
  blocked.sort(byNum);
  waitingHuman.sort(byNum);

  const total = openTotal + closedTotal;
  const leafTotal = leafOpen + leafClosed;
  return {
    scope,
    progress: {
      total,
      open: openTotal,
      closed: closedTotal,
      percent_completed: total > 0 ? Math.round((closedTotal / total) * 100) : 0,
    },
    leaf_progress: {
      total: leafTotal,
      open: leafOpen,
      closed: leafClosed,
      percent_completed: leafTotal > 0 ? Math.round((leafClosed / leafTotal) * 100) : 0,
    },
    counts: {
      ready: ready.length,
      blocked: blocked.length,
      waiting_human: waitingHuman.length,
      containers: containers.length,
    },
    ready,
    blocked,
    waiting_human: waitingHuman,
    containers,
  };
}

export function validateSpecBundle(spec, subIssues = [], options = {}) {
  const isDraft = Boolean(options.draft);
  const specStatus =
    typeof spec?.status === "string"
      ? spec.status.trim()
      : typeof spec?.status?.name === "string"
        ? spec.status.name.trim()
        : "";
  const specAssignees = (spec?.assignees || [])
    .map((a) => (typeof a === "string" ? a.trim() : a?.login?.trim()))
    .filter(Boolean);

  const specCheck = validateIssueRecord(
    {
      number: spec?.number,
      title: spec?.title,
      body: spec?.body,
      labels: spec?.labels,
      assignees: specAssignees,
      status: specStatus,
    },
    { draft: isDraft }
  );

  if (!isDraft && specStatus && specStatus.toLowerCase() !== "backlog" && subIssues.length === 0) {
    specCheck.violations.push(
      `Spec with status "${specStatus}" must have at least one linked sub-issue`
    );
    specCheck.ok = false;
  }

  const specMilestone = normalizeMilestone(spec?.milestone);
  let allOk = specCheck.ok;
  const tickets = [];
  for (const t of subIssues) {
    const tStatus =
      typeof t?.status === "string"
        ? t.status.trim()
        : typeof t?.status?.name === "string"
          ? t.status.name.trim()
          : "";
    const tAssignees = (t?.assignees || [])
      .map((a) => (typeof a === "string" ? a.trim() : a?.login?.trim()))
      .filter(Boolean);
    const tMilestone = normalizeMilestone(t?.milestone);
    const tCheck = validateIssueRecord(
      {
        number: t?.number,
        title: t?.title,
        body: t?.body,
        labels: t?.labels,
        assignees: tAssignees,
        status: tStatus,
      },
      {
        requireSubTicketIndex: true,
        expectedSubTicketTotal: subIssues.length,
      }
    );
    if (specMilestone && !tMilestone) {
      const msLabel = specMilestone.title || String(specMilestone.number);
      const issueHint = t?.number ? ` --issue ${t.number}` : " --issue <N>";
      tCheck.violations.push(
        `Sub-ticket is missing a Milestone while parent spec #${spec?.number ?? "?"} has Milestone "${msLabel}" (run: node .agents/skills/setup-matt-pocock-skills/scripts/gh-issue-ops.mjs set-milestone${issueHint} --milestone "${msLabel}")`
      );
      tCheck.ok = false;
    }
    if (!tCheck.ok) {
      allOk = false;
    }
    tickets.push({
      number: t?.number,
      title: t?.title,
      state: t?.state,
      status: tStatus || null,
      assignees: tAssignees,
      milestone: tMilestone,
      labels: (t?.labels || []).map((l) => (typeof l === "string" ? l : l?.name)).filter(Boolean),
      blocked_by_open: t?.issue_dependencies_summary?.blocked_by || 0,
      blocked_by_total: t?.issue_dependencies_summary?.total_blocked_by || 0,
      ok: tCheck.ok,
      violations: tCheck.violations,
    });
  }

  return {
    ok: allOk,
    spec: {
      number: spec?.number,
      title: spec?.title,
      state: spec?.state,
      status: specStatus || null,
      assignees: specAssignees,
      milestone: specMilestone,
      labels: (spec?.labels || []).map((l) => (typeof l === "string" ? l : l?.name)).filter(Boolean),
      sub_issues_total: spec?.sub_issues_summary?.total ?? subIssues.length,
      ok: specCheck.ok,
      violations: specCheck.violations,
    },
    tickets,
  };
}

const TICKET_TITLE_PREFIX_TO_LABEL = {
  feat: "ticket:feat",
  fix: "ticket:fix",
  refactor: "ticket:refactor",
  perf: "ticket:perf",
  test: "ticket:test",
  docs: "ticket:docs",
  chore: "ticket:chore",
  bug: "bug",
};

export function resolveTicketLabels(title, rawLabels = []) {
  const parsed = Array.isArray(rawLabels)
    ? rawLabels.map((s) => String(s || "").trim()).filter(Boolean)
    : typeof rawLabels === "string"
      ? rawLabels
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      : [];

  const seen = new Set();
  const deduped = [];
  for (const label of parsed) {
    const key = label.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      deduped.push(label);
    }
  }

  const hasTicketOrBug = deduped.some((l) => {
    const lower = l.toLowerCase();
    return lower === "bug" || (lower.startsWith("ticket:") && PRIMARY_MANAGED_LABELS.has(lower));
  });
  if (hasTicketOrBug) {
    return deduped;
  }

  const titleStr = String(title || "").trim();
  const prefixMatch = titleStr.match(/^([a-z]+)\(/i);
  const inferred =
    (prefixMatch && TICKET_TITLE_PREFIX_TO_LABEL[prefixMatch[1].toLowerCase()]) || "ticket:feat";
  return [inferred, ...deduped];
}

export function formatAcceptanceCriteria(rawCriteria) {
  const trimmed = String(rawCriteria || "").trim();
  if (!trimmed) {
    return "";
  }
  if (CHECKLIST_ITEM_RE.test(trimmed)) {
    return trimmed;
  }
  const lines = trimmed
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  return lines
    .map((line) => {
      if (/^[-*]\s+\[[ xX]\]\s+/.test(line)) {
        return line;
      }
      const cleaned = line.replace(/^[-*]\s+/, "");
      return `- [ ] ${cleaned}`;
    })
    .join("\n");
}

export function assembleTicketBody({ what = "", body = "", criteria = "", parent = null } = {}) {
  const whatStr = String(what || "").trim();
  const bodyStr = String(body || "").trim();
  const criteriaStr = formatAcceptanceCriteria(criteria);

  let parentNum = null;
  if (parent !== null && parent !== undefined && String(parent).trim() !== "") {
    const parsedParent = Number(String(parent).trim().replace(/^#/, ""));
    if (!Number.isInteger(parsedParent) || parsedParent <= 0) {
      throw new Error(`Invalid --parent issue number: ${parent}`);
    }
    parentNum = parsedParent;
  }

  const baseText = bodyStr;
  const parsedBase = baseText ? parseMarkdownSections(baseText) : { preamble: [], sections: [] };
  const hasParentSec = parsedBase.sections.some((s) => matchesBilingualHeading(s.heading, { en: "Parent" }));
  const hasWhatSec = parsedBase.sections.some((s) => matchesBilingualHeading(s.heading, { en: "What to build" }));
  const hasCriteriaSec = parsedBase.sections.some((s) =>
    matchesBilingualHeading(s.heading, { en: "Acceptance criteria" })
  );

  const parts = [];
  if (parentNum !== null && !hasParentSec) {
    parts.push(`## Parent\n\n#${parentNum}`);
  }

  if (whatStr) {
    parts.push(`## What to build\n\n${whatStr}`);
    if (baseText) {
      parts.push(baseText);
    }
  } else if (baseText) {
    if (hasWhatSec) {
      parts.push(baseText);
    } else {
      parts.push(`## What to build\n\n${baseText}`);
    }
  }

  if (criteriaStr) {
    if (!hasCriteriaSec) {
      parts.push(`## Acceptance criteria\n\n${criteriaStr}`);
    } else {
      parts.push(criteriaStr);
    }
  }

  return parts.join("\n\n").trim();
}

export function buildCreateTicketInput(flags, { readBodyFile = (p) => readFileSync(p, "utf8") } = {}) {
  const title = typeof flags.title === "string" ? flags.title.trim() : "";
  if (!title) {
    throw new Error("Missing required flag --title");
  }

  const what = typeof flags.what === "string" ? flags.what : "";
  const rawBody =
    typeof flags["body-file"] === "string"
      ? readBodyFile(flags["body-file"])
      : typeof flags.body === "string"
        ? flags.body
        : "";
  const criteria = typeof flags.criteria === "string" ? flags.criteria : "";
  const parent =
    typeof flags.parent === "string" || typeof flags.parent === "number" ? flags.parent : null;

  if (!what.trim() && !rawBody.trim()) {
    throw new Error("Missing required flag --what (or --body / --body-file)");
  }

  const body = assembleTicketBody({ what, body: rawBody, criteria, parent });
  const labels = resolveTicketLabels(title, resolveLabelsFlag(flags));
  const assignee =
    typeof flags.assignee === "string" && flags.assignee.trim() ? flags.assignee.trim() : "@me";
  const status =
    typeof flags.status === "string" && flags.status.trim() ? flags.status.trim() : "In progress";
  const subTicket = Boolean(flags["sub-ticket"]);
  const allowPrivateRef = Boolean(flags["allow-private-ref"]);
  const milestone =
    typeof flags.milestone === "string" && flags.milestone.trim() ? flags.milestone.trim() : null;
  const noInheritMilestone = Boolean(flags["no-inherit-milestone"]);
  const repo = typeof flags.repo === "string" && flags.repo.trim() ? flags.repo.trim() : null;
  let parentNum = null;
  if (parent !== null && parent !== undefined && String(parent).trim() !== "") {
    parentNum = Number(String(parent).trim().replace(/^#/, ""));
  }

  return {
    title,
    body,
    labels,
    assignee,
    status,
    subTicket,
    allowPrivateRef,
    parent: parentNum,
    milestone,
    noInheritMilestone,
    repo,
  };
}

export function preflightCreateIssue({
  title,
  body,
  labels = [],
  assignee = null,
  status = null,
  draft = false,
  subTicket = false,
  repo = null,
  isPublicRepo = undefined,
  allowPrivateRef = false,
  privateRepoKeywords = undefined,
  keywordsFilePath = undefined,
}) {
  let resolvedIsPublic = isPublicRepo;
  if (typeof resolvedIsPublic !== "boolean") {
    const effectiveRepo = (typeof repo === "string" && repo.trim()) ? repo.trim() : parseRepoFromGitRemote();
    resolvedIsPublic = effectiveRepo ? isKnownPublicRepo(effectiveRepo) === true : false;
  }
  return validateIssueRecord(
    {
      title,
      body,
      labels,
      assignees: assignee ? [assignee] : [],
      status: status || "",
    },
    {
      requireStatus: Boolean(status),
      draft: Boolean(draft),
      requireSubTicketIndex: Boolean(subTicket),
      repo,
      isPublicRepo: resolvedIsPublic,
      allowPrivateRef: Boolean(allowPrivateRef),
      privateRepoKeywords,
      keywordsFilePath,
    }
  );
}

function isGhAvailable() {
  if (process.env.GH_ISSUE_OPS_TRANSPORT === "fetch") {
    return false;
  }
  if (cachedGhAvailable !== null) {
    return cachedGhAvailable;
  }
  try {
    execFileSync("gh", ["--version"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    cachedGhAvailable = true;
  } catch {
    cachedGhAvailable = false;
  }
  return cachedGhAvailable;
}

export function resolveGitHubToken() {
  if (cachedToken) {
    return cachedToken;
  }
  const envToken = (process.env.GH_TOKEN || process.env.GITHUB_TOKEN || "").trim();
  if (envToken) {
    cachedToken = envToken;
    return cachedToken;
  }
  const tokenPath = join(homedir(), ".config", "gh_token");
  if (existsSync(tokenPath)) {
    const fileToken = readFileSync(tokenPath, "utf8").trim();
    if (fileToken) {
      cachedToken = fileToken;
      return cachedToken;
    }
  }
  throw new Error(
    "GitHub authentication unavailable: `gh` CLI is not installed and no token was found in GH_TOKEN, GITHUB_TOKEN, or ~/.config/gh_token."
  );
}

function runGh(args, allowFailure = false) {
  try {
    return execFileSync("gh", args, {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
  } catch (err) {
    if (allowFailure) {
      return null;
    }
    const stderr = (err.stderr || "").toString().trim();
    const stdout = (err.stdout || "").toString().trim();
    throw new Error(`gh ${args.join(" ")} failed: ${stderr || stdout || err.message}`);
  }
}

function parseNextLink(linkHeader) {
  if (!linkHeader) {
    return null;
  }
  for (const part of linkHeader.split(",")) {
    const match = part.match(/<([^>]+)>;\s*rel="next"/);
    if (match) {
      return match[1];
    }
  }
  return null;
}

async function fetchJson(url, { method = "GET", body = null } = {}) {
  const token = resolveGitHubToken();
  const headers = {
    Authorization: `Bearer ${token}`,
    Accept: "application/vnd.github+json",
    "X-GitHub-Api-Version": "2022-11-28",
    "User-Agent": "pengj-templates-gh-issue-ops",
  };
  const init = { method, headers };
  if (body !== null) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const resp = await fetch(url, init);
  const text = await resp.text();
  if (!resp.ok) {
    throw new Error(`GitHub API ${method} ${url} failed (HTTP ${resp.status}): ${text || resp.statusText}`);
  }
  if (resp.status === 204 || !text.trim()) {
    return { data: null, nextUrl: null };
  }
  return {
    data: JSON.parse(text),
    nextUrl: parseNextLink(resp.headers.get("link")),
  };
}

async function apiRest(method, path, body = null, { paginate = false } = {}) {
  const normalizedPath = path.replace(/^\/+/, "");
  if (isGhAvailable()) {
    const args = ["api"];
    if (paginate) {
      args.push("--paginate");
    }
    if (method !== "GET") {
      args.push("--method", method);
    }
    args.push(normalizedPath);
    if (body !== null) {
      // Pass JSON body via stdin when using gh api so nested arrays/numbers preserve types.
      const out = execFileSync("gh", [...args, "--input", "-"], {
        input: JSON.stringify(body),
        encoding: "utf8",
        stdio: ["pipe", "pipe", "pipe"],
      }).trim();
      return out ? JSON.parse(out) : null;
    }
    const out = runGh(args);
    return out ? JSON.parse(out) : null;
  }

  let url = `${GITHUB_API_BASE}/${normalizedPath}`;
  if (!paginate) {
    const { data } = await fetchJson(url, { method, body });
    return data;
  }

  const allItems = [];
  while (url) {
    const { data, nextUrl } = await fetchJson(url, { method, body });
    if (Array.isArray(data)) {
      allItems.push(...data);
    } else if (data !== null) {
      allItems.push(data);
    }
    url = nextUrl;
  }
  return allItems;
}

async function apiGraphql(query, variables = {}) {
  if (isGhAvailable()) {
    const args = ["api", "graphql", "-f", `query=${query}`];
    for (const [key, val] of Object.entries(variables)) {
      if (typeof val === "number" || typeof val === "boolean") {
        args.push("-F", `${key}=${val}`);
      } else {
        args.push("-f", `${key}=${val}`);
      }
    }
    const out = runGh(args);
    const parsed = out ? JSON.parse(out) : null;
    if (parsed?.errors?.length) {
      throw new Error(`GraphQL error: ${parsed.errors.map((e) => e.message).join("; ")}`);
    }
    return parsed;
  }

  const { data } = await fetchJson(`${GITHUB_API_BASE}/graphql`, {
    method: "POST",
    body: { query, variables },
  });
  if (data?.errors?.length) {
    throw new Error(`GraphQL error: ${data.errors.map((e) => e.message).join("; ")}`);
  }
  return data;
}

async function resolveAssigneeLogin(assignee) {
  if (assignee !== "@me") {
    return assignee;
  }
  if (cachedViewerLogin) {
    return cachedViewerLogin;
  }
  const user = await apiRest("GET", "user");
  if (!user?.login) {
    throw new Error("Unable to resolve authenticated GitHub user login for @me");
  }
  cachedViewerLogin = user.login;
  return cachedViewerLogin;
}

async function addAssigneeToIssue(repo, issueNum, assignee) {
  if (isGhAvailable()) {
    runGh(["issue", "edit", String(issueNum), "--repo", repo, "--add-assignee", assignee]);
    return;
  }
  const login = await resolveAssigneeLogin(assignee);
  await apiRest("POST", `repos/${repo}/issues/${issueNum}/assignees`, {
    assignees: [login],
  });
}

function parseRepoFromGitRemote() {
  try {
    const remote = execFileSync("git", ["remote", "get-url", "origin"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
    const match = remote.match(/github\.com[:/]([^/\s]+\/[^/\s]+?)(?:\.git)?$/i);
    return match ? match[1] : null;
  } catch {
    return null;
  }
}

function resolveRepo(repoArg) {
  if (repoArg) {
    return repoArg;
  }
  if (isGhAvailable()) {
    const out = runGh(["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"], true);
    if (out && out.includes("/")) {
      return out;
    }
  }
  const fromGit = parseRepoFromGitRemote();
  if (fromGit) {
    return fromGit;
  }
  throw new Error("Unable to resolve owner/repo; pass --repo owner/repo explicitly.");
}

function detectIsPublicRepo(repo, { allowNetwork = false } = {}) {
  const known = isKnownPublicRepo(repo);
  if (typeof known === "boolean") {
    return known;
  }
  if (allowNetwork && repo && isGhAvailable()) {
    const out = runGh(["repo", "view", repo, "--json", "isPrivate", "--jq", ".isPrivate"], true);
    if (out === "false") {
      return true;
    }
    if (out === "true") {
      return false;
    }
  }
  return false;
}

const BOOLEAN_FLAGS = new Set([
  "dry-run",
  "json",
  "draft",
  "sub-ticket",
  "prune-defaults",
  "allow-private-ref",
  "no-inherit-milestone",
  "clear",
  "help",
]);

export function parseArgs(argv) {
  let cmd = undefined;
  const flags = {};
  for (let i = 2; i < argv.length; i++) {
    const token = argv[i];
    if (token === "-h" || token === "--help") {
      flags.help = true;
      continue;
    }
    if (token.startsWith("--")) {
      const rawKey = token.slice(2);
      const eqIdx = rawKey.indexOf("=");
      if (eqIdx !== -1) {
        const key = rawKey.slice(0, eqIdx);
        flags[key] = rawKey.slice(eqIdx + 1);
      } else {
        const key = rawKey;
        const next = argv[i + 1];
        if (BOOLEAN_FLAGS.has(key) || !next || next.startsWith("--") || next === "-h") {
          flags[key] = true;
        } else {
          flags[key] = next;
          i++;
        }
      }
    } else if (!cmd) {
      cmd = token;
    }
  }
  return { cmd, flags };
}

export const ALLOWED_FLAGS_BY_COMMAND = {
  "sync-labels": new Set(["repo", "prune-defaults", "lang", "help"]),
  "ensure-labels": new Set(["issue", "labels", "label", "repo", "help"]),
  "create-issue": new Set([
    "title",
    "body",
    "body-file",
    "labels",
    "label",
    "assignee",
    "status",
    "parent",
    "milestone",
    "no-inherit-milestone",
    "draft",
    "sub-ticket",
    "allow-private-ref",
    "repo",
    "help",
  ]),
  "create-ticket": new Set([
    "title",
    "what",
    "body",
    "body-file",
    "criteria",
    "parent",
    "milestone",
    "no-inherit-milestone",
    "labels",
    "label",
    "assignee",
    "status",
    "sub-ticket",
    "allow-private-ref",
    "repo",
    "help",
  ]),
  "close-issue": new Set(["issue", "issues", "status", "repo", "help"]),
  "link-sub-issue": new Set(["parent", "child", "no-inherit-milestone", "repo", "help"]),
  "link-blocked-by": new Set(["child", "blocker", "repo", "help"]),
  "assign-issue": new Set(["issue", "issues", "assignee", "repo", "help"]),
  "set-status": new Set(["issue", "issues", "status", "repo", "help"]),
  "verify-issue": new Set(["issue", "expect-status", "draft", "repo", "help"]),
  "verify-spec": new Set(["spec", "issue", "draft", "repo", "help"]),
  "ensure-milestone": new Set(["title", "description", "due-on", "state", "repo", "help"]),
  "set-milestone": new Set(["issue", "issues", "milestone", "clear", "repo", "help"]),
  "close-milestone": new Set(["milestone", "title", "number", "repo", "help"]),
  frontier: new Set(["map", "spec", "milestone", "json", "repo", "help"]),
  "next-adr": new Set(["dir", "repo", "json", "help"]),
  "cleanup-merged-branches": new Set(["pr", "repo", "dry-run", "help"]),
};

function levenshteinDistance(a, b) {
  const m = a.length;
  const n = b.length;
  const dp = Array.from({ length: m + 1 }, () => new Array(n + 1).fill(0));
  for (let i = 0; i <= m; i++) dp[i][0] = i;
  for (let j = 0; j <= n; j++) dp[0][j] = j;
  for (let i = 1; i <= m; i++) {
    for (let j = 1; j <= n; j++) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      dp[i][j] = Math.min(dp[i - 1][j] + 1, dp[i][j - 1] + 1, dp[i - 1][j - 1] + cost);
    }
  }
  return dp[m][n];
}

function findNearestFlag(unknown, allowedSet) {
  let best = null;
  let bestDist = Infinity;
  for (const candidate of allowedSet) {
    if (candidate === "help") continue;
    const dist = levenshteinDistance(unknown, candidate);
    if (dist < bestDist) {
      bestDist = dist;
      best = candidate;
    }
  }
  const maxDist = Math.max(2, Math.floor(unknown.length / 2));
  return best && bestDist <= maxDist ? best : null;
}

export const COMMAND_TYPO_HINTS = {
  "add-sub-issue": "link-sub-issue",
  "add-subissue": "link-sub-issue",
  "add-blocker": "link-blocked-by",
  "add-blocked-by": "link-blocked-by",
  "remove-sub-issue": "unlink-sub-issue",
  "remove-blocker": "unlink-blocked-by",
  create: "create-issue",
  "new-issue": "create-issue",
  close: "close-issue",
  assign: "assign-issue",
  status: "set-status",
  verify: "verify-issue",
  "create-milestone": "ensure-milestone",
  milestone: "ensure-milestone",
  "assign-milestone": "set-milestone",
  ready: "frontier",
};

export function formatUnknownCommandError(cmd) {
  const normalized = String(cmd || "").trim().toLowerCase();
  if (Object.prototype.hasOwnProperty.call(COMMAND_TYPO_HINTS, normalized)) {
    return `Unknown command: "${cmd}" (did you mean "${COMMAND_TYPO_HINTS[normalized]}"?)`;
  }
  const nearest = findNearestFlag(normalized, new Set(Object.keys(ALLOWED_FLAGS_BY_COMMAND)));
  if (nearest) {
    return `Unknown command: "${cmd}" (did you mean "${nearest}"?)`;
  }
  return `Unknown command: "${cmd}"`;
}

export function validateCommandFlags(cmd, flags) {
  const allowed = ALLOWED_FLAGS_BY_COMMAND[cmd];
  if (!allowed) {
    return;
  }
  const unknown = Object.keys(flags || {}).filter((k) => !allowed.has(k));
  if (unknown.length === 0) {
    return;
  }
  const validList = [...allowed]
    .filter((k) => k !== "help")
    .map((k) => `--${k}`)
    .join(", ");
  const details = unknown.map((k) => {
    const nearest = findNearestFlag(k, allowed);
    return nearest ? `--${k} (did you mean "--${nearest}"?)` : `--${k}`;
  });
  throw new Error(
    `Unknown flag(s) for command "${cmd}": ${details.join(", ")}. Valid flags: ${validList}`
  );
}

export function resolveLabelsFlag(flags) {
  if (typeof flags?.labels === "string" && flags.labels.trim()) {
    return flags.labels;
  }
  if (typeof flags?.label === "string" && flags.label.trim()) {
    return flags.label;
  }
  return "";
}

export function resolveIssueIdsFlag(flags) {
  return flags.issue ?? flags.issues;
}

export function resolveSpecIdFlag(flags) {
  return flags.spec ?? flags.issue;
}

export function parseNumberList(raw, flagName) {
  if (!raw) {
    throw new Error(`Missing required flag --${flagName}`);
  }
  return String(raw)
    .split(",")
    .map((s) => Number(s.trim().replace(/^#/, "")))
    .filter((n) => Number.isInteger(n) && n > 0);
}

async function fetchNativeStatus(repo, issueNum) {
  const [owner, name] = repo.split("/");
  const query = `query($owner:String!,$name:String!,$num:Int!){repository(owner:$owner,name:$name){issue(number:$num){status{name}}}}`;
  const resp = await apiGraphql(query, { owner, name, num: issueNum });
  return resp?.data?.repository?.issue?.status?.name || null;
}

async function detectRepoLang(repo, explicitLang = null) {
  if (explicitLang === "zh" || explicitLang === "en") {
    return explicitLang;
  }
  try {
    const manifestObj = await apiRest("GET", `repos/${repo}/contents/.pengj-templates/manifest.json`);
    if (manifestObj && manifestObj.content) {
      const parsed = JSON.parse(Buffer.from(manifestObj.content, "base64").toString("utf8"));
      const opts = parsed?.options || {};
      if (opts.repo_lang === "zh" || opts.repo_lang === "en") {
        return opts.repo_lang;
      }
      if (opts.skill_lang === "zh" || opts.commit_zh === true) {
        return "zh";
      }
      if (opts.skill_lang === "en" && opts.commit_zh === false) {
        return "en";
      }
    }
  } catch {
    // Fallback to recent commit language detection.
  }
  try {
    const commits = (await apiRest("GET", `repos/${repo}/commits?per_page=5`)) || [];
    for (const c of commits) {
      const msg = c?.commit?.message || "";
      if (/[\u4e00-\u9fff]/.test(msg)) {
        return "zh";
      }
    }
  } catch {
    // Default to English if detection fails.
  }
  return "en";
}

function labelDescription(spec, lang) {
  if (lang === "zh" && spec.descriptionZh) {
    return spec.descriptionZh;
  }
  return spec.description || "";
}

async function syncLabels(repo, pruneDefaults, langOpt = null) {
  const lang = await detectRepoLang(repo, langOpt);
  const existing = (await apiRest("GET", `repos/${repo}/labels?per_page=100`, null, { paginate: true })) || [];
  const existingMap = new Map(existing.map((l) => [l.name.toLowerCase(), l]));
  const created = [];
  const updated = [];
  const deleted = [];

  for (const spec of MANAGED_LABELS) {
    const desc = labelDescription(spec, lang);
    const cur = existingMap.get(spec.name.toLowerCase());
    if (!cur) {
      await apiRest("POST", `repos/${repo}/labels`, {
        name: spec.name,
        color: spec.color,
        description: desc,
      });
      created.push(spec.name);
    } else if (
      cur.color.toLowerCase() !== spec.color.toLowerCase() ||
      (cur.description || "") !== desc
    ) {
      await apiRest("PATCH", `repos/${repo}/labels/${encodeURIComponent(cur.name)}`, {
        new_name: spec.name,
        color: spec.color,
        description: desc,
      });
      updated.push(spec.name);
    }
  }

  if (pruneDefaults) {
    for (const cur of existing) {
      const lower = cur.name.toLowerCase();
      if (lower.startsWith("autorelease:")) {
        continue;
      }
      if (DEPRECATED_LABELS.has(lower)) {
        await apiRest("DELETE", `repos/${repo}/labels/${encodeURIComponent(cur.name)}`);
        deleted.push(cur.name);
      }
    }
  }

  console.log(JSON.stringify({ repo, lang, created, updated, deleted }, null, 2));
}

async function ensureLabelsExist(repo, labelList, langOpt = null) {
  const existing = (await apiRest("GET", `repos/${repo}/labels?per_page=100`, null, { paginate: true })) || [];
  const existingNames = new Set(existing.map((l) => l.name.toLowerCase()));
  const missing = labelList.filter((name) => !existingNames.has(name.toLowerCase()));
  if (missing.length === 0) return;

  const lang = await detectRepoLang(repo, langOpt);
  const managedMap = new Map(MANAGED_LABELS.map((l) => [l.name.toLowerCase(), l]));

  for (const name of missing) {
    if (!existingNames.has(name.toLowerCase())) {
      const def = managedMap.get(name.toLowerCase()) || {
        name,
        color: "ededed",
        description: "",
      };
      await apiRest("POST", `repos/${repo}/labels`, {
        name: def.name,
        color: def.color,
        description: labelDescription(def, lang),
      });
      existingNames.add(name.toLowerCase());
    }
  }
}

async function ensureLabelsOnIssue(repo, issueNum, labelList) {
  await ensureLabelsExist(repo, labelList);
  await apiRest("POST", `repos/${repo}/issues/${issueNum}/labels`, { labels: labelList });
  console.log(JSON.stringify({ repo, issue: issueNum, labels_added: labelList }, null, 2));
}

async function listRepoMilestones(repo, state = "all") {
  return (await apiRest("GET", `repos/${repo}/milestones?state=${state}&per_page=100`, null, { paginate: true })) || [];
}

async function resolveRepoMilestone(repo, ref, { state = "all" } = {}) {
  const milestones = await listRepoMilestones(repo, state);
  const matched = matchMilestoneRef(milestones, ref);
  if (!matched) {
    const available = milestones.map((m) => `#${m.number} "${m.title}" (${m.state})`).join(", ") || "none";
    throw new Error(`Milestone "${ref}" not found in ${repo}. Available: ${available}`);
  }
  return matched;
}

function summarizeMilestone(m) {
  if (!m) return null;
  return {
    number: m.number,
    title: m.title,
    state: m.state,
    description: m.description ?? "",
    due_on: m.due_on ?? null,
    open_issues: m.open_issues ?? 0,
    closed_issues: m.closed_issues ?? 0,
    html_url: m.html_url || "",
  };
}

async function ensureMilestone(repo, { title, description = null, dueOn = null, state = null }) {
  const trimmedTitle = String(title || "").trim();
  if (!trimmedTitle) {
    throw new Error("Missing required flag --title");
  }
  const existingList = await listRepoMilestones(repo, "all");
  const existing = existingList.find(
    (m) => String(m.title || "").trim().toLowerCase() === trimmedTitle.toLowerCase()
  );

  if (!existing) {
    const payload = { title: trimmedTitle };
    if (description !== null) payload.description = description;
    if (dueOn) payload.due_on = dueOn;
    if (state) payload.state = state;
    const created = await apiRest("POST", `repos/${repo}/milestones`, payload);
    console.log(
      JSON.stringify(
        {
          repo,
          action: "created",
          milestone: summarizeMilestone(created),
        },
        null,
        2
      )
    );
    return;
  }

  const patch = {};
  if (description !== null && (existing.description || "") !== description) {
    patch.description = description;
  }
  if (dueOn && existing.due_on !== dueOn) {
    patch.due_on = dueOn;
  }
  if (state && existing.state !== state) {
    patch.state = state;
  }
  if (Object.keys(patch).length > 0) {
    const updated = await apiRest("PATCH", `repos/${repo}/milestones/${existing.number}`, patch);
    console.log(
      JSON.stringify(
        {
          repo,
          action: "updated",
          milestone: summarizeMilestone(updated),
        },
        null,
        2
      )
    );
    return;
  }

  console.log(
    JSON.stringify(
      {
        repo,
        action: "unchanged",
        milestone: summarizeMilestone(existing),
      },
      null,
      2
    )
  );
}

async function setMilestone(repo, issueNums, milestoneRef, { clear = false } = {}) {
  let targetMilestone = null;
  let targetNumber = null;
  const shouldClear =
    clear ||
    milestoneRef === null ||
    milestoneRef === undefined ||
    ["none", "null"].includes(String(milestoneRef).trim().toLowerCase());

  if (!shouldClear) {
    targetMilestone = await resolveRepoMilestone(repo, milestoneRef, { state: "all" });
    targetNumber = targetMilestone.number;
  }

  const updated = [];
  for (const num of issueNums) {
    const res = await apiRest("PATCH", `repos/${repo}/issues/${num}`, {
      milestone: targetNumber,
    });
    const actualNum = res?.milestone?.number ?? null;
    if (actualNum !== targetNumber) {
      throw new Error(
        `Verification failed: issue #${num} milestone is ${actualNum ?? "null"}, expected ${targetNumber ?? "null"}`
      );
    }
    updated.push({
      issue: num,
      milestone: res?.milestone ? { number: res.milestone.number, title: res.milestone.title } : null,
    });
  }

  console.log(
    JSON.stringify(
      {
        repo,
        milestone: targetMilestone ? { number: targetMilestone.number, title: targetMilestone.title } : null,
        updated,
      },
      null,
      2
    )
  );
}

async function closeMilestone(repo, ref) {
  const existing = await resolveRepoMilestone(repo, ref, { state: "all" });
  if (existing.state === "closed") {
    console.log(
      JSON.stringify(
        {
          repo,
          action: "already_closed",
          milestone: summarizeMilestone(existing),
        },
        null,
        2
      )
    );
    return;
  }
  const closed = await apiRest("PATCH", `repos/${repo}/milestones/${existing.number}`, {
    state: "closed",
  });
  console.log(
    JSON.stringify(
      {
        repo,
        action: "closed",
        milestone: summarizeMilestone(closed),
      },
      null,
      2
    )
  );
}

async function frontierCommand(repo, { mapNum = null, specNum = null, milestoneRef = null } = {}) {
  const parentNum = mapNum ?? specNum;
  if (!parentNum && !milestoneRef) {
    throw new Error("Missing scope: pass --milestone <title|N>, --map <N>, or --spec <N>");
  }

  let scope = null;
  let issues = [];

  if (parentNum) {
    const parent = await apiRest("GET", `repos/${repo}/issues/${parentNum}`);
    const subs =
      (await apiRest("GET", `repos/${repo}/issues/${parentNum}/sub_issues?per_page=100`, null, {
        paginate: true,
      })) || [];
    issues = subs;
    scope = {
      kind: mapNum ? "map" : "spec",
      parent: {
        number: parent.number,
        title: parent.title,
        state: parent.state,
        milestone: normalizeMilestone(parent.milestone),
      },
    };
    if (milestoneRef) {
      const ms = await resolveRepoMilestone(repo, milestoneRef, { state: "all" });
      issues = issues.filter((item) => item?.milestone?.number === ms.number);
      scope.milestone = { number: ms.number, title: ms.title };
    }
  } else {
    const ms = await resolveRepoMilestone(repo, milestoneRef, { state: "all" });
    issues =
      (await apiRest(
        "GET",
        `repos/${repo}/issues?milestone=${ms.number}&state=all&per_page=100`,
        null,
        { paginate: true }
      )) || [];
    scope = {
      kind: "milestone",
      milestone: summarizeMilestone(ms),
    };
  }

  const result = computeFrontier(issues, { scope });
  console.log(JSON.stringify({ repo, ...result }, null, 2));
}

async function createIssue(
  repo,
  {
    title,
    body,
    labels = [],
    assignee = null,
    status = null,
    parent = null,
    milestone = null,
    noInheritMilestone = false,
    draft = false,
    subTicket = false,
    allowPrivateRef = false,
  }
) {
  if (!title || !title.trim()) {
    throw new Error("Missing required flag --title");
  }
  if (!body || !body.trim()) {
    throw new Error("Missing required flag --body or --body-file");
  }
  const isPublicRepo = detectIsPublicRepo(repo, { allowNetwork: true });
  const preflight = preflightCreateIssue({
    title,
    body,
    labels,
    assignee,
    status,
    draft,
    subTicket,
    repo,
    isPublicRepo,
    allowPrivateRef,
  });
  if (!preflight.ok) {
    console.log(
      JSON.stringify(
        {
          ok: false,
          preflight: true,
          violations: preflight.violations,
        },
        null,
        2
      )
    );
    process.exit(1);
  }
  if (labels.length > 0) {
    await ensureLabelsExist(repo, labels);
  }
  const payload = {
    title: title.trim(),
    body: body.trim(),
  };
  if (labels.length > 0) {
    payload.labels = labels;
  }
  if (assignee) {
    payload.assignees = [await resolveAssigneeLogin(assignee)];
  }
  let explicitMilestoneNum = null;
  let parentMilestone = null;
  let inheritedFromParent = null;
  if (milestone) {
    const ms = await resolveRepoMilestone(repo, milestone, { state: "all" });
    explicitMilestoneNum = ms.number;
  } else if (parent && !noInheritMilestone) {
    const parentIssue = await apiRest("GET", `repos/${repo}/issues/${parent}`);
    parentMilestone = parentIssue?.milestone || null;
  }
  const effectiveMilestoneNum = resolveEffectiveMilestoneNumber({
    explicitMilestone: explicitMilestoneNum,
    parentMilestone,
    noInheritMilestone,
  });
  if (effectiveMilestoneNum !== null) {
    payload.milestone = effectiveMilestoneNum;
    if (explicitMilestoneNum === null && parent) {
      inheritedFromParent = parent;
    }
  }
  const created = await apiRest("POST", `repos/${repo}/issues`, payload);
  let finalStatus = null;
  if (status) {
    const updated = await setStatusInternal(repo, [created.number], status);
    finalStatus = updated[0]?.status || null;
  }
  console.log(
    JSON.stringify(
      {
        repo,
        number: created.number,
        url: created.html_url,
        title: created.title,
        labels: (created.labels || []).map((l) => l.name),
        assignees: (created.assignees || []).map((a) => a.login),
        milestone: created.milestone
          ? { number: created.milestone.number, title: created.milestone.title }
          : null,
        ...(inheritedFromParent !== null ? { inherited_milestone_from_parent: inheritedFromParent } : {}),
        status: finalStatus,
      },
      null,
      2
    )
  );
}

async function closeIssue(repo, issueNums, targetStatus = null) {
  const closed = [];
  for (const num of issueNums) {
    await apiRest("PATCH", `repos/${repo}/issues/${num}`, { state: "closed" });
    closed.push(num);
  }
  let statusUpdates = null;
  if (targetStatus) {
    statusUpdates = await setStatusInternal(repo, issueNums, targetStatus);
  }
  console.log(JSON.stringify({ repo, closed, status_updates: statusUpdates }, null, 2));
}

async function linkSubIssue(repo, parentNum, childNum, { noInheritMilestone = false } = {}) {
  const child = await apiRest("GET", `repos/${repo}/issues/${childNum}`);
  if (!child || !child.id) {
    throw new Error(`Could not resolve numeric database id for issue #${childNum}`);
  }
  const expectedParentSuffix = `/issues/${parentNum}`;
  let status = "linked_and_verified";
  if (child.parent_issue_url && child.parent_issue_url.endsWith(expectedParentSuffix)) {
    status = "already_linked";
  } else {
    await apiRest("POST", `repos/${repo}/issues/${parentNum}/sub_issues`, {
      sub_issue_id: child.id,
    });

    // Read-back verification (never silently degrade).
    const verified = await apiRest("GET", `repos/${repo}/issues/${childNum}`);
    if (!verified.parent_issue_url || !verified.parent_issue_url.endsWith(expectedParentSuffix)) {
      throw new Error(
        `Verification failed: issue #${childNum} parent_issue_url is ${verified.parent_issue_url || "null"}, expected #${parentNum}`
      );
    }
  }

  let milestoneInherited = null;
  if (!noInheritMilestone && !child.milestone) {
    const parent = await apiRest("GET", `repos/${repo}/issues/${parentNum}`);
    if (parent?.milestone?.number) {
      await apiRest("PATCH", `repos/${repo}/issues/${childNum}`, {
        milestone: parent.milestone.number,
      });
      milestoneInherited = {
        number: parent.milestone.number,
        title: parent.milestone.title,
      };
    }
  }

  console.log(
    JSON.stringify({
      repo,
      parent: parentNum,
      child: childNum,
      status,
      ...(milestoneInherited ? { milestone_inherited: milestoneInherited } : {}),
    })
  );
}

async function linkBlockedBy(repo, childNum, blockerNums) {
  const linked = [];
  for (const blockerNum of blockerNums) {
    const blocker = await apiRest("GET", `repos/${repo}/issues/${blockerNum}`);
    if (!blocker || !blocker.id) {
      throw new Error(`Could not resolve numeric database id for blocker #${blockerNum}`);
    }
    try {
      await apiRest("POST", `repos/${repo}/issues/${childNum}/dependencies/blocked_by`, {
        issue_id: blocker.id,
      });
    } catch (err) {
      // Idempotent if already linked (HTTP 422 duplicate).
      if (!String(err.message).includes("already") && !String(err.message).includes("422")) {
        throw err;
      }
    }
    linked.push(blockerNum);
  }

  // Read-back verification via GraphQL blockedBy list.
  const [owner, name] = repo.split("/");
  const query = `query($owner:String!,$name:String!,$num:Int!){repository(owner:$owner,name:$name){issue(number:$num){blockedBy(first:50){nodes{number}}}}}`;
  const resp = await apiGraphql(query, { owner, name, num: childNum });
  const actual = new Set((resp?.data?.repository?.issue?.blockedBy?.nodes || []).map((n) => n.number));
  const missing = blockerNums.filter((b) => !actual.has(b));
  if (missing.length > 0) {
    throw new Error(`Verification failed: issue #${childNum} is missing native blocked_by links: ${missing.join(", ")}`);
  }
  console.log(JSON.stringify({ repo, child: childNum, blocked_by: linked, status: "linked_and_verified" }));
}

async function assignIssue(repo, issueNums, assignee = "@me") {
  const results = [];
  for (const num of issueNums) {
    await addAssigneeToIssue(repo, num, assignee);
    const verified = await apiRest("GET", `repos/${repo}/issues/${num}`);
    const assignees = (verified?.assignees || []).map((a) => a.login).filter(Boolean);
    if (assignees.length === 0) {
      throw new Error(`Verification failed: issue #${num} still has no assignees after adding "${assignee}"`);
    }
    results.push({ issue: num, assignees });
  }
  console.log(JSON.stringify({ repo, assigned: results }, null, 2));
}

async function setStatusInternal(repo, issueNums, targetStatus) {
  const [owner, name] = repo.split("/");
  const statusQuery = `query($owner:String!,$name:String!){repository(owner:$owner,name:$name){planningStatuses(first:20){nodes{id name}}}}`;
  const statusResp = await apiGraphql(statusQuery, { owner, name });
  const statuses = statusResp?.data?.repository?.planningStatuses?.nodes || [];
  const matched = statuses.find((s) => s.name.toLowerCase() === targetStatus.toLowerCase());
  if (!matched) {
    throw new Error(
      `Status "${targetStatus}" not found in ${repo}. Available: ${statuses.map((s) => s.name).join(", ")}`
    );
  }

  const results = [];
  for (const num of issueNums) {
    const issueQuery = `query($owner:String!,$name:String!,$num:Int!){repository(owner:$owner,name:$name){issue(number:$num){id assignees(first:5){nodes{login}}}}}`;
    const issueResp = await apiGraphql(issueQuery, { owner, name, num });
    const issueNode = issueResp?.data?.repository?.issue;
    const issueId = issueNode?.id;
    if (!issueId) {
      throw new Error(`Issue #${num} not found in ${repo}`);
    }
    const existingAssignees = (issueNode?.assignees?.nodes || []).map((a) => a.login).filter(Boolean);
    const mut = `mutation($id:ID!,$statusId:ID!){updateIssue(input:{id:$id,statusId:$statusId}){issue{number status{name}}}}`;
    const mutResp = await apiGraphql(mut, { id: issueId, statusId: matched.id });
    const finalName = mutResp?.data?.updateIssue?.issue?.status?.name;
    if (!finalName || finalName.toLowerCase() !== matched.name.toLowerCase()) {
      throw new Error(`Verification failed: issue #${num} status is "${finalName}", expected "${matched.name}"`);
    }
    let autoAssigned = false;
    if (ASSIGNEE_REQUIRED_STATUSES.has(finalName.toLowerCase()) && existingAssignees.length === 0) {
      await addAssigneeToIssue(repo, num, "@me");
      autoAssigned = true;
    }
    results.push({ issue: num, status: finalName, auto_assigned: autoAssigned });
  }
  return results;
}

async function setStatus(repo, issueNums, targetStatus) {
  const results = await setStatusInternal(repo, issueNums, targetStatus);
  console.log(JSON.stringify({ repo, updated: results }, null, 2));
}

async function verifyIssue(repo, issueNum, expectStatus, { draft = false } = {}) {
  const issue = await apiRest("GET", `repos/${repo}/issues/${issueNum}`);
  const status = issue.status?.name || (await fetchNativeStatus(repo, issueNum));
  const assignees = (issue.assignees || []).map((a) => a.login).filter(Boolean);
  const check = validateIssueRecord(
    {
      number: issue.number,
      title: issue.title,
      body: issue.body,
      labels: issue.labels,
      assignees,
      status,
    },
    { expectStatus, draft }
  );
  const report = {
    repo,
    ok: check.ok,
    issue: {
      number: issue.number,
      title: issue.title,
      state: issue.state,
      status,
      assignees,
      milestone: normalizeMilestone(issue.milestone),
      labels: (issue.labels || []).map((l) => l.name),
    },
    violations: check.violations,
  };
  console.log(JSON.stringify(report, null, 2));
  if (!check.ok) {
    process.exit(1);
  }
}

async function verifySpec(repo, specNum, { draft = false } = {}) {
  const spec = await apiRest("GET", `repos/${repo}/issues/${specNum}`);
  const specStatus = spec.status?.name || (await fetchNativeStatus(repo, specNum));

  const subs =
    (await apiRest("GET", `repos/${repo}/issues/${specNum}/sub_issues?per_page=100`, null, { paginate: true })) || [];
  const enrichedSubs = [];
  for (const t of subs) {
    const tStatus = t.status?.name || (await fetchNativeStatus(repo, t.number));
    enrichedSubs.push({ ...t, status: tStatus });
  }

  const bundle = validateSpecBundle(
    { ...spec, status: specStatus },
    enrichedSubs,
    { draft }
  );

  const report = {
    repo,
    ok: bundle.ok,
    spec: bundle.spec,
    tickets: bundle.tickets,
  };
  console.log(JSON.stringify(report, null, 2));
  if (!bundle.ok) {
    process.exit(1);
  }
}

const ADR_FILENAME_RE = /^(\d{4})-[^/]+\.md$/;
const ADR_MENTION_RE = /\badr-(\d{4})\b/gi;

export function extractAdrNumbersFromFilenames(fileNames = []) {
  const numbers = new Set();
  for (const name of fileNames) {
    const base = String(name || "").split("/").pop() || "";
    const match = base.match(ADR_FILENAME_RE);
    if (match) {
      numbers.add(Number(match[1]));
    }
  }
  return [...numbers].sort((a, b) => a - b);
}

export function extractAdrNumbersFromIssues(issues = []) {
  const numbers = new Set();
  const refs = [];
  for (const issue of issues) {
    if (!issue || issue.pull_request) {
      continue;
    }
    const text = `${issue.title || ""}\n${issue.body || ""}`;
    const found = new Set();
    ADR_MENTION_RE.lastIndex = 0;
    let match;
    while ((match = ADR_MENTION_RE.exec(text)) !== null) {
      const n = Number(match[1]);
      if (Number.isInteger(n) && n > 0) {
        numbers.add(n);
        found.add(n);
      }
    }
    if (found.size > 0) {
      refs.push({
        issue: issue.number ?? null,
        title: issue.title || "",
        adr_numbers: [...found].sort((a, b) => a - b).map((n) => String(n).padStart(4, "0")),
      });
    }
  }
  return {
    numbers: [...numbers].sort((a, b) => a - b),
    refs,
  };
}

export function computeNextAdr({ fileNames = [], issues = [] } = {}) {
  const fileNumbers = extractAdrNumbersFromFilenames(fileNames);
  const issueScan = extractAdrNumbersFromIssues(issues);
  const maxFromFiles = fileNumbers.length > 0 ? fileNumbers[fileNumbers.length - 1] : 0;
  const maxFromIssues =
    issueScan.numbers.length > 0 ? issueScan.numbers[issueScan.numbers.length - 1] : 0;
  const maxNumber = Math.max(maxFromFiles, maxFromIssues);
  const nextNumber = maxNumber + 1;
  return {
    next: String(nextNumber).padStart(4, "0"),
    next_number: nextNumber,
    max_number: maxNumber,
    max_from_files: maxFromFiles,
    max_from_issues: maxFromIssues,
    file_count: fileNumbers.length,
    issue_refs: issueScan.refs,
  };
}

function listAdrFilesFromGitOrLocal(dir) {
  const normalizedDir = String(dir || "docs/adr")
    .replace(/\\/g, "/")
    .replace(/^\.\/+/, "")
    .replace(/\/+$/, "") || "docs/adr";
  try {
    const out = execFileSync("git", ["ls-tree", "--name-only", `origin/main:${normalizedDir}`], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
    const files = out ? out.split(/\r?\n/).map((s) => s.trim()).filter(Boolean) : [];
    return { dir: normalizedDir, source: "origin/main", files };
  } catch {
    if (existsSync(normalizedDir)) {
      const files = readdirSync(normalizedDir);
      return { dir: normalizedDir, source: "local", files };
    }
    return { dir: normalizedDir, source: "local", files: [] };
  }
}

export function extractClosingIssueNumbersFromPr(prBody, closingIssuesReferences = []) {
  const nums = new Set();
  for (const ref of closingIssuesReferences || []) {
    const n = typeof ref === "number" ? ref : Number(ref?.number);
    if (Number.isInteger(n) && n > 0) {
      nums.add(n);
    }
  }
  const body = String(prBody || "");
  const keywordLineRe =
    /\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b[^\n]*/gi;
  let lineMatch;
  while ((lineMatch = keywordLineRe.exec(body)) !== null) {
    const segment = lineMatch[0];
    const numRe = /(?:[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+)?#(\d+)\b/g;
    let m;
    while ((m = numRe.exec(segment)) !== null) {
      const n = Number(m[1]);
      if (Number.isInteger(n) && n > 0) {
        nums.add(n);
      }
    }
  }
  return Array.from(nums).sort((a, b) => a - b);
}

const PROTECTED_BRANCH_PREFIXES = ["prototype/", "research/", "archive/", "assets/"];

export function matchBranchesForIssueNumbers(branches, issueNumbers, defaultBranch = "main") {
  const targetSet = new Set(
    (issueNumbers || []).filter((n) => Number.isInteger(n) && n > 0)
  );
  if (targetSet.size === 0) {
    return [];
  }
  const defaultLower = String(defaultBranch || "main").toLowerCase();
  const matched = [];
  for (const raw of branches || []) {
    const name = typeof raw === "string" ? raw : raw?.name || "";
    if (!name) continue;
    const lower = name.toLowerCase();
    if (lower === defaultLower) continue;
    if (PROTECTED_BRANCH_PREFIXES.some((prefix) => lower.startsWith(prefix))) {
      continue;
    }
    const tokenRe = /(?:^|[\/_.-])(?:(?:dt|uui|dunting|issue|ticket)-)?(\d+)(?=$|[\/_.-])/gi;
    let m;
    let hit = false;
    while ((m = tokenRe.exec(name)) !== null) {
      const n = Number(m[1]);
      if (targetSet.has(n)) {
        hit = true;
        break;
      }
    }
    if (hit) {
      matched.push(name);
    }
  }
  return Array.from(new Set(matched)).sort();
}

async function cleanupMergedBranches(repo, prNum, { dryRun = false } = {}) {
  const [owner, name] = repo.split("/");
  const query = `query($owner:String!,$name:String!,$num:Int!){
    repository(owner:$owner,name:$name){
      defaultBranchRef{ name }
      pullRequest(number:$num){
        number
        state
        merged
        body
        headRefName
        baseRefName
        closingIssuesReferences(first:50){ nodes{ number } }
      }
    }
  }`;
  const resp = await apiGraphql(query, { owner, name, num: prNum });
  const repoNode = resp?.data?.repository;
  const pr = repoNode?.pullRequest;
  if (!pr) {
    throw new Error(`PR #${prNum} not found in ${repo}`);
  }
  if (!pr.merged && pr.state !== "MERGED") {
    throw new Error(
      `PR #${prNum} in ${repo} is not merged (state=${pr.state}); refusing to delete branches.`
    );
  }
  const defaultBranch = repoNode?.defaultBranchRef?.name || pr.baseRefName || "main";
  const issueNumbers = extractClosingIssueNumbersFromPr(
    pr.body,
    pr.closingIssuesReferences?.nodes || []
  );
  const remoteBranches =
    (await apiRest("GET", `repos/${repo}/branches?per_page=100`, null, { paginate: true })) || [];
  const branchNames = remoteBranches.map((b) => b?.name).filter(Boolean);
  const matchedBranches = matchBranchesForIssueNumbers(branchNames, issueNumbers, defaultBranch);

  const deletedBranches = [];
  const failedBranches = [];
  if (!dryRun) {
    for (const branch of matchedBranches) {
      try {
        await apiRest("DELETE", `repos/${repo}/git/refs/heads/${encodeURIComponent(branch)}`);
        deletedBranches.push(branch);
      } catch (err) {
        failedBranches.push({ branch, error: err.message });
      }
    }
  }

  console.log(
    JSON.stringify(
      {
        ok: failedBranches.length === 0,
        dryRun: Boolean(dryRun),
        repo,
        pr: prNum,
        defaultBranch,
        issueNumbers,
        matchedBranches,
        deletedBranches,
        failedBranches,
      },
      null,
      2
    )
  );
  if (failedBranches.length > 0) {
    process.exit(1);
  }
}

async function nextAdrCommand(repo, dir = "docs/adr", { json = false } = {}) {
  const scan = listAdrFilesFromGitOrLocal(dir);
  const openIssues =
    (await apiRest("GET", `repos/${repo}/issues?state=open&per_page=100`, null, { paginate: true })) || [];
  const computed = computeNextAdr({ fileNames: scan.files, issues: openIssues });
  if (json) {
    console.log(
      JSON.stringify(
        {
          repo,
          dir: scan.dir,
          source: scan.source,
          ...computed,
        },
        null,
        2
      )
    );
    return;
  }
  console.log(computed.next);
}

async function main() {
  const { cmd, flags } = parseArgs(process.argv);
  if (!cmd || cmd === "--help" || cmd === "-h" || flags.help) {
    console.log(
      [
        "Usage: node gh-issue-ops.mjs <command> [options]",
        "Commands:",
        "  sync-labels      [--repo owner/repo] [--prune-defaults] [--lang zh|en]",
        "  ensure-labels    --issue <N> --labels <a,b> [--repo owner/repo]",
        "  create-issue     --title <title> (--body <body> | --body-file <path>) [--labels <a,b>] [--assignee <@me|user>] [--status <Status>] [--parent <N>] [--milestone <title|N>] [--no-inherit-milestone] [--draft] [--sub-ticket] [--allow-private-ref] [--repo owner/repo]",
        "  create-ticket    --title <title> (--what <text> | --body <body> | --body-file <path>) --criteria <text> [--parent <N>] [--milestone <title|N>] [--no-inherit-milestone] [--labels <a,b>] [--assignee <@me|user>] [--status <Status>] [--sub-ticket] [--allow-private-ref] [--repo owner/repo]",
        "  close-issue      --issue <N1,N2> [--status Done] [--repo owner/repo]",
        "  link-sub-issue   --parent <N> --child <M> [--no-inherit-milestone] [--repo owner/repo]",
        "  link-blocked-by  --child <M> --blocker <B1,B2> [--repo owner/repo]",
        "  assign-issue     --issue <N1,N2> [--assignee @me] [--repo owner/repo]",
        "  set-status       --issue|--issues <N1,N2> --status <Backlog|Todo|In progress|In review|Done> [--repo owner/repo]",
        "  verify-issue     --issue <N> [--expect-status <Status>] [--draft] [--repo owner/repo]",
        "  verify-spec      --spec|--issue <N> [--draft] [--repo owner/repo]",
        "  ensure-milestone --title <title> [--description <text>] [--due-on <ISO8601>] [--state open|closed] [--repo owner/repo]",
        "  set-milestone    --issue|--issues <N1,N2> (--milestone <title|N|none> | --clear) [--repo owner/repo]",
        "  close-milestone  (--milestone|--title|--number) <title|N> [--repo owner/repo]",
        "  frontier         (--milestone <title|N> | --map <N> | --spec <N>) [--json] [--repo owner/repo]",
        "  next-adr         [--dir docs/adr] [--repo owner/repo] [--json]",
        "  cleanup-merged-branches --pr <N> [--repo owner/repo] [--dry-run]",
      ].join("\n")
    );
    return;
  }

  if (!Object.prototype.hasOwnProperty.call(ALLOWED_FLAGS_BY_COMMAND, cmd)) {
    throw new Error(formatUnknownCommandError(cmd));
  }
  validateCommandFlags(cmd, flags);

  if (cmd === "create-issue") {
    const body =
      typeof flags["body-file"] === "string"
        ? readFileSync(flags["body-file"], "utf8")
        : typeof flags.body === "string"
          ? flags.body
          : "";
    const rawLabels = resolveLabelsFlag(flags);
    const labels = rawLabels
      ? rawLabels
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      : [];
    const assignee =
      typeof flags.assignee === "string" && flags.assignee.trim() ? flags.assignee.trim() : null;
    const status = typeof flags.status === "string" && flags.status.trim() ? flags.status.trim() : null;
    const title = typeof flags.title === "string" ? flags.title : "";
    const draft = Boolean(flags.draft);
    const subTicket = Boolean(flags["sub-ticket"]);
    const allowPrivateRef = Boolean(flags["allow-private-ref"]);
    const milestone =
      typeof flags.milestone === "string" && flags.milestone.trim() ? flags.milestone.trim() : null;
    const noInheritMilestone = Boolean(flags["no-inherit-milestone"]);
    let parent = null;
    if (flags.parent !== undefined && flags.parent !== null && String(flags.parent).trim() !== "") {
      const parsedParent = Number(String(flags.parent).trim().replace(/^#/, ""));
      if (!Number.isInteger(parsedParent) || parsedParent <= 0) {
        throw new Error(`Invalid --parent issue number: ${flags.parent}`);
      }
      parent = parsedParent;
    }

    if (!title.trim()) {
      throw new Error("Missing required flag --title");
    }
    if (!body.trim()) {
      throw new Error("Missing required flag --body or --body-file");
    }

    // Fail-fast zero-network preflight before resolving repo or calling any GitHub API.
    const preflight = preflightCreateIssue({
      title,
      body,
      labels,
      assignee,
      status,
      draft,
      subTicket,
      repo: typeof flags.repo === "string" ? flags.repo : null,
      allowPrivateRef,
    });
    if (!preflight.ok) {
      console.log(
        JSON.stringify(
          {
            ok: false,
            preflight: true,
            violations: preflight.violations,
          },
          null,
          2
        )
      );
      process.exit(1);
    }

    const repo = resolveRepo(flags.repo);
    await createIssue(repo, {
      title,
      body,
      labels,
      assignee,
      status,
      parent,
      milestone,
      noInheritMilestone,
      draft,
      subTicket,
      allowPrivateRef,
    });
    return;
  }

  if (cmd === "create-ticket") {
    const input = buildCreateTicketInput(flags);

    // Fail-fast zero-network preflight before resolving repo or calling any GitHub API.
    const preflight = preflightCreateIssue({
      title: input.title,
      body: input.body,
      labels: input.labels,
      assignee: input.assignee,
      status: input.status,
      draft: false,
      subTicket: input.subTicket,
      repo: input.repo,
      allowPrivateRef: input.allowPrivateRef,
    });
    if (!preflight.ok) {
      console.log(
        JSON.stringify(
          {
            ok: false,
            preflight: true,
            violations: preflight.violations,
          },
          null,
          2
        )
      );
      process.exit(1);
    }

    const repo = resolveRepo(input.repo);
    await createIssue(repo, {
      title: input.title,
      body: input.body,
      labels: input.labels,
      assignee: input.assignee,
      status: input.status,
      parent: input.parent,
      milestone: input.milestone,
      noInheritMilestone: input.noInheritMilestone,
      draft: false,
      subTicket: input.subTicket,
      allowPrivateRef: input.allowPrivateRef,
    });
    return;
  }

  const repo = resolveRepo(flags.repo);
  switch (cmd) {
    case "sync-labels":
      await syncLabels(repo, Boolean(flags["prune-defaults"]), typeof flags.lang === "string" ? flags.lang : null);
      break;
    case "ensure-labels": {
      const [issueNum] = parseNumberList(flags.issue, "issue");
      const labels = resolveLabelsFlag(flags)
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      if (labels.length === 0) throw new Error("Missing required flag --labels");
      await ensureLabelsOnIssue(repo, issueNum, labels);
      break;
    }
    case "close-issue": {
      const issues = parseNumberList(flags.issue, "issue");
      const status = typeof flags.status === "string" && flags.status.trim() ? flags.status.trim() : null;
      await closeIssue(repo, issues, status);
      break;
    }
    case "link-sub-issue": {
      const [parentNum] = parseNumberList(flags.parent, "parent");
      const [childNum] = parseNumberList(flags.child, "child");
      await linkSubIssue(repo, parentNum, childNum, {
        noInheritMilestone: Boolean(flags["no-inherit-milestone"]),
      });
      break;
    }
    case "link-blocked-by": {
      const [childNum] = parseNumberList(flags.child, "child");
      const blockers = parseNumberList(flags.blocker, "blocker");
      await linkBlockedBy(repo, childNum, blockers);
      break;
    }
    case "assign-issue": {
      const issues = parseNumberList(flags.issue, "issue");
      const assignee =
        typeof flags.assignee === "string" && flags.assignee.trim() ? flags.assignee.trim() : "@me";
      await assignIssue(repo, issues, assignee);
      break;
    }
    case "set-status": {
      const issues = parseNumberList(resolveIssueIdsFlag(flags), "issue");
      if (!flags.status) throw new Error("Missing required flag --status");
      await setStatus(repo, issues, String(flags.status));
      break;
    }
    case "verify-issue": {
      const [issueNum] = parseNumberList(flags.issue, "issue");
      const expectStatus = typeof flags["expect-status"] === "string" ? flags["expect-status"] : undefined;
      await verifyIssue(repo, issueNum, expectStatus, { draft: Boolean(flags.draft) });
      break;
    }
    case "verify-spec": {
      const [specNum] = parseNumberList(resolveSpecIdFlag(flags), "spec");
      await verifySpec(repo, specNum, { draft: Boolean(flags.draft) });
      break;
    }
    case "ensure-milestone": {
      const title = typeof flags.title === "string" ? flags.title : "";
      const description = typeof flags.description === "string" ? flags.description : null;
      const dueOn = typeof flags["due-on"] === "string" && flags["due-on"].trim() ? flags["due-on"].trim() : null;
      const state = typeof flags.state === "string" && flags.state.trim() ? flags.state.trim() : null;
      await ensureMilestone(repo, { title, description, dueOn, state });
      break;
    }
    case "set-milestone": {
      const issues = parseNumberList(resolveIssueIdsFlag(flags), "issue");
      const clear = Boolean(flags.clear);
      const milestoneRef = typeof flags.milestone === "string" ? flags.milestone : null;
      if (!clear && (!milestoneRef || !milestoneRef.trim())) {
        throw new Error("Missing required flag --milestone (or pass --clear)");
      }
      await setMilestone(repo, issues, milestoneRef, { clear });
      break;
    }
    case "close-milestone": {
      const ref = flags.milestone ?? flags.title ?? flags.number;
      if (!ref || !String(ref).trim()) {
        throw new Error("Missing required flag --milestone (or --title / --number)");
      }
      await closeMilestone(repo, String(ref));
      break;
    }
    case "frontier": {
      const mapNum = flags.map ? parseNumberList(flags.map, "map")[0] : null;
      const specNum = flags.spec ? parseNumberList(flags.spec, "spec")[0] : null;
      const milestoneRef =
        typeof flags.milestone === "string" && flags.milestone.trim() ? flags.milestone.trim() : null;
      await frontierCommand(repo, { mapNum, specNum, milestoneRef });
      break;
    }
    case "next-adr": {
      const dir = typeof flags.dir === "string" && flags.dir.trim() ? flags.dir.trim() : "docs/adr";
      await nextAdrCommand(repo, dir, { json: Boolean(flags.json) });
      break;
    }
    case "cleanup-merged-branches": {
      const [prNum] = parseNumberList(flags.pr, "pr");
      await cleanupMergedBranches(repo, prNum, { dryRun: Boolean(flags["dry-run"]) });
      break;
    }
    default:
      throw new Error(formatUnknownCommandError(cmd));
  }
}

// Compare the entry path through its real location: Node resolves
// `import.meta.url` to the real file while `process.argv[1]` keeps the path the
// caller typed, so a junction or symlink path would otherwise skip the whole run
// and exit silently with no output.
const isDirectEntry = (() => {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return import.meta.url === pathToFileURL(realpathSync(entry)).href;
  } catch {
    return import.meta.url === pathToFileURL(entry).href;
  }
})();

if (isDirectEntry) {
  main().catch((err) => {
    console.error(err?.message || err);
    process.exit(1);
  });
}