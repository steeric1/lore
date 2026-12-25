# User Guide

This guide covers installing and configuring `lore`, using the CLI and interactive TUI, writing in `$EDITOR`, embedding immutable `@ref` code snapshots, and linking commits from Git.

Back to [README.md](../README.md).

## Installation & Configuration

### Install `lore`

From the repository root:

```bash
cargo install --path crates/client
```

Or build a release binary and place it on your `PATH`:

```bash
cargo build --release -p lore-client
install -m 0755 target/release/lore ~/.local/bin/lore
```

Optional: symlink `lore` as `git-lore` so Git recognizes `git lore`:

```bash
ln -s "$(command -v lore)" ~/.local/bin/git-lore
git lore ls
```

### Configuration File (`~/.config/lore/config.toml`)

```toml
host = "lore@vps.example.com"
remote_cmd = "lored" # optional; defaults to "lored"
```

- `host` must be non-empty, must not start with `-`, and must not contain whitespace or control characters.
- `remote_cmd` is ignored by the server when your SSH key uses a forced `command="..."` entry in `authorized_keys` (see [deployment.md](./deployment.md)).
- `lore` always invokes OpenSSH as:
  ```bash
  ssh -T -o BatchMode=yes <host> <remote_cmd>
  ```

### Configuration Precedence

Resolved in strict order:

1. `LORE_LOCAL_CMD` — bypasses SSH and spawns a local server command (supports POSIX single/double quotes and backslash escapes).
2. `LORE_HOST` — overrides `host` from `config.toml`.
3. Config file path:
   1. `$LORE_CONFIG`
   2. `$XDG_CONFIG_HOME/lore/config.toml`
   3. `$HOME/.config/lore/config.toml`

Editor selection (`n`, `r`, `e`, `o`, and `lore new -e`) resolves in order: `$VISUAL` → `$EDITOR` → `vi` (also supports quoted arguments, e.g. `EDITOR="code --wait"`).

### Local Git Context Detection

When run inside a Git working tree, `lore` detects:

- **Repository name:** final path segment of `git remote get-url origin` with trailing `.git` stripped (handles `ssh://`, `https://`, `git@host:org/repo.git`, and local paths). Falls back to the top-level directory name if no `origin` remote exists. Outside any Git repo, defaults to `All Repos`.
- **Branch:** `git rev-parse --abbrev-ref HEAD` (falls back to `git symbolic-ref --short HEAD` on unborn repos; `None` on detached `HEAD`).
- **Commit:** 12-character short SHA (`git rev-parse --short=12 HEAD`).

---

## CLI Reference

### `lore`

Launches the interactive TUI scoped to the current Git repo (or `All Repos` outside Git). Requires an interactive TTY on both `stdin` and `stdout`; exits non-zero with an error when piped.

### `lore <id>`

Accepts `42` or `#42` (positive integer `>= 1`).

- **On a TTY:** opens the interactive TUI directly in Thread View for `#<id>`.
- **When `stdin` or `stdout` is not a TTY (piped/redirected):** prints the full thread as plain Markdown using stored immutable `@ref` snapshots (never invokes `git`).

```bash
lore 42
lore '#42'
lore 42 | cat
```

### `lore new <title>`

Creates an issue (default) or discussion immediately with current repo/branch/commit metadata. Outside a Git repo, pass `--repo <name>`.

| Flag | Description |
| :--- | :--- |
| `-d`, `--discussion` | Create a `discussion` instead of an `issue` |
| `-e`, `--edit` | Open `$EDITOR` to compose the Markdown body |
| `-t`, `--tag <tag>` | Attach a tag (repeatable; normalized lowercase `[a-z0-9-_]`, max 64 chars) |
| `--ref <spec>` | Snapshot a code reference and append `@ref <spec>` to body (repeatable) |
| `--repo <name>` | Target repository name (overrides detected Git repo) |

```bash
lore new --ref src/sync.rs:112-128 -t bug -t backend "Retry loop drops backoff"
lore new -d -e --repo billing -t rfc "Billing webhook idempotency"
```

### `lore ls`

Prints a compact aligned table of items (sorted `pinned DESC, updated_at DESC, id DESC`). Default scope is open items in the current repo.

| Flag | Description |
| :--- | :--- |
| `--all-repos` | Show items across all repositories (conflicts with `--repo`) |
| `--repo <name>` | Filter to a specific repository (conflicts with `--all-repos`) |
| `--closed` | Show only closed items (conflicts with `--all-status`) |
| `--all-status` | Show both open and closed items (conflicts with `--closed`) |
| `--kind <issue\|discussion>` | Filter by item kind |
| `--tag <tag>` | Filter by normalized tag |
| `--search <query>` | Full-text search (SQLite FTS5) |

The `REPO` column is shown when querying across all repos (`--all-repos` or outside Git) and omitted when scoped to a single repo.

```bash
lore ls
lore ls --closed
lore ls --all-repos --tag bug --search "retry backoff"
```

### `lore digest`

Prints recent activity grouped by repository. Returns exit `0` with empty stdout if there was no activity in the window.

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--since <duration>` | `24h` | Lookback window using `s`, `m`, `h`, `d`, `w` or compound values (e.g. `30m`, `7d`, `1d12h`) |
| `--repo <name>` | all repos | Optional repository filter |
| `--format <text\|slack-mrkdwn>` | `text` | Plain text or Slack mrkdwn |

```bash
lore digest --since 24h
lore digest --since 7d --repo billing --format slack-mrkdwn
```

---

## Interactive TUI Walkthrough

### Views & Layout

- **List View (default):** Header shows active scope (`repo: <name>` or `ALL REPOS`), filters (`open`/`closed`/`all status`, `all kinds`/`issues`/`discussions`, optional `tag:<tag>`, optional `/<query>`), item count, and connection indicator (`● <user>`, `◌ connecting…`, or `✕ disconnected`). Pinned items are prefixed with `*`.
- **Responsive split pane:** On terminals `>= 120` columns wide, List View splits into the list (`40%`) on the left and a live Thread Preview (`60%`) on the right (preview fetches are debounced by `100ms`). Narrower terminals render a single pane.
- **Thread View:** Metadata header (`#ID`, kind, status, pinned marker, repo, author, relative updated time, branch, short SHA, tags) above a scrollable feed containing Markdown, bordered `syntect`-highlighted `@ref` snippet cards, comments, and commit-link events.
- **Disconnected banner:** If SSH drops, UI state is preserved and a red banner displays `Disconnected — press R to reconnect`.

### Keybindings

#### Global

| Key | Action |
| :--- | :--- |
| `q` / `Esc` | Close active overlay/input, clear active search (List View or local thread find), return to List View from Thread View, or quit from List View |
| `Ctrl+c` | Quit immediately from any view or modal |
| `?` | Toggle help overlay |
| `R` | Refresh current view from server, or reconnect when disconnected |

#### List View

| Key | Action |
| :--- | :--- |
| `j` / `k`, `Down` / `Up` | Move selection |
| `Home` / `End` | Jump to first / last item |
| `Enter` | Open selected thread |
| `n` | Compose new item in `$EDITOR` (auto-opens the new Thread View on submit) |
| `/` | Open FTS5 search bar (executes on `Enter`; matching terms highlight across List, Preview, and Thread views; press `q` or `Esc` in List View to clear search) |
| `a` | Toggle Current Repo vs. `All Repos` |
| `Tab` | Cycle kind filter (`all kinds` → `issues` → `discussions`) |
| `s` | Cycle status filter (`open` → `closed` → `all status`) |
| `t` | Open tag filter bar (empty clears filter) |
| `p` | Toggle pin on selected item |

#### Thread View

| Key | Action |
| :--- | :--- |
| `j` / `k`, `Down` / `Up` | Scroll thread line by line |
| `PgDn` / `PgUp` | Scroll by viewport height minus 2 lines |
| `Home` / `End` | Jump to top / bottom of thread |
| `/` | Find within thread (local highlight & jump; press `q`/`Esc` to clear local find first) |
| `n` / `N` | Jump to next / previous search match (wraps around; auto-jumps to match 1 on thread open) |
| `r` | Reply to thread in `$EDITOR` |
| `e` | Edit your own item or comment in `$EDITOR` (opens Edit Picker if you have multiple editable targets) |
| `x` | Toggle status (`open` ↔ `closed`) |
| `p` | Toggle pin |
| `t` | Edit comma-separated tags inline |
| `y` | Copy `Refs #<id>` to clipboard (OSC 52 + native fallback) |
| `]` / `[` | Cycle focused `@ref` snippet card forward / backward |
| `o` | Open focused `@ref` in `$EDITOR +<line> <path>` (requires matching local repo) |

#### Inline Prompts & Modals

- **Inline input (`/` search / thread find, `t` tag filter/edit):** `Enter` submits, `Esc` cancels (restoring the previous search query), `Left`/`Right`/`Home`/`End` move cursor, `Backspace`/`Delete` edit, `Ctrl+u` clears the buffer.
- **Edit Picker modal (`e` with multiple own targets):** `j`/`k`/`Down`/`Up` select, `Enter` opens in `$EDITOR`, `Esc`/`q` cancel.
- **Draft Preserved modal (failed `$EDITOR` submit):** `Enter`/`e` re-opens the draft in `$EDITOR` with `<!-- LORE ERROR: ... -->` at the top; `Esc`/`q` dismisses while keeping the draft file on disk.

> **Note:** Deleting items or comments (`delete_item`/`delete_comment`) exists on the server and wire protocol (restricted to the original author), but V1 does not expose a delete CLI command or TUI keybinding.

---

## `$EDITOR` Workflow & Draft Safety

### New Item Template (`n`)

```markdown
---
title: ""
kind: issue # issue | discussion
tags: []
repo: billing
branch: feat/retry-queue
commit: 9f4a21c01234
---

<!-- Write Markdown below. Use `@ref path/to/file.rs:10-25` on its own line to embed code.
     Save and close to submit; leave title empty to abort. -->
```

- `tags` accepts YAML flow lists (`[bug, api]`) or block lists (`- bug`).
- HTML comments (`<!-- ... -->`) are stripped before submission.
- **Edit item template (`e`)** includes only `title`, `kind`, and `tags` (it rejects `repo`, `branch`, or `commit`).
- **Reply / edit comment templates** use plain Markdown with an HTML comment header (no frontmatter).

### Aborting & Draft Preservation

Draft files are created as `lore-draft-<pid>-<nanos>-<attempt>.md` inside `$TMPDIR` (the OS temp directory).

- **New item with empty title AND empty body:** cleanly aborted; temp file is deleted.
- **New item with empty title AND non-empty body:** aborted submission, but temp file is **preserved** so you do not lose notes.
- **Reply with empty body / edit with no changes:** cleanly aborted; temp file is deleted.
- **Any parse error, `@ref` failure, non-zero editor exit, or server/disconnect error:** temp file is **never deleted**.
  - In the TUI, the **Draft Preserved** modal displays the error and file path; press `Enter`/`e` to re-open with a `<!-- LORE ERROR: ... -->` banner prepended, or `Esc`/`q` to dismiss and keep the file on disk.
  - In `lore new -e`, the preserved draft path is printed to `stderr`.

---

## `@ref` Code Snapshotting

### Syntax

Include standalone `@ref` lines in Markdown bodies/comments, or pass `--ref <spec>` to `lore new`:

| Form | Behavior |
| :--- | :--- |
| `@ref src/sync.rs:42` | Captures lines `39..=45` (`±3` clamped to file bounds) and highlights line `42` |
| `@ref src/sync.rs:10-25` | Captures exact inclusive range `10..=25` (no single-line highlight) |
| `@ref 9f4a21c:src/sync.rs:10-25` | Resolves against an explicit commit/ref instead of `HEAD` |

Rules enforced identically by client and server:

- Must appear on its own line (leading/trailing whitespace allowed). `@ref` lines inside fenced code blocks (```` ``` ```` or `~~~`) are ignored.
- Paths must be repo-relative POSIX paths (no leading `/`, no `..` or `.` segments, no `\`).
- **Hard 60-line maximum** per ref (`ref_too_large` error—strictly rejected, never truncated).

### Resolution & Staleness

1. **Local resolution:** When inside the matching local Git repo, `lore` runs `git show <commit>:<path>` against `HEAD` (or the explicit commit). If the working-tree file has uncommitted changes while resolving `HEAD`, a non-fatal warning is emitted.
2. **Server fallback:** When outside the repo (or when an explicit commit is missing locally), `lore` sends an unresolved ref to `lored`, which attempts `git --git-dir=<repos-dir>/<repo>.git show`.
3. **Staleness indicator:** When viewing a thread inside a matching local repo, a background worker compares each stored snapshot against current `HEAD` and renders `[changed since <7-char-sha>]` in the card header if the file was modified or removed.
4. **Jump to line (`o`):** Opens `$EDITOR +<line> <path>` using the highlighted line (or `start_line` for ranged refs).

---

## Linking Commits from Git

Press `y` in Thread View to copy `Refs #<id>` to your clipboard. `lore` emits an OSC 52 escape sequence (`\x1b]52;c;<base64>\x07`) and also tries native clipboard helpers with a 300ms non-hanging timeout:

- **macOS:** `pbcopy`
- **Windows:** `clip`
- **Linux/Unix:** `wl-copy` (when `WAYLAND_DISPLAY` is set), then `xclip -selection clipboard` or `xsel --clipboard --input` (when `DISPLAY` is set)

When pushed to a bare repo configured with `lored ingest-hook` (see [deployment.md](./deployment.md)), commit messages are matched case-insensitively with word boundaries:

| Action | Keywords | Effect |
| :--- | :--- | :--- |
| `refs` | `ref #42`, `refs #42`, `see #42`, `relate to #42`, `relates to #42` | Adds a commit link event and bumps `updated_at` |
| `fixes` | `fix #42`, `fixes #42`, `fixed #42`, `close #42`, `closes #42`, `closed #42`, `resolve #42`, `resolves #42`, `resolved #42` | Adds a commit link event, sets item status to `closed`, and bumps `updated_at` |

If the same commit references the same `#ID` with both `refs` and `fixes`, `fixes` takes precedence. Duplicate deliveries on the same `(item_id, repo, commit_sha)` are ignored.
