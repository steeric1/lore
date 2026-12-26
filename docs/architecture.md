# Architecture & Wire Protocol

This document describes how `lore`, `lored`, `lore-web`, OpenSSH, SQLite, and bare Git repositories fit together, along with the complete NDJSON wire protocol and V1 design boundaries.

Back to [README.md](../README.md).

## System Overview

| Component | Location | Role |
| :--- | :--- | :--- |
| `lore` CLI / TUI | Developer machine | Detects local Git context, resolves local `@ref` snapshots, runs `$EDITOR` handoffs, sends NDJSON requests over `ssh -T -o BatchMode=yes` (or `LORE_LOCAL_CMD`) |
| OpenSSH transport | VPS `authorized_keys` | Authenticates the developer's key and invokes forced `command="lored --db ... --user <name> --repos-dir ..."` |
| `lored serve` | VPS (per SSH session) | Reads compact NDJSON from `stdin`, enforces author-only edit/delete checks, runs SQLite queries, writes responses to `stdout`, logs diagnostics to `stderr` |
| SQLite database | `/var/lib/lore/lore.db` | Single-file persistence in `WAL` mode with `FTS5` full-text index |
| Bare Git repos | `/srv/git/<repo>.git` | Serve fallback `@ref` reads (and `lore-web` staleness checks) via `--repos-dir` and invoke `lored ingest-hook` (single-VPS) or `lore-hook` (split-VPS) from `hooks/post-receive` |
| `lore-hook` (optional) | Git VPS (split-host) | Lightweight `post-receive` forwarder (no SQLite, `lore-server`, or `tokio`) that walks new commits locally and streams `HookPushRequest` NDJSON over one-way SSH to `lored ingest-push` |
| `lore-web` (optional) | VPS or local host | Strictly read-only (`GET`/`HEAD`), mobile-first zero-JS HTTP companion (`axum` + `maud`) reading SQLite via `ReadOnlyStore` and optional bare repos via `--repos-dir` |

### Request Paths

1. **Interactive / CLI path:** `lore` → `SshClient` (`stdin`/`stdout` pipes) → `ssh -T -o BatchMode=yes` → `lored serve` → SQLite (`WAL`).
2. **Local hook ingestion path (single-VPS):** `git push` → bare repo `hooks/post-receive` → `lored ingest-hook --db ... --repo ... --git-dir ...` → SQLite (`WAL`).
3. **Remote hook ingestion path (split-VPS):** `git push` → `git-vps` `hooks/post-receive` → `lore-hook` → one-way `ssh -T -o BatchMode=yes -o ConnectTimeout=5` → `lore-vps` forced `lored ingest-push --db ...` → SQLite (`WAL`).
4. **Digest path:** `cron` → `lored digest --db ... --since 24h --format slack-mrkdwn` (or remotely via `lore digest`).
5. **Read-only web path:** Browser (behind TLS/auth reverse proxy) → `lore-web` (`GET`/`HEAD` only, `axum` + `maud`) → `ReadOnlyStore` (`SQLITE_OPEN_READ_ONLY`, `query_only = ON`) + optional `check_code_refs_staleness_bare`.

In V1 split-VPS deployments where `--repos-dir` is absent on `lore-vps`, developers resolve `@ref` snapshots and staleness badges locally inside their Git clones, server-side `--repos-dir` fallback is unavailable, and `lore-web` omits `@ref` staleness badges (remote staleness tracking via pushed file paths may be added in a future schema version).

### TUI Threading Model

`lore` and `lored` use synchronous OS threads rather than `tokio` (`tokio` is isolated strictly to `lore-web`). The interactive TUI coordinates **4 cooperating threads**:

- **UI thread (`crates/client/src/tui/mod.rs`):** Runs an event-driven `std::sync::mpsc` `LoopEvent` loop (`recv_timeout` up to `250ms` idle fallback or next state deadline), woken immediately by background callbacks. Drains up to `64` batched events per frame, renders `ratatui` from cached `RenderedThread` lines (`ThreadRenderCache`), and cleanly suspends raw mode, mouse capture, and alternate screen for `$EDITOR`.
- **Input reader thread (`InputReader` in `crates/client/src/tui/mod.rs`):** Polls Crossterm events every `20ms` and forwards `LoopEvent::Terminal(Event)` to the UI loop. Stopped before `$EDITOR` suspend so the editor owns `stdin`, then respawned on resume.
- **Transport worker thread (`TuiWorker` in `crates/client/src/tui/worker.rs`):** Owns `Option<SshClient>`, receives `WorkerRequest` messages over `std::sync::mpsc`, skips/coalesces superseded `PreviewPane` fetches in its backlog, drops stale queued reads while disconnected, executes all transport RPCs and local Git staleness checks, emits `WorkerEvent` values (including `Disconnected { message, timed_out, source }`; stale responses suppressed via monotonic `seq: u64` counters), and invokes the UI wake callback. `TuiWorker::shutdown()` sets an `AtomicBool` cancel flag so hung `ssh` child processes are killed promptly (`<= 50ms`) instead of waiting for the full RPC timeout.
- **Cross-platform `SshClient` timeouts (`crates/client/src/transport.rs`):** Spawns a dedicated `stdout` reader thread feeding an `std::sync::mpsc` channel alongside the `stderr` drain thread (no Unix-only syscalls, no `tokio`). Both session connect+`hello`/`hello_ok` and each individual RPC share a single configurable deadline (`timeout_secs` / `LORE_TIMEOUT_SECS`, default `12s`). On timeout, the child process is killed and reaped immediately, with bounded thread joining so leaked grandchild FDs cannot hang the client. Transport keepalives and `ControlMaster` multiplexing stay strictly outside `lore`'s scope (configured in OpenSSH).
- **Backoff & write safety (`crates/client/src/tui/state.rs`):** On disconnect/timeout, the TUI enters sticky-red backoff (`2s → 4s → 8s → 16s → 30s`, double-`R` to skip remaining cooldown without resetting curve position, manual-only after the 5th failure; only `hello_ok` resets the budget). Connected reads exceeding the `1.5s` grace period show yellow `◌ waiting…`. Timed-out write RPCs are never replayed automatically; `$EDITOR` drafts are preserved on disk and inline writes warn the user to verify after reconnecting.
- **Syntax-highlight worker (`HighlightWorker` in `crates/client/src/tui/highlight.rs`):** Asynchronously highlights `@ref` snippet cards and fenced Markdown code blocks with `syntect` (256-entry FIFO cache). Uncached blocks render plain text immediately and wake the UI thread to upgrade in place when highlighting completes.

---

## Read-Only Web Companion (`lore-web`)

Implemented in [crates/web](../crates/web) (`axum` + `tokio` + `maud` + `pulldown-cmark` + `ammonia` + `syntect`). See [DESIGN.md](../DESIGN.md) for layout, color tokens, and mobile ergonomics.

### Routes & Response Headers

- **`GET`/`HEAD` only:**
  - `/` — Filterable, searchable, paginated List View (`25` items/page via `ItemPage`).
  - `/items/{id}` — Thread View with `?back=...` navigation validated by `sanitize_back_url` (allows only `/` or `/?...` with no CR/LF).
  - `/style.css` — Single embedded stylesheet (`include_str!("../static/style.css")`).
  - `/healthz` — Read-only SQLite probe (`200 ok` / `503 unavailable`).
  - Fallback — Styled `404` page.
- **Security headers** applied to every response:
  - `X-Content-Type-Options: nosniff`
  - `Referrer-Policy: no-referrer`
  - `Content-Security-Policy: default-src 'none'; style-src 'self' 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'`

### Safe Markdown & Blocking Isolation

- **Sanitization order (`crates/web/src/markdown.rs`):** `pulldown-cmark` extracts fenced code blocks to `syntect`-escaped HTML behind collision-free sentinels, `ammonia` sanitizes all remaining Markdown HTML (stripping `<img>`, `<script>`, `javascript:`, `on*` handlers, and inline styles), tables are wrapped in `.table-scroll`, and only then are the `syntect`-escaped blocks spliced back in.
- **Blocking isolation:** All SQLite reads (`ReadOnlyStore`), optional bare-repo staleness checks (`check_code_refs_staleness_bare`), and startup `syntect` asset pre-warming run on `tokio::task::spawn_blocking`.

---

## NDJSON Wire Protocol

Defined in [crates/protocol/src/wire.rs](../crates/protocol/src/wire.rs) and [crates/protocol/src/types.rs](../crates/protocol/src/types.rs). Current `PROTOCOL_VERSION = 1`.

### Framing Rules

- **Encoding:** One compact JSON object per line terminated with `\n` (no pretty-printing; decoder strips trailing `\r\n`).
- **Flushing:** Both client and server call `.flush()` immediately after writing every line.
- **Stream separation:** `lored serve` writes only NDJSON responses to `stdout`; all logs and internal errors go to `stderr`.
- **Correlation:** Every request envelope carries `req_id: u64` (client increments monotonically starting at `1`); the server echoes the same `req_id` on its response (or `0` when malformed JSON has no valid `req_id`).
- **Mandatory handshake:** The first message on every connection must be `hello`. Sending any other request before handshake returns `invalid_request`. A mismatched `protocol_version` returns `version_mismatch`. On success, `hello_ok` also advertises any configured server `allowed_origin_hosts` (from `lored.toml` or `--allowed-origin-hosts`).

Example exchange:

```json
{"req_id":1,"type":"hello","protocol_version":1}
{"req_id":1,"type":"hello_ok","server_version":1,"user":"alice"}
{"req_id":2,"type":"get_item","id":42}
{"req_id":2,"type":"item_detail","detail":{"item":{...},"tags":[...],"code_refs":[...],"comments":[...],"commit_links":[...]}}
```

### `Request` Variants (14)

Envelope shape: `{"req_id": <u64>, "type": "<snake_case>", ...}`.

| `type` | Fields | Notes |
| :--- | :--- | :--- |
| `hello` | `protocol_version: u32` | Must be first message |
| `list_repos` | — | Distinct repo names sorted ascending |
| `list_items` | `filter?: ListItemsFilter` | Optional `repo`, `status`, `kind`, `tag`, `search`, `limit` |
| `get_item` | `id: i64` | Full `ThreadDetail` |
| `create_item` | `repo`, `kind`, `title`, `body`, `branch?`, `commit_sha?`, `tags?`, `code_refs?` | Resolves any `Unresolved` refs via `--repos-dir` |
| `update_item` | `id`, `title?`, `body?`, `kind?`, `code_refs?` | Author-only (`forbidden` otherwise) |
| `delete_item` | `id` | Author-only (not exposed in V1 CLI/TUI) |
| `set_item_status` | `id`, `status` | Any authenticated user (`open` / `closed`) |
| `set_item_pinned` | `id`, `pinned` | Any authenticated user |
| `set_item_tags` | `id`, `tags` | Replaces normalized tags |
| `add_comment` | `item_id`, `body`, `code_refs?` | Any authenticated user |
| `update_comment` | `id`, `body`, `code_refs?` | Author-only (`forbidden` otherwise) |
| `delete_comment` | `id` | Author-only (not exposed in V1 CLI/TUI) |
| `digest` | `since_secs: u64`, `repo?` | Activity report since `now - since_secs` |

`CodeRefInput` is tagged by `"state": "resolved" | "unresolved"`.

### `Response` Variants (8)

Envelope shape: `{"req_id": <u64>, "type": "<snake_case>", ...}`.

| `type` | Fields |
| :--- | :--- |
| `hello_ok` | `server_version: u32`, `user: String`, `allowed_origin_hosts?: Vec<String>` *(omitted when empty)* |
| `repos` | `repos: Vec<String>` |
| `items` | `items: Vec<ItemSummary>` |
| `item_detail` | `detail: ThreadDetail` |
| `comment_detail` | `comment: CommentDetail` |
| `deleted` | `id: i64` |
| `digest` | `report: DigestReport` |
| `error` | `code: ErrorCode`, `message: String` |

### `ErrorCode` Values (7)

| Code | Meaning |
| :--- | :--- |
| `version_mismatch` | Client `protocol_version` != server `PROTOCOL_VERSION` |
| `invalid_request` | Malformed JSON, missing handshake, bad field/tag/repo/duration |
| `not_found` | Requested item or comment ID does not exist |
| `forbidden` | Non-author attempted to edit/delete an item or comment, or `lored ingest-push --repo` rejected a disallowed repository |
| `ref_too_large` | Code reference exceeds `MAX_CODE_REF_LINES` (`60`) |
| `ref_resolution_failed` | Server fallback could not resolve repo, commit, UTF-8 file, or line range |
| `internal_error` | Database, I/O, or unexpected internal failure (details logged to `stderr` only) |

---

## Remote Hook Wire Protocol (`HOOK_PROTOCOL_VERSION = 1`)

Defined in [crates/protocol/src/hook.rs](../crates/protocol/src/hook.rs) independently of `PROTOCOL_VERSION` and the developer `Request`/`Response` enums:

- **Why separate:** Evolving hook ingestion never forces developer `lore` upgrades, and `lored ingest-push` enforces least privilege at the type and subcommand boundary (it never enters `lored serve`, requires no `--user`, ignores `--repos-dir`, and rejects developer RPCs such as `hello` or `delete_item` with `invalid_request`).
- **Framing:** Compact `\n`-terminated NDJSON flushed after every line, streamed over a single one-way SSH session from `lore-hook` to `lored ingest-push`. `protocol_version` is carried inline in each request to avoid an extra handshake RTT.
- **Request (`HookPushRequest`):** `{"protocol_version":1,"repo":"billing","commits":[{"sha":"...","author":"...","summary":"...","message":"..."}]}`.
- **Response (`HookPushResponse`):**
  - `{"type":"ingest_ok","server_version":1,"stats":{"inserted_links":...,"duplicate_links":...,"closed_items":...,"skipped_missing_items":...}}`
  - `{"type":"error","code":"<ErrorCode>","message":"..."}`
- **Bounds:** `MAX_HOOK_COMMITS_PER_BATCH = 200`, `MAX_HOOK_LINE_BYTES = 1 MiB` (bounded reader on `lored`), `MAX_HOOK_BATCHES_PER_SESSION = 500`, `MAX_HOOK_AUTHOR_BYTES = 256`, `MAX_HOOK_SUMMARY_BYTES = 1 KiB`, `MAX_HOOK_MESSAGE_BYTES = 64 KiB`, sender target batch size `512 KiB`, default `--max-commits = 2000`.
- **Optional repo pinning:** `lored ingest-push --repo <name>` rejects payloads targeting any other repo with `forbidden`.

---

## SQLite Storage Design

Implemented in [crates/server/src/db.rs](../crates/server/src/db.rs) using `rusqlite` with `features = ["bundled"]`.

### Connection & Concurrency Settings

- `busy_timeout = 5000` (5 seconds)
- `journal_mode = WAL` (initialized inside a bounded 5-second jittered retry loop to handle concurrent process startup on a new DB)
- `foreign_keys = ON`
- `PRAGMA user_version = 1` (`SCHEMA_VERSION = 1`), migrated inside `BEGIN IMMEDIATE`
- All write transactions use `TransactionBehavior::Immediate` (`BEGIN IMMEDIATE`) so concurrent writers wait on `busy_timeout` instead of failing on deferred read-to-write lock upgrades.
- **`ReadOnlyStore` (for companion readers like `lore-web`):** Opens with `OpenFlags::SQLITE_OPEN_READ_ONLY`, `busy_timeout = 5000`, `foreign_keys = ON`, and `PRAGMA query_only = ON`. Never runs migrations or changes `journal_mode`; rejects uninitialized (`user_version == 0`) or newer (`user_version > SCHEMA_VERSION`) databases. Exposes `check_health`, `list_repos`, `list_items_page` (returning `ItemPage`), and `get_item`.
- **Bare-repo staleness check:** `check_code_refs_staleness_bare` in [crates/server/src/git_ref.rs](../crates/server/src/git_ref.rs) compares stored `@ref` snapshots against `HEAD` in `<repos-dir>/<repo>.git` for `lore-web` (non-fatal; returns empty map if the bare repo is absent or unreadable).

### Tables

| Table | Purpose & Key Constraints |
| :--- | :--- |
| `items` | Global autoincrement `#ID`, `repo`, `kind` (`issue`\|`discussion`), `status` (`open`\|`closed`), `pinned` (`0`\|`1`), `title`, `body`, `author`, nullable `branch`/`commit_sha`, UTC ISO-8601 `created_at`/`updated_at`. Sorted `pinned DESC, updated_at DESC, id DESC`. |
| `comments` | Replies linked to `items(id)` with `ON DELETE CASCADE`, `author`, `body`, timestamps. |
| `item_tags` | `(item_id, tag)` primary key with `ON DELETE CASCADE`. Tags normalized lowercase `[a-z0-9-_]`, max `64` chars. |
| `code_refs` | Immutable snapshots attached to `item_id` and nullable `comment_id` (`ON DELETE CASCADE`): `ref_key`, `commit_sha`, `path`, `start_line`, `end_line`, nullable `highlight_line`, `content`. |
| `commit_links` | Hook-ingested commits (`item_id`, `repo`, `commit_sha`, `author`, `summary`, `action` `refs`\|`fixes`, `created_at`) with `UNIQUE (item_id, repo, commit_sha)` for idempotent ingestion. |
| `items_fts` | FTS5 virtual table (`tokenize = 'unicode61'`) indexing `repo`, `title`, `body`, `comments_text`, and `code_refs_text` with `item_id UNINDEXED`. Updated transactionally via `sync_item_fts`. |

### FTS5 Query Sanitization

`build_fts_query` converts raw user search input into safe FTS5 `MATCH` syntax:

- Balanced double-quoted phrases match literally (`"exact phrase"`).
- Unquoted tokens become prefix queries (`"token"*`).
- Tokens without alphanumeric characters are dropped so punctuation never causes FTS5 syntax errors.
- `is_fts5_syntax_error` provides a defensive fallback in `ReadOnlyStore::list_items_page` so any unexpected FTS5 syntax error returns an empty `ItemPage` instead of a `500` error.

---

## Explicit V1 Non-Goals

Core write workflows remain strictly CLI/TUI over SSH (`lore-web` is an optional read-only viewer). Intentionally excluded to keep `lore` minimal:

- Assignees, milestones, sprints, due dates, or priority levels.
- File or image uploads (plain text and Markdown only).
- Complex RBAC or per-repo permissions (all authenticated SSH users can create, reply, tag, pin, and close/reopen; editing/deleting is restricted to the original author).
- Web-based authentication, comment forms, or write UI.
- Real-time push / WebSocket-style live updates (manual `R` refresh + auto-refresh on mutations).
- Embedded multi-line rich text editor inside the TUI (bodies and replies use `$EDITOR`).
