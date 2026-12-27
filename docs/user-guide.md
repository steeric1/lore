# User Guide

This guide covers installing and configuring `lore`, using the CLI and interactive TUI, writing in `$EDITOR`, embedding immutable `@ref` code snapshots, and linking commits from Git.

Back to [README.md](../README.md).

**On this page:**

- [Installation & Configuration](#installation--configuration)
- [Everyday Workflow](#everyday-workflow)
- [CLI Reference](#cli-reference)
- [Interactive TUI Walkthrough](#interactive-tui-walkthrough)
- [`$EDITOR` Workflow & Draft Safety](#editor-workflow--draft-safety)
- [`@ref` Code Snapshotting](#ref-code-snapshotting)
- [Linking Commits from Git](#linking-commits-from-git)
- [Read-Only Web Companion (`lore-web`)](#read-only-web-companion-lore-web)

## Installation & Configuration

### Install `lore`

#### Option A: Download prebuilt binary

Prebuilt static Linux (`x86_64` / `aarch64`, `musl`) and Windows (`x86_64`) binaries are published on [GitHub Releases](https://github.com/steeric1/lore/releases).

**Linux (`x86_64` / `aarch64`):**

```bash
VERSION="0.2.2"
ARCH="$(uname -m)" # x86_64 or aarch64
ARCHIVE="lore-v${VERSION}-${ARCH}-unknown-linux-musl.tar.gz"
BASE_URL="https://github.com/steeric1/lore/releases/download/v${VERSION}"

curl -fsSLO "${BASE_URL}/${ARCHIVE}"
curl -fsSLO "${BASE_URL}/SHA256SUMS.txt"
sha256sum -c --ignore-missing SHA256SUMS.txt

tar -xzf "${ARCHIVE}" lore
install -D -m 0755 lore "$HOME/.local/bin/lore"
lore --version
```

**Windows (`x86_64`, PowerShell):**

```powershell
$Version = "0.2.2"
$Archive = "lore-v$Version-x86_64-pc-windows-msvc.zip"
$BaseUrl = "https://github.com/steeric1/lore/releases/download/v$Version"

Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $Archive
Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile SHA256SUMS.txt

$Expected = (Select-String -Path SHA256SUMS.txt -Pattern ([regex]::Escape($Archive))).Line.Split(" ")[0]
$Actual = (Get-FileHash -Algorithm SHA256 $Archive).Hash.ToLower()
if ($Actual -ne $Expected.ToLower()) { throw "SHA-256 mismatch for $Archive" }

$InstallDir = "$env:LOCALAPPDATA\lore\bin"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Expand-Archive -Path $Archive -DestinationPath $InstallDir -Force
& "$InstallDir\lore.exe" --version
```

Add `$env:LOCALAPPDATA\lore\bin` to your user `PATH`. On Windows, `lore` uses the built-in OpenSSH client (`ssh.exe` — enable the **OpenSSH Client** optional feature if missing) and falls back to `notepad` when `$env:VISUAL` and `$env:EDITOR` are unset (set `$env:EDITOR` to e.g. `nvim` or `code --wait` if you use `o` to jump to a specific line number).

#### Option B: Build from source

From the repository root:

```bash
cargo install --path crates/client
```

Or build a release binary and place it on your `PATH`:

```bash
cargo build --release -p lore-client
install -m 0755 target/release/lore ~/.local/bin/lore
```

Optional (Unix): symlink `lore` as `git-lore` so Git recognizes `git lore`:

```bash
ln -s "$(command -v lore)" ~/.local/bin/git-lore
git lore ls
```

### Configuration File (`~/.config/lore/config.toml`)

```toml
host = "lore@vps.example.com"
remote_cmd = "lored" # optional; defaults to "lored"
timeout_secs = 12 # optional; connect & per-RPC timeout in seconds (1..=3600, default: 12)
allowed_origin_hosts = ["git-vps.example.com"] # optional; guards Git auto-detection
```

- `host` must be non-empty, must not start with `-`, and must not contain whitespace or control characters.
- `remote_cmd` is ignored by the server when your SSH key uses a forced `command="..."` entry in `authorized_keys` (see [deployment.md](./deployment.md)).
- `timeout_secs` sets a single shared timeout (default **`12` seconds**, allowed range `1..=3600`) applied to both establishing a session (spawning `ssh` + `hello`/`hello_ok` handshake) and awaiting any individual RPC response. One-shot CLI commands (`lore ls`, `lore new`, `lore <id>`, `lore digest`) fail fast on timeout with a non-zero exit code and no retry loop (`lore new -e` preserves the `$EDITOR` draft on disk).
- `lore` always invokes OpenSSH as:
  ```bash
  ssh -T -o BatchMode=yes [-F <path>] <host> <remote_cmd>
  ```
  (`-F <path>` is included only when `LORE_SSH_CONFIG` is set.)

#### Guarding Git Auto-Detection (`allowed_origin_hosts`)

`allowed_origin_hosts` (optional) limits **local Git auto-detection** to repositories whose `origin` remote host matches, preventing accidental filings from unrelated clones (such as open-source checkouts). *(It is an accident guardrail, not a server-side security boundary.)*

- **Matching rules:** Entries must be **exact, case-insensitive bare hostnames or IPs**. Wildcards (e.g., `*.example.com`) and subdomain matching are not supported, and ports must be omitted (ports are stripped from remote URLs automatically).
- **SSH aliases:** For SSH/SCP remotes whose raw host is a personal `~/.ssh/config` alias (e.g., `mygit:billing.git`), `lore` runs offline `ssh -G` to check the resolved `HostName`.
- **Origin-less & local remotes:** Repositories with no `origin` remote, or whose `origin` is a `file://` URL or local filesystem path, do **not** match an active policy.
- **Server override precedence:** If the `lored` server advertises a **non-empty** `allowed_origin_hosts` list (via `lored.toml` or `--allowed-origin-hosts`), it overrides this client setting during the `hello_ok` handshake. If the server advertises none, the client list remains active.
- **Effect across commands when a repo does not match:**
  - `lore ls` and the TUI fall back to `All Repos` (local branch/commit metadata, local `@ref` resolution, staleness badges, and `o` jump-to-editor are disabled for that repo).
  - `lore new` refuses unless `--repo <name>` is passed; `lore new --repo <name>` succeeds without attaching the unrelated repo's branch or commit.
  - `lore <id>` still opens `#<id>` directly (or prints Markdown when piped).
  - To deliberately file into a non-Git bucket (e.g., `ops`), pass `--repo ops` on the CLI or set `repo: ops` in `$EDITOR` frontmatter.

#### Custom SSH Ports & Options

`lore` intentionally delegates connection options to OpenSSH rather than adding a `port` field in `config.toml`. If your `lored` VPS listens on a port other than `22`, use either approach:

1. **OpenSSH `~/.ssh/config` host alias (recommended)** — also handles non-standard key files, `ProxyJump`, and other SSH options (`~/.ssh/config` on Unix or `%USERPROFILE%\.ssh\config` on Windows):
   ```sshconfig
   Host lore-vps
     HostName vps.example.com
     User lore
     Port 2222
     IdentityFile ~/.ssh/lore_ed25519
     IdentitiesOnly yes
   ```
   ```toml
   # config.toml
   host = "lore-vps"
   ```
   *(If the key has a passphrase, load it into `ssh-agent` with `ssh-add` first—`BatchMode=yes` disables interactive passphrase prompts. `IdentitiesOnly yes` avoids offering unrelated agent keys.)*
2. **OpenSSH `ssh://` URI** directly in `config.toml` or `LORE_HOST` (quick option when you only need a custom port):
   ```toml
   host = "ssh://lore@vps.example.com:2222"
   ```
   *(Bare `lore@vps.example.com:2222` without `ssh://` is rejected by OpenSSH.)*

#### Recommended OpenSSH Keepalives & Multiplexing

Transport keepalives and connection multiplexing are intentionally delegated to OpenSSH rather than reimplemented inside `lore`. Recommended client `~/.ssh/config` settings:

```sshconfig
Host lore-vps
  HostName vps.example.com
  User lore
  IdentityFile ~/.ssh/lore_ed25519
  IdentitiesOnly yes
  ServerAliveInterval 30
  ServerAliveCountMax 3
  # Unix (Linux/macOS) only — Windows OpenSSH does not support ControlMaster:
  ControlMaster auto
  ControlPath ~/.ssh/sockets/%C
  ControlPersist 10m
```

*(Create `~/.ssh/sockets` with `mkdir -p ~/.ssh/sockets && chmod 700 ~/.ssh/sockets` on Unix.)*

- **`ControlMaster` half-open socket caveat:** On timeout, `lore` kills its own child `ssh` process, not the background `ControlMaster` process. If the shared master connection goes half-open (e.g., after laptop sleep or a Wi-Fi drop), reconnect attempts will keep attaching to that dead master socket and timing out until it is closed—automatically by `ServerAliveInterval` if configured, or manually with `ssh -O exit <host>`. Without `ServerAliveInterval`, a dead master can linger until the OS TCP timeout expires or you close it yourself.
- **VPS `sshd_config` & `ufw limit`:** On the server, set `ClientAliveInterval 60` and `ClientAliveCountMax 3` so orphaned `lored` processes are reaped promptly on silent drops, and be aware that `ufw limit` can trigger `Connection refused` when opening/closing `lore` rapidly without `ControlMaster`. See [troubleshooting.md](./troubleshooting.md#timeouts-stalled-connections--firewall-rate-limits-ufw-limit).

### Configuration Precedence

Resolved in strict order:

1. `LORE_LOCAL_CMD` — bypasses SSH, `host`, and `remote_cmd` and spawns a local server command (supports POSIX single/double quotes and backslash escapes). When set, `LORE_SSH_CONFIG` is ignored, though `allowed_origin_hosts` and `timeout_secs` from `config.toml` are still loaded if present.
2. `LORE_HOST` — overrides `host` from `config.toml` only (`remote_cmd`, `timeout_secs`, and `allowed_origin_hosts` from `config.toml` still apply).
3. `LORE_TIMEOUT_SECS` — overrides `timeout_secs` from `config.toml` (positive integer seconds in `1..=3600`, default `12`).
4. Config file path:
   1. `$LORE_CONFIG`
   2. `$XDG_CONFIG_HOME/lore/config.toml`
   3. On Unix: `$HOME/.config/lore/config.toml`.
      On Windows: the first existing file among `%APPDATA%\lore\config.toml`, `$HOME/.config/lore/config.toml`, and `%USERPROFILE%\.config\lore\config.toml` (defaulting to the first set variable among `%APPDATA%`, `$HOME`, and `%USERPROFILE%` when none exist yet).

Optional SSH modifier:

- `LORE_SSH_CONFIG` — when using SSH transport, passes `-F <path>` to `ssh` before `<host>` (useful for isolated/per-project SSH configs or the local VPS simulator). Must point to an existing, readable file; empty, whitespace-only, missing, directory, or unreadable paths fail fast before spawning `ssh`. Unset `LORE_SSH_CONFIG` to use OpenSSH's default config.

Editor selection (`n`, `r`, `e`, `o`, and `lore new -e`) resolves in order: `$VISUAL` → `$EDITOR` → `vi` (Unix) / `notepad` (Windows) (also supports quoted arguments, e.g. `EDITOR="code --wait"`).

### Local Git Context Detection

When run inside a Git working tree, `lore` detects:

- **Repository name:** final path segment of `git remote get-url origin` with trailing `.git` stripped (handles `ssh://`, `https://`, `git@host:org/repo.git`, and local paths). Falls back to the top-level directory name if no `origin` remote exists (this fallback is suppressed when an `allowed_origin_hosts` policy is active). Outside any Git repo, defaults to `All Repos`.
- **Branch:** `git rev-parse --abbrev-ref HEAD` (falls back to `git symbolic-ref --short HEAD` on unborn repos; `None` on detached `HEAD`).
- **Commit:** 12-character short SHA (`git rev-parse --short=12 HEAD`).

---

## Everyday Workflow

From inside a Git repository, a typical loop takes seconds:

```bash
lore new --ref src/sync.rs:112-128 -t bug "Retry loop drops backoff"   # creates #42
lore                               # browse, search, reply (r), or copy Refs #42 (y)
git commit -m "Keep exponential backoff on retry. Fixes #42"
git push                           # post-receive hook links the commit & closes #42
```

---

## CLI Reference

### Global Flags

- **`-v`, `--verbose`** — Accepted in any position across `lore`, `lore <id>`, `lore new`, `lore ls`, and `lore digest`. Emits timestamped diagnostics in the format `[YYYY-MM-DDTHH:MM:SS.mmmZ] <TAG> <message>`:
  - `-->` — outbound NDJSON request line
  - `<--` — inbound NDJSON response line with round-trip latency (`(Xms)`)
  - `INF` — config resolution source (including `LORE_SSH_CONFIG` when set), exact SSH/local command line, Git context, editor command, clipboard trace, staleness timings
  - `WRN` — non-fatal warnings (dirty working tree, preserved draft paths)
  - `ERR` — remote `stderr`, disconnects, decode/editor/clipboard failures
- In CLI commands and piped `lore <id>`, verbose logs go strictly to `stderr` so `stdout` stays clean.
- In the interactive TUI, `-v`/`--verbose` enables the **`L` Verbose Log modal** (1000-entry ring buffer). When `stderr` is redirected/piped, entries mirror live to `stderr`; when `stderr` is a TTY, buffered entries are dumped to `stderr` on exit.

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

- **List View (default):** Header shows active scope (`repo: <name>` or `ALL REPOS`), filters (`open`/`closed`/`all status`, `all kinds`/`issues`/`discussions`, optional `tag:<tag>`, optional `/<query>`), item count, and connection indicator:
  - **Green (`● <user>`):** Connected and healthy.
  - **Yellow (`◌ connecting…` / `◌ waiting…`):** Shown during the initial connection attempt, or after an in-flight read/refresh exceeds the `1.5s` grace period (preventing header flicker on fast responses).
  - **Red (sticky until `hello_ok`):** Entered immediately on disconnect or timeout. Displays `✕ retry in Xs` during cooldown countdowns, `✕ retrying…` while retry attempts are in flight, and `✕ disconnected` once automatic retries stop.
  Pinned items are prefixed with `*`.
- **Responsive split pane:** On terminals `>= 120` columns wide, List View splits into the list (`40%`) on the left and a live Thread Preview (`60%`) on the right. Rapid selection changes debounce preview fetches so scrolling stays responsive. Narrower terminals render a single pane.
- **Thread View:** Header bar displays a breadcrumb (`repo: <name> > #<id>`) above the metadata block (`#ID`, title, kind/status badges, pinned marker, repo, author, branch, short SHA, tags). Timestamps always show `created <relative>`, adding `· updated <relative>` only when `updated_at > created_at` and the relative label differs from `created` (adapting layout to viewport width; never search-highlighted). The scrollable feed renders the body and replies inside rounded bordered cards (`╭ ... ╮`, `╭ N replies ───╮`) with full-width comment dividers, `syntect`-highlighted fenced Markdown code blocks (```` ```lang ```` / `~~~lang`) alongside bordered `@ref` snippet cards, comments, and commit-link events.
- **Dynamic footer & unified status bar:** Footer key hints adapt to context (`p:pin`/`p:unpin`, `x:close`/`x:reopen`, `[/]:refs` and `o:open ref` only when `@ref`s exist, `n/N:match` when search is active, and `L:logs` under `--verbose`). Operational refresh, timeout, and retry status appear consistently in the bottom status bar alongside the top-right connection indicator (no separate inline `"refreshing…"` label inside Thread View). Info and error notices auto-clear after a few seconds; in-flight notices like `Refreshing…` stay visible until the action completes or fails.
- **Disconnected banner, exponential backoff & write safety:** If SSH drops or times out, UI state is preserved, the top-right indicator stays red, and a red banner tracks reconnect progress:
  - `lore` automatically schedules up to **5 retries** with exponential backoff **`2s → 4s → 8s → 16s → 30s`**.
  - **Double-`R` force retry:** Pressing `R` once during a cooldown arms confirmation in the bottom status bar (`Retrying in Xs — press R again to force retry`). Pressing `R` a second time skips only the remaining cooldown **without resetting the retry counter or curve position**. Navigating or waiting clears the armed confirmation.
  - **Manual-only fallback:** After the 5th failed attempt, automatic retries stop and the banner settles on `✕ disconnected — press R to reconnect`. A single `R` then attempts a reconnect immediately (failures stay in manual-only mode). Only a successful `hello_ok` resets the 5-attempt budget.
  - **No auto-replay of writes:** Read views refresh automatically after reconnect, but timed-out mutations (`create_item`, `update_item`, `add_comment`, `update_comment`, `set_item_status`, `set_item_pinned`, `set_item_tags`) are **never** replayed automatically to prevent duplicates. `$EDITOR` drafts are preserved on disk and inline writes warn you to verify changes after reconnecting.

### Keybindings

#### Global

| Key | Action |
| :--- | :--- |
| `q` | Close active modal overlay, clear active search (List View or local thread find), return to List View from Thread View, or quit from List View (types literal `q` inside inline `/` or `t` prompts) |
| `Esc` | Same as `q`, plus cancels inline prompts (`/` or `t`) |
| `Ctrl+c` | Quit immediately from any view or modal |
| `?` | Toggle help overlay |
| `R` | Refresh when connected; press twice during a backoff cooldown to skip the remaining delay; press once in manual-only disconnected mode to reconnect |
| `L` | Toggle verbose log modal (when launched with `-v` / `--verbose`) |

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
- **Verbose Log modal (`L`, requires `-v`/`--verbose`):** `j`/`k`/`Down`/`Up` scroll line by line, `PgDn`/`PgUp` scroll by viewport height minus 2 lines, `g`/`Home` jump to top, `G`/`End` jump to bottom and re-enable auto-follow, `c` clears the buffer, and `L`/`Esc`/`q` close. Retains up to `1000` entries and indicates `+N older dropped` when older entries rotate out.

#### Mouse Wheel Support

Mouse capture is enabled in the TUI so scrolling the wheel acts on the hovered pane:

- **List View:** scrolling over the list moves selection up/down; scrolling over the wide Preview pane scrolls the preview feed.
- **Thread View:** scrolling over the thread feed scrolls `3` lines per notch.
- **Verbose Log modal:** scrolling inside the modal scrolls logs (`3` lines per notch; scrolling down to the bottom re-enables auto-follow, scrolling up pauses it).
- Rapid wheel bursts are coalesced so scroll-multiplier terminals (e.g., Zed or Alacritty) feel consistent.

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
- **`lore new -e` template** also uses plain Markdown without YAML frontmatter (unlike TUI `n`), pre-populating any `--ref` flags as `@ref` lines.

### Aborting & Draft Preservation

Draft files are created as `lore-draft-<pid>-<nanos>-<attempt>.md` inside `$TMPDIR` (the OS temp directory).

- **New item with empty title AND empty body:** cleanly aborted; temp file is deleted.
- **New item with empty title AND non-empty body:** aborted submission, but temp file is **preserved** so you do not lose notes.
- **Reply with empty body / edit with no changes:** cleanly aborted; temp file is deleted.
- **Clearing `title` in Edit Item or clearing the body in Edit Comment:** treated as a validation error and **preserved** so nothing is lost.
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

When pushed to a bare repo configured with `lored ingest-hook` (single-VPS; see [deployment.md](./deployment.md)) or `lore-hook` (split-VPS; see [split-vps.md](./split-vps.md)), commit messages are matched case-insensitively with word boundaries:

| Action | Keywords | Effect |
| :--- | :--- | :--- |
| `refs` | `ref #42`, `refs #42`, `see #42`, `relate to #42`, `relates to #42` | Adds a commit link event and bumps `updated_at` |
| `fixes` | `fix #42`, `fixes #42`, `fixed #42`, `close #42`, `closes #42`, `closed #42`, `resolve #42`, `resolves #42`, `resolved #42` | Adds a commit link event, sets item status to `closed`, and bumps `updated_at` |

If the same commit references the same `#ID` with both `refs` and `fixes`, `fixes` takes precedence. Duplicate deliveries on the same `(item_id, repo, commit_sha)` are ignored.

---

## Read-Only Web Companion (`lore-web`)

`lore-web` is an optional, strictly read-only, mobile-first web UI backed by the same SQLite database (zero JavaScript, zero external assets, automatic dark/light theme via `prefers-color-scheme`). See [DESIGN.md](../DESIGN.md) for the visual specification and [operations.md](./operations.md#optional-read-only-web-companion-lore-web) for hosting behind a reverse proxy.

- **List View (`/`):** Supports plain `GET` query filters and full-text search: `repo`, `status` (`open`, `closed`, `all`), `kind` (`all`, `issue`, `discussion`), `tag`, `q` (FTS5), and `page` (`25` items per page). Active filters are preserved across pagination and thread links.
- **Thread View (`/items/{id}`):** Preserves the originating list filters in `← Back to list` (`?back=...`), renders sanitized Markdown with `syntect`-highlighted fenced code blocks and bordered `@ref` cards (plus optional staleness badges when `--repos-dir` is configured), commit links, comments, and `created`/conditional `updated` timestamps matching TUI rules.
- **Read-only by design:** No write endpoints, comment forms, login screens, or client-side scripts exist—all mutations stay in `lore` (CLI/TUI over SSH).
