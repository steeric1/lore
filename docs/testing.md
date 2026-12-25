# Testing & Quality Assurance

Every test runs strictly locally using `tempfile::TempDir` for SQLite databases, bare Git repos, and isolated environment variables. No test invokes real `ssh`.

Back to [README.md](../README.md).

## Test Layers

74 tests across the workspace:

| Layer | Location | Count | What It Covers |
| :--- | :--- | :---: | :--- |
| Protocol unit tests | `crates/protocol/src/lib.rs` | 12 | All `Request`/`Response` NDJSON round-trips, CRLF/default handling, enum parsing, tag/repo/path validation, `@ref` spec parsing & slicing (including 60-line cap), duration parsing, text & Slack digest formatting |
| Server unit tests | `crates/server/src/{db,hook}.rs` | 8 | SQLite pragmas & `user_version`, 6-thread concurrent WAL open, FTS5 query sanitization, `commit_links` constraints & cascade, digest windows/grouping, `post-receive` line parsing, commit directive regex & precedence, SHA-1/SHA-256 zero OIDs |
| Client unit tests | `crates/client/src/**` | 34 | `clap` CLI parsing, config precedence & SSH argv, OSC 52/base64/native clipboard, `$EDITOR` templates/frontmatter/draft guards, table & Markdown formatters, Git context detection, `@ref` extraction/dirty warnings/staleness, TUI highlight wrapping & pure state machine |
| Server stdio integration | `crates/server/tests/integration.rs` | 8 | Real `lored` child process over pipes: handshake & malformed recovery, explicit `serve`, CRUD/global IDs/sort order, FTS5 search, multi-user WAL & author-only permissions, `@ref` guardrails & bare-repo fallback, digest over NDJSON & CLI, bare-repo `git push` hook ingestion |
| Client CLI & transport integration | `crates/client/tests/cli_integration.rs` | 3 | `SshClient` handshake/version mismatch/EOF stderr/CRUD, CLI `new`/`ls`/`<id>`/`digest` + dirty-file warning + bare-repo fallback, `lore new -e` draft cleanup & preservation on `@ref` or server errors |
| Ratatui `TestBackend` & worker | `crates/client/tests/tui_render.rs` | 5 | Narrow and wide (`>= 120` col) layouts, disconnected banner, Thread View Markdown & `@ref` focus, overlays (help, edit picker, draft recovery, staleness badge), background `TuiWorker` round-trip & reconnect |
| End-to-end CLI & hook smoke | `crates/client/tests/cli_and_hook_smoke.rs` | 1 | `assert_cmd` + `predicates` (`#![cfg(unix)]`): `lore new --ref` → `lore ls` / `--all-repos` → piped `lore 1` → real `git commit` + `git push` closing `#1` via `post-receive` → `Fixes #9999` exits `0` → `lore digest --format slack-mrkdwn` |
| Interactive PTY smoke | `crates/client/tests/tui_pty_smoke.rs` | 3 | `termlens` PTY + fake `$EDITOR` scripts (`#![cfg(unix)]`, explicit 10s timeouts, zero `thread::sleep`): create/`@ref`/reply/close/quit (`100×30`), wide split-pane + FTS5 search (`130×30`), draft preservation on invalid `@ref` (`100×30`) |

---

## Running Tests

### Fast Iteration (Targeted)

Use the `agent` profile defined in [.config/nextest.toml](../.config/nextest.toml) for compact output:

```bash
# One crate
cargo nextest run --profile agent --cargo-quiet -p lore-client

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

## Manual Terminal QA Checklist

Automated tests use `LORE_LOCAL_CMD`, `TestBackend`, and fake shell `$EDITOR` scripts. Manually verify these behaviors when changing TUI, editor, clipboard, or transport code:

- [ ] **Real `$EDITOR` suspend/resume inside `tmux` and a plain terminal:** press `n`, `r`, `e`, and `o` with `vim`/`nvim`/`nano`; confirm alternate screen, raw mode, cursor visibility, and colors restore cleanly.
- [ ] **Clipboard copy & paste (`y`):** verify `Refs #<id>` lands in the OS clipboard both locally (`wl-copy`/`xclip`/`xsel`/`pbcopy`) and via OSC 52 over SSH / `tmux`.
- [ ] **Live window resizing:** drag a terminal across the 120-column threshold and verify smooth toggle between single-pane and split-pane List View without garbled borders.
- [ ] **Real SSH disconnect & reconnect:** kill the network or remote `lored` mid-session, confirm the red `Disconnected — press R to reconnect` banner appears without losing list/thread state, and confirm `R` reconnects cleanly.
