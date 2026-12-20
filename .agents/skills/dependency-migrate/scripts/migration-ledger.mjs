#!/usr/bin/env node
/**
 * Cross-platform, zero-dependency migration ledger tool for downstream & upstream repos.
 *
 * Subcommands:
 *   pending       Inspect registered upstreams in .pengj-templates/migrations.toml and list pending migrations.
 *   diff          Extract docs/migrations/*.md added or modified in (old_ref, new_ref].
 *   mark-applied  Atomically update last_migrated_ref, applied_ids, and dismissed_ids in migrations.toml.
 *   lint          Validate docs/migrations/*.md filenames and YAML frontmatter contract.
 */

import { spawnSync } from "node:child_process";
import {
  existsSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const DEFAULT_CONFIG_PATH = ".pengj-templates/migrations.toml";
export const DEFAULT_DOC_DIR = "docs/migrations";
export const VALID_KINDS = Object.freeze(["breaking", "new-system", "deprecation"]);
export const VALID_UPSTREAM_KINDS = Object.freeze(["submodule", "cargo-git", "release-pin"]);
export const MIGRATION_FILENAME_RE = /^\d{4}-\d{2}-\d{2}-[a-z0-9][a-z0-9-]*\.md$/;
const IGNORED_DOC_FILENAMES = new Set(["README.md", "TEMPLATE.md", "INDEX.md"]);

// ---------------------------------------------------------------------------
// Minimal TOML parser & atomic updater for .pengj-templates/migrations.toml
// ---------------------------------------------------------------------------

function stripInlineComment(line) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (inDouble && ch === "\\") {
      escaped = true;
      continue;
    }
    if (!inSingle && ch === '"') {
      inDouble = !inDouble;
    } else if (!inDouble && ch === "'") {
      inSingle = !inSingle;
    } else if (!inSingle && !inDouble && ch === "#") {
      return line.slice(0, i);
    }
  }
  return line;
}

function parseTomlString(raw) {
  const s = raw.trim();
  if (s.startsWith('"') && s.endsWith('"') && s.length >= 2) {
    try {
      return JSON.parse(s);
    } catch {
      return s.slice(1, -1);
    }
  }
  if (s.startsWith("'") && s.endsWith("'") && s.length >= 2) {
    return s.slice(1, -1);
  }
  return s;
}

function parseTomlArray(raw) {
  const inner = raw.trim().slice(1, -1).trim();
  if (!inner) return [];
  const items = [];
  let cur = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i];
    if (escaped) {
      cur += ch;
      escaped = false;
      continue;
    }
    if (inDouble && ch === "\\") {
      cur += ch;
      escaped = true;
      continue;
    }
    if (!inSingle && ch === '"') {
      inDouble = !inDouble;
      cur += ch;
    } else if (!inDouble && ch === "'") {
      inSingle = !inSingle;
      cur += ch;
    } else if (!inSingle && !inDouble && ch === ",") {
      const trimmed = cur.trim();
      if (trimmed) items.push(parseTomlString(trimmed));
      cur = "";
    } else {
      cur += ch;
    }
  }
  const tail = cur.trim();
  if (tail) items.push(parseTomlString(tail));
  return items;
}

export function parseMigrationsToml(content) {
  if (typeof content !== "string" || !content.trim()) {
    return { upstreams: [] };
  }
  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const upstreams = [];
  let current = null;
  let pendingKey = null;
  let pendingBuf = "";

  const commitValue = (target, key, rawVal) => {
    const val = rawVal.trim();
    if (val.startsWith("[") && val.endsWith("]")) {
      target[key] = parseTomlArray(val);
    } else if (val === "true") {
      target[key] = true;
    } else if (val === "false") {
      target[key] = false;
    } else if (/^-?\d+(\.\d+)?$/.test(val)) {
      target[key] = Number(val);
    } else {
      target[key] = parseTomlString(val);
    }
  };

  for (const rawLine of lines) {
    const cleaned = stripInlineComment(rawLine).trim();
    if (!cleaned) continue;

    if (pendingKey !== null) {
      pendingBuf += " " + cleaned;
      if (cleaned.includes("]")) {
        if (current) commitValue(current, pendingKey, pendingBuf);
        pendingKey = null;
        pendingBuf = "";
      }
      continue;
    }

    if (cleaned === "[[upstream]]") {
      current = {
        name: "",
        repo: "",
        kind: "",
        path: "",
        manifest_path: "",
        package: "",
        file: "",
        pattern: "",
        doc_dir: DEFAULT_DOC_DIR,
        last_migrated_ref: "",
        applied_ids: [],
        dismissed_ids: [],
      };
      upstreams.push(current);
      continue;
    }

    if (cleaned.startsWith("[")) {
      current = null;
      continue;
    }

    if (!current) continue;
    const eqIdx = cleaned.indexOf("=");
    if (eqIdx === -1) continue;
    const key = cleaned.slice(0, eqIdx).trim();
    const val = cleaned.slice(eqIdx + 1).trim();
    if (val.startsWith("[") && !val.endsWith("]")) {
      pendingKey = key;
      pendingBuf = val;
    } else {
      commitValue(current, key, val);
    }
  }

  for (const u of upstreams) {
    if (!Array.isArray(u.applied_ids)) u.applied_ids = [];
    if (!Array.isArray(u.dismissed_ids)) u.dismissed_ids = [];
    if (!u.doc_dir) u.doc_dir = DEFAULT_DOC_DIR;
  }

  return { upstreams };
}

function formatTomlString(value) {
  return JSON.stringify(String(value));
}

function formatTomlStringArray(values) {
  const unique = [];
  const seen = new Set();
  for (const v of values || []) {
    const s = String(v).trim();
    if (!s || seen.has(s)) continue;
    seen.add(s);
    unique.push(s);
  }
  return `[${unique.map((v) => formatTomlString(v)).join(", ")}]`;
}

export function findOverlappingIds(appliedIds = [], dismissedIds = []) {
  const appliedSet = new Set(
    (appliedIds || []).map((v) => String(v).trim()).filter(Boolean)
  );
  const overlap = [];
  const seen = new Set();
  for (const raw of dismissedIds || []) {
    const id = String(raw).trim();
    if (!id || seen.has(id) || !appliedSet.has(id)) continue;
    seen.add(id);
    overlap.push(id);
  }
  return overlap.sort();
}

function uniqueTrimmedIds(values = []) {
  const out = [];
  const seen = new Set();
  for (const raw of values || []) {
    const s = String(raw).trim();
    if (!s || seen.has(s)) continue;
    seen.add(s);
    out.push(s);
  }
  return out;
}

/**
 * Update a single [[upstream]] block in-place inside migrations.toml content,
 * preserving managed comment blocks and all other sections/formatting.
 */
export function updateMigrationsToml(content, upstreamName, updates = {}) {
  const eol = content.includes("\r\n") ? "\r\n" : "\n";
  const lines = content.replace(/\r\n/g, "\n").split("\n");

  const blocks = [];
  let blockStart = -1;
  for (let i = 0; i < lines.length; i++) {
    const trimmed = stripInlineComment(lines[i]).trim();
    if (trimmed === "[[upstream]]") {
      if (blockStart !== -1) blocks.push({ start: blockStart, end: i });
      blockStart = i;
    } else if (blockStart !== -1 && trimmed.startsWith("[") && trimmed !== "[[upstream]]") {
      blocks.push({ start: blockStart, end: i });
      blockStart = -1;
    }
  }
  if (blockStart !== -1) blocks.push({ start: blockStart, end: lines.length });

  let targetBlock = null;
  for (const b of blocks) {
    const slice = lines.slice(b.start, b.end).join("\n");
    const parsed = parseMigrationsToml(slice).upstreams[0];
    if (parsed && (parsed.name === upstreamName || parsed.repo === upstreamName)) {
      targetBlock = { ...b, parsed };
      break;
    }
  }

  if (!targetBlock) {
    throw new Error(`Upstream "${upstreamName}" not found in migrations.toml.`);
  }

  const incomingApply = uniqueTrimmedIds(updates.applyIds || []);
  const incomingDismiss = uniqueTrimmedIds(updates.dismissIds || []);
  const incomingOverlap = findOverlappingIds(incomingApply, incomingDismiss);
  if (incomingOverlap.length > 0) {
    throw new Error(
      `Conflicting IDs passed to both applied_ids and dismissed_ids: ${incomingOverlap.join(", ")}`
    );
  }

  const existingApplied = uniqueTrimmedIds(targetBlock.parsed.applied_ids || []);
  const existingDismissed = uniqueTrimmedIds(targetBlock.parsed.dismissed_ids || []);

  const incomingApplySet = new Set(incomingApply);
  const incomingDismissSet = new Set(incomingDismiss);

  let nextApplied = updates.setAppliedIds
    ? uniqueTrimmedIds(updates.setAppliedIds)
    : uniqueTrimmedIds([...existingApplied, ...incomingApply]);
  let nextDismissed = updates.setDismissedIds
    ? uniqueTrimmedIds(updates.setDismissedIds)
    : uniqueTrimmedIds([...existingDismissed, ...incomingDismiss]);

  // Enforce mutual exclusivity: explicit apply wins over existing dismissed; explicit dismiss wins over existing applied.
  if (incomingApplySet.size > 0) {
    nextDismissed = nextDismissed.filter((id) => !incomingApplySet.has(id));
  }
  if (incomingDismissSet.size > 0) {
    nextApplied = nextApplied.filter((id) => !incomingDismissSet.has(id));
  }
  // If using setAppliedIds/setDismissedIds without explicit incomingApply/incomingDismiss, keep applied_ids authoritative.
  const finalAppliedSet = new Set(nextApplied);
  nextDismissed = nextDismissed.filter((id) => !finalAppliedSet.has(id));

  const appliedChanged =
    nextApplied.length !== existingApplied.length ||
    nextApplied.some((id, idx) => id !== existingApplied[idx]);
  const dismissedChanged =
    nextDismissed.length !== existingDismissed.length ||
    nextDismissed.some((id, idx) => id !== existingDismissed[idx]);

  const desiredFields = {};
  if (typeof updates.lastMigratedRef === "string" && updates.lastMigratedRef.trim()) {
    desiredFields.last_migrated_ref = formatTomlString(updates.lastMigratedRef.trim());
  }
  if (incomingApply.length > 0 || updates.setAppliedIds || appliedChanged) {
    desiredFields.applied_ids = formatTomlStringArray(nextApplied);
  }
  if (incomingDismiss.length > 0 || updates.setDismissedIds || dismissedChanged) {
    desiredFields.dismissed_ids = formatTomlStringArray(nextDismissed);
  }

  const blockLines = lines.slice(targetBlock.start, targetBlock.end);
  const rewritten = [];
  const seenKeys = new Set();

  for (let i = 0; i < blockLines.length; i++) {
    const raw = blockLines[i];
    const cleaned = stripInlineComment(raw).trim();
    const eqIdx = cleaned.indexOf("=");
    if (eqIdx !== -1 && !cleaned.startsWith("[")) {
      const key = cleaned.slice(0, eqIdx).trim();
      const val = cleaned.slice(eqIdx + 1).trim();
      if (Object.prototype.hasOwnProperty.call(desiredFields, key)) {
        seenKeys.add(key);
        rewritten.push(`${key} = ${desiredFields[key]}`);
        // Skip continuation lines of a multi-line array.
        if (val.startsWith("[") && !val.endsWith("]")) {
          while (i + 1 < blockLines.length) {
            i++;
            if (stripInlineComment(blockLines[i]).includes("]")) break;
          }
        }
        continue;
      }
    }
    rewritten.push(raw);
  }

  // Insert any missing desired fields before trailing blank lines of the block.
  let insertAt = rewritten.length;
  while (insertAt > 0 && rewritten[insertAt - 1].trim() === "") {
    insertAt--;
  }
  const additions = [];
  for (const [key, formatted] of Object.entries(desiredFields)) {
    if (!seenKeys.has(key)) {
      additions.push(`${key} = ${formatted}`);
    }
  }
  if (additions.length > 0) {
    rewritten.splice(insertAt, 0, ...additions);
  }

  const finalLines = [
    ...lines.slice(0, targetBlock.start),
    ...rewritten,
    ...lines.slice(targetBlock.end),
  ];
  return finalLines.join(eol);
}

export function writeFileAtomic(filePath, content) {
  const dir = dirname(resolve(filePath));
  const tmpPath = join(dir, `.${basename(filePath)}.tmp-${process.pid}-${Date.now()}`);
  writeFileSync(tmpPath, content, "utf8");
  renameSync(tmpPath, filePath);
}

// ---------------------------------------------------------------------------
// YAML Frontmatter parser & migration entry linter
// ---------------------------------------------------------------------------

function unquoteYaml(val) {
  const s = val.trim();
  if ((s.startsWith('"') && s.endsWith('"')) || (s.startsWith("'") && s.endsWith("'"))) {
    return s.slice(1, -1);
  }
  return s;
}

function parseYamlInlineList(val) {
  const inner = val.trim().slice(1, -1).trim();
  if (!inner) return [];
  const items = [];
  let cur = "";
  let quote = null;
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i];
    if (quote) {
      if (ch === quote) quote = null;
      cur += ch;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
      cur += ch;
    } else if (ch === ",") {
      const t = cur.trim();
      if (t) items.push(unquoteYaml(t));
      cur = "";
    } else {
      cur += ch;
    }
  }
  const tail = cur.trim();
  if (tail) items.push(unquoteYaml(tail));
  return items;
}

export function parseFrontmatter(markdown) {
  if (typeof markdown !== "string") {
    return { hasFrontmatter: false, data: {}, body: "" };
  }
  const normalized = markdown.replace(/\r\n/g, "\n");
  if (!normalized.startsWith("---\n")) {
    return { hasFrontmatter: false, data: {}, body: normalized };
  }
  const endMatch = normalized.indexOf("\n---", 4);
  if (endMatch === -1) {
    return { hasFrontmatter: false, data: {}, body: normalized };
  }
  const afterEnd = normalized.slice(endMatch + 4);
  if (afterEnd.length > 0 && !afterEnd.startsWith("\n")) {
    return { hasFrontmatter: false, data: {}, body: normalized };
  }

  const yamlBlock = normalized.slice(4, endMatch);
  const body = afterEnd.startsWith("\n") ? afterEnd.slice(1) : afterEnd;
  const lines = yamlBlock.split("\n");
  const data = {};

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim() || line.trim().startsWith("#")) {
      i++;
      continue;
    }
    const match = /^([A-Za-z0-9_-]+)\s*:\s*(.*)$/.exec(line);
    if (!match) {
      i++;
      continue;
    }
    const key = match[1];
    const rest = match[2].trim();

    if (rest === "|" || rest === ">" || rest === "|-" || rest === ">-") {
      const fold = rest.startsWith(">");
      const blockLines = [];
      i++;
      let baseIndent = null;
      while (i < lines.length) {
        const nextLine = lines[i];
        if (!nextLine.trim()) {
          blockLines.push("");
          i++;
          continue;
        }
        const indent = nextLine.match(/^(\s*)/)[1].length;
        if (indent === 0) break;
        if (baseIndent === null) baseIndent = indent;
        blockLines.push(nextLine.slice(Math.min(indent, baseIndent)));
        i++;
      }
      data[key] = fold
        ? blockLines.join(" ").replace(/\s+/g, " ").trim()
        : blockLines.join("\n").trim();
      continue;
    }

    if (rest === "") {
      // Check for multi-line list items (`  - foo`).
      const list = [];
      let j = i + 1;
      while (j < lines.length) {
        const nextLine = lines[j];
        if (!nextLine.trim()) {
          j++;
          continue;
        }
        const itemMatch = /^\s+-\s+(.*)$/.exec(nextLine);
        if (itemMatch) {
          list.push(unquoteYaml(itemMatch[1]));
          j++;
        } else {
          break;
        }
      }
      if (list.length > 0) {
        data[key] = list;
        i = j;
      } else {
        data[key] = "";
        i++;
      }
      continue;
    }

    if (rest.startsWith("[") && rest.endsWith("]")) {
      data[key] = parseYamlInlineList(rest);
    } else {
      data[key] = unquoteYaml(rest);
    }
    i++;
  }

  return { hasFrontmatter: true, data, body };
}

function isNonEmptyStringOrList(val) {
  if (typeof val === "string") return val.trim().length > 0;
  if (Array.isArray(val)) return val.length > 0 && val.every((x) => typeof x === "string" && x.trim().length > 0);
  return false;
}

export function validateMigrationEntry(filePath, content) {
  const errors = [];
  const name = basename(filePath);
  if (!MIGRATION_FILENAME_RE.test(name)) {
    errors.push(`Filename "${name}" must match YYYY-MM-DD-<slug>.md (lowercase kebab-case).`);
  }

  const parsed = parseFrontmatter(content);
  if (!parsed.hasFrontmatter) {
    errors.push("Missing YAML frontmatter delimited by ---.");
    return { file: filePath, valid: false, errors, frontmatter: null };
  }

  const d = parsed.data;
  if (typeof d.id !== "string" || !d.id.trim()) {
    errors.push('Frontmatter field "id" is required and must be a non-empty string.');
  }
  if (typeof d.kind !== "string" || !VALID_KINDS.includes(d.kind)) {
    errors.push(`Frontmatter field "kind" must be one of: ${VALID_KINDS.join(", ")}.`);
  }
  if (!isNonEmptyStringOrList(d.scope) && !isNonEmptyStringOrList(d.crates)) {
    errors.push('Frontmatter requires non-empty "scope" or "crates".');
  }
  if (d.adrs !== undefined && d.adrs !== "" && !Array.isArray(d.adrs)) {
    errors.push('Frontmatter field "adrs" must be a list when specified.');
  }
  if (typeof d.summary !== "string" || !d.summary.trim()) {
    errors.push('Frontmatter field "summary" is required and must be a non-empty string.');
  }
  if (!isNonEmptyStringOrList(d.verification)) {
    errors.push('Frontmatter field "verification" is required and must be a non-empty string or list.');
  }
  if (!parsed.body || !parsed.body.trim()) {
    errors.push("Migration entry body must not be empty.");
  }

  return {
    file: filePath,
    valid: errors.length === 0,
    errors,
    frontmatter: d,
  };
}

export function lintMigrationEntries(entries) {
  const results = [];
  const seenIds = new Map();

  for (const entry of entries) {
    const res = validateMigrationEntry(entry.file, entry.content);
    const id = res.frontmatter?.id;
    if (typeof id === "string" && id.trim()) {
      if (seenIds.has(id)) {
        res.errors.push(`Duplicate migration id "${id}" (already defined in ${seenIds.get(id)}).`);
        res.valid = false;
      } else {
        seenIds.set(id, entry.file);
      }
    }
    results.push(res);
  }

  return {
    ok: results.every((r) => r.valid),
    checked: results.length,
    results,
  };
}

// ---------------------------------------------------------------------------
// Dependency current-ref resolvers (submodule, cargo-git, release-pin)
// ---------------------------------------------------------------------------

function runCmd(cmd, args, cwd) {
  const res = spawnSync(cmd, args, {
    cwd,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  return {
    status: res.status ?? 1,
    stdout: (res.stdout || "").trim(),
    stderr: (res.stderr || "").trim(),
    error: res.error || null,
  };
}

export function resolveSubmoduleRef(repoRoot, subPath) {
  if (!subPath) return null;
  const fullPath = isAbsolute(subPath) ? subPath : resolve(repoRoot, subPath);
  if (existsSync(fullPath)) {
    const head = runCmd("git", ["-C", fullPath, "rev-parse", "HEAD"], repoRoot);
    if (head.status === 0 && /^[0-9a-f]{7,40}$/i.test(head.stdout)) {
      return head.stdout;
    }
  }
  const staged = runCmd("git", ["-C", repoRoot, "ls-files", "--stage", "--", subPath], repoRoot);
  if (staged.status === 0 && staged.stdout) {
    const match = /^160000\s+([0-9a-f]{40})\s+/m.exec(staged.stdout);
    if (match) return match[1];
  }
  const tree = runCmd("git", ["-C", repoRoot, "ls-tree", "HEAD", "--", subPath], repoRoot);
  if (tree.status === 0 && tree.stdout) {
    const match = /^160000\s+commit\s+([0-9a-f]{40})\s+/m.exec(tree.stdout);
    if (match) return match[1];
  }
  return null;
}

export function isHexSha(s) {
  const trimmed = String(s || "").trim();
  return trimmed.length >= 7 && trimmed.length <= 40 && /^[0-9a-f]+$/i.test(trimmed);
}

export function refsMatch(a, b) {
  const left = String(a || "").trim();
  const right = String(b || "").trim();
  if (!left || !right) return false;
  if (left === right) return true;
  if (isHexSha(left) && isHexSha(right)) {
    const ll = left.toLowerCase();
    const rl = right.toLowerCase();
    return ll.startsWith(rl) || rl.startsWith(ll);
  }
  return false;
}

export function gitUrlMatchesRepo(url, targetRepo) {
  const target = String(targetRepo || "").trim().replace(/^\/+|\/+$/g, "").replace(/\.git$/i, "");
  if (!target) return true;
  let cleaned = String(url || "").trim().replace(/[?#].*$/, "").replace(/\/+$/, "").replace(/\.git$/i, "");
  let pathPart = cleaned;
  const schemeIdx = cleaned.indexOf("://");
  if (schemeIdx !== -1) {
    const rest = cleaned.slice(schemeIdx + 3);
    const slashIdx = rest.indexOf("/");
    pathPart = slashIdx === -1 ? "" : rest.slice(slashIdx + 1);
  } else {
    const colonIdx = cleaned.indexOf(":");
    if (colonIdx !== -1) {
      pathPart = cleaned.slice(colonIdx + 1);
    }
  }
  return pathPart.replace(/^\/+|\/+$/g, "").toLowerCase() === target.toLowerCase();
}

function parseCargoGitRefSpec(cargoTomlContent, repoSlug, packageName = "") {
  if (typeof cargoTomlContent !== "string" || !cargoTomlContent.trim()) return null;
  const lines = cargoTomlContent.replace(/\r\n/g, "\n").split("\n");

  // Strategy 1: inline table dependency line containing git = "...owner/repo..."
  for (const rawLine of lines) {
    const line = stripInlineComment(rawLine).trim();
    if (!line || !line.includes("git") || !line.includes("{")) continue;
    const gitMatch = /git\s*=\s*["']([^"']+)["']/.exec(line);
    if (!gitMatch) continue;
    if (!gitUrlMatchesRepo(gitMatch[1], repoSlug)) continue;
    if (packageName) {
      const keyMatch = /^([A-Za-z0-9_-]+)\s*=/.exec(line);
      const pkgMatch = /package\s*=\s*["']([^"']+)["']/.exec(line);
      const effectivePkg = pkgMatch ? pkgMatch[1] : keyMatch ? keyMatch[1] : "";
      if (effectivePkg && effectivePkg !== packageName) continue;
    }
    const rev = /rev\s*=\s*["']([^"']+)["']/.exec(line);
    if (rev) return { ref: rev[1], pinned: true };
    const tag = /tag\s*=\s*["']([^"']+)["']/.exec(line);
    if (tag) return { ref: tag[1], pinned: true };
    const branch = /branch\s*=\s*["']([^"']+)["']/.exec(line);
    if (branch) return { ref: branch[1], pinned: false };
    return { ref: null, pinned: false };
  }

  // Strategy 2: [dependencies.<crate>] or [workspace.dependencies.<crate>] table section
  let inDepSection = false;
  let sectionName = "";
  let sectionGit = "";
  let sectionPkg = "";
  let sectionRev = null;
  let sectionTag = null;
  let sectionBranch = null;

  const flushSection = () => {
    if (!inDepSection || !sectionGit) return null;
    if (!gitUrlMatchesRepo(sectionGit, repoSlug)) return null;
    if (packageName) {
      const effectivePkg = sectionPkg || sectionName;
      if (effectivePkg && effectivePkg !== packageName) return null;
    }
    if (sectionRev) return { ref: sectionRev, pinned: true };
    if (sectionTag) return { ref: sectionTag, pinned: true };
    if (sectionBranch) return { ref: sectionBranch, pinned: false };
    return { ref: null, pinned: false };
  };

  for (const rawLine of lines) {
    const line = stripInlineComment(rawLine).trim();
    if (!line) continue;
    const secMatch = /^\[([^\]]+)\]$/.exec(line);
    if (secMatch) {
      const hit = flushSection();
      if (hit) return hit;
      const header = secMatch[1].trim();
      inDepSection = header.includes("dependencies.");
      sectionName = inDepSection ? header.split(".").pop().trim() : "";
      sectionGit = "";
      sectionPkg = "";
      sectionRev = null;
      sectionTag = null;
      sectionBranch = null;
      continue;
    }
    if (!inDepSection) continue;
    const gitM = /^git\s*=\s*["']([^"']+)["']/.exec(line);
    if (gitM) sectionGit = gitM[1];
    const pkgM = /^package\s*=\s*["']([^"']+)["']/.exec(line);
    if (pkgM) sectionPkg = pkgM[1];
    const revM = /^rev\s*=\s*["']([^"']+)["']/.exec(line);
    if (revM) sectionRev = revM[1];
    const tagM = /^tag\s*=\s*["']([^"']+)["']/.exec(line);
    if (tagM) sectionTag = tagM[1];
    const branchM = /^branch\s*=\s*["']([^"']+)["']/.exec(line);
    if (branchM) sectionBranch = branchM[1];
  }

  return flushSection();
}

export function resolveCargoLockGitRef(cargoLockContent, repoSlug, packageName = "") {
  if (typeof cargoLockContent !== "string" || !cargoLockContent.trim()) return null;
  const blocks = cargoLockContent.replace(/\r\n/g, "\n").split(/^\[\[package\]\]\s*$/m);
  for (let i = 1; i < blocks.length; i++) {
    const block = blocks[i];
    const nameMatch = /^name\s*=\s*["']([^"']+)["']/m.exec(block);
    if (packageName && nameMatch && nameMatch[1] !== packageName) continue;
    const srcMatch = /^source\s*=\s*["']git\+([^"'#]+)#([0-9a-f]{7,40})["']/mi.exec(block);
    if (!srcMatch) continue;
    if (gitUrlMatchesRepo(srcMatch[1], repoSlug)) {
      return srcMatch[2];
    }
  }
  return null;
}

export function resolveCargoGitRef(cargoTomlContent, repoSlug, packageName = "") {
  const spec = parseCargoGitRefSpec(cargoTomlContent, repoSlug, packageName);
  return spec ? spec.ref : null;
}

export function resolveReleasePinRef(fileContent, pattern) {
  if (typeof fileContent !== "string" || !pattern) return null;
  const re = new RegExp(pattern, "m");
  const match = re.exec(fileContent);
  if (!match) return null;
  return (match[1] ?? match[0]).trim();
}

export function resolveCurrentRef(upstream, repoRoot, fixtureRefs = null) {
  if (fixtureRefs && Object.prototype.hasOwnProperty.call(fixtureRefs, upstream.name)) {
    return fixtureRefs[upstream.name];
  }
  if (fixtureRefs && Object.prototype.hasOwnProperty.call(fixtureRefs, upstream.repo)) {
    return fixtureRefs[upstream.repo];
  }

  if (upstream.kind === "submodule") {
    return resolveSubmoduleRef(repoRoot, upstream.path);
  }
  if (upstream.kind === "cargo-git") {
    const manifestRel = upstream.manifest_path || upstream.path || "Cargo.toml";
    const manifestAbs = isAbsolute(manifestRel) ? manifestRel : resolve(repoRoot, manifestRel);
    if (!existsSync(manifestAbs)) return null;
    const content = readFileSync(manifestAbs, "utf8");
    const spec = parseCargoGitRefSpec(content, upstream.repo, upstream.package || "");
    if (!spec) return null;
    if (spec.pinned && spec.ref) return spec.ref;
    // Fallback to nearest Cargo.lock (manifest dir, then repo root) when only branch/git is declared.
    const lockCandidates = [resolve(dirname(manifestAbs), "Cargo.lock"), resolve(repoRoot, "Cargo.lock")];
    for (const lockPath of lockCandidates) {
      if (!existsSync(lockPath)) continue;
      const lockRef = resolveCargoLockGitRef(
        readFileSync(lockPath, "utf8"),
        upstream.repo,
        upstream.package || ""
      );
      if (lockRef) return lockRef;
    }
    return spec.ref;
  }
  if (upstream.kind === "release-pin") {
    const targetRel = upstream.file || upstream.path || upstream.manifest_path;
    if (!targetRel || !upstream.pattern) return null;
    const targetAbs = isAbsolute(targetRel) ? targetRel : resolve(repoRoot, targetRel);
    if (!existsSync(targetAbs)) return null;
    const content = readFileSync(targetAbs, "utf8");
    return resolveReleasePinRef(content, upstream.pattern);
  }
  return null;
}

// ---------------------------------------------------------------------------
// Deterministic (old_ref, new_ref] extraction (local git & remote Compare API)
// ---------------------------------------------------------------------------

function normalizeDocPath(p) {
  return String(p || "").replace(/\\/g, "/").replace(/^\.\//, "");
}

function isMigrationDocPath(filePath, docDir = DEFAULT_DOC_DIR) {
  const norm = normalizeDocPath(filePath);
  const prefix = normalizeDocPath(docDir).replace(/\/+$/, "") + "/";
  if (!norm.startsWith(prefix)) return false;
  const name = basename(norm);
  if (!name.endsWith(".md") || IGNORED_DOC_FILENAMES.has(name)) return false;
  return true;
}

export function extractSubmoduleDiff({
  repoRoot,
  subPath,
  oldRef,
  newRef,
  docDir = DEFAULT_DOC_DIR,
}) {
  if (!oldRef || !newRef || refsMatch(oldRef, newRef)) return [];
  const fullPath = isAbsolute(subPath) ? subPath : resolve(repoRoot, subPath);
  if (!existsSync(fullPath)) {
    throw new Error(`Submodule path not found: ${fullPath}`);
  }
  const diffRes = runCmd(
    "git",
    ["-C", fullPath, "-c", "core.quotepath=false", "diff", "--name-status", "--diff-filter=AM", `${oldRef}..${newRef}`, "--", docDir],
    repoRoot
  );
  if (diffRes.status !== 0) {
    throw new Error(`git diff failed in ${subPath} (${oldRef}..${newRef}): ${diffRes.stderr}`);
  }
  if (!diffRes.stdout) return [];

  const entries = [];
  for (const line of diffRes.stdout.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const parts = trimmed.split(/\t+/);
    const status = parts[0];
    const relFile = normalizeDocPath(parts[parts.length - 1]);
    if (!isMigrationDocPath(relFile, docDir)) continue;

    const showRes = runCmd("git", ["-C", fullPath, "show", `${newRef}:${relFile}`], repoRoot);
    if (showRes.status !== 0) {
      throw new Error(`git show ${newRef}:${relFile} failed: ${showRes.stderr}`);
    }
    const parsed = parseFrontmatter(showRes.stdout);
    entries.push({
      path: relFile,
      status: status.startsWith("A") ? "added" : "modified",
      frontmatter: parsed.data,
      hasFrontmatter: parsed.hasFrontmatter,
      body: parsed.body,
      raw: showRes.stdout,
    });
  }
  entries.sort((a, b) => a.path.localeCompare(b.path));
  return entries;
}

export function extractRemoteCompareDiff({
  repo,
  oldRef,
  newRef,
  docDir = DEFAULT_DOC_DIR,
  ghRunner = null,
}) {
  if (!oldRef || !newRef || refsMatch(oldRef, newRef)) return [];
  const execGh =
    ghRunner ||
    ((args) => {
      const res = runCmd("gh", args, process.cwd());
      if (res.status !== 0) {
        throw new Error(`gh ${args.join(" ")} failed: ${res.stderr}`);
      }
      return res.stdout;
    });

  const compareEndpoint = `repos/${repo}/compare/${encodeURIComponent(oldRef)}...${encodeURIComponent(newRef)}`;
  const rawCompare = execGh(["api", compareEndpoint]);
  const compare = typeof rawCompare === "string" ? JSON.parse(rawCompare) : rawCompare;
  const files = Array.isArray(compare?.files) ? compare.files : [];

  const matched = files.filter(
    (f) =>
      (f.status === "added" || f.status === "modified") &&
      isMigrationDocPath(f.filename, docDir)
  );

  const entries = [];
  for (const file of matched) {
    const relFile = normalizeDocPath(file.filename);
    const contentEndpoint = `repos/${repo}/contents/${relFile}?ref=${encodeURIComponent(newRef)}`;
    const rawContentResp = execGh(["api", contentEndpoint]);
    const contentObj =
      typeof rawContentResp === "string" ? JSON.parse(rawContentResp) : rawContentResp;
    const decoded =
      contentObj?.encoding === "base64" && typeof contentObj.content === "string"
        ? Buffer.from(contentObj.content.replace(/\n/g, ""), "base64").toString("utf8")
        : typeof contentObj?.content === "string"
          ? contentObj.content
          : "";
    const parsed = parseFrontmatter(decoded);
    entries.push({
      path: relFile,
      status: file.status,
      frontmatter: parsed.data,
      hasFrontmatter: parsed.hasFrontmatter,
      body: parsed.body,
      raw: decoded,
    });
  }

  entries.sort((a, b) => a.path.localeCompare(b.path));
  return entries;
}

export function extractMigrationDiff({
  upstream,
  repoRoot,
  oldRef,
  newRef,
  fixtures = null,
  ghRunner = null,
}) {
  if (!oldRef || !newRef || refsMatch(oldRef, newRef)) return [];

  if (fixtures?.diffs) {
    const keyExact = `${upstream.repo}:${oldRef}..${newRef}`;
    const keyByName = `${upstream.name}:${oldRef}..${newRef}`;
    const rawList = fixtures.diffs[keyExact] || fixtures.diffs[keyByName] || fixtures.diffs[upstream.name] || [];
    return rawList
      .filter((item) => isMigrationDocPath(item.path, upstream.doc_dir || DEFAULT_DOC_DIR))
      .map((item) => {
        const raw = item.raw ?? item.content ?? "";
        const parsed = parseFrontmatter(raw);
        return {
          path: normalizeDocPath(item.path),
          status: item.status || "added",
          frontmatter: parsed.data,
          hasFrontmatter: parsed.hasFrontmatter,
          body: parsed.body,
          raw,
        };
      })
      .sort((a, b) => a.path.localeCompare(b.path));
  }

  if (upstream.kind === "submodule") {
    return extractSubmoduleDiff({
      repoRoot,
      subPath: upstream.path,
      oldRef,
      newRef,
      docDir: upstream.doc_dir || DEFAULT_DOC_DIR,
    });
  }

  return extractRemoteCompareDiff({
    repo: upstream.repo,
    oldRef,
    newRef,
    docDir: upstream.doc_dir || DEFAULT_DOC_DIR,
    ghRunner,
  });
}

// ---------------------------------------------------------------------------
// Pending computation & formatting
// ---------------------------------------------------------------------------

export function computePendingMigrations({
  config,
  repoRoot,
  upstreamFilter = null,
  fixtures = null,
  ghRunner = null,
}) {
  const results = [];
  const upstreams = (config?.upstreams || []).filter((u) => {
    if (!upstreamFilter) return true;
    return u.name === upstreamFilter || u.repo === upstreamFilter;
  });

  for (const upstream of upstreams) {
    const currentRef = resolveCurrentRef(upstream, repoRoot, fixtures?.current_refs || null);
    const lastRef = upstream.last_migrated_ref || "";
    const appliedSet = new Set(upstream.applied_ids || []);
    const dismissedSet = new Set(upstream.dismissed_ids || []);
    const overlappingIds = findOverlappingIds(upstream.applied_ids, upstream.dismissed_ids);
    const uninitialized = Boolean(currentRef && !lastRef);
    const drifted = Boolean(currentRef && (!lastRef || !refsMatch(currentRef, lastRef)));

    let extracted = [];
    let error = null;
    if (drifted && lastRef) {
      try {
        extracted = extractMigrationDiff({
          upstream,
          repoRoot,
          oldRef: lastRef,
          newRef: currentRef,
          fixtures,
          ghRunner,
        });
      } catch (err) {
        error = err.message;
      }
    }

    const pending = [];
    const skipped = [];
    for (const item of extracted) {
      const id = item.frontmatter?.id || basename(item.path, ".md");
      if (appliedSet.has(id) && dismissedSet.has(id)) {
        skipped.push({ id, path: item.path, reason: "conflict-applied-and-dismissed" });
      } else if (appliedSet.has(id)) {
        skipped.push({ id, path: item.path, reason: "already-applied" });
      } else if (dismissedSet.has(id)) {
        skipped.push({ id, path: item.path, reason: "dismissed" });
      } else {
        pending.push({
          id,
          path: item.path,
          status: item.status,
          kind: item.frontmatter?.kind || "unknown",
          scope: item.frontmatter?.scope || item.frontmatter?.crates || [],
          adrs: item.frontmatter?.adrs || [],
          summary: item.frontmatter?.summary || "",
          verification: item.frontmatter?.verification || "",
        });
      }
    }

    results.push({
      name: upstream.name,
      repo: upstream.repo,
      kind: upstream.kind,
      last_migrated_ref: lastRef,
      current_ref: currentRef,
      watermark_drifted: drifted,
      uninitialized,
      overlapping_ids: overlappingIds,
      pending_count: pending.length,
      pending,
      skipped,
      error,
    });
  }

  return {
    total_upstreams: results.length,
    drifted_upstreams: results.filter((r) => r.watermark_drifted).length,
    overlapping_upstreams: results.filter((r) => r.overlapping_ids.length > 0).length,
    total_pending: results.reduce((sum, r) => sum + r.pending_count, 0),
    upstreams: results,
  };
}

export function formatPendingMarkdown(report) {
  const lines = [];
  lines.push("# Migration Ledger Status");
  lines.push("");
  const conflictSummary =
    report.overlapping_upstreams > 0
      ? ` | Ledger conflicts: ${report.overlapping_upstreams}`
      : "";
  lines.push(
    `- Registered upstreams: ${report.total_upstreams} | Drifted watermarks: ${report.drifted_upstreams} | Pending migrations: ${report.total_pending}${conflictSummary}`
  );
  lines.push("");

  if (report.upstreams.length === 0) {
    lines.push("No upstreams registered.");
    return lines.join("\n") + "\n";
  }

  lines.push("| Upstream | Repo | Kind | Last Migrated | Current Ref | Status | Pending |");
  lines.push("| :--- | :--- | :--- | :--- | :--- | :--- | :--- |");
  for (const u of report.upstreams) {
    const status = u.error
      ? `ERROR: ${u.error}`
      : u.overlapping_ids && u.overlapping_ids.length > 0
        ? `CONFLICT: ${u.overlapping_ids.join(", ")}`
        : !u.current_ref
          ? "UNRESOLVED"
          : !u.last_migrated_ref
            ? "UNINITIALIZED"
            : u.watermark_drifted
              ? "DRIFTED"
              : "SYNCED";
    lines.push(
      `| ${u.name} | ${u.repo} | ${u.kind} | \`${u.last_migrated_ref || "-"}\` | \`${u.current_ref || "-"}\` | ${status} | ${u.pending_count} |`
    );
  }

  for (const u of report.upstreams) {
    if (u.overlapping_ids && u.overlapping_ids.length > 0) {
      lines.push("");
      lines.push(
        `## Ledger Conflicts for ${u.name} (overlapping \`applied_ids\` & \`dismissed_ids\`)`
      );
      lines.push("");
      for (const id of u.overlapping_ids) {
        lines.push(`- \`${id}\` must appear in only one of \`applied_ids\` or \`dismissed_ids\`.`);
      }
    }
    if (u.pending.length === 0) continue;
    lines.push("");
    lines.push(`## Pending Entries for ${u.name} (\`${u.last_migrated_ref}..${u.current_ref}\`)`);
    lines.push("");
    for (const item of u.pending) {
      lines.push(`- **[${item.kind}] \`${item.id}\`** (\`${item.path}\`): ${item.summary}`);
    }
  }

  return lines.join("\n") + "\n";
}

// ---------------------------------------------------------------------------
// CLI parsing & execution
// ---------------------------------------------------------------------------

export function parseCliArgs(argv) {
  const args = {
    command: "",
    config: DEFAULT_CONFIG_PATH,
    repoRoot: process.cwd(),
    upstream: "",
    repo: "",
    kind: "",
    path: "",
    docDir: DEFAULT_DOC_DIR,
    from: "",
    to: "",
    ref: "",
    apply: [],
    dismiss: [],
    dir: "",
    files: [],
    fixtures: "",
    format: "markdown",
    failOnPending: false,
    help: false,
  };

  const rest = [];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "-h" || a === "--help") {
      args.help = true;
    } else if (a === "--json") {
      args.format = "json";
    } else if (a === "--markdown") {
      args.format = "markdown";
    } else if (a === "--fail-on-pending") {
      args.failOnPending = true;
    } else if (a === "--config" && argv[i + 1]) {
      args.config = argv[++i];
    } else if (a === "--repo-root" && argv[i + 1]) {
      args.repoRoot = resolve(argv[++i]);
    } else if (a === "--upstream" && argv[i + 1]) {
      args.upstream = argv[++i];
    } else if (a === "--repo" && argv[i + 1]) {
      args.repo = argv[++i];
    } else if (a === "--kind" && argv[i + 1]) {
      args.kind = argv[++i];
    } else if (a === "--path" && argv[i + 1]) {
      args.path = argv[++i];
    } else if (a === "--doc-dir" && argv[i + 1]) {
      args.docDir = argv[++i];
    } else if (a === "--from" && argv[i + 1]) {
      args.from = argv[++i];
    } else if (a === "--to" && argv[i + 1]) {
      args.to = argv[++i];
    } else if (a === "--ref" && argv[i + 1]) {
      args.ref = argv[++i];
    } else if (a === "--apply" && argv[i + 1]) {
      args.apply.push(
        ...argv[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (a === "--dismiss" && argv[i + 1]) {
      args.dismiss.push(
        ...argv[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (a === "--dir" && argv[i + 1]) {
      args.dir = argv[++i];
    } else if (a === "--fixtures" && argv[i + 1]) {
      args.fixtures = argv[++i];
    } else if (!a.startsWith("-")) {
      rest.push(a);
    }
  }

  if (rest.length > 0) {
    args.command = rest[0];
    args.files = rest.slice(1);
  }

  return args;
}

function printHelp() {
  process.stdout.write(`Usage: node migration-ledger.mjs <command> [options]

Commands:
  pending       Compare current refs against .pengj-templates/migrations.toml and list pending entries
  diff          Extract docs/migrations/*.md added or modified in (old_ref, new_ref]
  mark-applied  Atomically advance last_migrated_ref and record applied/dismissed IDs
  lint          Validate migration markdown files and YAML frontmatter contract

Common Options:
  --config <path>         Path to migrations.toml (default: ${DEFAULT_CONFIG_PATH})
  --repo-root <dir>       Repository root directory (default: cwd)
  --upstream <name>       Filter or target upstream name or owner/repo
  --fixtures <json>       Load offline fixture data for deterministic testing
  --json                  Output JSON
  --markdown              Output Markdown (default)
  -h, --help              Show this help message

Command-Specific Options:
  pending:      --fail-on-pending
  diff:         --from <ref> --to <ref> [--repo <owner/repo> --kind <kind> --path <dir> --doc-dir <dir>]
  mark-applied: --upstream <name> [--ref <new_ref>] [--apply <id1,id2>] [--dismiss <id1,id2>]
  lint:         [--dir <docs/migrations>] [file1.md file2.md ...]
`);
}

function loadConfig(repoRoot, configPath) {
  const abs = isAbsolute(configPath) ? configPath : resolve(repoRoot, configPath);
  if (!existsSync(abs)) {
    throw new Error(`Config file not found: ${abs}`);
  }
  const raw = readFileSync(abs, "utf8");
  return { abs, raw, parsed: parseMigrationsToml(raw) };
}

function loadFixtures(fixturesPath) {
  if (!fixturesPath) return null;
  return JSON.parse(readFileSync(resolve(fixturesPath), "utf8"));
}

function collectLintFiles(args) {
  const paths = [];
  if (args.files.length > 0) {
    for (const f of args.files) {
      paths.push(isAbsolute(f) ? f : resolve(args.repoRoot, f));
    }
  } else {
    const dir = isAbsolute(args.dir || DEFAULT_DOC_DIR)
      ? args.dir || DEFAULT_DOC_DIR
      : resolve(args.repoRoot, args.dir || DEFAULT_DOC_DIR);
    if (!existsSync(dir) || !statSync(dir).isDirectory()) {
      throw new Error(`Migration directory not found: ${dir}`);
    }
    for (const name of readdirSync(dir).sort()) {
      if (!name.endsWith(".md") || IGNORED_DOC_FILENAMES.has(name)) continue;
      paths.push(join(dir, name));
    }
  }
  return paths.map((p) => ({ file: p, content: readFileSync(p, "utf8") }));
}

export async function main(argv = process.argv.slice(2)) {
  const args = parseCliArgs(argv);
  if (args.help || !args.command) {
    printHelp();
    if (!args.help && !args.command) process.exitCode = 1;
    return;
  }

  const fixtures = loadFixtures(args.fixtures);

  if (args.command === "pending") {
    const { parsed } = loadConfig(args.repoRoot, args.config);
    const report = computePendingMigrations({
      config: parsed,
      repoRoot: args.repoRoot,
      upstreamFilter: args.upstream || null,
      fixtures,
    });
    if (args.format === "json") {
      console.log(JSON.stringify(report, null, 2));
    } else {
      process.stdout.write(formatPendingMarkdown(report));
    }
    if (report.overlapping_upstreams > 0) {
      for (const u of report.upstreams) {
        if (u.overlapping_ids && u.overlapping_ids.length > 0) {
          console.error(
            `[migration-ledger] Conflict in "${u.name}": ID(s) present in both applied_ids and dismissed_ids: ${u.overlapping_ids.join(", ")}`
          );
        }
      }
      process.exitCode = 1;
    } else if (args.failOnPending && (report.total_pending > 0 || report.drifted_upstreams > 0)) {
      process.exitCode = 2;
    }
    return;
  }

  if (args.command === "diff") {
    let upstreamObj = null;
    if (args.upstream && existsSync(isAbsolute(args.config) ? args.config : resolve(args.repoRoot, args.config))) {
      const { parsed } = loadConfig(args.repoRoot, args.config);
      upstreamObj = parsed.upstreams.find(
        (u) => u.name === args.upstream || u.repo === args.upstream
      );
    }
    if (!upstreamObj) {
      upstreamObj = {
        name: args.upstream || args.repo || "upstream",
        repo: args.repo || args.upstream,
        kind: args.kind || (args.path ? "submodule" : "cargo-git"),
        path: args.path,
        doc_dir: args.docDir || DEFAULT_DOC_DIR,
        last_migrated_ref: args.from,
      };
    }
    const oldRef = args.from || upstreamObj.last_migrated_ref;
    const newRef = args.to || resolveCurrentRef(upstreamObj, args.repoRoot, fixtures?.current_refs || null);
    if (!oldRef || !newRef) {
      throw new Error("diff requires --from and --to (or resolvable config watermark and current ref).");
    }
    const entries = extractMigrationDiff({
      upstream: upstreamObj,
      repoRoot: args.repoRoot,
      oldRef,
      newRef,
      fixtures,
    });
    if (args.format === "json") {
      console.log(
        JSON.stringify(
          {
            upstream: upstreamObj.name,
            repo: upstreamObj.repo,
            kind: upstreamObj.kind,
            from: oldRef,
            to: newRef,
            entries,
          },
          null,
          2
        )
      );
    } else {
      const lines = [`# Migration Diff (${oldRef}..${newRef})`, ""];
      if (entries.length === 0) {
        lines.push("No added or modified migration entries.");
      } else {
        for (const e of entries) {
          lines.push(
            `- [${e.frontmatter?.kind || "unknown"}] \`${e.frontmatter?.id || basename(e.path, ".md")}\` (${e.path}): ${e.frontmatter?.summary || ""}`
          );
        }
      }
      process.stdout.write(lines.join("\n") + "\n");
    }
    return;
  }

  if (args.command === "mark-applied") {
    if (!args.upstream) {
      throw new Error("mark-applied requires --upstream <name>.");
    }
    const { abs, raw, parsed } = loadConfig(args.repoRoot, args.config);
    const upstreamObj = parsed.upstreams.find(
      (u) => u.name === args.upstream || u.repo === args.upstream
    );
    if (!upstreamObj) {
      throw new Error(`Upstream "${args.upstream}" not found in ${abs}.`);
    }
    const targetRef =
      args.ref || resolveCurrentRef(upstreamObj, args.repoRoot, fixtures?.current_refs || null);
    if (!targetRef) {
      throw new Error("mark-applied requires --ref <new_ref> when current ref cannot be auto-resolved.");
    }
    const updated = updateMigrationsToml(raw, args.upstream, {
      lastMigratedRef: targetRef,
      applyIds: args.apply,
      dismissIds: args.dismiss,
    });
    writeFileAtomic(abs, updated);
    const result = {
      config: abs,
      upstream: upstreamObj.name,
      last_migrated_ref: targetRef,
      applied_added: args.apply,
      dismissed_added: args.dismiss,
    };
    if (args.format === "json") {
      console.log(JSON.stringify(result, null, 2));
    } else {
      console.log(`Updated ${upstreamObj.name} watermark to ${targetRef} in ${abs}`);
    }
    return;
  }

  if (args.command === "lint") {
    const entries = collectLintFiles(args);
    const report = lintMigrationEntries(entries);
    if (args.format === "json") {
      console.log(JSON.stringify(report, null, 2));
    } else {
      for (const r of report.results) {
        if (r.valid) {
          console.log(`OK   ${r.file}`);
        } else {
          console.log(`FAIL ${r.file}`);
          for (const err of r.errors) {
            console.log(`  - ${err}`);
          }
        }
      }
      console.log(`Checked ${report.checked} migration file(s): ${report.ok ? "PASS" : "FAIL"}`);
    }
    if (!report.ok) process.exitCode = 1;
    return;
  }

  throw new Error(`Unknown command "${args.command}". Run with --help for usage.`);
}

function isDirectEntry() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(resolve(process.argv[1]));
  } catch {
    return false;
  }
}

if (isDirectEntry()) {
  main().catch((err) => {
    console.error(`[migration-ledger] ${err.message}`);
    process.exitCode = 1;
  });
}
