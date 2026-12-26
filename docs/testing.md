# Testing & Quality Assurance

Every test runs strictly locally using `tempfile::TempDir` for SQLite databases, bare Git repos, and isolated environment variables. No test invokes real `ssh`.

Back to [README.md](../README.md).

## Test Layers

173 tests across 4 crates / 10 test targets:

| Layer | Location | Count | What It Covers |
| :--- | :--- | :---: | :--- |
| Protocol unit tests | `crates/protocol/src/lib.rs` | 12 | All `Request`/`Response` NDJSON round-trips, CRLF/default handling, enum parsing, tag/repo/path validation, `@ref` spec parsing & slicing (including 60-line cap), duration parsing, text & Slack digest formatting |
| Server unit tests | `crates/server/src/{db,git_ref,hook}.rs` | 11 | SQLite pragmas & `user_version`, 6-thread concurrent WAL open, `ReadOnlyStore` concurrent reads / write rejection / uninitialized DB rejection, FTS5 query sanitization, `commit_links` constraints & cascade, digest windows/grouping, bare-repo staleness detection, `post-receive` line parsing, commit directive regex & precedence, SHA-1/SHA-256 zero OIDs |
| Client unit tests | `crates/client/src/**` | 92 | `clap` CLI parsing (incl. `-v`/`--verbose` positions), config precedence/source metadata & SSH argv, verbose log formatting/laziness, OSC 52/base64/native clipboard traces, `$EDITOR` templates/frontmatter/draft guards, table/Markdown/timestamp label formatters, Git context detection, `@ref` extraction/dirty warnings/staleness/verbose logs, TUI `highlight` (cards, fenced code blocks, async worker, snippet cache), `search` (Unicode/emoji/wrapping/skip-prefix), `render` (timestamps, dynamic footer hints, verbose `L` hint), and pure `state` machine (mouse coalescing, preview burst, search, verbose log modal, status TTLs) |
| Web unit tests | `crates/web/src/{format,markdown,query}.rs` | 12 | Relative time & short SHA formatting, TUI-matching timestamp labels, `syntect` fenced code & `@ref` highlighting, XSS sanitization, blockquote/table/task-list handling, `@ref` splitting, tolerant query parsing, filter URL builders, `sanitize_back_url` open-redirect defense |
| Server stdio integration | `crates/server/tests/integration.rs` | 9 | Real `lored` child process over pipes: handshake & malformed recovery, explicit `serve`, CRUD/global IDs/sort order, `created_at == updated_at` & bump rules, FTS5 search, multi-user WAL & author-only permissions, `@ref` guardrails & bare-repo fallback, digest over NDJSON & CLI, bare-repo `git push` hook ingestion |
| Client CLI & transport integration | `crates/client/tests/cli_integration.rs` | 5 | `SshClient` handshake/version mismatch/EOF stderr/CRUD + verbose sink latency/stderr/EOF capture, CLI `new`/`ls`/`<id>`/`digest` + dirty-file warning + bare-repo fallback, CLI `-v` logging to `stderr` without polluting `stdout`, `lore new -e` draft cleanup & preservation on `@ref` or server errors |
| Ratatui `TestBackend` & worker | `crates/client/tests/tui_render.rs` | 22 | Narrow and wide (`>= 120` col) layouts, rounded borders & focus highlighting, thread header breadcrumb, body/reply cards & comment dividers, fenced code highlighting alongside `@ref` cards, mouse wheel scrolling, search highlighting/wrapped quoted phrases/auto-jump, `created`/`updated` timestamps, dynamic footer hints & notice expiration, verbose footer hint/help/log modal, overlays (help, edit picker, draft recovery, staleness badge), background `TuiWorker` round-trip, reconnect, verbose events, wake callback & superseded preview coalescing |
| End-to-end CLI & hook smoke | `crates/client/tests/cli_and_hook_smoke.rs` | 1 | `assert_cmd` + `predicates` (`#![cfg(unix)]`): `lore new --ref` → `lore ls` / `--all-repos` → piped `lore 1` → real `git commit` + `git push` closing `#1` via `post-receive` → `Fixes #9999` exits `0` → `lore digest --format slack-mrkdwn` |
| Interactive PTY smoke | `crates/client/tests/tui_pty_smoke.rs` | 5 | `termlens` PTY + fake `$EDITOR` scripts (`#![cfg(unix)]`, explicit 10s timeouts, zero `thread::sleep`): create/`@ref`/reply/close/quit (`100×30`), wide split-pane + FTS5 search (`130×30`), wide preview update after reply & return, verbose footer hint & `L` log modal, draft preservation on invalid `@ref` (`100×30`) |
| Web HTTP integration | `crates/web/tests/web_integration.rs` | 4 | Axum `oneshot` router against real SQLite WAL DBs: List View filtering/search/malformed FTS/pagination, Thread View timestamps/`@ref`s/bare-repo staleness/commit links/comments/`404`, HTTP methods/`style.css`/`healthz`/security headers/concurrent WAL writer, end-to-end XSS sanitization & escaping |

---

## Running Tests

### Fast Iteration (Targeted)

Use the `agent` profile defined in [.config/nextest.toml](../.config/nextest.toml) for compact output:

```bash
# One crate
cargo nextest run --profile agent --cargo-quiet -p lore-client
cargo nextest run --profile agent --cargo-quiet -p lore-web

# Filtered by test name
cargo nextest run --profile agent --cargo-quiet -p lore-server -- multi_user_wal

# Only one smoke test binary
cargo nextest run -p lore-client --test cli_and_hook_smoke
cargo nextest run -p lore-client --test tui_pty_smoke

# Debug live stdout/stderr of one failing test
cargo nextest run --cargo-quiet -p lore-server --no-capture -- multi_user_wal_and_author_permissions

# Stress-test for flakiness
cargo nextest run --profile agent --cargo-quiet -p lore-client --test tui_pty_smoke --stress-count 5
cargo nextest run --profile agent --cargo-quiet -p lore-server --test integration --stress-count 50 -- multi_user_wal_and_author_permissions
```

### Full Workspace Verification

Run before committing or finishing any change:

```bash
cargo nextest run --profile agent --cargo-quiet --workspace
cargo clippy -q --workspace --all-targets -- -D warnings
cargo fmt --check
```

`cargo-nextest` does not execute doctests; if you add or modify doc examples, also run:

```bash
cargo test --doc -q --workspace
```

### `.config/nextest.toml` Profiles

`[profile.agent]` keeps passing runs silent while surfacing failures immediately:

```toml
[profile.agent]
status-level = "fail"
final-status-level = "none"
failure-output = "immediate"
success-output = "never"
fail-fast = true
```

Run without `--profile agent` when you want per-test pass lines and summary counts.

---

## Environment Isolation & Cross-Crate `lored` Resolution

The shared harness in [crates/client/tests/common/mod.rs](../crates/client/tests/common/mod.rs) handles two tricky details on stable Rust:

1. **Reliable `lored` binary resolution:** Cargo's artifact dependencies are nightly-only, so `common::lored_bin()` invokes `cargo build --package lore-server --bin lored --message-format=json` matching the active profile of `lore` (and caches the path in a `OnceLock`). Even running `cargo nextest run -p lore-client` after deleting `target/debug/lored` automatically builds and runs the current `lored`.
2. **Hermetic isolation (`SmokeEnv`):** Every smoke test runs inside its own `tempfile::TempDir` with `env_clear()` and explicit `HOME`, `XDG_CONFIG_HOME`, `TMPDIR`, `USER=smoke`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_AUTHOR_*`/`GIT_COMMITTER_*`, `TERM=xterm-256color`, and `LORE_LOCAL_CMD`. Preserved drafts stay inside that `TempDir` and are cleaned up when the test ends.

---

## Visual Stress-Test Sandbox

[scripts/seed-sandbox.ts](../scripts/seed-sandbox.ts) is a standalone, executable, zero-dependency Bun TypeScript script (requires `bun`; no `package.json` or npm packages) for manual visual QA of the `lore` TUI. It builds `lore` and `lored`, sets up two Git repositories, populates a throwaway SQLite database strictly through the real `lored` NDJSON wire (alternating across `alice`, `bob`, `matti`, and `sara`) and `lored ingest-hook`, verifies FTS5 search and `commit_links`, prints a cheat sheet of notable `#ID`s, and launches `lore` interactively inside the primary repo.

- **Isolation:** All cloned repos, bare hook repo, push worktree, and SQLite state live strictly under `/tmp/lore-sandbox` (`lore.db`, `repos/`, `bare/`, `push-worktree/`), and `lore` is launched with `LORE_CONFIG=/tmp/lore-sandbox/config.toml` alongside `LORE_LOCAL_CMD` so `~/.config/lore` and this repository are never touched.
- **Offline test safety:** The script is intentionally **not** wired into `cargo nextest` so automated tests stay offline and deterministic.

### Common Invocations

```bash
# Online: shallow-clone default GitHub repos, fetch real issues/comments, and launch lore
bun scripts/seed-sandbox.ts --reset

# Offline: synthesize two local multi-commit repos (sandbox-core, sandbox-ui) and synthetic issues
bun scripts/seed-sandbox.ts --reset --offline

# Build and launch optimized release binaries (or add --skip-build on subsequent runs)
bun scripts/seed-sandbox.ts --offline --release
bun scripts/seed-sandbox.ts --offline --release --skip-build

# Seed, verify FTS5 + commit_links, print cheat sheet + launch command, and exit without launching TUI
bun scripts/seed-sandbox.ts --reset --offline --no-launch

# Custom GitHub repos (optionally set GITHUB_TOKEN for higher API rate limits)
bun scripts/seed-sandbox.ts --reset --primary-repo BurntSushi/ripgrep --secondary-repo ratatui/ratatui
```

### CLI Flags

| Flag | Default | Behavior |
| :--- | :--- | :--- |
| `--reset` | `false` | Wipe `/tmp/lore-sandbox` completely (including cloned repos) before rebuilding. Without `--reset`, existing clones under `/tmp/lore-sandbox/repos/` are reused while `lore.db`, `bare/`, and `push-worktree/` are rebuilt cleanly so `#ID`s stay deterministic. |
| `--offline` | `false` | Skip all network calls; synthesize local repos (`sandbox-core`, `sandbox-ui`) and 15 synthetic backlog items. |
| `--release` | `false` | Build (`cargo build --workspace --release`) and run `target/release/{lore,lored}` instead of debug binaries. |
| `--skip-build` | `false` | Skip `cargo build` and reuse existing binaries for the selected profile (`debug` or `release`). |
| `--no-launch` | `false` | Seed, run post-seed FTS5 and `commit_links` verification, print the cheat sheet and manual re-launch command, and exit `0`. |
| `--primary-repo <slug>` | `BurntSushi/ripgrep` | Primary GitHub `owner/repo` to shallow-clone (`--depth 30`) and fetch issues/comments from. |
| `--secondary-repo <slug>` | `ratatui/ratatui` | Secondary GitHub `owner/repo` for testing `a` (Current Repo vs. All Repos). |
| `--user <name>` | `alice` | Persona identity passed to `lored` when launching `lore`. |
| `-h`, `--help` | — | Print usage and exit. |

### Seeded Fixtures

- **5 targeted UI stress fixtures on the primary repo:**
  - `#1` (**pinned, open**) — Deep thread with 14 replies, Markdown table, fenced `sql`/`rust`/`diff` blocks, inline `@ref` cards in body and reply, deep-comment FTS5 token `KINETIC_WAL_SENTINEL_742`, and both `Refs` and `Fixes` `commit_links` ingested via `lored ingest-hook` (reopened after hook ingestion so it stays visible under the default `open` filter).
  - `#2` (**pinned, open**) — Multi-extension `@ref` showcase covering a single-line `.rs` ref (with highlight line), `.toml` and `.md` range refs, a wide unwrapped line, a stale `HEAD~N` snapshot triggering `[changed since <sha>]`, and an `@ref`-snippet FTS5 token (`ZEPHYR_SNIPPET_NEEDLE_909` offline; dynamically extracted identifier online).
  - `#3` (**open**) — 140+ character title with Finnish `ÅÄÖ/åäö`, wide emojis (`🐛`, `🚀`, `🦀`, `🇫🇮`), 6 tags, and a long unbroken URL.
  - `#4` (**closed**) — Discussion auto-closed strictly by a `Fixes #4` commit pushed to the bare repo and ingested via `lored ingest-hook` (visible under `s` → Closed / All).
  - `#5` (**open**) — Minimal empty-body discussion.
- **Primary backlog (~15–17 items):** Online mode fetches up to 17 non-PR issues and up to 8 comment threads from the GitHub REST API (honoring `GITHUB_TOKEN` if set and gracefully falling back to 15 synthetic items on rate-limit, offline, or clone failure).
- **Secondary repo (6 items):** Mixed `issue`/`discussion`, `open`/`closed`, 1 pinned item, tags, replies, and a real `@ref` resolved from the secondary repo for testing `a` (Current Repo vs. All Repos).

---

## Manual Terminal QA Checklist

Run `bun scripts/seed-sandbox.ts --offline` (or `--reset` online) for a pre-populated sandbox that covers most items below.

Automated tests use `LORE_LOCAL_CMD`, `TestBackend`, and fake shell `$EDITOR` scripts. Manually verify these behaviors when changing TUI, editor, clipboard, or transport code:

- [ ] **Real `$EDITOR` suspend/resume inside `tmux` and a plain terminal:** press `n`, `r`, `e`, and `o` with `vim`/`nvim`/`nano`; confirm alternate screen, raw mode, cursor visibility, and colors restore cleanly.
- [ ] **Clipboard copy & paste (`y`):** verify `Refs #<id>` lands in the OS clipboard both locally (`wl-copy`/`xclip`/`xsel`/`pbcopy`) and via OSC 52 over SSH / `tmux`.
- [ ] **Live window resizing:** drag a terminal across the 120-column threshold and verify smooth toggle between single-pane and split-pane List View without garbled borders.
- [ ] **Real SSH disconnect & reconnect:** kill the network or remote `lored` mid-session, confirm the red `Disconnected — press R to reconnect` banner appears without losing list/thread state, and confirm `R` reconnects cleanly.
- [ ] **Mouse wheel scrolling:** verify wheel scrolling moves list selection, scrolls the wide Preview pane, Thread View feed, and `L` Verbose Log modal without over-scrolling on scroll-multiplier terminals (e.g., Zed, Alacritty).
- [ ] **Verbose diagnostics (`-v` / `L`):** run `lore -v` and confirm the `L` log modal opens, follows live entries, scrolls cleanly, and dumps buffered logs to `stderr` on exit.
- [ ] **`lore-web` mobile & theming:** check `/` and `/items/{id}` at `375px` viewport width (no horizontal page scroll, horizontally scrollable code/tables, `>= 44px` tap targets) and verify both dark and light `prefers-color-scheme` modes.
