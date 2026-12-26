# Development Setup

This guide covers setting up a local Rust environment, navigating the workspace, following architectural invariants, and iterating against a local `lored` instance without a VPS.

Back to [README.md](../README.md).

## Prerequisites

- **Rust toolchain:** Edition `2024` (requires Rust `1.89+`; verified on `1.101.0`).
- **Components:** `clippy` and `rustfmt`:
  ```bash
  rustup component add clippy rustfmt
  ```
- **System tools:** `git` (used by local context detection, `@ref` resolution, and integration tests).
- **Recommended:** `cargo-nextest` (used with [.config/nextest.toml](../.config/nextest.toml)):
  ```bash
  cargo install cargo-nextest --locked
  ```
- **Optional fast linker (`mold`):** Add to `~/.cargo/config.toml` on Linux to speed up test linking:
  ```toml
  [target.x86_64-unknown-linux-gnu]
  linker = "clang"
  rustflags = ["-C", "link-arg=-fuse-ld=mold"]
  ```
- **Optional (`curl`):** Used only by `tools/seed-sandbox` in online mode to fetch real GitHub issues (falls back automatically to synthetic offline issues if unavailable or rate-limited).
- **Optional (`docker` with Compose v2+):** Required only for the single-VPS and dual-VPS OpenSSH simulator (`tools/vps-sim`).

---

## Workspace Crate Map

| Path | Package | Binary | Responsibility |
| :--- | :--- | :--- | :--- |
| `crates/protocol` | `lore-protocol` | — | Shared `serde` NDJSON envelopes (`Request`/`Response`), DTOs, `PROTOCOL_VERSION`, `ErrorCode`, validation, `@ref` spec parsing & line slicing, duration parsing & digest formatting. Minimal deps: `serde`, `serde_json`, `thiserror`. |
| `crates/server` | `lore-server` | `lored` | `clap` CLI (`serve` default, `digest`, `ingest-hook`, `ingest-push`, `key`, `hook`, `doctor`), NDJSON `stdin`/`stdout` loop, SQLite + FTS5 persistence (`Store`, `ReadOnlyStore`, `ItemPage`, `rusqlite` `bundled`), bare-repo `@ref` fallback & staleness check (`check_code_refs_staleness_bare`), local & remote `post-receive` hook ingestion, and atomic VPS setup/rollback/doctor helpers (`src/setup/`). |
| `crates/hook` | `lore-hook` | `lore-hook` | Lightweight remote `post-receive` hook forwarder and `git-vps` setup helper (`init`, `uninstall`, `install-hook`, `uninstall-hook`, `doctor`) for split-VPS Git hosts (`lore-protocol`, `clap`, `thiserror` only — zero `rusqlite`, `lore-server`, or `tokio`). Walks bare-repo commits, skips empty pushes, and streams bounded `HookPushRequest` NDJSON over one-way SSH (or `LORE_HOOK_LOCAL_CMD`). |
| `crates/client` | `lore-client` | `lore` | `clap` CLI (with global `-v`/`--verbose`), config & `SshClient` transport, `verbose` logging, local Git context & `@ref` resolution, `$EDITOR` frontmatter & `DraftFile` guard, OSC 52 + native clipboard, Ratatui TUI (`state`, `render`, `highlight`, `search`, `worker`). |
| `crates/web` | `lore-web` | `lore-web` | Optional strictly read-only (`GET`/`HEAD`), mobile-first zero-JS HTTP companion (`axum`, `tokio`, `maud`, `pulldown-cmark`, `ammonia`, `syntect`), embedded CSS matching [DESIGN.md](../DESIGN.md). Reuses `lore-server`'s `ReadOnlyStore` and `check_code_refs_staleness_bare`. |
| `tools/vps-sim` | `vps-sim` | `vps-sim` | Internal Docker OpenSSH simulator (`single-vps` and split-host `dual-vps` topologies) & E2E runner using `lore-protocol` directly (`publish = false`, excluded from `default-members`). Zero new external dependencies. |
| `tools/seed-sandbox` | `seed-sandbox` | `seed-sandbox` | Internal visual stress-test sandbox seeder using `lore-protocol` directly (`publish = false`, excluded from `default-members`). Zero new external dependencies (optional `curl` in online mode). |

Dev-only dependencies stay strictly under `[dev-dependencies]` so release binaries stay clean (`assert_cmd`, `predicates`, `tempfile`, and Unix-only `termlens` on `lore-client`; `tempfile`, `rusqlite`, `tower`, `http-body-util` on `lore-web`; plus `tempfile` across server, hook, and sandbox tests). `tokio` is used exclusively by `lore-web`—never by `lore` or `lored`.

---

## Hard Invariants

From [AGENTS.md](../AGENTS.md)—preserve these across every change:

1. **Server `stdout` is strictly the NDJSON wire:** Never write logs or `println!` to `stdout` in `serve` mode. Send diagnostics to `stderr`.
2. **Flush after every NDJSON line:** Both `lored` and `SshClient` write compact single-line JSON terminated by `\n` and call `.flush()` immediately.
3. **SSH flags:** Always spawn system `ssh` with `-T` and `-o BatchMode=yes` (plus `-F <path>` when `LORE_SSH_CONFIG` is set; `lore-hook` also passes `-o ConnectTimeout=<secs>` and optional `-i <path> -o IdentitiesOnly=yes`).
4. **Never block the TUI loop:** All `SshClient` calls, local Git staleness checks, input reads, and `syntect` highlighting run on dedicated OS threads communicating over `std::sync::mpsc` (no `tokio` in `lore`, `lored`, or `lore-hook`; `tokio` is isolated strictly to the optional `lore-web` HTTP companion, which runs `ReadOnlyStore` and staleness checks via `spawn_blocking`).
5. **SQLite concurrency & safety:** Every connection enables `busy_timeout = 5000`, `journal_mode = WAL`, and `foreign_keys = ON`. Write transactions use `BEGIN IMMEDIATE`. Parameterized queries only.
6. **Immutable `@ref` snapshots:** Resolve and persist snippet content in `code_refs` on write; never call `git show` during thread rendering. Enforce the 60-line maximum.
7. **Draft preservation:** Never delete the user's `$EDITOR` temp file if parsing, `@ref` resolution, or submission fails.
8. **Hook safety:** Both `lored ingest-hook` and `lore-hook` must remain idempotent and exit `0` on missing `#ID`s, SSH/timeout errors, or non-fatal parse errors. `lore-hook` must skip spawning SSH when a push yields zero new commits.

Also never run `ssh` against any real remote host in tests—use `LORE_LOCAL_CMD` / `LORE_HOOK_LOCAL_CMD` or `SshClient::connect_with_command`.

---

## Local Iteration Without a VPS

Build the workspace binaries and point `LORE_LOCAL_CMD` at a scratch SQLite database:

```bash
cargo build --workspace

export LORE_LOCAL_CMD="$PWD/target/debug/lored --db /tmp/lore-dev.db --user dev"

# CLI commands (add -v / --verbose for timestamped stderr diagnostics)
./target/debug/lore new --repo sandbox -t bug "Test item"
./target/debug/lore ls --all-repos
./target/debug/lore -v ls --all-repos
./target/debug/lore 1 | cat

# Interactive TUI (add -v to enable the L verbose log modal)
./target/debug/lore
./target/debug/lore -v

# Optional read-only web companion (http://127.0.0.1:8080)
./target/debug/lore-web --db /tmp/lore-dev.db
./target/debug/lore-web --db /tmp/lore-dev.db --repos-dir /path/to/bare-repos

# Local offline split-VPS hook testing (bypasses SSH)
export LORE_HOOK_LOCAL_CMD="$PWD/target/debug/lored ingest-push --db /tmp/lore-dev.db"
printf '%040d %s refs/heads/main\n' 0 "$(git -C /path/to/bare.git rev-parse HEAD)" \
  | ./target/debug/lore-hook --repo sandbox --git-dir /path/to/bare.git
```

If you want to test server-side `@ref` fallback locally, append `--repos-dir /path/to/bare-repos` to `LORE_LOCAL_CMD`.

### Pre-Populated Visual Sandbox

`tools/seed-sandbox` builds `lore`/`lored`, seeds a throwaway multi-repo database under `/tmp/lore-sandbox` with realistic threads, `@ref` cards, and `commit_links`, prints a cheat sheet of notable `#ID`s, and launches the TUI:

```bash
cargo run -p seed-sandbox -- --reset --offline
cargo run -p seed-sandbox -- --offline --release   # optimized release binaries
```

See [testing.md](./testing.md#visual-stress-test-sandbox) for all CLI flags, fixture details, and FTS5 search tokens.

### Docker VPS OpenSSH Simulator (`single-vps` & `dual-vps`)

To test `lore` against real OpenSSH forced commands, bare-repo `post-receive` hooks, `lore-hook` → `lored ingest-push` cross-host forwarding, `--repos-dir` fallback, and WAL-safe `sqlite3` backups without touching any real VPS or `~/.ssh/config`, use `tools/vps-sim`:

```bash
cargo run -p vps-sim -- --up                    # start single-vps (default), provision keys & demo.git, print exports
cargo run -p vps-sim -- --up --topology dual    # start split-host git-vps + lore-vps, print exports
cargo run -p vps-sim -- --test                  # run automated E2E suites for both single-vps and dual-vps
cargo run -p vps-sim -- --down                  # tear down both topologies, volumes, network, and /tmp/lore-vps-sim
```

See [testing.md](./testing.md#docker-vps-simulator--e2e-suite) for full details and flags.

### Testing `lored` Directly Over NDJSON `stdin`

Pipe compact `\n`-terminated JSON lines straight into `lored`:

```bash
printf '%s\n' \
  '{"req_id":1,"type":"hello","protocol_version":1}' \
  '{"req_id":2,"type":"create_item","repo":"sandbox","kind":"issue","title":"Hello wire","body":"body","tags":["dev"]}' \
  '{"req_id":3,"type":"list_items","filter":{"repo":"sandbox"}}' \
  | ./target/debug/lored --db /tmp/lore-wire.db --user dev
```

You should receive three compact single-line JSON responses echoing `req_id` `1`, `2`, and `3`, and `lored` exits `0` on EOF.

See [testing.md](./testing.md) for the test suite layout and verification workflow, and [architecture.md](./architecture.md) for all wire message variants.

---

## Cutting a Release

Releases are built and published automatically by [.github/workflows/release.yml](../.github/workflows/release.yml) when a `v*` tag is pushed (publishing static Linux `x86_64`/`aarch64` `musl` archives for `lore`, `lored`, `lore-hook`, and `lore-web`, a Windows `x86_64` `.zip` for `lore.exe`, and `SHA256SUMS.txt`).

1. **Check protocol & schema versions** if wire formats or SQLite tables changed:
   - `PROTOCOL_VERSION` in [crates/protocol/src/types.rs](../crates/protocol/src/types.rs)
   - `HOOK_PROTOCOL_VERSION` in [crates/protocol/src/hook.rs](../crates/protocol/src/hook.rs)
   - `SCHEMA_VERSION` in [crates/server/src/db.rs](../crates/server/src/db.rs)
2. **Bump the workspace version** in `[workspace.package]` inside root [Cargo.toml](../Cargo.toml) (all workspace crates inherit via `version.workspace = true`), then update `Cargo.lock` and check `--version`:
   ```bash
   cargo check --workspace
   cargo run -q -p lore-client -- --version
   cargo run -q -p lore-server -- --version
   cargo run -q -p lore-hook -- --version
   cargo run -q -p lore-web -- --version
   ```
3. **Update release docs:** Bump `VERSION="X.Y.Z"` in the 4 prebuilt download guides ([user-guide.md](./user-guide.md#install-lore), [deployment.md](./deployment.md#step-1--install-lored), [split-vps.md](./split-vps.md#installing-lore-hook), [operations.md](./operations.md#install)) and add a release entry to [CHANGELOG.md](../CHANGELOG.md).
4. **Run the full local verification suite:**
   ```bash
   cargo nextest run --profile agent --cargo-quiet --workspace
   cargo clippy -q --workspace --all-targets -- -D warnings
   cargo fmt --check
   cargo run -p vps-sim -- --test
   ```
5. **Optional dry-run:** Trigger the `Release` workflow manually via `workflow_dispatch` on `main` to verify all runners, static `musl` smoke tests, and `SHA256SUMS.txt` without creating a GitHub Release.
6. **Tag and push** (the workflow rejects any tag that does not match `Cargo.toml`):
   ```bash
   git tag -a vX.Y.Z -m "Release vX.Y.Z"
   git push origin vX.Y.Z
   ```
   Pre-release versions containing `-` (for example, `v0.2.0-rc.1`) are automatically marked as GitHub Pre-releases.
