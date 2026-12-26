# `lore` — Lightweight Issue & Discussion Tracker for Bare Git Repos

> [!NOTE]
> This document is the **original V1 design specification** written before implementation. For up-to-date, living documentation covering `lore-hook`, `lore-web`, setup helpers, and `allowed_origin_hosts`, see [docs/architecture.md](docs/architecture.md), [docs/user-guide.md](docs/user-guide.md), and [DESIGN.md](DESIGN.md).

## 1. Overview

`lore` is a fast, terminal-native issue and discussion tracker designed for a small engineering team using bare Git repositories hosted on a VPS. It adds searchable, persistent code context (bugs, ideas, architectural decisions, and inline code references) without migrating to GitHub or running a web server.

- **Client (`lore`):** Local Rust binary providing both an interactive Ratatui TUI and fast CLI subcommands. Auto-detects local Git context (repo, branch, HEAD commit) and delegates long-form writing to `$EDITOR`.
- **Server (`lored`):** Single static Rust binary on the VPS backed by SQLite (with FTS5). Speaks compact NDJSON over `stdin`/`stdout` via OpenSSH—no HTTP ports, no custom auth, no background daemon required.

### Core Design Principles

1. **Low-friction capture:** Logging an idea mid-coding takes seconds via CLI or TUI.
2. **Global `#ID` sequence:** Every item gets one unique integer ID across all repositories (`#42`), so `lore 42` and commit hooks work unambiguously from anywhere.
3. **Immutable code context:** `@ref` code snippets are snapshotted on save so rebases, squashes, or unpushed branches never break historical threads.
4. **Zero bureaucracy:** No sprints, assignees, priorities, or web UI bloat.

### Explicit Non-Goals (V1)

Do **not** implement any of the following in V1:

- Assignees, milestones, sprints, due dates, or priority levels.
- File or image uploads (plain text and Markdown only).
- Complex RBAC or per-repo permissions (all authenticated SSH users can create, reply, tag, pin, and close/reopen; editing/deleting is restricted to the original author).
- Real-time push notifications or WebSocket-style live updates (manual `R` refresh + auto-refresh on mutations).
- Multi-line rich text editing inside the TUI (use `$EDITOR` for bodies and replies; inline inputs are only for search, tags, and single-line prompts).

---

## 2. Architecture & Transport

### Cargo Workspace Layout

```text
.
├── Cargo.toml           # Workspace root
├── SPEC.md
├── AGENTS.md
└── crates/
    ├── protocol/        # Shared NDJSON Request/Response types, DTOs, protocol version
    ├── server/          # `lored` binary (NDJSON stdio loop, SQLite + FTS5, hook & digest subcommands)
    └── client/          # `lore` binary (clap CLI, Ratatui TUI, SSH transport, local git helpers)
```

### SSH NDJSON Transport

- The client spawns the system `ssh` binary once per session:
    ```bash
    ssh -T -o BatchMode=yes <host> lored
    ```
- Framing is **NDJSON**: one compact JSON object per line terminated by `\n`, flushed immediately after every write.
- Every request includes a client-generated monotonic `req_id: u64`; the server echoes `req_id` in the corresponding response.
- **Handshake:** The first message of every session is `Hello { protocol_version: u32 }`. The server responds with `HelloOk { server_version: u32, user: String }` or `Error { code: "version_mismatch", message: String }`.
- **Identity:** Determined server-side via `--user <name>` (set via OpenSSH `authorized_keys` forced commands on the VPS, e.g., `command="lored --db /var/lib/lore/lore.db --user alice"`), falling back to `$USER` for local development.
- **Disconnect handling:** EOF on `stdout` transitions the TUI into a non-fatal disconnected banner (`Disconnected — press R to reconnect`) without losing UI state.

### Client Configuration (`~/.config/lore/config.toml`)

```toml
host = "lore@vps.example.com"
remote_cmd = "lored" # optional; ignored if server uses forced command
```

Environment override `LORE_HOST` takes precedence over `config.toml`. For local testing, `LORE_LOCAL_CMD` (e.g., `./target/debug/lored --db /tmp/test.db --user dev`) bypasses `ssh` and spawns the server binary directly.

### Local Git Context Detection

When launched inside a Git working tree, the client inspects:

- **Repo name:** Derived from `git remote get-url origin` (stripping trailing `.git` and taking the final path segment, e.g., `ssh://vps/srv/git/billing.git` -> `billing`). Falls back to the top-level directory name if no `origin` remote exists. If outside any Git repo, defaults to `All Repos`.
- **Branch:** `git rev-parse --abbrev-ref HEAD`
- **Commit:** `git rev-parse --short=12 HEAD` (and full SHA internally for `git show` resolution)

---

## 3. Data Model (SQLite)

Configure SQLite on every connection with:

- `PRAGMA journal_mode = WAL;`
- `PRAGMA busy_timeout = 5000;`
- `PRAGMA foreign_keys = ON;`

### Tables

1. **`items`**
    - `id INTEGER PRIMARY KEY AUTOINCREMENT` (global `#ID`)
    - `repo TEXT NOT NULL`
    - `kind TEXT NOT NULL CHECK (kind IN ('issue', 'discussion'))`
    - `status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed'))`
    - `pinned INTEGER NOT NULL DEFAULT 0`
    - `title TEXT NOT NULL`
    - `body TEXT NOT NULL DEFAULT ''`
    - `author TEXT NOT NULL`
    - `branch TEXT` (nullable)
    - `commit_sha TEXT` (nullable)
    - `created_at TEXT NOT NULL` (ISO-8601 UTC)
    - `updated_at TEXT NOT NULL` (ISO-8601 UTC; bumped on edit, comment, status change, or commit link)

2. **`comments`**
    - `id INTEGER PRIMARY KEY AUTOINCREMENT`
    - `item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE`
    - `author TEXT NOT NULL`
    - `body TEXT NOT NULL`
    - `created_at TEXT NOT NULL`
    - `updated_at TEXT NOT NULL`

3. **`item_tags`**
    - `item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE`
    - `tag TEXT NOT NULL` (normalized lowercase, trimmed, `[a-z0-9-_]`)
    - `PRIMARY KEY (item_id, tag)`

4. **`code_refs`**
    - `id INTEGER PRIMARY KEY AUTOINCREMENT`
    - `item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE`
    - `comment_id INTEGER REFERENCES comments(id) ON DELETE CASCADE` (`NULL` if attached to item body)
    - `ref_key TEXT NOT NULL` (exact `@ref` target string as written, e.g. `src/sync.rs:112-128`)
    - `commit_sha TEXT NOT NULL` (resolved commit SHA)
    - `path TEXT NOT NULL` (repo-relative POSIX path)
    - `start_line INTEGER NOT NULL` (1-indexed, inclusive)
    - `end_line INTEGER NOT NULL` (1-indexed, inclusive)
    - `highlight_line INTEGER` (nullable; set for single-line refs)
    - `content TEXT NOT NULL` (exact sliced lines joined by `\n`)

5. **`commit_links`**
    - `id INTEGER PRIMARY KEY AUTOINCREMENT`
    - `item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE`
    - `repo TEXT NOT NULL`
    - `commit_sha TEXT NOT NULL`
    - `author TEXT NOT NULL`
    - `summary TEXT NOT NULL` (first line of commit message)
    - `action TEXT NOT NULL CHECK (action IN ('refs', 'fixes'))`
    - `created_at TEXT NOT NULL`
    - `UNIQUE (item_id, repo, commit_sha)` (ensures idempotent hook ingestion)

6. **Full-Text Search (`items_fts`)**
    - SQLite FTS5 virtual table indexing `item_id`, `repo`, `title`, `body`, concatenated `comments`, and `code_refs.content` (or separate synced FTS table updated transactionally on writes).
    - Search supports filtering by `repo` (optional), `status` (optional), `kind` (optional), and `tag` (optional).

---

## 4. `@ref` Code Snippet Snapshotting

### Syntax

Users can reference code in two ways:

1. **CLI flag:** `lore new --ref src/sync.rs:112-128 "Retry loop drops backoff"` (repeatable `--ref`). Automatically appends `@ref src/sync.rs:112-128` to the body.
2. **Inline directive in Markdown (item body or comment):** A standalone line matching:
    - `@ref <path>:<line>` — Single-line reference. Captures `line - 3` through `line + 3` (clamped to file bounds) and sets `highlight_line = <line>`.
    - `@ref <path>:<start>-<end>` — Explicit inclusive range (`highlight_line = None`).
    - `@ref <commit>:<path>:<line|start-end>` — Explicit commit override instead of current `HEAD`.

### Resolution & Guardrails

- **Max lines:** Reject or truncate any single ref exceeding **60 lines** with a clear user-facing error before submitting.
- **Resolution order:**
    1. Client resolves locally via `git show <commit>:<path>` (defaulting `<commit>` to `HEAD`, keeping the commit SHA accurate; warn if the referenced file has uncommitted modifications or resolve from `HEAD` consistently).
    2. If the client is outside the repo or doesn't have the explicit `<commit>` locally, the client sends the unresolved ref to `lored`, which attempts fallback resolution from `--repos-dir /srv/git/<repo>.git` via `git --git-dir=... show`.
    3. On submit from `$EDITOR`, if any `@ref` fails to resolve (bad path or out-of-range line), **do not discard the draft**; preserve the temp file and notify the user (with an option to re-open `$EDITOR` showing the error as a comment at the top).

### TUI Rendering & Interaction

- Inline `@ref` lines in Thread View are rendered as bordered snippet cards:
    - Header: `<path>:<start>-<end>  @ <short_sha>`
    - Optional staleness badge: when viewing inside a matching local repo, compare snippet against current local `HEAD` and show `[changed since <short_sha>]` if the lines differ.
    - Body: muted right-aligned line numbers (`112 │ ...`) + syntax-highlighted code (`syntect` by file extension), with subtle highlight styling on `highlight_line`.
- Pressing `o` in Thread View opens the focused code ref directly in `$EDITOR` (`$EDITOR +<line> <path>`) when inside the matching local repo.

---

## 5. CLI Interface (`lore`)

| Command            | Behavior                                                                                                                                                                                                                                                       |
| :----------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `lore`             | Launches the interactive TUI scoped to the current Git repo (or All Repos outside a repo).                                                                                                                                                                     |
| `lore <id>`        | Opens the TUI directly to thread `#<id>` (if stdout is not a TTY, prints the thread as plain Markdown to stdout).                                                                                                                                              |
| `lore new <title>` | Creates an `issue` immediately with current repo/branch/commit. Flags: `-d`/`--discussion`, `-e`/`--edit` (open `$EDITOR` for body), `-t <tag>` (repeatable), `--ref <spec>` (repeatable), `--repo <name>`.                                                    |
| `lore ls`          | Prints a compact plain-text table of open items for the current repo. Flags: `--all-repos`, `--closed`, `--all-status`, `--kind <issue\|discussion>`, `--tag <tag>`, `--search <query>`.                                                                       |
| `lore digest`      | Prints a plain-text/Markdown summary of recently created or updated items and comments for piping into Slack webhooks via `cron`. Flags: `--since <duration>` (default `24h`, e.g., `24h`, `7d`), `--repo <name>` (optional), `--format <text\|slack-mrkdwn>`. |

---

## 6. TUI Specification

### Layout & Views

1. **List View (Default):**
    - **Header:** Active scope (`repo: billing` or `ALL REPOS`), active filters (`open`, `all kinds`, tag/search badge), item count, connection indicator.
    - **List rows:** Pinned marker (`*`), `#ID`, kind badge (`ISS` / `DISC`), status marker, title, tags, author, reply count, relative updated time.
    - **Sort order:** `pinned DESC, updated_at DESC`.
    - **Responsive split pane:** On terminals 120 columns or wider, optionally render List View (40%) on the left and a live Thread Preview (60%) on the right; collapse to single-pane navigation on narrower terminals.
    - **Footer:** Context-sensitive key hints and transient status/error messages.
2. **Thread View:**
    - **Metadata bar:** `#ID`, kind, status, pinned indicator, tags, repo, branch, short commit SHA, author, timestamps.
    - **Scrollable feed:** Markdown-rendered body (`tui-markdown`) with inline `@ref` snippet cards, followed chronologically by comments (also supporting `@ref` cards) and system commit-link events (`commit 9f4a21c by bob — Fixes #42`).
3. **Search / Filter Bar:**
    - Inline input activated by `/` querying SQLite FTS5 on Enter (or debounced).
4. **Help Overlay:**
    - Centered modal toggled with `?` listing all active keybindings.

### Keybindings

| Context         | Key                        | Action                                                                     |
| :-------------- | :------------------------- | :------------------------------------------------------------------------- |
| **Global**      | `q` / `Esc`                | Back to previous view / Quit from List View                                |
| **Global**      | `Ctrl+c`                   | Quit immediately                                                           |
| **Global**      | `?`                        | Toggle help overlay                                                        |
| **Global**      | `R`                        | Refresh from VPS (or reconnect if disconnected)                            |
| **List View**   | `j` / `k`, `Down` / `Up`   | Move selection                                                             |
| **List View**   | `Enter`                    | Open selected thread                                                       |
| **List View**   | `n`                        | New item in `$EDITOR`                                                      |
| **List View**   | `/`                        | Full-text search                                                           |
| **List View**   | `a`                        | Toggle Current Repo vs. All Repos                                          |
| **List View**   | `Tab`                      | Cycle kind filter (`All` -> `Issues` -> `Discussions`)                     |
| **List View**   | `s`                        | Toggle status filter (`Open` -> `Closed` -> `All`)                         |
| **List View**   | `t`                        | Filter by tag (inline input)                                               |
| **List View**   | `p`                        | Toggle pin on selected item                                                |
| **Thread View** | `j` / `k`, `PgDn` / `PgUp` | Scroll thread                                                              |
| **Thread View** | `r`                        | Reply to thread in `$EDITOR`                                               |
| **Thread View** | `e`                        | Edit item or selected own comment in `$EDITOR`                             |
| **Thread View** | `x`                        | Close / Reopen item                                                        |
| **Thread View** | `p`                        | Pin / Unpin item                                                           |
| **Thread View** | `t`                        | Add/edit tags (inline comma-separated input)                               |
| **Thread View** | `y`                        | Copy `Refs #<id>` to system clipboard (OSC 52 + native clipboard fallback) |
| **Thread View** | `]` / `[`                  | Cycle focused `@ref` snippet card                                          |
| **Thread View** | `o`                        | Open focused `@ref` in `$EDITOR +<line> <path>`                            |

### `$EDITOR` Handoff

When creating or editing an item:

1. Cleanly suspend Ratatui (leave alternate screen, disable raw mode).
2. Create a temporary `.md` file pre-populated with YAML frontmatter:
    ```markdown
    ---
    title: ""
    kind: issue # issue | discussion
    tags: []
    repo: billing
    branch: feat/retry-queue
    commit: 9f4a21c
    ---

    <!-- Write Markdown below. Use `@ref path/to/file.rs:10-25` on its own line to embed code.
         Save and close to submit; leave title empty to abort. -->
    ```
3. Spawn `$VISUAL`, then `$EDITOR`, falling back to `vi`.
4. Resume Ratatui, strip HTML comments, parse frontmatter, resolve `@ref` snippets, and submit over SSH.
5. **Draft safety:** Never delete the temp file if submission fails (network drop, parse error, bad `@ref`); display the saved temp file path so the user never loses work.

---

## 7. Bare-Repo `post-receive` Git Hook

To keep all parsing and SQLite logic inside tested Rust code, `lored` exposes a local subcommand run directly on the VPS:

```bash
lored ingest-hook --db /var/lib/lore/lore.db --repo <repo-name> --git-dir <path-to-bare-repo>
```

Each bare repo's `hooks/post-receive` script is simply:

```sh
#!/bin/sh
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lored ingest-hook \
  --db /var/lib/lore/lore.db \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)"
```

### Hook Behavior

- Reads standard Git `post-receive` lines (`<oldrev> <newrev> <refname>`) from `stdin`.
- Skips branch deletions (`newrev` is all zeros).
- Walks newly received commits via `git --git-dir <git-dir> log --format=... <oldrev>..<newrev>` (handling new branches where `oldrev` is all zeros safely).
- Scans each commit message (case-insensitive) for:
    - `(?:refs?|see|relates? to)\s+#(\d+)` -> records a `refs` entry in `commit_links` and bumps `items.updated_at`.
    - `(?:fix(?:es|ed)?|close[sd]?|resolve[sd]?)\s+#(\d+)` -> records a `fixes` entry in `commit_links`, sets `items.status = 'closed'`, and bumps `items.updated_at`.
- Ignores `#ID` references that do not exist in `items` (never fails the `git push`).
- Uses `INSERT OR IGNORE` on `(item_id, repo, commit_sha)` so force-pushes or multi-branch merges don't create duplicates.
- Always exits `0` on non-fatal errors (logging warnings to `stderr`) so a `lore` issue never blocks developers from pushing code.

---

## 8. Activity Digest (`lore digest`)

Runs via cron on a dev machine or directly on the VPS (`lored digest --db /var/lib/lore/lore.db --since 24h`):

- Queries items created, closed, or commented on within the `--since` window.
- Groups output by `repo`, showing `#ID`, kind, title, status change, and new reply count.
- Exits cleanly with empty output (no message sent) if there was no activity in the window, so cron scripts can easily skip posting empty Slack messages:
    ```sh
    MSG="$(lored digest --db /var/lib/lore/lore.db --since 24h --format slack-mrkdwn)"
    [ -n "$MSG" ] && curl -fsS -X POST -H 'Content-type: application/json' \
      --data "$(jq -Rs '{text: .}' <<< "$MSG")" "$SLACK_WEBHOOK_URL"
    ```

---

## 9. Build Milestones

1. **Slice 1 — Workspace, Protocol & Server:** Cargo workspace, `protocol` crate, SQLite + FTS5 + `code_refs` + `commit_links` schema, `lored` NDJSON stdio loop, and local process-spawning integration tests.
2. **Slice 2 — Transport, Git Context & CLI:** `SshClient` with injectable command for tests, local Git repo/branch/commit & `@ref` resolver, `lore new`, `lore ls`, `lore <id>` (non-TTY), and `lore digest`.
3. **Slice 3 — Ratatui TUI:** Non-blocking background worker thread for SSH calls, List View, Thread View (`tui-markdown` + `syntect` `@ref` cards), search/filter bar, help overlay, and `TestBackend` rendering tests.
4. **Slice 4 — `$EDITOR` Handoff, Clipboard & Hook:** Terminal suspend/resume for `$EDITOR` (new/reply/edit + draft preservation on error), `o` jump-to-line, `y` clipboard copy, staleness badge, and `lored ingest-hook` with bare-repo integration tests.
