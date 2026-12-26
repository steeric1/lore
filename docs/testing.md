# Testing & Quality Assurance

Every automated `cargo nextest` test runs strictly locally and offline (no Docker required) using `tempfile::TempDir` for SQLite databases, bare Git repos, and isolated environment variables. No `cargo nextest` test invokes real `ssh`. For real OpenSSH end-to-end verification, see [Docker VPS Simulator & E2E Suite](#docker-vps-simulator--e2e-suite).

Back to [README.md](../README.md).

## Test Layers

297 tests across 7 crates / 16 test targets:

| Layer | Location | Count | What It Covers |
| :--- | :--- | :---: | :--- |
| Protocol unit tests | `crates/protocol/src/{lib,hook}.rs` | 18 | All `Request`/`Response` NDJSON round-trips, CRLF/default handling, enum parsing, tag/repo/path validation, `@ref` spec parsing & slicing (including 60-line cap), duration parsing, text & Slack digest formatting, remote hook wire contract (`HOOK_PROTOCOL_VERSION`), OID checks, `post-receive` line parsing, push payload validation, and UTF-8 truncation |
| Server unit tests | `crates/server/src/{db,git_ref,hook,setup/*}.rs` | 31 | SQLite pragmas & `user_version`, 6-thread concurrent WAL open, `ReadOnlyStore` concurrent reads / write rejection / uninitialized DB rejection, FTS5 query sanitization, `commit_links` constraints & cascade, digest windows/grouping, bare-repo staleness detection, `post-receive` line parsing, commit directive regex & precedence, SHA-1/SHA-256 zero OIDs, `run_ingest_push_session` bounds / repo allow-list / errors / replay, plus setup helper validation, SHA-256 checksums, atomic writes/LIFO rollback, `authorized_keys` markers, hook classification, and `doctor` checks |
| Hook unit tests | `crates/hook/src/{cli,config,git,transport,setup/*}.rs` | 34 | `clap` flag/default/numeric validation (env-isolated) + admin subcommands + env bindings, SSH argv (`-T -o BatchMode=yes -o ConnectTimeout=... -i ... -F ...`), `--ssh-config /dev/null` acceptance, `LORE_HOOK_LOCAL_CMD` quoting & precedence, host/path/timeout/repo validation, commit field sanitization & UTF-8 truncation, batch splitting by count & byte budget, deterministic timeout kill, `stderr` capture, decode errors, plus layout path/mode resolution, `known_hosts` parsing/markers, hook rendering/checksums, `init`/`uninstall` guards, and `doctor` checks |
| Client unit tests | `crates/client/src/**` | 94 | `clap` CLI parsing (incl. `-v`/`--verbose` positions), config precedence/source metadata, `LORE_SSH_CONFIG` validation & SSH argv, verbose log formatting/laziness, OSC 52/base64/native clipboard traces, `$EDITOR` templates/frontmatter/draft guards, table/Markdown/timestamp label formatters, Git context detection, `@ref` extraction/dirty warnings/staleness/verbose logs, TUI `highlight` (cards, fenced code blocks, async worker, snippet cache), `search` (Unicode/emoji/wrapping/skip-prefix), `render` (timestamps, dynamic footer hints, verbose `L` hint), and pure `state` machine (mouse coalescing, preview burst, search, verbose log modal, status TTLs) |
| Web unit tests | `crates/web/src/{format,markdown,query}.rs` | 12 | Relative time & short SHA formatting, TUI-matching timestamp labels, `syntect` fenced code & `@ref` highlighting, XSS sanitization, blockquote/table/task-list handling, `@ref` splitting, tolerant query parsing, filter URL builders, `sanitize_back_url` open-redirect defense |
| VPS simulator unit tests | `tools/vps-sim/src/{cli,cmd,ssh_config,ssh_client}.rs` | 24 | `clap` CLI mode/topology/flag/port/overflow/collision validation (env-isolated) + env bindings (`LORE_SIM_SSH_PORT`, `LORE_SIM_GIT_SSH_PORT`), shell quoting, `GIT_SSH_COMMAND`, `clean_env_for_lore` override stripping, Cargo JSON artifact parsing, single-VPS & dual-VPS SSH config (incl. dynamic dev host alias) / forced-command `authorized_keys` / hook SSH config / `post-receive` hook / multi-user shared-`$HOME` config & hook rendering, `ssh-keyscan` / pubkey / `known_hosts` parsing, `ssh -T -o BatchMode=yes` command construction |
| Sandbox seeder unit tests | `tools/seed-sandbox/src/{cli,cmd,git_fixtures,github,paths}.rs` | 13 | `clap` CLI defaults/flags/validation, shell quoting, slug extraction, line normalization, Cargo JSON artifact parsing (`lore` + `lored`), sandbox env isolation, offline repo generation + `@ref` slicing/staleness via `lore-protocol`, distinctive token extraction, tag sanitization, `curl` stdin config escaping & HTTP response parsing |
| Server stdio integration | `crates/server/tests/integration.rs` | 10 | Real `lored` child process over pipes: handshake & malformed recovery, explicit `serve`, CRUD/global IDs/sort order, `created_at == updated_at` & bump rules, FTS5 search, multi-user WAL & author-only permissions, `@ref` guardrails & bare-repo fallback, digest over NDJSON & CLI, bare-repo `git push` hook ingestion, and restricted `lored ingest-push` NDJSON session (multi-batch, replay, `version_mismatch`, `--repo` `forbidden`, rejects `lored serve` RPCs) |
| Server setup integration | `crates/server/tests/setup_integration.rs` | 6 | Real `lored` binary covering `key add-dev`/`add-hook`/`remove`/`list`, `hook install`/`uninstall` (`--dry-run`, idempotency, checksum tamper & custom-hook refusal), and read-only `doctor` diagnostics |
| Hook end-to-end integration | `crates/hook/tests/integration.rs` | 5 | `#![cfg(unix)]` offline bare-repo `git push` → `lore-hook` → `LORE_HOOK_LOCAL_CMD="lored ingest-push"`: `Refs`/`Fixes`/unknown `#ID` + multiline/quotes/Unicode/emoji, new branch + delete-only/zero-commit transport skip sentinel, idempotent replay keeping reopened item open, 210-commit multi-batch streaming via `git fast-import`, and graceful exit `0` on missing target / `--repo` `forbidden` / `--timeout 1` / unconfigured host |
| Hook setup integration | `crates/hook/tests/setup_integration.rs` | 7 | Real `lore-hook` binary covering `init`, `uninstall`, `install-hook`, `uninstall-hook`, and `doctor` across `system`, `user`, `shared-home`, and `separate-home` layouts (using `LORE_HOOK_KEYSCAN_CMD` and `LORE_HOOK_LOCAL_CMD`, zero network/SSH) |
| Client CLI & transport integration | `crates/client/tests/cli_integration.rs` | 6 | `SshClient` handshake/version mismatch/EOF stderr/CRUD + verbose sink latency/stderr/EOF capture, CLI `new`/`ls`/`<id>`/`digest` + dirty-file warning + bare-repo fallback, CLI `-v` logging to `stderr` without polluting `stdout`, `LORE_SSH_CONFIG` validation & `LORE_LOCAL_CMD` bypass, `lore new -e` draft cleanup & preservation on `@ref` or server errors |
| Ratatui `TestBackend` & worker | `crates/client/tests/tui_render.rs` | 22 | Narrow and wide (`>= 120` col) layouts, rounded borders & focus highlighting, thread header breadcrumb, body/reply cards & comment dividers, fenced code highlighting alongside `@ref` cards, mouse wheel scrolling, search highlighting/wrapped quoted phrases/auto-jump, `created`/`updated` timestamps, dynamic footer hints & notice expiration, verbose footer hint/help/log modal, overlays (help, edit picker, draft recovery, staleness badge), background `TuiWorker` round-trip, reconnect, verbose events, wake callback & superseded preview coalescing |
| End-to-end CLI & hook smoke | `crates/client/tests/cli_and_hook_smoke.rs` | 1 | `assert_cmd` + `predicates` (`#![cfg(unix)]`): `lore new --ref` → `lore ls` / `--all-repos` → piped `lore 1` → real `git commit` + `git push` closing `#1` via `post-receive` → `Fixes #9999` exits `0` → `lore digest --format slack-mrkdwn` |
| Interactive PTY smoke | `crates/client/tests/tui_pty_smoke.rs` | 10 | `termlens` PTY + fake `$EDITOR` scripts (`#![cfg(unix)]`, explicit 10s timeouts, zero `thread::sleep`): create/`@ref`/reply/close/quit (`100×30`), wide split-pane + FTS5 search (`130×30`), wide preview update after reply & return, draft preservation on invalid `@ref` (`100×30`), TTY-interactive `$EDITOR` suspend/resume & `o` jump-to-line (`n`/`r`/`e`/`o`), OSC 52 + fake `wl-copy` native clipboard fallback, live `SIGWINCH` resize across `119`/`120` threshold, mid-session `lored` disconnect banner/state preservation + `R` reconnect, SGR mouse wheel scrolling + 25ms burst coalescing across all 4 panes, verbose `-v`/`L` live follow, `g`/`G` scrolling & post-exit `stderr` dump |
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
cargo run -p vps-sim -- --test   # requires Docker (verifies both single-vps and dual-vps)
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

[tools/seed-sandbox](../tools/seed-sandbox) is an internal Rust workspace tool (`publish = false`, excluded from `default-members`, depending directly on `lore-protocol` with zero new external crates) for manual visual QA of the `lore` TUI. It builds `lore` and `lored`, sets up two Git repositories, populates a throwaway SQLite database strictly through the real `lored` NDJSON wire (alternating across `alice`, `bob`, `matti`, and `sara`) and `lored ingest-hook`, verifies FTS5 search and `commit_links`, prints a cheat sheet of notable `#ID`s, and launches `lore` interactively inside the primary repo. Online mode uses system `curl` for optional GitHub API fetching and falls back gracefully to synthetic offline issues if `curl` is unavailable, offline, or rate-limited.

- **Isolation:** All cloned repos, bare hook repo, push worktree, and SQLite state live strictly under `/tmp/lore-sandbox` (`lore.db`, `repos/`, `bare/`, `push-worktree/`), and `lore` is launched with `LORE_CONFIG=/tmp/lore-sandbox/config.toml` alongside `LORE_LOCAL_CMD` so `~/.config/lore` and this repository are never touched.
- **Offline test safety:** The script is intentionally **not** wired into `cargo nextest` so automated tests stay offline and deterministic.

### Common Invocations

```bash
# Online: shallow-clone default GitHub repos, fetch real issues/comments, and launch lore
cargo run -p seed-sandbox -- --reset

# Offline: synthesize two local multi-commit repos (sandbox-core, sandbox-ui) and synthetic issues
cargo run -p seed-sandbox -- --reset --offline

# Build and launch optimized release binaries (or add --skip-build on subsequent runs)
cargo run -p seed-sandbox -- --offline --release
cargo run -p seed-sandbox -- --offline --release --skip-build

# Seed, verify FTS5 + commit_links, print cheat sheet + launch command, and exit without launching TUI
cargo run -p seed-sandbox -- --reset --offline --no-launch

# Custom GitHub repos (optionally set GITHUB_TOKEN for higher API rate limits)
cargo run -p seed-sandbox -- --reset --primary-repo BurntSushi/ripgrep --secondary-repo ratatui/ratatui
```

### CLI Flags

| Flag | Default | Behavior |
| :--- | :--- | :--- |
| `--reset` | `false` | Wipe `/tmp/lore-sandbox` completely (including cloned repos) before rebuilding. Without `--reset`, existing clones under `/tmp/lore-sandbox/repos/` are reused while `lore.db`, `bare/`, and `push-worktree/` are rebuilt cleanly so `#ID`s stay deterministic. |
| `--offline` | `false` | Skip all network calls; synthesize local repos (`sandbox-core`, `sandbox-ui`) and 15 synthetic backlog items. |
| `--release` | `false` | Build (`cargo build -p lore-server --bin lored -p lore-client --bin lore --release`) and run `target/release/{lore,lored}` instead of debug binaries. |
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

## Docker VPS Simulator & E2E Suite

[docker/docker-compose.yml](../docker/docker-compose.yml) and [tools/vps-sim](../tools/vps-sim) (a Rust workspace tool depending directly on `lore-protocol` for compile-time wire safety) simulate both production OpenSSH topologies locally:

- **`single-vps`** (`docker/single-vps/Dockerfile`): OpenSSH + `lored` + bare Git + local `lored ingest-hook` on one container (`127.0.0.1:2222`).
- **`dual-vps`** (`docker/dual-vps/Dockerfile`): Split-host deployment over a dedicated Docker bridge network (`lore_dual_net`) with **zero shared volumes**:
  - **`lore-vps`** (`127.0.0.1:2222`): OpenSSH + `lored` + SQLite WAL on named volume `lore_dual_data`. No `git`, no `lore-hook`, no `--repos-dir`, no outbound SSH keys.
  - **`git-vps`** (`127.0.0.1:2223`): OpenSSH + `git` + `lore-hook` + bare repos on named volume `lore_dual_git`. No `lored`, no `sqlite3`. Forwards `post-receive` events over strict one-way SSH to `lore-vps` using a dedicated ephemeral deploy key forced to `lored ingest-push` and a dynamically pinned `known_hosts`.

Pure unit tests inside `tools/vps-sim` run offline in `cargo nextest`, while Docker is only invoked when running the `vps-sim` binary itself.

### Prerequisites & Layout

- **Docker** with Compose v2+ and BuildKit enabled (default in modern Docker).
- **Binary build strategy:** Multi-stage Dockerfiles (`rust:1-slim-bookworm` → `debian:bookworm-slim`) compile only the required binary per host (`lored` for `single-vps` and `lore-vps`; `lore-hook` for `git-vps`) using BuildKit cache mounts (`sharing=locked`). Use `--skip-build` after the first build to reuse existing images and the local `lore` binary.
- **SQLite WAL safety:** `/var/lib/lore` and `/srv/git` live on independent **named Docker volumes**, never host bind mounts.

### Ephemeral State & Isolation

All generated keys (`alice`, `bob`, `git`, and dual-VPS `hook` Ed25519), `known_hosts`, `ssh_config` (`lore-sim-alice`, `lore-sim-bob`, `git-sim`), empty `LORE_CONFIG`, and cloned repos live strictly under `/tmp/lore-vps-sim`. No secrets are baked into Docker images, nothing is written to the repository, and your real `$HOME`, `~/.ssh/config`, and `~/.config/lore` are never modified.

### Common Invocations

```bash
# Run the automated fail-fast E2E suites for BOTH single-vps and dual-vps (tears down on exit)
cargo run -p vps-sim -- --test

# Target a single topology
cargo run -p vps-sim -- --test --topology single
cargo run -p vps-sim -- --test --topology dual

# Start an interactive local sandbox and print copy-pasteable shell exports
cargo run -p vps-sim -- --up                    # defaults to --topology single
cargo run -p vps-sim -- --up --topology dual    # split-host git-vps + lore-vps

# Fast subsequent restarts reusing built images and the local lore binary
cargo run -p vps-sim -- --up --topology dual --skip-build

# Build and run release binaries (host lore + container lored/lore-hook)
cargo run -p vps-sim -- --test --release

# Keep containers and /tmp/lore-vps-sim alive after --test for debugging
cargo run -p vps-sim -- --test --topology dual --keep

# Override loopback SSH ports (defaults: --port 2222 / LORE_SIM_SSH_PORT, --git-port port+1 / LORE_SIM_GIT_SSH_PORT)
cargo run -p vps-sim -- --up --topology dual --port 2322 --git-port 2323

# Tear down both topologies, named volumes, bridge network, and /tmp/lore-vps-sim
cargo run -p vps-sim -- --down
```

### Automated E2E Checks (`--test`)

#### `single-vps` (10 checks)

1. **SSH handshake & forced-command identity:** Verifies `LORE_SSH_CONFIG` + `-F <path>` appear in `-v` logs, client `remote_cmd` is ignored by OpenSSH forced commands, and `lore-sim-alice` / `lore-sim-bob` authenticate as `alice` / `bob`.
2. **CLI CRUD round-trip over SSH:** `lore new --ref`, `lore ls`, `lore ls --all-repos`, and piped `lore 1` Markdown output.
3. **Multi-user author-only permissions:** As `bob` over SSH NDJSON, comments on and closes/reopens `alice`'s `#1`, while `update_item` and `delete_item` are rejected with wire `code: "forbidden"`.
4. **Server-side `--repos-dir` `@ref` fallback:** Creates `#2` from outside any Git clone and verifies snapshotted lines resolved from `/srv/git/demo.git`.
5. **Real `git push` over SSH & `post-receive` hook:** Pushes `Refs #2` (links commit, stays open), `Fixes #1` (links commit, auto-closes `#1`), and `Fixes #9999` (exits `0`).
6. **`lore digest` over SSH & WAL-safe online backup:** Verifies `slack-mrkdwn` digest output, confirms `PRAGMA journal_mode = wal`, runs `sqlite3 .backup`, and verifies `PRAGMA integrity_check = ok`.
7. **`BatchMode=yes` fail-fast checks:** Confirms missing `LORE_SSH_CONFIG` fails pre-spawn and a mismatched host key fails fast with `Host key verification failed`.
8. **`lored key` helpers lifecycle:** Exercises `--dry-run`, `lored key add-dev --label laptop --pubkey-stdin`, idempotency, `lored key list`, real OpenSSH authentication as `carol`, and surgical `lored key remove --dev carol --label laptop` (confirming sentinel/`alice`/`bob` lines survive with `0600` and `carol` is subsequently rejected).
9. **`lored hook` & `lored doctor` helpers lifecycle:** Exercises `lored hook install` (`--dry-run`, apply, idempotency) on `helper-demo.git`, verifies `lored doctor` passes `6 passed, 0 warnings, 0 failed`, pushes `Fixes #3` over real SSH to close `#3`, verifies custom-hook refusal without `--force` on `custom-demo.git`, and runs surgical `lored hook uninstall` (`--dry-run` then apply).
10. **`allowed_origin_hosts` & `ssh -G` alias resolution:** Tests client `config.toml` (`["127.0.0.1"]`) allowing `demo` via offline `ssh -G` (`git-sim` → `127.0.0.1`), blocking a stray `github.com` repo (`ripgrep`), allowing explicit `--repo ops` without attaching stray branch/commit, falling back to `All Repos` on `lore ls`, server `/var/lib/lore/lored.toml` overriding conflicting client config (`["github.com"]`), and server `--allowed-origin-hosts` CLI flag overriding `lored.toml` in both blocking and allowing directions.

#### `dual-vps` (10 checks)

1. **Host isolation & developer SSH identity on `lore-vps`:** Verifies `git-vps` lacks `lored` and `/var/lib/lore` (and has executable `lore-hook`), `lore-vps` lacks `/srv/git`, `lore-hook`, and outbound SSH keys, and forced-command identity distinguishes `alice` vs. `bob`.
2. **CLI CRUD, author-only permissions & split-VPS `@ref` behavior:** `alice` creates `#1` with local `--ref` and `#2`; `bob` comments/closes/reopens `#1` while `update_item`/`delete_item` return `forbidden`; unresolved `--ref` from outside a Git clone fails cleanly with `server --repos-dir is not configured`.
3. **Cross-VPS `git push` → `lore-hook` → `lored ingest-push`:** Pushes multiline/quoted/Unicode/emoji `Refs #2` (keeps `#2` open, preserves summary), `Fixes #1` (auto-closes `#1`), and `Fixes #9999` (exits `0` without warnings).
4. **Least-privilege boundary check:** Uses `git-vps`'s hook deploy key to try invoking `lored --user alice` with developer `Request::Hello`, `CreateItem`, and `UpdateItem` payloads; verifies every response is `HookPushResponse::Error(invalid_request)` and no items were created or modified.
5. **Outage resilience drill & delete-only skip:** Stops `lore-vps`, pushes a commit (`Refs #2`) to `git-vps` verifying exit `0`, prompt completion (`< 12s`), and `lore-hook: warning:` on `stderr`; pushes a branch deletion while `lore-vps` is still stopped verifying exit `0` with no `lore-hook: warning:` (SSH skipped); restarts `lore-vps`, confirms host key unchanged, and verifies a recovery push links cleanly.
6. **Operational checks on `lore-vps`:** `lore digest --since 24h --format slack-mrkdwn` over SSH and WAL-safe online `sqlite3 .backup` (executed as user `lore`) + `PRAGMA integrity_check = ok`.
7. **`BatchMode=yes` fail-fast checks on `lore-vps`:** Confirms missing `LORE_SSH_CONFIG` fails pre-spawn and a mismatched host key fails fast with `Host key verification failed`.
8. **Multi-user shared-`$HOME` no-`sudo` layout (Scenario 3a) via helpers:** Provisions unprivileged `dev1`/`dev2` in group `devs` sharing `/srv/shared-home` on `git-vps`, runs `lore-hook init --layout shared-home --shared-only` (`dev1`, `--dry-run` → apply) and `--user-only` (`dev1`/`dev2`), registers both keys via `lored key add-hook`, installs `team.git`'s hook via `lore-hook install-hook --layout shared-home` (`--ssh-config /dev/null`), asserts `dev2` cannot read or delete `dev1.ed25519` and that non-interactive SSH `PATH` omits `$HOME/.local/bin`, verifies `dev2`'s `lore-hook doctor` and push catch missing `safe.directory` and foreign-owned `~/.ssh/config` (`Bad owner or permissions`), restores the managed hook, asserts `lore-hook doctor --check-connectivity` passes with `0 writes` for both users, pushes `Refs #3` (`dev1`) and `Fixes #3` (`dev2`), and executes surgical rollback (`uninstall-hook`, `uninstall --user-only`, `uninstall`, and `lored key remove --hook`) preserving unrelated `known_hosts` and `authorized_keys` entries.
9. **Single-user (`--layout user`) `lore-hook` + `lored` helpers lifecycle:** Exercises `lore-hook init --layout user --repo helper-dual` (`--dry-run`, apply, idempotency) with real `ssh-keyscan`, registers the repo-pinned key via `lored key add-hook --repo helper-dual`, verifies `lored doctor` passes cleanly, installs hook on `helper-dual.git` (and refuses custom hook on `custom-dual.git`), confirms `lore-hook doctor --check-connectivity` passes with `0 writes` and rejects `--repo wrong-repo`, pushes `Fixes #4` over real SSH to close `#4`, and runs surgical rollback on both hosts preserving sentinel/unrelated `known_hosts` and `authorized_keys` lines.
10. **`allowed_origin_hosts` & `ssh -G` alias resolution on `lore-vps`:** Runs the same client `config.toml`, explicit `--repo ops`, `lore ls` fallback, server `/var/lib/lore/lored.toml`, server `--allowed-origin-hosts` CLI flag override, and offline `ssh -G` (`git-sim` → `127.0.0.1`) checks against `lore-vps`.

---

## Manual QA Checklist

Run `cargo run -p seed-sandbox -- --offline` (or `--reset` online) for a pre-populated sandbox that covers most items below.

Automated tests use `LORE_LOCAL_CMD`, `TestBackend`, and POSIX `/bin/sh` TTY scripts inside `termlens`. The checklist below covers only host-emulator, OS, network, and browser behaviors that automated tests cannot fully verify.

### Terminal & Host Environment

- [ ] **Real `nvim`/`vim`/`nano` inside real `tmux`:** spot-check `n`, `r`, `e`, and `o` for editor-specific `DECSCUSR` cursor-shape reset, `tmux` escape-time, and truecolor palette quirks. *(Core suspend/resume, cooked mode, alternate screen, cursor visibility, mouse tracking, and header SGR restoration are automated in `tui_pty_smoke`.)*
- [ ] **Host clipboard paste & OSC 52 passthrough (`y`):** verify `Refs #<id>` actually pastes into another OS window via native tools (`wl-copy`/`xclip`/`xsel`/`pbcopy`) and over SSH / `tmux` (`set-clipboard on`). *(OSC 52 wire emission and native helper invocation are automated in `tui_pty_smoke`.)*
- [ ] **Silent SSH network drop:** verify behavior on a real TCP/network blackhole (e.g., Wi-Fi drop or laptop sleep relying on `ServerAliveInterval`) and confirm `R` reconnects once connectivity returns. *(Mid-session `lored` death, red disconnect banner, preserved UI state, and `R` reconnect are automated in `tui_pty_smoke`.)*
- [ ] **Terminal scroll feel:** spot-check trackpad/wheel inertia and subjective responsiveness on scroll-multiplier terminals (e.g., Zed, Alacritty, macOS). *(SGR wheel pane routing across List/Preview/Thread/`L` modal and 25ms burst coalescing are automated in `tui_pty_smoke`.)*

### Web UI (`lore-web`)

- [ ] **`lore-web` mobile & theming:** check `/` and `/items/{id}` at `375px` viewport width (no horizontal page scroll, horizontally scrollable code/tables, `>= 44px` tap targets) and verify both dark and light `prefers-color-scheme` modes.
