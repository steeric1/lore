# Architecture & Wire Protocol

This document describes how `lore`, `lored`, OpenSSH, SQLite, and bare Git repositories fit together, along with the complete NDJSON wire protocol and V1 design boundaries.

Back to [README.md](../README.md).

## System Overview

| Component | Location | Role |
| :--- | :--- | :--- |
| `lore` CLI / TUI | Developer machine | Detects local Git context, resolves local `@ref` snapshots, runs `$EDITOR` handoffs, sends NDJSON requests over `ssh -T -o BatchMode=yes` (or `LORE_LOCAL_CMD`) |
| OpenSSH transport | VPS `authorized_keys` | Authenticates the developer's key and invokes forced `command="lored --db ... --user <name> --repos-dir ..."` |
| `lored serve` | VPS (per SSH session) | Reads compact NDJSON from `stdin`, enforces author-only edit/delete checks, runs SQLite queries, writes responses to `stdout`, logs diagnostics to `stderr` |
| SQLite database | `/var/lib/lore/lore.db` | Single-file persistence in `WAL` mode with `FTS5` full-text index |
| Bare Git repos | `/srv/git/<repo>.git` | Serve fallback `@ref` reads via `--repos-dir` and invoke `lored ingest-hook` from `hooks/post-receive` |

### Request Paths

1. **Interactive / CLI path:** `lore` → `SshClient` (`stdin`/`stdout` pipes) → `ssh -T -o BatchMode=yes` → `lored serve` → SQLite (`WAL`).
2. **Hook ingestion path:** `git push` → bare repo `hooks/post-receive` → `lored ingest-hook --db ... --repo ... --git-dir ...` → SQLite (`WAL`).
3. **Digest path:** `cron` → `lored digest --db ... --since 24h --format slack-mrkdwn` (or remotely via `lore digest`).

### TUI Threading Model

`lore` uses synchronous OS threads rather than `tokio`:

- **UI thread (`crates/client/src/tui/mod.rs`):** Runs `ratatui`, polls Crossterm events every `50ms`, drains non-blocking worker events, renders from cached `RenderedThread` lines, and temporarily suspends raw mode / alternate screen for `$EDITOR`.
- **Worker thread (`crates/client/src/tui/worker.rs`):** Owns `Option<SshClient>`, receives `WorkerRequest` messages over `std::sync::mpsc`, executes all transport RPCs and local Git staleness checks, and emits `WorkerEvent` values back to the UI. Stale responses are suppressed using monotonic `seq: u64` counters.

---

## NDJSON Wire Protocol

Defined in [crates/protocol/src/wire.rs](../crates/protocol/src/wire.rs) and [crates/protocol/src/types.rs](../crates/protocol/src/types.rs). Current `PROTOCOL_VERSION = 1`.

### Framing Rules

- **Encoding:** One compact JSON object per line terminated with `\n` (no pretty-printing; decoder strips trailing `\r\n`).
- **Flushing:** Both client and server call `.flush()` immediately after writing every line.
- **Stream separation:** `lored serve` writes only NDJSON responses to `stdout`; all logs and internal errors go to `stderr`.
- **Correlation:** Every request envelope carries `req_id: u64` (client increments monotonically starting at `1`); the server echoes the same `req_id` on its response (or `0` when malformed JSON has no valid `req_id`).
- **Mandatory handshake:** The first message on every connection must be `hello`. Sending any other request before handshake returns `invalid_request`. A mismatched `protocol_version` returns `version_mismatch`.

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
| `hello_ok` | `server_version: u32`, `user: String` |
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
| `forbidden` | Non-author attempted to edit or delete an item/comment |
| `ref_too_large` | Code reference exceeds `MAX_CODE_REF_LINES` (`60`) |
| `ref_resolution_failed` | Server fallback could not resolve repo, commit, UTF-8 file, or line range |
| `internal_error` | Database, I/O, or unexpected internal failure (details logged to `stderr` only) |

---

## SQLite Storage Design

Implemented in [crates/server/src/db.rs](../crates/server/src/db.rs) using `rusqlite` with `features = ["bundled"]`.

### Connection & Concurrency Settings

- `busy_timeout = 5000` (5 seconds)
- `journal_mode = WAL` (initialized inside a bounded 5-second jittered retry loop to handle concurrent process startup on a new DB)
- `foreign_keys = ON`
- `PRAGMA user_version = 1` (`SCHEMA_VERSION = 1`), migrated inside `BEGIN IMMEDIATE`
- All write transactions use `TransactionBehavior::Immediate` (`BEGIN IMMEDIATE`) so concurrent writers wait on `busy_timeout` instead of failing on deferred read-to-write lock upgrades.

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

---

## Explicit V1 Non-Goals

Intentionally excluded to keep `lore` minimal:

- Assignees, milestones, sprints, due dates, or priority levels.
- File or image uploads (plain text and Markdown only).
- Complex RBAC or per-repo permissions (all authenticated SSH users can create, reply, tag, pin, and close/reopen; editing/deleting is restricted to the original author).
- Real-time push / WebSocket-style live updates (manual `R` refresh + auto-refresh on mutations).
- Embedded multi-line rich text editor inside the TUI (bodies and replies use `$EDITOR`).
