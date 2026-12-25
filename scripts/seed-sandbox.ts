#!/usr/bin/env bun
import { $ } from "bun";
import { mkdir, rm } from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";

const SANDBOX_DIR = "/tmp/lore-sandbox";
const DB_PATH = path.join(SANDBOX_DIR, "lore.db");
const CONFIG_PATH = path.join(SANDBOX_DIR, "config.toml");
const REPOS_DIR = path.join(SANDBOX_DIR, "repos");
const BARE_DIR = path.join(SANDBOX_DIR, "bare");
const PUSH_WORKTREE_DIR = path.join(SANDBOX_DIR, "push-worktree");

const PROTOCOL_VERSION = 1;
const MAX_CODE_REF_LINES = 60;
const PERSONAS = ["alice", "bob", "matti", "sara"] as const;
type Persona = (typeof PERSONAS)[number];

const DEEP_COMMENT_NEEDLE = "KINETIC_WAL_SENTINEL_742";
const OFFLINE_SNIPPET_NEEDLE = "ZEPHYR_SNIPPET_NEEDLE_909";

type ItemKind = "issue" | "discussion";
type ItemStatus = "open" | "closed";

interface CodeRefInputResolved {
  state: "resolved";
  ref_key: string;
  commit_sha: string;
  path: string;
  start_line: number;
  end_line: number;
  highlight_line: number | null;
  content: string;
}

interface CommitLink {
  id: number;
  item_id: number;
  repo: string;
  commit_sha: string;
  author: string;
  summary: string;
  action: "refs" | "fixes";
  created_at: string;
}

interface ItemDto {
  id: number;
  repo: string;
  kind: ItemKind;
  status: ItemStatus;
  pinned: boolean;
  title: string;
  body: string;
  author: string;
  branch: string | null;
  commit_sha: string | null;
  created_at: string;
  updated_at: string;
}

interface ItemSummaryDto {
  id: number;
  repo: string;
  kind: ItemKind;
  status: ItemStatus;
  pinned: boolean;
  title: string;
  author: string;
  branch: string | null;
  commit_sha: string | null;
  tags: string[];
  comment_count: number;
  created_at: string;
  updated_at: string;
}

interface ThreadDetailDto {
  item: ItemDto;
  tags: string[];
  code_refs: Array<Record<string, unknown>>;
  comments: Array<Record<string, unknown>>;
  commit_links: CommitLink[];
}

interface ResponseEnvelope {
  req_id: number;
  type: string;
  server_version?: number;
  user?: string;
  repos?: string[];
  items?: ItemSummaryDto[];
  detail?: ThreadDetailDto;
  comment?: Record<string, unknown>;
  code?: string;
  message?: string;
}

interface GitHubLabel {
  name?: string;
}

interface GitHubUser {
  login?: string;
}

interface GitHubIssue {
  number: number;
  title: string;
  body: string | null;
  state: "open" | "closed";
  labels: GitHubLabel[];
  user: GitHubUser | null;
  comments: number;
  comments_url: string;
  pull_request?: unknown;
}

interface GitHubComment {
  body: string | null;
  user: GitHubUser | null;
}

interface PrimaryRepoInspection {
  branch: string;
  fullSha: string;
  shortSha: string;
  rsSingleRef: CodeRefInputResolved;
  tomlRangeRef: CodeRefInputResolved;
  mdRangeRef: CodeRefInputResolved;
  longLineRef: CodeRefInputResolved;
  staleRef: CodeRefInputResolved;
  snippetSearchToken: string;
  deepBodyRef: CodeRefInputResolved;
  deepCommentRef: CodeRefInputResolved;
}

interface NotableIds {
  deepId: number;
  refsId: number;
  unicodeId: number;
  hookClosedId: number;
  emptyBodyId: number;
  githubOrSyntheticCount: number;
  secondaryCount: number;
  totalCount: number;
}

class LoredClient {
  private readonly proc: ReturnType<typeof Bun.spawn<"pipe", "pipe", "pipe">>;
  private readonly reader: ReadableStreamDefaultReader<Uint8Array>;
  private readonly decoder = new TextDecoder();
  private buffer = "";
  private stderrOutput = "";
  private readonly stderrDone: Promise<void>;
  private nextReqId = 1;
  private closed = false;

  constructor(
    private readonly loredBin: string,
    private readonly dbPath: string,
    readonly user: string,
  ) {
    this.proc = Bun.spawn([loredBin, "--db", dbPath, "--user", user], {
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
    });
    this.reader = this.proc.stdout.getReader();
    this.stderrDone = this.drainStderr();
  }

  private async drainStderr(): Promise<void> {
    const errReader = this.proc.stderr.getReader();
    const errDecoder = new TextDecoder();
    try {
      while (true) {
        const { done, value } = await errReader.read();
        if (done) break;
        this.stderrOutput += errDecoder.decode(value, { stream: true });
      }
      this.stderrOutput += errDecoder.decode();
    } finally {
      errReader.releaseLock();
    }
  }

  private async readLine(): Promise<string> {
    while (true) {
      const nlIndex = this.buffer.indexOf("\n");
      if (nlIndex !== -1) {
        const line = this.buffer.slice(0, nlIndex).replace(/\r$/, "");
        this.buffer = this.buffer.slice(nlIndex + 1);
        return line;
      }
      const { done, value } = await this.reader.read();
      if (done) {
        await this.stderrDone;
        throw new Error(
          `lored (${this.user}) closed stdout unexpectedly. stderr: ${this.stderrOutput.trim()}`,
        );
      }
      this.buffer += this.decoder.decode(value, { stream: true });
    }
  }

  async request(payload: Record<string, unknown>): Promise<ResponseEnvelope> {
    if (this.closed) {
      throw new Error(`LoredClient (${this.user}) is already closed`);
    }
    const reqId = this.nextReqId++;
    const wireLine = `${JSON.stringify({ req_id: reqId, ...payload })}\n`;
    this.proc.stdin.write(wireLine);
    await this.proc.stdin.flush();

    const raw = await this.readLine();
    const resp = JSON.parse(raw) as ResponseEnvelope;
    if (resp.req_id !== reqId) {
      throw new Error(
        `lored (${this.user}) req_id mismatch: expected ${reqId}, got ${resp.req_id}`,
      );
    }
    if (resp.type === "error") {
      throw new Error(
        `lored (${this.user}) error [${resp.code ?? "unknown"}]: ${resp.message ?? ""}`,
      );
    }
    return resp;
  }

  async connect(): Promise<void> {
    const resp = await this.request({
      type: "hello",
      protocol_version: PROTOCOL_VERSION,
    });
    if (resp.type !== "hello_ok") {
      throw new Error(
        `lored (${this.user}) expected hello_ok, got ${resp.type}`,
      );
    }
  }

  async listRepos(): Promise<string[]> {
    const resp = await this.request({ type: "list_repos" });
    return resp.repos ?? [];
  }

  async listItems(filter: Record<string, unknown> = {}): Promise<ItemSummaryDto[]> {
    const resp = await this.request({ type: "list_items", filter });
    return resp.items ?? [];
  }

  async getItem(id: number): Promise<ThreadDetailDto> {
    const resp = await this.request({ type: "get_item", id });
    if (!resp.detail) throw new Error(`missing detail for item #${id}`);
    return resp.detail;
  }

  async createItem(params: {
    repo: string;
    kind: ItemKind;
    title: string;
    body: string;
    branch?: string | null;
    commit_sha?: string | null;
    tags?: string[];
    code_refs?: CodeRefInputResolved[];
  }): Promise<ThreadDetailDto> {
    const resp = await this.request({
      type: "create_item",
      repo: params.repo,
      kind: params.kind,
      title: params.title,
      body: params.body,
      branch: params.branch ?? null,
      commit_sha: params.commit_sha ?? null,
      tags: params.tags ?? [],
      code_refs: params.code_refs ?? [],
    });
    if (!resp.detail) throw new Error("create_item response missing detail");
    return resp.detail;
  }

  async addComment(params: {
    item_id: number;
    body: string;
    code_refs?: CodeRefInputResolved[];
  }): Promise<void> {
    await this.request({
      type: "add_comment",
      item_id: params.item_id,
      body: params.body,
      code_refs: params.code_refs ?? [],
    });
  }

  async setItemPinned(id: number, pinned: boolean): Promise<ThreadDetailDto> {
    const resp = await this.request({ type: "set_item_pinned", id, pinned });
    if (!resp.detail) throw new Error("set_item_pinned response missing detail");
    return resp.detail;
  }

  async setItemStatus(id: number, status: ItemStatus): Promise<ThreadDetailDto> {
    const resp = await this.request({ type: "set_item_status", id, status });
    if (!resp.detail) throw new Error("set_item_status response missing detail");
    return resp.detail;
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    await this.proc.stdin.end();
    this.reader.releaseLock();
    const code = await this.proc.exited;
    await this.stderrDone;
    if (code !== 0) {
      throw new Error(
        `lored (${this.user}) exited with code ${code}. stderr: ${this.stderrOutput.trim()}`,
      );
    }
  }
}

function printUsage(): void {
  console.log(`Usage: bun scripts/seed-sandbox.ts [options]

Standalone visual stress-test sandbox for lore / lored.
All cloned repos, bare repos, and SQLite state live strictly under /tmp/lore-sandbox.

Options:
  --reset                  Wipe /tmp/lore-sandbox completely before rebuilding
  --offline                Skip network calls; generate local synthetic repos & issues
  --no-launch              Seed and verify, print cheat sheet + launch command, and exit
  --skip-build             Skip 'cargo build' when binaries already exist
  --release                Build and run release binaries (cargo build --workspace --release)
  --primary-repo <slug>    GitHub owner/repo for primary repo (default: BurntSushi/ripgrep)
  --secondary-repo <slug>  GitHub owner/repo for secondary repo (default: ratatui/ratatui)
  --user <name>            Persona used when launching lore (default: alice)
  -h, --help               Show this help message and exit`);
}

function repoNameFromSlug(slug: string): string {
  const trimmed = slug.trim().replace(/\/+$/, "");
  const parts = trimmed.split("/");
  const last = parts[parts.length - 1] ?? trimmed;
  return last.replace(/\.git$/, "");
}

function sanitizeTag(raw: string): string | null {
  const cleaned = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9-_]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 64)
    .replace(/-+$/g, "");
  return cleaned.length > 0 ? cleaned : null;
}

function sanitizeTags(rawTags: string[]): string[] {
  const out: string[] = [];
  for (const raw of rawTags) {
    const tag = sanitizeTag(raw);
    if (tag && !out.includes(tag)) {
      out.push(tag);
    }
  }
  return out;
}

function splitLinesNormalized(text: string): string[] {
  const normalized = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  if (normalized.length === 0) return [];
  const lines = normalized.split("\n");
  if (lines[lines.length - 1] === "") {
    lines.pop();
  }
  return lines;
}

function isLikelyText(content: string): boolean {
  if (content.includes("\0")) return false;
  if (content.includes("\uFFFD")) return false;
  return content.length > 0;
}

function shellSingleQuote(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

async function gitLines(repoDir: string, args: string[]): Promise<string[]> {
  const out = await $`git -C ${repoDir} ${args}`.quiet().text();
  return splitLinesNormalized(out);
}

async function gitText(repoDir: string, args: string[]): Promise<string> {
  return (await $`git -C ${repoDir} ${args}`.quiet().text()).trim();
}

async function gitCommit(
  repoDir: string,
  authorName: string,
  authorEmail: string,
  message: string,
): Promise<void> {
  await $`git -C ${repoDir} -c user.name=${authorName} -c user.email=${authorEmail} -c commit.gpgsign=false commit -m ${message}`.quiet();
}

async function resolveCodeRef(
  repoDir: string,
  opts: {
    commitSpec?: string;
    path: string;
    range:
      | { kind: "single_line"; line: number }
      | { kind: "range"; start_line: number; end_line: number };
  },
): Promise<CodeRefInputResolved> {
  const spec = opts.commitSpec ?? "HEAD";
  const fullSha = await gitText(repoDir, ["rev-parse", "--verify", `${spec}^{commit}`]);
  const raw = await $`git -C ${repoDir} show ${`${fullSha}:${opts.path}`}`.quiet().text();
  const lines = splitLinesNormalized(raw);
  if (lines.length === 0) {
    throw new Error(`cannot resolve @ref for empty file: ${opts.path}`);
  }

  let startLine: number;
  let endLine: number;
  let highlightLine: number | null;
  let refKey: string;

  if (opts.range.kind === "single_line") {
    const line = Math.max(1, Math.min(lines.length, opts.range.line));
    startLine = Math.max(1, line - 3);
    endLine = Math.min(lines.length, line + 3);
    highlightLine = line;
    refKey = opts.commitSpec
      ? `${opts.commitSpec}:${opts.path}:${line}`
      : `${opts.path}:${line}`;
  } else {
    startLine = Math.max(1, Math.min(lines.length, opts.range.start_line));
    endLine = Math.max(startLine, Math.min(lines.length, opts.range.end_line));
    if (endLine - startLine + 1 > MAX_CODE_REF_LINES) {
      endLine = startLine + MAX_CODE_REF_LINES - 1;
    }
    highlightLine = null;
    refKey = opts.commitSpec
      ? `${opts.commitSpec}:${opts.path}:${startLine}-${endLine}`
      : `${opts.path}:${startLine}-${endLine}`;
  }

  const content = lines.slice(startLine - 1, endLine).join("\n");
  return {
    state: "resolved",
    ref_key: refKey,
    commit_sha: fullSha,
    path: opts.path,
    start_line: startLine,
    end_line: endLine,
    highlight_line: highlightLine,
    content,
  };
}

async function createOfflineRepos(): Promise<{
  primaryRepoName: string;
  primaryRepoDir: string;
  secondaryRepoName: string;
  secondaryRepoDir: string;
}> {
  const primaryRepoName = "sandbox-core";
  const secondaryRepoName = "sandbox-ui";
  const primaryRepoDir = path.join(REPOS_DIR, primaryRepoName);
  const secondaryRepoDir = path.join(REPOS_DIR, secondaryRepoName);

  await rm(primaryRepoDir, { recursive: true, force: true });
  await rm(secondaryRepoDir, { recursive: true, force: true });
  await mkdir(path.join(primaryRepoDir, "src"), { recursive: true });
  await mkdir(path.join(secondaryRepoDir, "src"), { recursive: true });

  // --- sandbox-core (3 commits so HEAD~2 yields a deterministic stale @ref) ---
  await $`git -C ${primaryRepoDir} init -b main`.quiet();

  await Bun.write(
    path.join(primaryRepoDir, "Cargo.toml"),
    `[package]
name = "sandbox-core"
version = "0.4.2"
edition = "2024"
description = "Synthetic storage engine fixture for lore visual stress tests"

[features]
default = ["wal", "metrics"]
wal = []
metrics = []

[dependencies]
serde = { version = "1", features = ["derive"] }
thiserror = "2"
`,
  );

  await Bun.write(
    path.join(primaryRepoDir, "README.md"),
    `# sandbox-core

Synthetic core repository used by \`scripts/seed-sandbox.ts --offline\`.

## Architecture Notes

- Append-only WAL segments rotate at 64 MiB.
- Readers run concurrently without blocking checkpoint flushes.
- Retry policy uses bounded exponential backoff with deterministic jitter.
`,
  );

  await Bun.write(
    path.join(primaryRepoDir, "src", "engine.rs"),
    `//! Core retry scheduler (v1 — replaced in commit 3 to trigger stale @ref badge).

pub const DEFAULT_BASE_DELAY_MS: u64 = 25;
pub const DEFAULT_MAX_DELAY_MS: u64 = 5_000;

/// Legacy linear backoff implementation prior to jitter refactor.
pub fn retry_backoff_ms(attempt: u32) -> u64 {
    let linear = DEFAULT_BASE_DELAY_MS.saturating_mul(u64::from(attempt + 1));
    if linear > DEFAULT_MAX_DELAY_MS {
        DEFAULT_MAX_DELAY_MS
    } else {
        linear
    }
}

pub fn should_retry(attempt: u32, max_attempts: u32) -> bool {
    attempt < max_attempts
}

pub fn clamp_timeout(ms: u64) -> u64 {
    ms.clamp(50, 30_000)
}
`,
  );

  await Bun.write(
    path.join(primaryRepoDir, "src", "long_lines.rs"),
    `//! Fixtures containing wide unwrapped diagnostic lines and a unique FTS5 token.

/// Unique needle stored strictly inside a code_ref snapshot for FTS5 search verification.
pub const DIAGNOSTIC_SENTINEL: &str = "${OFFLINE_SNIPPET_NEEDLE}";

pub fn format_slow_query_banner(shard: &str, elapsed_ms: u64) -> String {
    format!(
        "SLOW_QUERY_DIAGNOSTIC shard={shard} elapsed_ms={elapsed_ms} query=\\"SELECT item_id, repo, title, updated_at, comment_count FROM items_summary_view WHERE status = 'open' AND pinned >= 0 ORDER BY pinned DESC, updated_at DESC LIMIT 200\\" note=\\"kept_intentionally_unwrapped_for_horizontal_overflow_testing\\""
    )
}

pub fn is_sentinel(value: &str) -> bool {
    value == DIAGNOSTIC_SENTINEL
}
`,
  );

  await $`git -C ${primaryRepoDir} add .`.quiet();
  await gitCommit(
    primaryRepoDir,
    "alice",
    "alice@sandbox.local",
    "feat: initial sandbox-core storage engine",
  );

  // Commit 2: add WAL module & update README
  await Bun.write(
    path.join(primaryRepoDir, "src", "wal.rs"),
    `//! Write-ahead log checkpoint coordinator.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMode {
    Passive,
    Full,
    Restart,
    Truncate,
}

pub struct WalStats {
    pub frames_written: u64,
    pub frames_checkpointed: u64,
    pub busy_retries: u32,
}

impl WalStats {
    pub fn backlog_frames(&self) -> u64 {
        self.frames_written.saturating_sub(self.frames_checkpointed)
    }

    pub fn needs_urgent_flush(&self, threshold: u64) -> bool {
        self.backlog_frames() >= threshold
    }
}

pub fn recommend_mode(stats: &WalStats) -> CheckpointMode {
    if stats.needs_urgent_flush(4_096) {
        CheckpointMode::Restart
    } else if stats.busy_retries > 5 {
        CheckpointMode::Full
    } else {
        CheckpointMode::Passive
    }
}
`,
  );

  await Bun.write(
    path.join(primaryRepoDir, "README.md"),
    `# sandbox-core

Synthetic core repository used by \`scripts/seed-sandbox.ts --offline\`.

## Architecture Notes

- Append-only WAL segments rotate at 64 MiB.
- Readers run concurrently without blocking checkpoint flushes.
- Retry policy uses bounded exponential backoff with deterministic jitter.

## Benchmarks

| Scenario | p50 (ms) | p99 (ms) | Throughput |
| :--- | ---: | ---: | ---: |
| Passive checkpoint | 1.8 | 6.4 | 14.2k ops/s |
| Burst writers (8x) | 4.2 | 19.7 | 9.8k ops/s |
`,
  );

  await $`git -C ${primaryRepoDir} add .`.quiet();
  await gitCommit(
    primaryRepoDir,
    "bob",
    "bob@sandbox.local",
    "feat: add WAL checkpoint coordinator and benchmark notes",
  );

  // Commit 3: modify src/engine.rs lines 6-15 so Commit 1's @ref becomes stale!
  await Bun.write(
    path.join(primaryRepoDir, "src", "engine.rs"),
    `//! Core retry scheduler (v2 — jittered exponential backoff).

pub const DEFAULT_BASE_DELAY_MS: u64 = 25;
pub const DEFAULT_MAX_DELAY_MS: u64 = 5_000;

/// Exponential backoff with deterministic half-jitter to avoid thundering herds.
pub fn retry_backoff_ms(attempt: u32) -> u64 {
    let shift = attempt.min(10);
    let exp = DEFAULT_BASE_DELAY_MS.saturating_mul(1_u64 << shift);
    let capped = exp.min(DEFAULT_MAX_DELAY_MS);
    let jitter = (u64::from(attempt) * 17) % (capped / 2 + 1);
    (capped / 2).saturating_add(jitter)
}

pub fn should_retry(attempt: u32, max_attempts: u32) -> bool {
    attempt < max_attempts
}

pub fn clamp_timeout(ms: u64) -> u64 {
    ms.clamp(50, 30_000)
}
`,
  );

  await $`git -C ${primaryRepoDir} add src/engine.rs`.quiet();
  await gitCommit(
    primaryRepoDir,
    "matti",
    "matti@sandbox.local",
    "refactor: switch retry_backoff_ms to jittered exponential backoff",
  );

  // --- sandbox-ui ---
  await $`git -C ${secondaryRepoDir} init -b main`.quiet();

  await Bun.write(
    path.join(secondaryRepoDir, "Cargo.toml"),
    `[package]
name = "sandbox-ui"
version = "0.2.0"
edition = "2024"
description = "Synthetic terminal UI fixture for multi-repo scope testing"
`,
  );

  await Bun.write(
    path.join(secondaryRepoDir, "README.md"),
    `# sandbox-ui

Secondary synthetic repository for testing \`a\` (Current Repo vs. All Repos).
`,
  );

  await Bun.write(
    path.join(secondaryRepoDir, "src", "layout.rs"),
    `pub const SPLIT_THRESHOLD_COLS: u16 = 120;

pub fn should_split_panes(terminal_width: u16) -> bool {
    terminal_width >= SPLIT_THRESHOLD_COLS
}

pub fn compute_list_width(terminal_width: u16) -> u16 {
    if should_split_panes(terminal_width) {
        (u32::from(terminal_width) * 40 / 100) as u16
    } else {
        terminal_width
    }
}
`,
  );

  await Bun.write(
    path.join(secondaryRepoDir, "src", "theme.ts"),
    `export const palette = {
  accent: "#22d3ee",
  warn: "#facc15",
  danger: "#f87171",
  muted: "#6b7280",
} as const;
`,
  );

  await $`git -C ${secondaryRepoDir} add .`.quiet();
  await gitCommit(
    secondaryRepoDir,
    "sara",
    "sara@sandbox.local",
    "feat: initial sandbox-ui layout and theme tokens",
  );

  return { primaryRepoName, primaryRepoDir, secondaryRepoName, secondaryRepoDir };
}

async function cloneOrReuseRepo(slug: string): Promise<{ name: string; dir: string }> {
  const name = repoNameFromSlug(slug);
  const dir = path.join(REPOS_DIR, name);
  const gitDir = path.join(dir, ".git");
  if (await Bun.file(path.join(gitDir, "HEAD")).exists()) {
    console.log(`Reusing existing clone: ${dir}`);
    return { name, dir };
  }
  const url = `https://github.com/${slug}.git`;
  console.log(`Shallow-cloning ${url} -> ${dir} ...`);
  await $`git clone --depth 30 ${url} ${dir}`;
  return { name, dir };
}

function extractDistinctiveToken(snippets: string[], forbiddenText: string): string {
  const lowerForbidden = forbiddenText.toLowerCase();
  const counts = new Map<string, number>();
  for (const snippet of snippets) {
    const matches = snippet.match(/[A-Za-z_][A-Za-z0-9_]{9,}/g) ?? [];
    for (const token of matches) {
      if (lowerForbidden.includes(token.toLowerCase())) continue;
      if (/^[a-z]+$/.test(token)) continue;
      counts.set(token, (counts.get(token) ?? 0) + 1);
    }
  }
  const ranked = [...counts.entries()].sort((a, b) => {
    if (a[1] !== b[1]) return a[1] - b[1];
    return b[0].length - a[0].length;
  });
  if (ranked.length > 0) {
    return ranked[0][0];
  }
  // Fall back to any alphanumeric token >= 6 chars from the first snippet
  for (const snippet of snippets) {
    const matches = snippet.match(/[A-Za-z0-9_]{6,}/g) ?? [];
    for (const token of matches) {
      if (!lowerForbidden.includes(token.toLowerCase())) {
        return token;
      }
    }
  }
  return "version";
}

async function tryReadGitFile(repoDir: string, spec: string): Promise<string | null> {
  const result = await $`git -C ${repoDir} show ${spec}`.quiet().nothrow();
  if (result.exitCode !== 0) return null;
  const text = result.stdout.toString("utf8");
  return isLikelyText(text) ? text : null;
}

async function findStaleRef(
  repoDir: string,
  trackedFallback: string,
): Promise<CodeRefInputResolved> {
  const commits = await gitLines(repoDir, ["log", "-n", "25", "--format=%H"]);
  const headSha = commits[0];
  for (let i = 1; i < commits.length; i++) {
    const olderSha = commits[i];
    const diffFiles = await gitLines(repoDir, ["diff", "--name-only", olderSha, headSha]);
    for (const file of diffFiles) {
      if (!/\.(rs|toml|md|ts|js|py|go|txt)$/i.test(file)) continue;
      const oldText = await tryReadGitFile(repoDir, `${olderSha}:${file}`);
      if (!oldText) continue;
      const oldLines = splitLinesNormalized(oldText);
      if (oldLines.length < 3) continue;

      const headText = await tryReadGitFile(repoDir, `${headSha}:${file}`);
      const headLines = headText ? splitLinesNormalized(headText) : null;

      // Find the first line that changed (or was deleted) between olderSha and HEAD.
      let changedIdx = -1;
      const maxCheck = Math.min(oldLines.length, 400);
      for (let lineIdx = 0; lineIdx < maxCheck; lineIdx++) {
        if (!headLines || lineIdx >= headLines.length || oldLines[lineIdx] !== headLines[lineIdx]) {
          changedIdx = lineIdx;
          break;
        }
      }
      if (changedIdx === -1) continue;

      const startLine = Math.max(1, changedIdx + 1 - 2);
      const endLine = Math.min(oldLines.length, startLine + 9);
      const commitSpec = olderSha.slice(0, 12);
      return await resolveCodeRef(repoDir, {
        commitSpec,
        path: file,
        range: { kind: "range", start_line: startLine, end_line: endLine },
      });
    }
  }

  // Fallback if repo had only one commit in shallow clone
  return await resolveCodeRef(repoDir, {
    path: trackedFallback,
    range: { kind: "range", start_line: 1, end_line: 6 },
  });
}

async function inspectPrimaryRepo(
  repoDir: string,
  isOffline: boolean,
): Promise<PrimaryRepoInspection> {
  const rawBranch = await gitText(repoDir, ["rev-parse", "--abbrev-ref", "HEAD"]);
  const branch = rawBranch === "HEAD" ? "main" : rawBranch;
  const fullSha = await gitText(repoDir, ["rev-parse", "--verify", "HEAD^{commit}"]);
  const shortSha = fullSha.slice(0, 12);
  const tracked = await gitLines(repoDir, ["ls-files"]);

  const pickFile = async (
    preferred: string[],
    extRegex: RegExp,
    minLines = 1,
  ): Promise<string | null> => {
    for (const exact of preferred) {
      if (tracked.includes(exact)) {
        const text = await tryReadGitFile(repoDir, `HEAD:${exact}`);
        if (text && splitLinesNormalized(text).length >= minLines) return exact;
      }
    }
    for (const f of tracked) {
      if (!extRegex.test(f)) continue;
      const text = await tryReadGitFile(repoDir, `HEAD:${f}`);
      if (text && splitLinesNormalized(text).length >= minLines) return f;
    }
    return null;
  };

  if (isOffline) {
    const enginePath = "src/engine.rs";
    const head1Sha = await gitText(repoDir, ["rev-parse", "--verify", "HEAD~2^{commit}"]);
    const rsSingleRef = await resolveCodeRef(repoDir, {
      path: "src/wal.rs",
      range: { kind: "single_line", line: 27 },
    });
    const tomlRangeRef = await resolveCodeRef(repoDir, {
      path: "Cargo.toml",
      range: { kind: "range", start_line: 1, end_line: 13 },
    });
    const mdRangeRef = await resolveCodeRef(repoDir, {
      path: "README.md",
      range: { kind: "range", start_line: 1, end_line: 15 },
    });
    const longLineRef = await resolveCodeRef(repoDir, {
      path: "src/long_lines.rs",
      range: { kind: "range", start_line: 1, end_line: 12 },
    });
    const staleRef = await resolveCodeRef(repoDir, {
      commitSpec: head1Sha.slice(0, 12),
      path: enginePath,
      range: { kind: "range", start_line: 6, end_line: 14 },
    });
    const deepBodyRef = await resolveCodeRef(repoDir, {
      path: "src/wal.rs",
      range: { kind: "range", start_line: 16, end_line: 25 },
    });
    const deepCommentRef = await resolveCodeRef(repoDir, {
      path: "src/engine.rs",
      range: { kind: "single_line", line: 9 },
    });

    return {
      branch,
      fullSha,
      shortSha,
      rsSingleRef,
      tomlRangeRef,
      mdRangeRef,
      longLineRef,
      staleRef,
      snippetSearchToken: OFFLINE_SNIPPET_NEEDLE,
      deepBodyRef,
      deepCommentRef,
    };
  }

  // Dynamic online repo discovery
  const rsPath =
    (await pickFile(["src/main.rs", "src/lib.rs"], /\.rs$/i, 12)) ??
    (await pickFile([], /\.(rs|ts|js|py|go|c|h)$/i, 10)) ??
    tracked[0];
  const tomlPath =
    (await pickFile(["Cargo.toml"], /\.toml$/i, 6)) ??
    (await pickFile([], /\.(toml|yaml|yml|json)$/i, 6)) ??
    rsPath;
  const mdPath =
    (await pickFile(["README.md"], /\.md$/i, 6)) ??
    (await pickFile([], /\.(md|txt)$/i, 6)) ??
    rsPath;

  const rsSingleRef = await resolveCodeRef(repoDir, {
    path: rsPath,
    range: { kind: "single_line", line: 8 },
  });
  const tomlRangeRef = await resolveCodeRef(repoDir, {
    path: tomlPath,
    range: { kind: "range", start_line: 1, end_line: 14 },
  });
  const mdRangeRef = await resolveCodeRef(repoDir, {
    path: mdPath,
    range: { kind: "range", start_line: 1, end_line: 14 },
  });

  // Search tracked source/config files for a long unwrapped line (>= 110 chars)
  let longLineRef: CodeRefInputResolved | null = null;
  let bestLen = 0;
  let bestCandidate: { path: string; line: number } | null = null;
  const candidates = tracked
    .filter((f) => /\.(rs|toml|md|ts|js|py|go)$/i.test(f))
    .slice(0, 60);
  for (const file of candidates) {
    const text = await tryReadGitFile(repoDir, `HEAD:${file}`);
    if (!text) continue;
    const lines = splitLinesNormalized(text);
    for (let i = 0; i < lines.length; i++) {
      const len = lines[i].length;
      if (len >= 110 && len <= 400) {
        longLineRef = await resolveCodeRef(repoDir, {
          path: file,
          range: { kind: "single_line", line: i + 1 },
        });
        break;
      }
      if (len > bestLen) {
        bestLen = len;
        bestCandidate = { path: file, line: i + 1 };
      }
    }
    if (longLineRef) break;
  }
  if (!longLineRef) {
    longLineRef = await resolveCodeRef(repoDir, {
      path: bestCandidate?.path ?? rsPath,
      range: { kind: "single_line", line: bestCandidate?.line ?? 1 },
    });
  }

  const staleRef = await findStaleRef(repoDir, rsPath);

  const deepBodyRef = await resolveCodeRef(repoDir, {
    path: rsPath,
    range: { kind: "range", start_line: 1, end_line: 10 },
  });
  const deepCommentRef = await resolveCodeRef(repoDir, {
    path: tomlPath,
    range: { kind: "single_line", line: 4 },
  });

  const showcaseText =
    "Multi-extension @ref showcase: single-line highlight, TOML, Markdown, long line, and stale commit snapshot";
  const snippetSearchToken = extractDistinctiveToken(
    [
      longLineRef.content,
      rsSingleRef.content,
      tomlRangeRef.content,
      staleRef.content,
      mdRangeRef.content,
    ],
    showcaseText,
  );

  return {
    branch,
    fullSha,
    shortSha,
    rsSingleRef,
    tomlRangeRef,
    mdRangeRef,
    longLineRef,
    staleRef,
    snippetSearchToken,
    deepBodyRef,
    deepCommentRef,
  };
}

function makePersonaPicker(start = 0): () => Persona {
  let idx = start;
  return () => PERSONAS[idx++ % PERSONAS.length];
}

async function fetchGitHubIssues(
  slug: string,
): Promise<Array<{ issue: GitHubIssue; comments: GitHubComment[] }> | null> {
  const headers: Record<string, string> = {
    Accept: "application/vnd.github+json",
    "User-Agent": "lore-sandbox-seeder",
  };
  if (process.env.GITHUB_TOKEN) {
    headers.Authorization = `Bearer ${process.env.GITHUB_TOKEN}`;
  }

  const url = `https://api.github.com/repos/${slug}/issues?state=all&per_page=40&sort=updated&direction=desc`;
  try {
    const res = await fetch(url, { headers });
    if (res.status === 403 || res.status === 429) {
      console.error(
        `GitHub API rate-limited (${res.status}) for ${slug}; falling back to synthetic issues.`,
      );
      return null;
    }
    if (!res.ok) {
      console.error(
        `GitHub API returned ${res.status} for ${slug}; falling back to synthetic issues.`,
      );
      return null;
    }

    let remaining = Number.parseInt(res.headers.get("x-ratelimit-remaining") ?? "60", 10);
    if (Number.isNaN(remaining)) remaining = 10;

    const raw = (await res.json()) as GitHubIssue[];
    const issues = raw.filter((item) => !item.pull_request).slice(0, 17);
    const out: Array<{ issue: GitHubIssue; comments: GitHubComment[] }> = [];
    let commentFetches = 0;

    for (const issue of issues) {
      let comments: GitHubComment[] = [];
      if (issue.comments > 0 && commentFetches < 8 && remaining > 2) {
        commentFetches++;
        try {
          const cRes = await fetch(`${issue.comments_url}?per_page=5`, { headers });
          const nextRem = Number.parseInt(
            cRes.headers.get("x-ratelimit-remaining") ?? "",
            10,
          );
          if (!Number.isNaN(nextRem)) remaining = nextRem;
          if (cRes.ok) {
            comments = (await cRes.json()) as GitHubComment[];
          }
        } catch {
          // Non-fatal: keep issue without fetched comments
        }
      }
      out.push({ issue, comments });
    }
    console.log(
      `Fetched ${out.length} GitHub issues (${commentFetches} comment threads) from ${slug}.`,
    );
    return out;
  } catch (err) {
    console.error(
      `Failed to fetch GitHub issues for ${slug} (${String(err)}); falling back to synthetic issues.`,
    );
    return null;
  }
}

interface SyntheticItem {
  kind: ItemKind;
  status: ItemStatus;
  title: string;
  body: string;
  tags: string[];
  comments: string[];
}

function syntheticPrimaryBacklog(): SyntheticItem[] {
  return [
    {
      kind: "issue",
      status: "open",
      title: "Intermittent SQLITE_BUSY under parallel ingest-hook invocations",
      body: `Observed when two branches push simultaneously:\n\n\`\`\`text\nlored ingest-hook: warning: database is locked\n\`\`\`\n\n- [x] Confirm \`WAL\` mode is enabled\n- [ ] Verify \`busy_timeout = 5000\` handles 8 concurrent writers\n- [ ] Add regression stress test`,
      tags: ["sqlite", "concurrency", "hook"],
      comments: [
        "Reproduced on tmpfs with 4 parallel `git push` loops.",
        "Retry backoff with jitter dropped failure rate from 12% to 0%.",
      ],
    },
    {
      kind: "discussion",
      status: "open",
      title: "Should digest --format slack-mrkdwn group closed items separately?",
      body: `Right now everything is grouped by repo. On busy weeks, closed chores bury open discussions.\n\n> Proposal: keep repo groups, put open threads first and closed threads under a subtle divider.`,
      tags: ["digest", "ux", "slack"],
      comments: [
        "Prefer sorting open first inside each repo group rather than adding extra nesting.",
        "+1, keeps Slack messages compact.",
        "Let's also omit empty repos cleanly.",
      ],
    },
    {
      kind: "issue",
      status: "closed",
      title: "Header status pill clips on 60-column tmux splits",
      body: `When the terminal width drops below 64 cols, \`● alice\` collides with the filter badges.\n\nSteps to reproduce:\n1. Open \`lore\` in a narrow pane\n2. Enable both \`tag:\` and \`/search\` filters`,
      tags: ["tui", "layout", "narrow"],
      comments: ["Fixed by reserving right-side width before padding left spans."],
    },
    {
      kind: "issue",
      status: "open",
      title: "OSC 52 clipboard copy fails silently inside nested screen sessions",
      body: `Using \`y\` inside GNU \`screen\` inside \`tmux\` doesn't update the host clipboard.\n\nEnvironment:\n- \`TERM=screen-256color\`\n- \`wl-copy\` not present on headless SSH jump host`,
      tags: ["clipboard", "osc52", "ssh"],
      comments: [
        "We could detect `TERM=screen*` and wrap the sequence with DCS passthrough.",
      ],
    },
    {
      kind: "discussion",
      status: "open",
      title: "Conventions for tagging architectural decisions vs bug reports",
      body: `Currently people mix \`adr\`, \`architecture\`, and \`decision\`.\n\n| Tag | Suggested Use |\n| :--- | :--- |\n| \`adr\` | Long-lived design choice |\n| \`perf\` | Latency / throughput investigations |\n| \`bug\` | Confirmed defect |`,
      tags: ["process", "tags"],
      comments: ["Keep it minimal—three core tags are plenty.", "Agreed."],
    },
    {
      kind: "issue",
      status: "open",
      title: "Draft recovery modal should show line number when YAML frontmatter fails",
      body: `Leaving a stray colon inside \`title:\` produces a generic parse error.\n\n\`\`\`yaml\n---\ntitle: fix: broken quote\nkind: issue\n---\n\`\`\``,
      tags: ["editor", "frontmatter", "dx"],
      comments: [
        "Also make sure we never delete the temp `.md` file on parse failure.",
        "Confirmed draft preservation works; just need a clearer hint.",
      ],
    },
    {
      kind: "issue",
      status: "closed",
      title: "FTS5 search crashes on unbalanced double quote queries",
      body: `Typing \`/"unclosed\` returned an \`internal_error\` from SQLite FTS5.`,
      tags: ["fts5", "search", "bug"],
      comments: [
        "Added tokenizer sanitization to ignore unbalanced quotes.",
        "Verified against punctuation-only queries too (`!!!`, `---`).",
      ],
    },
    {
      kind: "discussion",
      status: "open",
      title: "Idea: lightweight keyboard jump to first/last item in List View (g / G)",
      body: `After seeding 50+ items, holding \`j\` takes a moment. \`gg\` / \`G\` or \`Home\` / \`End\` would feel natural.`,
      tags: ["keybindings", "tui"],
      comments: ["`Home`/`End` is easy without introducing multi-key chord state."],
    },
    {
      kind: "issue",
      status: "open",
      title: "Backtick-wrapped @ref inside Markdown fence should stay literal text",
      body: `Make sure documentation snippets showing how to write \`@ref\` do not trigger resolution errors:\n\n\`\`\`markdown\n@ref src/does_not_exist.rs:10-20\n\`\`\``,
      tags: ["code-refs", "markdown"],
      comments: [
        "Fence tracker handles both triple-backtick and triple-tilde blocks.",
      ],
    },
    {
      kind: "issue",
      status: "open",
      title: "Relative timestamp wraps awkwardly when reply count hits 3 digits",
      body: `Threads with \`120r\` shift the title column by one character compared to \`9r\`.`,
      tags: ["ui-layout", "polish"],
      comments: [],
    },
    {
      kind: "discussion",
      status: "closed",
      title: "Do we need per-repo color coding in ALL REPOS mode?",
      body: `When pressing \`a\` to view all repos together, distinguishing \`sandbox-core\` from \`sandbox-ui\` at a glance helps.`,
      tags: ["tui", "multi-repo"],
      comments: ["Simple cyan repo label is readable enough for now; closing."],
    },
    {
      kind: "issue",
      status: "open",
      title: "Check syntect highlighting fallback for files without extensions (Makefile, Dockerfile)",
      body: `Files like \`Makefile\` or \`justfile\` fall back to plain text because extension lookup returns empty.`,
      tags: ["syntax", "syntect"],
      comments: [
        "Could fall back to `find_syntax_for_file` or filename table later.",
      ],
    },
    {
      kind: "issue",
      status: "open",
      title: "Handle CRLF line endings identically across local and bare-repo @ref snapshots",
      body: `Windows contributors occasionally commit CRLF files; staleness check must normalize \`\\r\\n\` -> \`\\n\` so badges don't false-positive.`,
      tags: ["code-refs", "crlf", "cross-platform"],
      comments: ["Verified normalization in shared `slice_code_ref_lines` helper."],
    },
    {
      kind: "discussion",
      status: "open",
      title: "Notes on keeping SSH BatchMode errors actionable for first-time users",
      body: `When \`ssh -T -o BatchMode=yes\` fails due to missing key or unknown host, capturing bounded \`stderr\` (8 KiB) gives immediate feedback.`,
      tags: ["ssh", "errors", "onboarding"],
      comments: ["Yes! Never hang waiting for a password prompt."],
    },
    {
      kind: "issue",
      status: "closed",
      title: "Avoid panicking on zero-width control chars inside pasted stack traces",
      body: `Pasting raw terminal logs occasionally includes escape sequences or BEL characters.`,
      tags: ["unicode", "resilience"],
      comments: ["Covered by width calculation guards in render layer."],
    },
  ];
}

async function seedDatabase(opts: {
  loredBin: string;
  primaryRepoName: string;
  primaryRepoDir: string;
  secondaryRepoName: string;
  secondaryRepoDir: string;
  primarySlug: string;
  isOffline: boolean;
  inspection: PrimaryRepoInspection;
}): Promise<NotableIds> {
  const clients = new Map<Persona, LoredClient>();
  for (const persona of PERSONAS) {
    const client = new LoredClient(opts.loredBin, DB_PATH, persona);
    await client.connect();
    clients.set(persona, client);
  }
  const as = (persona: Persona): LoredClient => clients.get(persona)!;
  const pickPersona = makePersonaPicker();

  let totalCount = 0;

  try {
    // 1. Deep Thread (pinned, open, 14 replies total: 13 now + 1 after hook reopen, table, fenced blocks, @refs, FTS5 needle)
    const deepDetail = await as("alice").createItem({
      repo: opts.primaryRepoName,
      kind: "issue",
      title: "WAL checkpoint stalls burst writers under heavy @ref snapshot ingestion",
      branch: opts.inspection.branch,
      commit_sha: opts.inspection.shortSha,
      tags: ["architecture", "performance", "sqlite", "wal"],
      body: `## Summary

During burst imports of issues with multiple \`@ref\` snapshots, reader threads occasionally observe latency spikes while passive checkpoints run.

> **Note:** This thread stays open as the main stress fixture for scrolling, tables, fenced code blocks, inline \`@ref\` cards, and \`commit_links\`.

### Observed Latency

| Mode | Writers | p50 (ms) | p95 (ms) | p99 (ms) | Busy Retries |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Passive | 4 | 1.8 | 4.9 | 6.4 | 0 |
| Full | 8 | 5.1 | 14.3 | 22.8 | 3 |
| Restart | 8 | 9.6 | 24.0 | 41.2 | 7 |

### Snapshot Reference

@ref ${opts.inspection.deepBodyRef.ref_key}

### Diagnostic Query

\`\`\`sql
SELECT repo, count(*) AS items, sum(pinned) AS pinned_count
FROM items
GROUP BY repo
ORDER BY items DESC;
\`\`\`

### Proposed Patch Sketch

\`\`\`rust
pub fn should_retry_busy(attempt: u32) -> bool {
    attempt < 6
}
\`\`\`

\`\`\`diff
- const CHECKPOINT_THRESHOLD: u64 = 1_000;
+ const CHECKPOINT_THRESHOLD: u64 = 4_096;
\`\`\``,
      code_refs: [opts.inspection.deepBodyRef],
    });
    const deepId = deepDetail.item.id;
    await as("alice").setItemPinned(deepId, true);
    totalCount++;

    const deepReplies: Array<{ author: Persona; body: string; refs?: CodeRefInputResolved[] }> = [
      { author: "bob", body: "I can reproduce this when 6 clients write back-to-back on ext4." },
      {
        author: "matti",
        body: `Also check whether this section contributes to extra fsync calls:\n\n@ref ${opts.inspection.deepCommentRef.ref_key}`,
        refs: [opts.inspection.deepCommentRef],
      },
      { author: "sara", body: "Confirmed `busy_timeout = 5000` is set on every opened connection." },
      { author: "alice", body: "Good—so it's likely `PRAGMA wal_autocheckpoint` triggering mid-batch." },
      { author: "bob", body: "Tried batching 50 inserts inside a single transaction; p99 dropped by 4x." },
      { author: "matti", body: "Remember `ingest-hook` runs in a separate process, so cross-process locking still matters." },
      { author: "sara", body: "Added a quick histogram script locally: most stalls cluster around 12–18 ms." },
      { author: "alice", body: "Can we capture a clean trace with `Refs #` on the next benchmark commit?" },
      { author: "bob", body: "Yep, pushing a trace commit to the bare repo right after this review." },
      { author: "matti", body: "One subtle thing: keep FTS5 sync inside the same write transaction so search never lags." },
      {
        author: "sara",
        body: `Deep comment FTS5 verification token: \`${DEEP_COMMENT_NEEDLE}\` — searching this with \`/\` should jump straight to #${deepId}.`,
      },
      { author: "alice", body: "Double-checking that scrolling past reply #11 keeps the scrollbar smooth." },
      { author: "bob", body: "Looks solid. Ready for the `Fixes` commit test through `lored ingest-hook`." },
    ];
    for (const reply of deepReplies) {
      await as(reply.author).addComment({
        item_id: deepId,
        body: reply.body,
        code_refs: reply.refs ?? [],
      });
    }

    // 2. Multi-Extension & Stale @ref Showcase (pinned, open)
    const refsList = [
      opts.inspection.rsSingleRef,
      opts.inspection.tomlRangeRef,
      opts.inspection.mdRangeRef,
      opts.inspection.longLineRef,
      opts.inspection.staleRef,
    ];
    const refsDetail = await as("bob").createItem({
      repo: opts.primaryRepoName,
      kind: "issue",
      title: "Multi-extension @ref showcase: single-line highlight, TOML, Markdown, long line, and stale commit snapshot",
      branch: opts.inspection.branch,
      commit_sha: opts.inspection.shortSha,
      tags: ["code-refs", "syntax", "staleness"],
      body: `Use \`[\` and \`]\` to cycle focus across all 5 embedded snippet cards, and press \`o\` to jump into \`$EDITOR +<line>\`.

### 1. Single-line ref (with highlight line)
@ref ${opts.inspection.rsSingleRef.ref_key}

### 2. Config range ref (\`.toml\` / config)
@ref ${opts.inspection.tomlRangeRef.ref_key}

### 3. Docs range ref (\`.md\` / text)
@ref ${opts.inspection.mdRangeRef.ref_key}

### 4. Wide unwrapped line ref (horizontal clipping / wrapping check)
@ref ${opts.inspection.longLineRef.ref_key}

### 5. Stale commit ref (should display \`[changed since ${opts.inspection.staleRef.commit_sha.slice(0, 7)}]\`)
@ref ${opts.inspection.staleRef.ref_key}`,
      code_refs: refsList,
    });
    const refsId = refsDetail.item.id;
    await as("bob").setItemPinned(refsId, true);
    totalCount++;

    await as("matti").addComment({
      item_id: refsId,
      body: "Verify that the stale card clearly shows the `[changed since ...]` badge when launched inside the primary repo.",
    });
    await as("sara").addComment({
      item_id: refsId,
      body: `Also verify FTS5 search indexes snippet contents (try \`/${opts.inspection.snippetSearchToken}\`).`,
    });

    // 3. Ultra-long 140+ char title, 6 tags, UTF-8 / Finnish / Emoji
    const longTitle =
      "🐛 Pitkä otsikko — ääkkösten (ÅÄÖ/åäö), leveiden emojien 🚀🦀🇫🇮 ja 6 tagin katkaisu kapeassa sekä leveässä Ratatui-näkymässä pitää testata huolellisesti";
    const unicodeDetail = await as("matti").createItem({
      repo: opts.primaryRepoName,
      kind: "issue",
      title: longTitle,
      branch: opts.inspection.branch,
      commit_sha: opts.inspection.shortSha,
      tags: ["ui-layout", "unicode", "finnish", "truncation", "ratatui", "wide-chars"],
      body: `Tässä ketjussa testataan **UTF-8**-merkkien, suomalaisten ääkkösten (*hyvä sää, yöllinen työ, jäätävä räntä*), sekä monisolmuisten emojien (👨‍👩‍👧‍👦, 🇫🇮, 🦀, ⚡️) leveyksien laskentaa.

Long unbroken URL for wrapping stress test:
https://example.invalid/lore/visual-stress-test/very/long/path/without/any/spaces/segment-alpha-beta-gamma-delta-epsilon-zeta-eta-theta?filter=open&tags=unicode,finnish,ratatui,truncation

- [ ] Tarkista listan rivin tasaus 80 ja 120 sarakkeen leveyksillä
- [ ] Tarkista otsikon katkaisu \`…\`-merkillä ilman sarakkeiden siirtymistä
- [ ] Tarkista tagilistan rivitys Thread View -yläpalkissa`,
    });
    const unicodeId = unicodeDetail.item.id;
    totalCount++;

    await as("alice").addComment({
      item_id: unicodeId,
      body: "Hyvä testi! Varsinkin 🇫🇮 lippu ja ZWJ-emoji 👨‍👩‍👧‍👦 rikkovat helposti naive `.len()` -leikkaukset.",
    });
    await as("bob").addComment({
      item_id: unicodeId,
      body: "Confirmed title length is " + Array.from(longTitle).length + " code points.",
    });

    // 4. Hook Auto-Closed Discussion (will be closed strictly by `Fixes #ID` in ingest-hook)
    const hookClosedDetail = await as("sara").createItem({
      repo: opts.primaryRepoName,
      kind: "discussion",
      title: "RFC: Retain commit_links history even when a branch is force-pushed",
      branch: opts.inspection.branch,
      commit_sha: opts.inspection.shortSha,
      tags: ["rfc", "decisions"],
      body: `Should \`lored ingest-hook\` leave previously ingested \`commit_links\` intact on force-push?

Consensus: yes — \`UNIQUE(item_id, repo, commit_sha)\` keeps ingestion idempotent and preserves historical context.

*This discussion is closed automatically by a \`Fixes #ID\` commit pushed to the sandbox bare repo.*`,
    });
    const hookClosedId = hookClosedDetail.item.id;
    totalCount++;

    await as("alice").addComment({
      item_id: hookClosedId,
      body: "Agreed — immutable history matches our `@ref` design principle.",
    });
    await as("matti").addComment({
      item_id: hookClosedId,
      body: "Closing via commit trailer so we can test `s` -> Closed filter in the TUI.",
    });

    // 5. Minimal / Empty-body Discussion
    const emptyBodyDetail = await as("alice").createItem({
      repo: opts.primaryRepoName,
      kind: "discussion",
      title: "Quick triage: empty body discussion rendering check",
      branch: opts.inspection.branch,
      commit_sha: opts.inspection.shortSha,
      tags: ["triage"],
      body: "",
    });
    const emptyBodyId = emptyBodyDetail.item.id;
    totalCount++;

    await as("bob").addComment({
      item_id: emptyBodyId,
      body: "Rendering looks clean with zero body text.",
    });

    // 6. Real GitHub issues (online) or rich synthetic backlog (offline / fallback)
    let githubOrSyntheticCount = 0;
    const ghItems = opts.isOffline ? null : await fetchGitHubIssues(opts.primarySlug);
    if (ghItems && ghItems.length > 0) {
      for (let i = 0; i < ghItems.length; i++) {
        const { issue, comments } = ghItems[i];
        const author = pickPersona();
        const tags = sanitizeTags(
          issue.labels.map((l) => l.name ?? "").filter((n) => n.length > 0),
        ).slice(0, 6);
        const isDiscussion =
          tags.some((t) => /question|rfc|discussion|design|help/.test(t)) || i % 4 === 3;
        const bodyHeader = issue.user?.login
          ? `> Imported from \`${opts.primarySlug}#${issue.number}\` (original author: \`@${issue.user.login}\`)\n\n`
          : "";
        const rawBody = (issue.body ?? "").trim();
        const clampedBody =
          rawBody.length > 4000 ? `${rawBody.slice(0, 4000)}\n\n…(truncated for sandbox)` : rawBody;

        const created = await as(author).createItem({
          repo: opts.primaryRepoName,
          kind: isDiscussion ? "discussion" : "issue",
          title: issue.title.trim() || `GitHub issue #${issue.number}`,
          body: `${bodyHeader}${clampedBody}`,
          branch: opts.inspection.branch,
          commit_sha: opts.inspection.shortSha,
          tags,
        });
        totalCount++;
        githubOrSyntheticCount++;

        for (const c of comments) {
          const cAuthor = pickPersona();
          const cBody = (c.body ?? "").trim();
          if (!cBody) continue;
          const prefix = c.user?.login ? `> Reply by \`@${c.user.login}\`\n\n` : "";
          const clampedC =
            cBody.length > 1600 ? `${cBody.slice(0, 1600)}\n\n…(truncated)` : cBody;
          await as(cAuthor).addComment({
            item_id: created.item.id,
            body: `${prefix}${clampedC}`,
          });
        }

        if (issue.state === "closed") {
          await as(author).setItemStatus(created.item.id, "closed");
        }
      }
    } else {
      const backlog = syntheticPrimaryBacklog();
      for (const item of backlog) {
        const author = pickPersona();
        const created = await as(author).createItem({
          repo: opts.primaryRepoName,
          kind: item.kind,
          title: item.title,
          body: item.body,
          branch: opts.inspection.branch,
          commit_sha: opts.inspection.shortSha,
          tags: item.tags,
        });
        totalCount++;
        githubOrSyntheticCount++;

        for (const replyText of item.comments) {
          await as(pickPersona()).addComment({
            item_id: created.item.id,
            body: replyText,
          });
        }

        if (item.status === "closed") {
          await as(author).setItemStatus(created.item.id, "closed");
        }
      }
    }

    // 7. Secondary repo items for `a` (Current Repo vs. All Repos) testing
    const secondaryBranchRaw = await gitText(opts.secondaryRepoDir, [
      "rev-parse",
      "--abbrev-ref",
      "HEAD",
    ]);
    const secondaryBranch = secondaryBranchRaw === "HEAD" ? "main" : secondaryBranchRaw;
    const secondarySha = (
      await gitText(opts.secondaryRepoDir, ["rev-parse", "--verify", "HEAD^{commit}"])
    ).slice(0, 12);
    const secondaryFiles = await gitLines(opts.secondaryRepoDir, ["ls-files"]);
    const secondaryRefPath =
      secondaryFiles.find((f) => f === "src/layout.rs") ??
      secondaryFiles.find((f) => f.endsWith(".rs")) ??
      secondaryFiles.find((f) => f.endsWith(".md")) ??
      secondaryFiles[0];
    const secondaryRef = await resolveCodeRef(opts.secondaryRepoDir, {
      path: secondaryRefPath,
      range: { kind: "range", start_line: 1, end_line: 8 },
    });

    const secondaryFixtures: Array<{
      kind: ItemKind;
      status: ItemStatus;
      pinned?: boolean;
      title: string;
      body: string;
      tags: string[];
      code_refs?: CodeRefInputResolved[];
      comments: string[];
    }> = [
      {
        kind: "issue",
        status: "open",
        pinned: true,
        title: "Verify split-pane threshold behaves cleanly on ultrawide monitors",
        body: `Inspecting the layout helper in \`${opts.secondaryRepoName}\`:\n\n@ref ${secondaryRef.ref_key}`,
        tags: ["layout", "split-pane"],
        code_refs: [secondaryRef],
        comments: ["Looks crisp at 120, 140, and 220 columns."],
      },
      {
        kind: "discussion",
        status: "open",
        title: "Should focus border stay cyan when a modal overlay is open?",
        body: "Dimming background panes while keeping the active modal border bright makes focus obvious.",
        tags: ["theme", "a11y"],
        comments: ["Yes, muted background borders read much better.", "Agreed."],
      },
      {
        kind: "issue",
        status: "open",
        title: "Keyboard shortcut hint bar truncates `? help` on 70-col terminals",
        body: "Ensure global hints stay visible even when view-specific hints are dropped.",
        tags: ["footer", "narrow"],
        comments: ["Keep `q` and `?` high priority when trimming hints."],
      },
      {
        kind: "discussion",
        status: "open",
        title: "Color palette contrast check on light vs dark terminal backgrounds",
        body: "Verify ANSI yellow and light blue tags remain legible against both dark and solarized backgrounds.",
        tags: ["colors", "ux"],
        comments: [],
      },
      {
        kind: "issue",
        status: "closed",
        title: "Fix off-by-one scrollbar thumb position on single-page threads",
        body: "No scrollbar should render when `total_lines <= viewport_height`.",
        tags: ["scrollbar", "bug"],
        comments: ["Fixed by guarding scrollbar draw on overflow."],
      },
      {
        kind: "discussion",
        status: "closed",
        title: "Baseline benchmark: frame render time with 100 list items",
        body: "Average frame time stayed well below 1 ms in debug builds.",
        tags: ["perf"],
        comments: ["Closing as baseline recorded."],
      },
    ];

    let secondaryCount = 0;
    for (const sf of secondaryFixtures) {
      const author = pickPersona();
      const created = await as(author).createItem({
        repo: opts.secondaryRepoName,
        kind: sf.kind,
        title: sf.title,
        body: sf.body,
        branch: secondaryBranch,
        commit_sha: secondarySha,
        tags: sf.tags,
        code_refs: sf.code_refs ?? [],
      });
      totalCount++;
      secondaryCount++;
      if (sf.pinned) {
        await as(author).setItemPinned(created.item.id, true);
      }
      for (const c of sf.comments) {
        await as(pickPersona()).addComment({ item_id: created.item.id, body: c });
      }
      if (sf.status === "closed") {
        await as(author).setItemStatus(created.item.id, "closed");
      }
    }

    return {
      deepId,
      refsId,
      unicodeId,
      hookClosedId,
      emptyBodyId,
      githubOrSyntheticCount,
      secondaryCount,
      totalCount,
    };
  } finally {
    for (const client of clients.values()) {
      await client.close();
    }
  }
}

async function runIngestHookFlow(opts: {
  loredBin: string;
  primaryRepoName: string;
  primaryRepoDir: string;
  branch: string;
  deepId: number;
  hookClosedId: number;
}): Promise<void> {
  const bareRepoPath = path.join(BARE_DIR, `${opts.primaryRepoName}.git`);
  await $`git init --bare ${bareRepoPath}`.quiet();
  await $`git --git-dir=${bareRepoPath} config receive.shallowUpdate true`.quiet();
  await $`git -C ${opts.primaryRepoDir} push ${bareRepoPath} ${`HEAD:refs/heads/${opts.branch}`}`.quiet();
  await $`git --git-dir=${bareRepoPath} symbolic-ref HEAD ${`refs/heads/${opts.branch}`}`.quiet();
  await $`git -c clone.rejectShallow=false clone -b ${opts.branch} ${bareRepoPath} ${PUSH_WORKTREE_DIR}`.quiet();

  const oldRev = await gitText(PUSH_WORKTREE_DIR, ["rev-parse", "HEAD"]);
  const traceFile = path.join(PUSH_WORKTREE_DIR, ".lore-sandbox-hook-trace.log");

  await Bun.write(traceFile, `step=1 ref=#${opts.deepId}\n`);
  await $`git -C ${PUSH_WORKTREE_DIR} add .lore-sandbox-hook-trace.log`.quiet();
  await gitCommit(
    PUSH_WORKTREE_DIR,
    "bob",
    "bob@sandbox.local",
    `bench: capture WAL checkpoint latency trace\n\nRefs #${opts.deepId}`,
  );

  await Bun.write(
    traceFile,
    `step=1 ref=#${opts.deepId}\nstep=2 fix=#${opts.deepId}\n`,
  );
  await $`git -C ${PUSH_WORKTREE_DIR} add .lore-sandbox-hook-trace.log`.quiet();
  await gitCommit(
    PUSH_WORKTREE_DIR,
    "matti",
    "matti@sandbox.local",
    `fix: reduce burst write lock contention\n\nFixes #${opts.deepId}`,
  );

  await Bun.write(
    traceFile,
    `step=1 ref=#${opts.deepId}\nstep=2 fix=#${opts.deepId}\nstep=3 close=#${opts.hookClosedId}\n`,
  );
  await $`git -C ${PUSH_WORKTREE_DIR} add .lore-sandbox-hook-trace.log`.quiet();
  await gitCommit(
    PUSH_WORKTREE_DIR,
    "sara",
    "sara@sandbox.local",
    `docs: ratify storage retention policy\n\nFixes #${opts.hookClosedId}`,
  );

  await $`git -C ${PUSH_WORKTREE_DIR} push origin ${`HEAD:refs/heads/${opts.branch}`}`.quiet();
  const newRev = await gitText(PUSH_WORKTREE_DIR, ["rev-parse", "HEAD"]);

  const hookInput = `${oldRev} ${newRev} refs/heads/${opts.branch}\n`;
  await $`${opts.loredBin} ingest-hook --db ${DB_PATH} --repo ${opts.primaryRepoName} --git-dir ${bareRepoPath} < ${new Response(hookInput)}`;
}

async function finalizeAndVerify(opts: {
  loredBin: string;
  primaryRepoName: string;
  secondaryRepoName: string;
  deepId: number;
  refsId: number;
  hookClosedId: number;
  snippetSearchToken: string;
}): Promise<void> {
  const alice = new LoredClient(opts.loredBin, DB_PATH, "alice");
  await alice.connect();
  try {
    const deepBeforeReopen = await alice.getItem(opts.deepId);
    if (deepBeforeReopen.item.status !== "closed") {
      throw new Error(
        `expected ingest-hook to close #${opts.deepId}, got ${deepBeforeReopen.item.status}`,
      );
    }
    const actions = new Set(deepBeforeReopen.commit_links.map((l) => l.action));
    if (!actions.has("refs") || !actions.has("fixes")) {
      throw new Error(
        `expected both 'refs' and 'fixes' commit_links on #${opts.deepId}, got ${JSON.stringify(deepBeforeReopen.commit_links)}`,
      );
    }

    const hookClosed = await alice.getItem(opts.hookClosedId);
    if (hookClosed.item.status !== "closed") {
      throw new Error(
        `expected ingest-hook to close #${opts.hookClosedId}, got ${hookClosed.item.status}`,
      );
    }

    // Reopen deep thread so it stays visible in default `open` List View while retaining both commit links.
    await alice.setItemStatus(opts.deepId, "open");
    await alice.addComment({
      item_id: opts.deepId,
      body: "Reopened — still reproduces on cold cache after restart. Leaving both `Refs` and `Fixes` commit links visible for history.",
    });

    const repos = await alice.listRepos();
    if (!repos.includes(opts.primaryRepoName) || !repos.includes(opts.secondaryRepoName)) {
      throw new Error(
        `expected repos [${opts.primaryRepoName}, ${opts.secondaryRepoName}], got ${JSON.stringify(repos)}`,
      );
    }

    const commentHits = await alice.listItems({ search: DEEP_COMMENT_NEEDLE });
    if (!commentHits.some((item) => item.id === opts.deepId)) {
      throw new Error(
        `FTS5 search for '${DEEP_COMMENT_NEEDLE}' did not match deep thread #${opts.deepId}`,
      );
    }

    const snippetHits = await alice.listItems({ search: opts.snippetSearchToken });
    if (!snippetHits.some((item) => item.id === opts.refsId)) {
      throw new Error(
        `FTS5 search for '${opts.snippetSearchToken}' did not match @ref showcase #${opts.refsId}`,
      );
    }
  } finally {
    await alice.close();
  }
}

function printCheatSheet(opts: {
  profile: "debug" | "release";
  loreBin: string;
  loredBin: string;
  user: string;
  primaryRepoName: string;
  primaryRepoDir: string;
  secondaryRepoName: string;
  secondaryRepoDir: string;
  snippetSearchToken: string;
  staleShaShort: string;
  ids: NotableIds;
}): void {
  const localCmd = `${shellSingleQuote(opts.loredBin)} --db ${shellSingleQuote(DB_PATH)} --user ${shellSingleQuote(opts.user)}`;
  const launchCmd = `cd ${shellSingleQuote(opts.primaryRepoDir)} && LORE_LOCAL_CMD=${shellSingleQuote(localCmd)} LORE_CONFIG=${shellSingleQuote(CONFIG_PATH)} ${shellSingleQuote(opts.loreBin)}`;

  console.log("");
  console.log("================================================================");
  console.log(" lore visual stress-test sandbox ready");
  console.log("================================================================");
  console.log(`Profile:        ${opts.profile}`);
  console.log(`DB:             ${DB_PATH}`);
  console.log(`Primary repo:   ${opts.primaryRepoDir} (${opts.primaryRepoName})`);
  console.log(`Secondary repo: ${opts.secondaryRepoDir} (${opts.secondaryRepoName})`);
  console.log(`Bare hook repo: ${path.join(BARE_DIR, `${opts.primaryRepoName}.git`)}`);
  console.log(`Total items:    ${opts.ids.totalCount} (${opts.ids.githubOrSyntheticCount} backlog + ${opts.ids.secondaryCount} on ${opts.secondaryRepoName} + 5 targeted fixtures)`);
  console.log("");
  console.log("Notable #IDs:");
  console.log(`  #${opts.ids.deepId}  pinned, open   Deep thread (14 replies, table, fenced code, @refs, Refs + Fixes commit_links)`);
  console.log(`  #${opts.ids.refsId}  pinned, open   Multi-ext @ref showcase (.rs/.toml/.md, long line, stale @ ${opts.staleShaShort})`);
  console.log(`  #${opts.ids.unicodeId}  open           140+ char title, 6 tags, Finnish ÅÄÖ/åäö, wide emojis, long URL`);
  console.log(`  #${opts.ids.hookClosedId}  closed         Auto-closed by 'Fixes #${opts.ids.hookClosedId}' via lored ingest-hook (press 's' -> Closed)`);
  console.log(`  #${opts.ids.emptyBodyId}  open           Minimal / empty-body discussion`);
  console.log("");
  console.log("FTS5 '/' Search Tokens:");
  console.log(`  ${DEEP_COMMENT_NEEDLE}   -> deep comment inside #${opts.ids.deepId}`);
  console.log(`  ${opts.snippetSearchToken}   -> @ref snippet inside #${opts.ids.refsId}`);
  console.log("");
  console.log("Keybindings to try:");
  console.log("  a (Current/All repos)  s (Open/Closed/All)  Tab (All/Issues/Discussions)");
  console.log("  / (FTS5 search)        [/] (cycle @ref)     o (open @ref in $EDITOR)   ? (help)");
  console.log("");
  console.log("Manual re-launch command:");
  console.log(`  ${launchCmd}`);
  console.log("================================================================");
}

async function main(): Promise<void> {
  const { values } = parseArgs({
    options: {
      reset: { type: "boolean", default: false },
      offline: { type: "boolean", default: false },
      "no-launch": { type: "boolean", default: false },
      "skip-build": { type: "boolean", default: false },
      release: { type: "boolean", default: false },
      "primary-repo": { type: "string", default: "BurntSushi/ripgrep" },
      "secondary-repo": { type: "string", default: "ratatui/ratatui" },
      user: { type: "string", default: "alice" },
      help: { type: "boolean", short: "h", default: false },
    },
    strict: true,
  });

  if (values.help) {
    printUsage();
    return;
  }

  const workspaceRoot = path.resolve(import.meta.dir, "..");
  const profile: "debug" | "release" = values.release ? "release" : "debug";
  const loredBin = path.join(workspaceRoot, "target", profile, "lored");
  const loreBin = path.join(workspaceRoot, "target", profile, "lore");

  if (!values["skip-build"]) {
    if (values.release) {
      console.log("Building release workspace binaries (cargo build --workspace --release) ...");
      await $`cargo build --workspace --release`.cwd(workspaceRoot);
    } else {
      console.log("Building workspace binaries (cargo build --workspace) ...");
      await $`cargo build --workspace`.cwd(workspaceRoot);
    }
  }
  if (!(await Bun.file(loredBin).exists()) || !(await Bun.file(loreBin).exists())) {
    throw new Error(
      `Expected ${profile} binaries at ${loredBin} and ${loreBin}. Run without --skip-build.`,
    );
  }

  if (values.reset) {
    console.log(`Wiping ${SANDBOX_DIR} (--reset) ...`);
    await rm(SANDBOX_DIR, { recursive: true, force: true });
  } else {
    // Always rebuild DB, bare hook repo, and push worktree cleanly so IDs stay deterministic.
    await rm(DB_PATH, { force: true });
    await rm(`${DB_PATH}-wal`, { force: true });
    await rm(`${DB_PATH}-shm`, { force: true });
    await rm(BARE_DIR, { recursive: true, force: true });
    await rm(PUSH_WORKTREE_DIR, { recursive: true, force: true });
  }

  await mkdir(REPOS_DIR, { recursive: true });
  await mkdir(BARE_DIR, { recursive: true });

  let isOffline = values.offline;
  let primaryRepoName: string;
  let primaryRepoDir: string;
  let secondaryRepoName: string;
  let secondaryRepoDir: string;

  if (isOffline) {
    const offline = await createOfflineRepos();
    primaryRepoName = offline.primaryRepoName;
    primaryRepoDir = offline.primaryRepoDir;
    secondaryRepoName = offline.secondaryRepoName;
    secondaryRepoDir = offline.secondaryRepoDir;
  } else {
    try {
      const p = await cloneOrReuseRepo(values["primary-repo"]);
      const s = await cloneOrReuseRepo(values["secondary-repo"]);
      primaryRepoName = p.name;
      primaryRepoDir = p.dir;
      secondaryRepoName = s.name;
      secondaryRepoDir = s.dir;
    } catch (err) {
      console.error(
        `Online clone failed (${String(err)}); falling back to offline synthetic repos.`,
      );
      isOffline = true;
      const offline = await createOfflineRepos();
      primaryRepoName = offline.primaryRepoName;
      primaryRepoDir = offline.primaryRepoDir;
      secondaryRepoName = offline.secondaryRepoName;
      secondaryRepoDir = offline.secondaryRepoDir;
    }
  }

  const inspection = await inspectPrimaryRepo(primaryRepoDir, isOffline);
  console.log(
    `Seeding ${DB_PATH} across '${primaryRepoName}' (${inspection.branch}@${inspection.shortSha}) and '${secondaryRepoName}' ...`,
  );

  const ids = await seedDatabase({
    loredBin,
    primaryRepoName,
    primaryRepoDir,
    secondaryRepoName,
    secondaryRepoDir,
    primarySlug: values["primary-repo"],
    isOffline,
    inspection,
  });

  console.log("Pushing hook commits to bare repo and running lored ingest-hook ...");
  await runIngestHookFlow({
    loredBin,
    primaryRepoName,
    primaryRepoDir,
    branch: inspection.branch,
    deepId: ids.deepId,
    hookClosedId: ids.hookClosedId,
  });

  console.log("Reopening deep thread and verifying FTS5 + commit_links ...");
  await finalizeAndVerify({
    loredBin,
    primaryRepoName,
    secondaryRepoName,
    deepId: ids.deepId,
    refsId: ids.refsId,
    hookClosedId: ids.hookClosedId,
    snippetSearchToken: inspection.snippetSearchToken,
  });

  printCheatSheet({
    profile,
    loreBin,
    loredBin,
    user: values.user,
    primaryRepoName,
    primaryRepoDir,
    secondaryRepoName,
    secondaryRepoDir,
    snippetSearchToken: inspection.snippetSearchToken,
    staleShaShort: inspection.staleRef.commit_sha.slice(0, 7),
    ids,
  });

  if (values["no-launch"]) {
    return;
  }

  const localCmd = `${shellSingleQuote(loredBin)} --db ${shellSingleQuote(DB_PATH)} --user ${shellSingleQuote(values.user)}`;
  const child = Bun.spawn([loreBin], {
    cwd: primaryRepoDir,
    env: {
      ...process.env,
      LORE_LOCAL_CMD: localCmd,
      LORE_CONFIG: CONFIG_PATH,
    },
    stdin: "inherit",
    stdout: "inherit",
    stderr: "inherit",
  });
  const exitCode = await child.exited;
  process.exit(exitCode);
}

await main();
