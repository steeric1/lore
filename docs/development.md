# Development Setup

This guide covers setting up a local Rust environment, navigating the workspace, following architectural invariants, and iterating against a local `lored` instance without a VPS.

Back to [README.md](../README.md).

## Prerequisites

- **Rust toolchain:** Edition `2024` (requires Rust `1.85+`; verified on `1.101.0`).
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
- **Optional (`bun`):** Required only to run the standalone visual stress-test sandbox script (`scripts/seed-sandbox.ts`); zero external npm dependencies.

---

## Workspace Crate Map

| Path | Package | Binary | Responsibility |
| :--- | :--- | :--- | :--- |
| `crates/protocol` | `lore-protocol` | — | Shared `serde` NDJSON envelopes (`Request`/`Response`), DTOs, `PROTOCOL_VERSION`, `ErrorCode`, validation, `@ref` spec parsing & line slicing, duration parsing & digest formatting. Minimal deps: `serde`, `serde_json`, `thiserror`. |
| `crates/server` | `lore-server` | `lored` | `clap` CLI (`serve` default, `digest`, `ingest-hook`), NDJSON `stdin`/`stdout` loop, SQLite + FTS5 persistence (`rusqlite` `bundled`), bare-repo `@ref` fallback, `post-receive` hook ingestion. |
| `crates/client` | `lore-client` | `lore` | `clap` CLI, config & `SshClient` transport, local Git context & `@ref` resolution, `$EDITOR` frontmatter & `DraftFile` guard, OSC 52 + native clipboard, Ratatui TUI (`state`, `render`, `highlight`, `worker`). |

Dev-only dependencies on `lore-client` (`assert_cmd`, `predicates`, `termlens`) live strictly under `[dev-dependencies]` so release binaries stay unaffected.

---

## Hard Invariants

From [AGENTS.md](../AGENTS.md)—preserve these across every change:

1. **Server `stdout` is strictly the NDJSON wire:** Never write logs or `println!` to `stdout` in `serve` mode. Send diagnostics to `stderr`.
2. **Flush after every NDJSON line:** Both `lored` and `SshClient` write compact single-line JSON terminated by `\n` and call `.flush()` immediately.
3. **SSH flags:** Always spawn system `ssh` with `-T` and `-o BatchMode=yes`.
4. **Never block the TUI loop:** All `SshClient` calls and local Git staleness checks run on `TuiWorker` (`std::thread`) over `std::sync::mpsc` (no `tokio`).
5. **SQLite concurrency & safety:** Every connection enables `busy_timeout = 5000`, `journal_mode = WAL`, and `foreign_keys = ON`. Write transactions use `BEGIN IMMEDIATE`. Parameterized queries only.
6. **Immutable `@ref` snapshots:** Resolve and persist snippet content in `code_refs` on write; never call `git show` during thread rendering. Enforce the 60-line maximum.
7. **Draft preservation:** Never delete the user's `$EDITOR` temp file if parsing, `@ref` resolution, or submission fails.
8. **Hook safety:** `lored ingest-hook` must remain idempotent and exit `0` on missing `#ID`s or non-fatal parse errors.

Also never run `ssh` against any real remote host in tests—use `LORE_LOCAL_CMD` or `SshClient::connect_with_command`.

---

## Local Iteration Without a VPS

Build both binaries and point `LORE_LOCAL_CMD` at a scratch SQLite database:

```bash
cargo build --workspace

export LORE_LOCAL_CMD="$PWD/target/debug/lored --db /tmp/lore-dev.db --user dev"

# CLI commands
./target/debug/lore new --repo sandbox -t bug "Test item"
./target/debug/lore ls --all-repos
./target/debug/lore 1 | cat

# Interactive TUI
./target/debug/lore
```

If you want to test server-side `@ref` fallback locally, append `--repos-dir /path/to/bare-repos` to `LORE_LOCAL_CMD`.

### Pre-Populated Visual Sandbox

If you have `bun` installed, `scripts/seed-sandbox.ts` builds `lore`/`lored`, seeds a throwaway multi-repo database under `/tmp/lore-sandbox` with realistic threads, `@ref` cards, and `commit_links`, prints a cheat sheet of notable `#ID`s, and launches the TUI:

```bash
bun scripts/seed-sandbox.ts --reset --offline
bun scripts/seed-sandbox.ts --offline --release   # optimized release binaries
```

See [testing.md](./testing.md#visual-stress-test-sandbox) for all CLI flags, fixture details, and FTS5 search tokens.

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
