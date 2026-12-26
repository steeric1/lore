# Agent Instructions (`lore` / `lored`)

Read [SPEC.md](SPEC.md) alongside the living docs ([docs/architecture.md](docs/architecture.md) and [DESIGN.md](DESIGN.md)) before planning or implementing any feature. Build strictly one slice or task at a time and do not introduce features listed under **Explicit Non-Goals (V1)** in [docs/architecture.md](docs/architecture.md).

## 1. Architecture & Crates

- **Workspace:** 5 crates under `crates/` plus 2 internal tools under `tools/`:
    - `protocol` (`lore-protocol`): Shared `serde`-serialized NDJSON `Request` / `Response` envelopes, `HOOK_PROTOCOL_VERSION` payloads, DTOs, and `PROTOCOL_VERSION`. Keep dependency-light (`serde`, `serde_json`, `thiserror`).
    - `server` (`lored`): SQLite via `rusqlite` with `features = ["bundled"]` (so FTS5 and an up-to-date SQLite are statically linked). Subcommands via `clap` (`serve` default, `ingest-hook`, `ingest-push`, `digest`, `key`, `hook`, `doctor`).
    - `client` (`lore`): `clap` CLI + `ratatui` (with `crossterm`) TUI, `tui-markdown` + `syntect` for Markdown and `@ref` code highlighting, lightweight custom frontmatter parser for `$EDITOR` templates.
    - `hook` (`lore-hook`): Lightweight split-VPS `post-receive` forwarder and `git-vps` setup helper (`lore-protocol`, `clap`, `thiserror` only — zero `rusqlite`, `lore-server`, or `tokio`).
    - `web` (`lore-web`): Optional strictly read-only (`GET`/`HEAD`) mobile-first HTTP companion (`axum`, `tokio`, `maud`, `pulldown-cmark`, `ammonia`, `syntect`) reusing `lore-server`'s `ReadOnlyStore` and bare-repo staleness check.
    - `tools/vps-sim` & `tools/seed-sandbox`: Internal Docker OpenSSH simulator and visual sandbox seeder (`publish = false`, excluded from `default-members`).
- **Error handling:** Use `anyhow` in `client`, `server`, `web`, and tool binaries; use typed `thiserror` enums in `protocol`, `hook`, and library modules.

## 2. Hard Invariants (Never Violate)

1. **Server `stdout` is strictly the NDJSON wire:** `lored` MUST NEVER call `println!` or write logs to `stdout` in NDJSON server mode. Route all logging/diagnostics to `stderr`.
2. **Always flush after every NDJSON line:** Both `lored` (`stdout`) and `SshClient` (`ChildStdin`) MUST `.flush()` immediately after writing each `\n`-terminated compact JSON line. Never use pretty-printed JSON on the wire.
3. **SSH flags:** Always invoke system `ssh` with `-T` (disable PTY) and `-o BatchMode=yes` (fail fast instead of hanging on prompts).
4. **Never block the Ratatui UI loop:** All SSH/transport calls in the TUI MUST run on a dedicated background worker thread communicating via `std::sync::mpsc` channels. Never use `tokio` in `lore`, `lored`, or `lore-hook` (`tokio` is isolated strictly to `lore-web`, which runs blocking SQLite/Git calls via `spawn_blocking`).
5. **SQLite concurrency & safety:** Every SQLite connection MUST enable `WAL` mode, `busy_timeout = 5000`, and `foreign_keys = ON`. Use parameterized queries only.
6. **Immutable `@ref` snapshots:** Always resolve and store snippet text in `code_refs` on write; never rely on live `git show` to render a saved thread. Enforce the 60-line maximum per `@ref`.
7. **Draft preservation:** Never delete a user's `$EDITOR` temp file if parsing, `@ref` resolution, or SSH submission fails.
8. **Hook safety:** Both `lored ingest-hook` and `lore-hook` must be idempotent and exit `0` on missing `#ID`s, SSH/timeout errors, or non-fatal parse errors so they never block `git push`. `lore-hook` must skip spawning SSH when a push yields zero new commits.

## 3. Security & Environment Rules

- **NEVER run `ssh` against any real remote host or VPS.** All tests and verification must run strictly locally.
- Use injectable server commands (`LORE_LOCAL_CMD`, `LORE_HOOK_LOCAL_CMD`, or a transport builder accepting `Command`) and `LORE_SSH_CONFIG` so client and hook tests run locally against temporary SQLite databases and isolated SSH configs.

## 4. Testing Expectations

- **Server integration tests:** Spawn the compiled `lored` binary in tests, pipe NDJSON over `stdin`, assert on `stdout` responses, and verify FTS5 search, `code_refs`, and `ingest-hook` using temporary bare Git repos (`git init --bare` in `tempfile::TempDir`).
- **TUI tests:** Cover state transitions, keybindings, and layout rendering (both narrow and wide terminals) using Ratatui's `TestBackend`.
- **Keep tests deterministic:** Use `tempfile::TempDir` for all databases and scratch Git repositories; never write test artifacts into the project directory or `$HOME`.

## 5. Verification & Test Workflow

Use `cargo-nextest` with the `agent` profile (defined in `.config/nextest.toml`) to keep passing runs compact while preserving full failure output.

### During Iteration (Fast, Targeted)

- Run only the crate or test you are changing, passing test filters after `--`:
    ```bash
    cargo nextest run --profile agent --cargo-quiet -p <crate> -- <test_filter>
    ```
- Only use `--no-capture` when actively debugging a single failing test whose `stdout`/`stderr` you need to inspect live:
    ```bash
    cargo nextest run --cargo-quiet -p <crate> --no-capture -- <exact_test_name>
    ```

### Before Finishing Any Task (Full Workspace)

Run all checks below and ensure zero errors and zero warnings:

```bash
cargo nextest run --profile agent --cargo-quiet --workspace
cargo clippy -q --workspace --all-targets -- -D warnings
cargo fmt --check
cargo run -p vps-sim -- --test   # runs both single-vps and dual-vps E2E (or pass --topology single|dual)
```

- `cargo-nextest` does not run doctests; if you added or modified doc examples, also run `cargo test --doc -q --workspace`.

When reporting completion, summarize what changed, note any trade-offs or assumptions made, and list any interactive terminal behaviors (such as `$EDITOR` suspend/resume or clipboard copying) that require manual human verification.

- Before using unfamiliar APIs in `ratatui`, `tui-markdown`, `syntect`, `clap`, `rusqlite`, `axum`, `tokio`, `maud`, `pulldown-cmark`, or `ammonia`, query the `rustdocs` MCP server for the exact version pinned in `Cargo.lock`.
- If an MCP lookup is unavailable or unclear, inspect the exact installed crate source directly under `~/.cargo/registry/src/` (or check `Cargo.lock`) instead of guessing APIs.

## 6. Git & Version Control

- **Inspect first:** Run `git status` before making edits. Never overwrite, discard, or reset uncommitted user changes without explicit permission.
- **No destructive or remote ops:** Never amend, rebase, squash, rewrite history, or push to a remote unless explicitly instructed.
- **Safe staging:** Stage explicit file paths (never blind `git add -A` or `git add .`). Never commit secrets, local configs, build artifacts, or temporary files; extend `.gitignore` when needed.
- **When to commit:** You may create focused local commits after completing a verified milestone, provided all rules above hold; leave incomplete or unverified work uncommitted and summarize all created commits at the end of the slice.
- **Before committing:** All relevant Section 5 checks (`nextest`, `clippy`, `fmt`) must actually have been run and passed—never claim checks passed without running them. Review `git diff --staged` to ensure only related changes are included.
- **Conventional Commits:** Use concise messages (`feat`, `fix`, `refactor`, `test`, `docs`, `build`, `chore`) with optional crate scope—e.g., `build: establish Cargo workspace`, `feat(protocol): add request and response envelopes`, `feat(server): implement SQLite schema`.
