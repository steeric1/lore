/plan Implement configurable request/connect timeouts, TUI exponential-backoff retries with live status feedback, and OpenSSH keepalive/firewall documentation updates in `lore-client` and `docs/`.

Because this is a fresh session, inspect the workspace thoroughly before proposing the plan:

- `crates/client` (especially `config.rs`, `ssh.rs` / transport client, CLI entrypoints, `tui/mod.rs`, `tui/state.rs`, `tui/worker.rs`, `tui/render.rs`, and existing unit/integration/`TestBackend`/PTY tests).
- `docs/user-guide.md`, `docs/troubleshooting.md`, `docs/testing.md`, `docs/architecture.md`, and `AGENTS.md`.

## Goals

1. **Unified configurable timeout (default `12s`) in `lore-client`:**
    - Apply a single shared timeout (default **12 seconds**) to both establishing a session (spawn `ssh` + `hello`/`hello_ok` handshake) and awaiting any individual RPC response (`list_items`, `get_item`, `create_item`, `digest`, etc.).
    - Make the timeout configurable in `~/.config/lore/config.toml` (validate positive duration/seconds; inspect existing `config.toml` and env-var conventions to keep naming and verbose-log reporting consistent).
    - **One-shot CLI commands (`lore ls`, `lore new`, `lore <id>`, `lore digest`):** Fail fast on timeout with a clear error message and non-zero exit code—no retry loop. If `lore new -e` times out, preserve the `$EDITOR` draft on disk as usual.
    - **No `tokio`, no protocol/server changes, no app-level keepalives:** Keep `lore` synchronous (cross-platform Linux + Windows) and keep transport keepalives strictly outside `lore`'s scope (handled by OpenSSH). Use a dedicated `stdout` reader thread inside `SshClient` feeding an `std::sync::mpsc` channel with `recv_timeout`, killing and reaping the child `ssh` process on timeout so the reader thread exits cleanly and never hangs.

2. **TUI connection indicator & unified status UX:**
    - **Green (`● <user>`):** Connected and healthy.
    - **Yellow:**
        - Shown during the **initial connection attempt** (`◌ connecting…`).
        - Shown if an in-flight normal refresh/read has not completed after a short grace period (~`1.5s–2s`), avoiding header flicker on fast normal operations.
    - **Red (sticky until `hello_ok`):**
        - Entered immediately on disconnect or timeout.
        - **Stays red** during cooldown countdowns (showing seconds remaining next to the top-right status indicator, e.g. `✕ retry in 4s`) AND while retry attempts are in flight (e.g. `✕ retrying…`).
        - Only returns to green once a fresh `hello_ok` handshake succeeds.
    - **Single consistent status surface:** Clean up split/stuck `"Refreshing…"` messages (currently an inline pane label can stay stuck alongside a separate bottom status-bar `"Refreshing…"`). Operational refresh, timeout, and retry states should be communicated clearly and consistently in the bottom status bar alongside the top-right indicator.

3. **TUI exponential backoff, double-`R` confirmation & manual fallback:**
    - **5-attempt automatic retry curve:** On disconnect or timeout, schedule up to **5 automatic retries** with cooldowns **`2s → 4s → 8s → 16s → 30s`**.
    - **Double-`R` force retry during an active cooldown:**
        - Pressing `R` **once** while waiting on an automatic retry cooldown does not immediately reconnect; it arms confirmation and updates the bottom status bar (e.g., `Retrying in Xs — press R again to force retry`).
        - Pressing `R` a **second time** while armed skips only the remaining cooldown and runs that retry immediately—**without resetting the retry counter or curve position** (e.g., forcing during the `4s` cooldown means if that attempt fails, the next scheduled cooldown is still `8s`).
        - Disarm the confirmation cleanly when the cooldown fires, on cancel/other navigation as appropriate, or after a short timeout.
    - **Manual-only mode after 5th failure:**
        - Once the 5th automatic retry fails, stop all automatic/scheduled retries and settle on `✕ disconnected — press R to reconnect`.
        - In manual-only mode, a **single `R`** immediately attempts a reconnect (no double-`R` confirmation). If a manual attempt fails, remain in manual-only mode without restarting the 5-attempt automatic loop.
        - Only a **successful reconnect (`hello_ok`)** resets the 5-attempt retry budget.
    - **Never auto-retry mutations:**
        - Auto-reconnect and refresh read views (`list_items` / `get_item`) safely, but **never** automatically replay timed-out write RPCs (`create_item`, `update_item`, `add_comment`, `update_comment`, `set_item_status`, `set_item_pinned`, `set_item_tags`) to avoid duplicate items/comments if the server already committed before the pipe died.
        - On a write timeout: kill the wedged transport, transition to red + backoff, preserve any `$EDITOR` draft on disk, and surface a clear error telling the user to verify after reconnecting.

4. **Documentation updates (`docs/user-guide.md`, `docs/troubleshooting.md`, `docs/testing.md`, `docs/architecture.md`):**
    - Document the new `config.toml` timeout option (default `12s`), CLI fail-fast timeout, and TUI yellow/red status + 5-step backoff + double-`R` force-retry behavior.
    - Document recommended OpenSSH & VPS configuration (kept outside `lore`'s scope):
        - Client `~/.ssh/config`: `ControlMaster auto`, `ControlPath`, `ControlPersist`, `IdentitiesOnly yes`, `ServerAliveInterval 30`, `ServerAliveCountMax 3` (noting Windows OpenSSH does not support `ControlMaster`).
        - VPS `sshd_config`: `ClientAliveInterval 60`, `ClientAliveCountMax 3` so orphaned `lored` processes are reaped promptly on silent network drops.
        - VPS firewall (`ufw limit`): why opening/closing `lore` rapidly can trigger `Connection refused`, fixed by `ControlMaster` on Unix clients or switching `ufw limit` to `allow` when key-only SSH is enforced.
    - **Important `ControlMaster` caveat to document clearly (and account for in UX/error copy where helpful):** Killing `lore`'s child `ssh` process unsticks the TUI immediately, **however** if a user uses `ControlMaster` without `ServerAliveInterval` and the master socket goes half-open, reconnect attempts will continue attaching to the wedged master and timing out until `ServerAliveInterval` (or manual `ssh -O exit <host>`) reaps the master.
    - Also fix two minor list-numbering nits in `docs/troubleshooting.md` (duplicate `2.` under SQLite lock errors, and `0.` start under `post-receive` checks) if still present.

## Constraints & Invariants

- **Zero `tokio` in `lore`, `lored`, or `lore-hook`.**
- **Zero wire-protocol or server changes:** `PROTOCOL_VERSION`, `HOOK_PROTOCOL_VERSION`, `SCHEMA_VERSION`, and `lored` remain unchanged.
- **Cross-platform:** Must compile and work cleanly on both Linux and Windows (`lore.exe`), with no Unix-only syscalls needed for pipe timeouts.
- **Fast, deterministic offline tests:** All `cargo nextest` tests must stay 100% offline with zero real `ssh` and fast test-injected timeouts/backoff intervals (milliseconds, not 12–30s sleeps). Verify child processes and reader threads are reaped cleanly with no leaked zombie processes or hung threads.

## Architectural Decisions Left to the Planner

Inspect `crates/client` and propose the cleanest design for:

- Exact `config.toml` key name (and optional env-var override, if consistent with existing config precedence) plus validation rules and `-v`/`--verbose` trace messages.
- `SshClient` reader-thread lifecycle, clean shutdown on normal drop vs. timeout kill, and typed timeout error classification (`TransportError::TimedOut` vs. `Disconnected` / EOF) so `TuiWorker` and CLI callers handle timeouts cleanly.
- How `TuiWorker` handles in-flight cancellations/superseded requests, distinguishing read vs. write RPC timeouts, and coordinating with the UI event loop's deadline/countdown ticks (`recv_timeout` wakeups for 1s countdown updates and grace-period yellow transitions without busy-looping).
- Exact state-machine representation in `tui/state.rs` for:
    - initial connect vs. healthy vs. slow-grace yellow vs. backoff cooldown vs. retrying vs. manual-only disconnected,
    - double-`R` confirmation arming/disarming rules,
    - eliminating the stuck inline pane `"Refreshing…"` label in favor of unified feedback.
- Test coverage plan across unit tests (`config`, `ssh` timeout kill, pure `tui/state` transitions), `TestBackend` render tests (yellow/red badges, countdown, double-`R` prompt, manual-only banner), CLI integration tests (fail-fast timeout + draft preservation), and PTY smoke tests (simulated hung server → timeout → backoff → reconnect).

## Verification Criteria

Before implementation is considered complete, all of the following must pass:

- `cargo nextest run --profile agent --cargo-quiet --workspace`
- `cargo clippy -q --workspace --all-targets -- -D warnings`
- `cargo fmt --check`
- `cargo run -p vps-sim -- --test`

Present a structured implementation plan (including config schema, `SshClient` timeout/reader-thread design, TUI state-machine transition table, test plan, and exact files to modify) for review before editing any files.
