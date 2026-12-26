# `lore`

Lightweight, terminal-native issue and discussion tracker for small engineering teams running bare Git repositories on a VPS.

- **`lore` (`crates/client`):** Local Rust binary providing a CLI and an interactive Ratatui TUI. Auto-detects the current Git repo/branch/commit and delegates long-form writing to `$EDITOR`.
- **`lored` (`crates/server`):** Single Rust binary on the VPS backed by statically bundled SQLite (WAL + FTS5). Speaks compact NDJSON over `stdin`/`stdout` via OpenSSH—no HTTP server, no open ports, and no background daemon required for core use.
- **`lore-hook` (`crates/hook`):** Optional lightweight `post-receive` hook forwarder for split-VPS deployments (zero SQLite, `lore-server`, or `tokio`) that streams new commits over one-way SSH to `lored ingest-push`.
- **`lore-web` (`crates/web`):** Optional, strictly read-only, mobile-first HTTP companion (zero JavaScript, zero external requests; see [DESIGN.md](DESIGN.md)) reading the same SQLite WAL database.

Why it fits bare Git repos:

- **Global `#ID` sequence:** Every issue and discussion gets one unique integer ID across all repositories (`#42`), so `lore 42` and commit hooks work unambiguously from anywhere.
- **Immutable `@ref` snapshots:** Referenced code lines are resolved and stored on write (up to 60 lines), so rebases, squashes, or deleted files never break historical threads.
- **Zero-friction capture & hooks:** File items from the CLI or `$EDITOR`, link/close them automatically from bare-repo `post-receive` hooks, and send daily Slack/text digests via `cron`.

## 60-Second Quickstart

### Prebuilt Release Binaries

Static Linux (`x86_64` and `aarch64`, `musl`) binaries for `lore`, `lored`, `lore-hook`, and `lore-web`, plus Windows (`x86_64`) `lore.exe`, are published on [GitHub Releases](https://github.com/steeric1/lore/releases) with a `SHA256SUMS.txt` file:

- `lore` client (Linux & Windows): [docs/user-guide.md](docs/user-guide.md#install-lore)
- `lored` server (single-VPS & `lore-vps`): [docs/deployment.md](docs/deployment.md#step-1--install-lored)
- `lore-hook` forwarder (split-VPS `git-vps`): [docs/split-vps.md](docs/split-vps.md#installing-lore-hook)
- `lore-web` read-only web UI: [docs/operations.md](docs/operations.md#install)

### Try It Locally (No VPS Required)

Requires Rust 1.85+ (Edition 2024) and `git`.

```bash
cargo build --workspace

export LORE_LOCAL_CMD="$PWD/target/debug/lored --db /tmp/lore-demo.db --user $USER"

./target/debug/lore new --repo demo -t bug "Retry loop drops backoff"
./target/debug/lore ls --all-repos
./target/debug/lore 1 | cat                          # piped stdout prints Markdown
./target/debug/lore                                  # launches interactive TUI
./target/debug/lore-web --db /tmp/lore-demo.db       # optional read-only web UI at http://127.0.0.1:8080
```

> For a pre-populated multi-repo sandbox (with `@ref` cards, commit links, and UI edge cases), run `cargo run -p seed-sandbox -- --offline` — see [docs/testing.md](docs/testing.md#visual-stress-test-sandbox).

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
| [docs/user-guide.md](docs/user-guide.md)           | Client install & config, CLI reference (including `-v`/`--verbose`), TUI walkthrough, keybindings & mouse wheel, `$EDITOR` workflow, `@ref` snapshots, Git commit linking, `lore-web` companion                                          |
| [docs/deployment.md](docs/deployment.md)           | Single-VPS happy-path deployment powered by `lored key`, `lored hook`, and `lored doctor` (with `--dry-run`, atomic writes, and surgical rollback) |
| [docs/split-vps.md](docs/split-vps.md)             | Split-VPS (`git-vps` + `lore-vps`) guide with `lore-hook` + `lored` helpers across Scenarios 1, 2, 3a (shared `$HOME`), and 3b (separate `$HOME`s), plus V1 trade-offs |
| [docs/operations.md](docs/operations.md)           | Day-2 operations: routine `doctor` checks, WAL-safe SQLite backups & restore, Slack cron digest, optional `lore-web` deployment, and atomic upgrades |
| [docs/development.md](docs/development.md)         | Toolchain & optional `mold`/`cargo-nextest`, workspace crate map (`crates/` + `tools/vps-sim` + `tools/seed-sandbox`), architectural invariants, local `LORE_LOCAL_CMD` / `LORE_HOOK_LOCAL_CMD`, `--verbose`, `lore-web`, & NDJSON debugging |
| [docs/testing.md](docs/testing.md)                 | Unit, stdio integration, `TestBackend`, `assert_cmd` smoke, `termlens` PTY, `lore-hook`, `lore-web` HTTP integration, `vps-sim`, and `seed-sandbox` unit test layers; fast vs. full commands; Docker VPS E2E (`tools/vps-sim`); visual sandbox (`tools/seed-sandbox`); manual QA checklist |
| [docs/architecture.md](docs/architecture.md)       | Component flow, 4-thread TUI model, `lore-web` HTTP/security pipeline, NDJSON wire protocols (`PROTOCOL_VERSION` & `HOOK_PROTOCOL_VERSION`), SQLite + FTS5 + `ReadOnlyStore` schema, V1 non-goals |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Runbook for `-v`/`--verbose` diagnostics, SSH `BatchMode=yes`, shell banners breaking stdout, `version_mismatch`, SQLite locks, single- & split-VPS hooks, draft recovery, `@ref`, clipboard, and `lore-web` |
| [DESIGN.md](DESIGN.md)                             | `lore-web` mobile-first design system, dark/light color tokens, typography, and layout specification                                                                                                                                      |
