# `lore`

Lightweight, terminal-native issue and discussion tracker for small engineering teams running bare Git repositories on a VPS.

- **`lore` (`crates/client`):** Local Rust binary providing a CLI and an interactive Ratatui TUI. Auto-detects the current Git repo/branch/commit and delegates long-form writing to `$EDITOR`.
- **`lored` (`crates/server`):** Single Rust binary on the VPS backed by statically bundled SQLite (WAL + FTS5). Speaks compact NDJSON over `stdin`/`stdout` via OpenSSH—no HTTP server, no open ports, no background daemon.

Why it fits bare Git repos:

- **Global `#ID` sequence:** Every issue and discussion gets one unique integer ID across all repositories (`#42`), so `lore 42` and commit hooks work unambiguously from anywhere.
- **Immutable `@ref` snapshots:** Referenced code lines are resolved and stored on write (up to 60 lines), so rebases, squashes, or deleted files never break historical threads.
- **Zero-friction capture & hooks:** File items from the CLI or `$EDITOR`, link/close them automatically from bare-repo `post-receive` hooks, and send daily Slack/text digests via `cron`.

## 60-Second Quickstart

### Try It Locally (No VPS Required)

Requires Rust 1.85+ (Edition 2024) and `git`.

```bash
cargo build --workspace

export LORE_LOCAL_CMD="$PWD/target/debug/lored --db /tmp/lore-demo.db --user $USER"

./target/debug/lore new --repo demo -t bug "Retry loop drops backoff"
./target/debug/lore ls --all-repos
./target/debug/lore 1 | cat    # piped stdout prints Markdown
./target/debug/lore            # launches interactive TUI
```

> For a pre-populated multi-repo sandbox (with `@ref` cards, commit links, and UI edge cases), run `bun scripts/seed-sandbox.ts --offline` — see [docs/testing.md](docs/testing.md#visual-stress-test-sandbox).

### Connect to a VPS

Once `lored` is deployed with OpenSSH forced commands (see [docs/deployment.md](docs/deployment.md)), create `~/.config/lore/config.toml`:

```toml
host = "lore@vps.example.com"
```

Then run from inside any Git clone:

```bash
lore new --ref src/lib.rs:10-25 -t bug "Fix retry backoff"
lore ls
lore
```

## Documentation

| Document                                           | Contents                                                                                                                                                                                   |
| :------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [docs/user-guide.md](docs/user-guide.md)           | Client install & config, CLI reference, TUI walkthrough & keybindings, `$EDITOR` workflow, `@ref` snapshots, Git commit linking                                                            |
| [docs/deployment.md](docs/deployment.md)           | Release builds, VPS user/permissions, WAL-safe SQLite backups, OpenSSH forced commands, `post-receive` hooks, Slack cron digest, upgrades                                                  |
| [docs/development.md](docs/development.md)         | Toolchain & optional `mold`/`cargo-nextest`, workspace crate map, architectural invariants, local `LORE_LOCAL_CMD` & NDJSON debugging                                                      |
| [docs/testing.md](docs/testing.md)                 | Unit, stdio integration, `TestBackend`, `assert_cmd` smoke, and `termlens` PTY test layers; fast vs. full commands; visual sandbox script (`scripts/seed-sandbox.ts`); manual QA checklist |
| [docs/architecture.md](docs/architecture.md)       | Component flow, TUI threading model, NDJSON wire protocol (`Request`/`Response`/`ErrorCode`), SQLite + FTS5 schema, V1 non-goals                                                           |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Runbook for SSH `BatchMode=yes`, shell banners breaking stdout, `version_mismatch`, SQLite locks, hooks, draft recovery, `@ref` & clipboard                                                |
