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

## 5. Planning & Cross-Agent Handoff (`.plans/`)

Tasks are often planned in one agent session (e.g., `/plan`) and implemented by a separate agent in an unconnected session with zero prior context.

### When Planning (Read-Only)

- Do **not** edit source/test files or run the full verification suite during planning.
- Write a self-contained spec to `.plans/<task-slug>.md` (gitignored) containing:
    - **Exact locations:** Full relative file paths, module paths, and symbol names to read or modify.
    - **Concrete contracts:** Exact struct/enum definitions, function signatures, trait bounds, and error variants.
    - **Reference patterns:** 1–2 existing files/functions in the repo demonstrating the idiom to follow.
    - **Boundaries:** Explicit list of public APIs, modules, or invariants that must not be refactored.
    - **Phased checkpoints:** Small, compilable phases with exact scoped `cargo nextest` commands.

### When Implementing a Plan

- Execute one phase at a time, running each phase's verification command before advancing.
- **Stop on architectural conflict:** If a planned signature hits a borrow-checker, trait-bound, or `Send`/`Sync` conflict that requires altering public APIs or files outside the plan's scope, **stop and report the conflict** instead of improvising a broad refactor.

## 6. Verification & Test Workflow (Implementation Only)

Use `cargo-nextest` with the `agent` profile (defined in `.config/nextest.toml`) to keep passing runs compact while preserving full failure output.

- Before using unfamiliar APIs in `ratatui`, `tui-markdown`, `syntect`, `clap`, `rusqlite`, `axum`, `tokio`, `maud`, `pulldown-cmark`, or `ammonia`, query the `rustdocs` MCP server for the exact version pinned in `Cargo.lock`.
- If an MCP lookup is unavailable or unclear, inspect the exact installed crate source directly under `~/.cargo/registry/src/` (or check `Cargo.lock`) instead of guessing APIs.

### During Iteration (Fast, Targeted)

- Run only the crate or test you are changing, passing test filters after `--`:
    ```bash
    cargo nextest run --profile agent --cargo-quiet -p <crate> -- <test_filter>
    ```
- Only use `--no-capture` when actively debugging a single failing test whose `stdout`/`stderr` you need to inspect live:
    ```bash
    cargo nextest run --cargo-quiet -p <crate> --no-capture -- <exact_test_name>
    ```

### Before Opening or Updating a PR (Full Workspace)

Run all checks below and ensure zero errors and zero warnings:

```bash
cargo nextest run --profile agent --cargo-quiet --workspace
cargo clippy -q --workspace --all-targets -- -D warnings
cargo fmt --check
cargo run -p vps-sim -- --test   # runs both single-vps and dual-vps E2E (or pass --topology single|dual)
```

- `cargo-nextest` does not run doctests; if you added or modified doc examples, also run `cargo test --doc -q --workspace`.

## 7. Git, CodeRabbit & Pull Request Workflow

### Branching & Commits

- **Inspect first:** Run `git status` and `git branch --show-current` before making edits. Never overwrite, discard, or reset uncommitted user changes without explicit permission.
- **Never commit or push directly to `main`:** Always create a dedicated branch from `main` (e.g., `feat/<slug>`, `fix/<slug>`, `refactor/<slug>`) or work inside an isolated Git worktree.
- **No history rewrites:** Never force-push, amend pushed commits, rebase, or squash shared history unless explicitly instructed.
- **Safe staging:** Stage explicit file paths (never blind `git add -A` or `git add .`). Never commit `.plans/`, secrets, local configs, build artifacts, or temporary files.
- **Before committing:** Relevant Section 6 checks must actually have been run and passed—never claim checks passed without running them. Review `git diff --staged` before committing.
- **Conventional Commits:** Use concise messages (`feat`, `fix`, `refactor`, `test`, `docs`, `build`, `chore`) with optional crate scope—e.g., `feat(protocol): add request and response envelopes`, `fix(server): handle empty hook ref updates`.

### Pre-PR Local Review (CodeRabbit CLI)

- Once implementation is committed on the feature branch and Section 6 checks pass, run **at most ONE** local CodeRabbit CLI review per task:
    ```bash
    coderabbit review --agent --committed --base main --context .plans/<task-slug>.md
    ```
    _(Omit `--context ...` if no plan file exists for the task.)_
- Evaluate findings against the codebase (treat review output as a report to verify, not blind instructions). Fix real bugs, invariant violations, and clear improvements; commit fixes and re-run Section 6 checks.
- **Never loop `coderabbit review`:** Do not run a second CLI review after applying fixes (preserves hourly free-tier quota).

### Opening & Updating the Pull Request

- Push the feature branch **once** (`git push -u origin <branch>`) and open a PR against `main` via `gh pr create`.
- In the PR body (and completion summary), include: what changed, trade-offs or assumptions, checks executed, and any interactive TUI behaviors (e.g., `$EDITOR` suspend/resume, clipboard copying) requiring manual human verification.
- **Trigger the GitHub CodeRabbit review explicitly:** Because automatic reviews are disabled on repositories with fewer than 10 stars, immediately post a standalone PR comment after opening the PR (do **not** put the command inside the PR description or a code block):
    ```bash
    gh pr comment --body "@coderabbitai review"
    ```
- **Addressing GitHub PR review comments:** Always commit fixes to the **same branch** (never open a new PR and never enable CodeRabbit's cloud Autofix). Batch all accepted fixes locally, verify with Section 6 checks, push **once**, and trigger a single incremental re-review:
    ```bash
    git push
    gh pr comment --body "@coderabbitai review"
    ```
