# Troubleshooting & Runbook

Common failures, root causes, and concrete fixes grounded in `lore`, `lored`, and `lore-web` behavior.

Back to [README.md](../README.md).

**On this page:**

- [First-Line Diagnostics (`doctor` + `-v`)](#first-line-diagnostics-doctor---v)
- [SSH `BatchMode=yes` / `ssh-agent` Failures](#ssh-batchmodeyes--ssh-agent-failures)
- [Timeouts, Stalled Connections & Firewall Rate Limits (`ufw limit`)](#timeouts-stalled-connections--firewall-rate-limits-ufw-limit)
- [`allowed_origin_hosts` Refusals & Unexpected `All Repos`](#allowed_origin_hosts-refusals--unexpected-all-repos)
- [Remote Shell Profile or MOTD Breaking NDJSON `stdout`](#remote-shell-profile-or-motd-breaking-ndjson-stdout)
- [`version_mismatch` Errors](#version_mismatch-errors)
- [SQLite Lock or Permission Errors](#sqlite-lock-or-permission-errors)
- [`post-receive` Hook Not Triggering or Not Closing Items](#post-receive-hook-not-triggering-or-not-closing-items)
- [Split-VPS `lore-hook` & `lored ingest-push` Failures](#split-vps-lore-hook--lored-ingest-push-failures)
- [Recovering Unsent `$EDITOR` Draft Files](#recovering-unsent-editor-draft-files)
- [`@ref` Resolution Failures](#ref-resolution-failures)
- [TUI & Clipboard Quirks](#tui--clipboard-quirks)
- [`lore-web` Read-Only Web Companion Issues](#lore-web-read-only-web-companion-issues)

## First-Line Diagnostics (`doctor` + `-v`)

Start here before digging into logs manually:

- **On the VPS / `lore-vps`:** checks DB/WAL writability, `PRAGMA quick_check`, `git`, `--repos-dir` hooks, `lored.toml` (`--config`), and `.ssh`/`authorized_keys` permissions & binaries (non-destructive; uses a temporary write-probe file in the DB directory):
  ```bash
  sudo -u lore lored doctor \
    --db /var/lib/lore/lore.db \
    --repos-dir /srv/git \
    --authorized-keys /var/lib/lore/.ssh/authorized_keys
  # (Omit --repos-dir on split-VPS lore-vps.)
  ```
- **On `git-vps` (split-VPS):** checks `git`, `ssh`, key/dir permissions, UID ownership, `known_hosts`, `~/.ssh/config` ownership hazards, `safe.directory`, hook integrity, and optionally probes `lored ingest-push` with zero writes:
  ```bash
  sudo -u git lore-hook doctor \
    --layout system \
    --host lore@lore-vps.example.com \
    --check-connectivity \
    /srv/git/billing.git
  ```
- **On developer workstations:** trace config source, `ssh` argv, NDJSON wire traffic, latency, remote `stderr`, editor, clipboard, and `@ref` resolution:
  ```bash
  lore -v ls --all-repos
  lore -v                  # press L in the TUI to open the Verbose Log modal
  ```

Verbose output logs strictly to `stderr` in CLI mode so `stdout` stays clean.

---

## SSH `BatchMode=yes` / `ssh-agent` Failures

**Symptoms:** `Permission denied (publickey)`, `Host key verification failed`, or immediate disconnect on startup.

**Cause:** `lore` always runs `ssh -T -o BatchMode=yes [-F <path>] <host> <remote_cmd>`, which disables interactive passphrase and host-key prompts so the TUI never hangs.

**Fix:**
1. Test the exact command manually (include `-F "$LORE_SSH_CONFIG"` if set):
   ```bash
   ssh -T -o BatchMode=yes lore@vps.example.com
   # Or with LORE_SSH_CONFIG:
   ssh -T -o BatchMode=yes -F "$LORE_SSH_CONFIG" lore-sim-alice
   ```
2. Add your key to `ssh-agent`:
   ```bash
   ssh-add -l
   ssh-add ~/.ssh/id_ed25519
   ```
3. Accept the host key once interactively (or via `ssh-keyscan`) so it is stored in `~/.ssh/known_hosts`.
4. Confirm your key line exists in `/var/lib/lore/.ssh/authorized_keys` with mode `0600` (`.ssh` mode `0700`). Under OpenSSH `StrictModes yes`, the home directory (`/var/lib/lore`) must also not be group-writable—see the `StrictModes yes` note in [Step 2 of deployment.md](./deployment.md#step-2--create-the-lore-user--data-directory).

### `invalid LORE_SSH_CONFIG` Errors

If `lore` fails before spawning `ssh` with `invalid LORE_SSH_CONFIG '...'`:
- **Empty / whitespace-only:** unset `LORE_SSH_CONFIG` (`unset LORE_SSH_CONFIG`) to use OpenSSH's default config.
- **File does not exist / is a directory / not readable:** verify the path points to a readable SSH config file (not a directory or broken symlink).
- When `LORE_LOCAL_CMD` is set, `LORE_SSH_CONFIG` is ignored completely.

---

## Timeouts, Stalled Connections & Firewall Rate Limits (`ufw limit`)

`lore` enforces a unified request and connect timeout (default **`12s`**, configurable via `timeout_secs` in `~/.config/lore/config.toml` or `LORE_TIMEOUT_SECS`, range `1..=3600`). One-shot CLI commands fail fast on timeout (`lore new -e` preserves the draft file on disk); the TUI kills the wedged child `ssh` process, turns the top-right indicator red, and retries automatically along `2s → 4s → 8s → 16s → 30s` before falling back to manual `R` (never auto-replaying mutations).

### `ControlMaster` Half-Open Socket Caveat

On timeout, `lore` kills its own child `ssh` process so the hung request aborts cleanly, but that does not close a background `ControlMaster` connection. If the shared master connection goes half-open (for example, after laptop sleep or a silent Wi-Fi drop), every reconnect attempt will keep attaching to that dead master socket and timing out until it is closed—either automatically by `ServerAliveInterval` (if configured) or manually:

```bash
ssh -O exit lore-vps
```

Without `ServerAliveInterval`, a dead master can stay open until the OS TCP timeout expires or you run `ssh -O exit` yourself.

Add client keepalives to `~/.ssh/config` so OpenSSH detects dead TCP connections automatically (note that **Windows OpenSSH does not support `ControlMaster`**):

```sshconfig
Host lore-vps
  HostName vps.example.com
  User lore
  IdentitiesOnly yes
  ServerAliveInterval 30
  ServerAliveCountMax 3
  # Unix (Linux/macOS) only:
  ControlMaster auto
  ControlPath ~/.ssh/sockets/%C
  ControlPersist 10m
```

### Orphaned `lored` Processes on Silent Drops (VPS `sshd_config`)

If a client disappears without sending TCP RST/FIN, its server-side `lored` process stays alive until `sshd` drops the session. Configure keepalives in `/etc/ssh/sshd_config` (or a drop-in under `/etc/ssh/sshd_config.d/`) on the VPS and reload `sshd`:

```sshconfig
ClientAliveInterval 60
ClientAliveCountMax 3
```

### `Connection refused` After Rapid `lore` Runs (`ufw limit`)

**Symptoms:** Opening and closing `lore` (or running several `lore ls` / `lore new` commands back to back) briefly fails with `Connection refused` even though `sshd` is healthy.

**Cause:** `ufw limit ssh` rate-limits new TCP connections from the same IP (6 connections per 30 seconds by default).

**Fix:**
- **Unix clients (recommended):** Enable `ControlMaster auto` + `ControlPersist` in `~/.ssh/config` (above) so repeated `lore` invocations reuse one SSH session instead of opening new TCP connections.
- **VPS firewall (if key-only SSH is enforced):** Switch `ufw limit` to `allow` (e.g., `sudo ufw delete limit OpenSSH && sudo ufw allow OpenSSH`, or the matching port rule).

---

## `allowed_origin_hosts` Refusals & Unexpected `All Repos`

**Symptoms:** `lore new` fails with:

```text
local Git repo '<repo>' (<origin>) is not in <server|client> allowed_origin_hosts; pass --repo <name> to target a repository explicitly
```

Or `lore ls` / the TUI unexpectedly opens in `All Repos` from inside a Git repository.

**Diagnose first:** Run `lore -v ls` to inspect the exact `ignored local repo '...' (...)` line and see whether the `server` or `client` supplied the active policy.

**Common causes & fixes:**

1. **SSH alias in `origin` remote:** Ensure `~/.ssh/config` (or `LORE_SSH_CONFIG`) defines `HostName` for the alias so offline `ssh -G` resolves it to an allowed host.
2. **Port or wildcard in `allowed_origin_hosts`:** Entries must be exact, bare hostnames or IPs (no `:port`, no `*.example.com`, no subdomain matching).
3. **No `origin` remote or local/`file://` remote:** Repositories without a network `origin` host do not match an active policy.
4. **Server policy overriding client `config.toml`:** Check `<db_dir>/lored.toml` and `--allowed-origin-hosts` / `LORE_ALLOWED_ORIGIN_HOSTS` on the server (a non-empty server list overrides client `config.toml`). Run `lored doctor` on the server to validate `lored.toml` and catch malformed host entries.
5. **Intentional non-Git bucket (e.g., `ops`):** Pass `--repo ops` on the CLI or set `repo: ops` in `$EDITOR` frontmatter.

---

## Remote Shell Profile or MOTD Breaking NDJSON `stdout`

**Symptoms:** JSON decode error on connect (unexpected non-JSON characters before `hello_ok`).

**Cause:** `lored serve` shares `stdout` with OpenSSH's command output. If `.bashrc`, `.profile`, or `/etc/motd` prints text on non-interactive SSH login, `lore` tries to parse it as NDJSON.

**Fix:**
- Preferred: use a forced `command="/usr/local/bin/lored ..."` entry in `authorized_keys` with the `lore` user's shell set to `/bin/sh` (see [deployment.md](./deployment.md)).
- Otherwise, guard shell rc output so it only runs for interactive shells:
  ```sh
  case $- in
    *i*) ;;
    *) return ;;
  esac
  ```
- Confirm `stdout` starts cleanly with JSON:
  ```bash
  printf '{"req_id":1,"type":"hello","protocol_version":1}\n' \
    | ssh -T -o BatchMode=yes lore@vps.example.com
  ```

---

## `version_mismatch` Errors

**Symptoms:** `protocol version mismatch: client=<x>, server=<y>`.

**Cause:** The client `lore` and server `lored` were compiled with different `PROTOCOL_VERSION` values.

**Fix:**
1. Compare versions:
   ```bash
   lore --version
   ssh -T -o BatchMode=yes lore@vps.example.com --version  # if no forced command
   ```
2. Upgrade the mismatched binary following the atomic upgrade procedure in [operations.md](./operations.md#safe-upgrade-procedure).

---

## SQLite Lock or Permission Errors

**Symptoms:** `database is locked`, `attempt to write a readonly database`, or `unable to open database file`.

**Cause:** SQLite WAL mode requires write permission on the **directory** containing `lore.db` (to create/update `lore.db-wal` and `lore.db-shm`), not just the `.db` file. NFS/network filesystems also break WAL shared-memory locking.

**Fix:**
1. Run `sudo -u lore lored doctor --db /var/lib/lore/lore.db --authorized-keys /var/lib/lore/.ssh/authorized_keys` (add `--repos-dir /srv/git` on single-VPS) to pinpoint directory/file permission errors immediately.
2. Check ownership and permissions on `/var/lib/lore` and its files:
   ```bash
   ls -la /var/lib/lore
   ```
   Ensure the right user(s) have read/write access:
   - **Single-VPS:** `chown lore:git /var/lib/lore && chmod 2770 /var/lib/lore` (or a `2770 lore:git` data subdirectory if OpenSSH `StrictModes yes` rejects a group-writable home directory).
   - **Split-VPS (`lore-vps`):** only `lore` accesses `/var/lib/lore` (`chown lore:lore /var/lib/lore && chmod 0750 /var/lib/lore`).
3. Confirm `/var/lib/lore` is on a local filesystem (`df -T /var/lib/lore`).
4. Verify no process holds an orphaned exclusive lock:
   ```bash
   lsof /var/lib/lore/lore.db
   ```

---

## `post-receive` Hook Not Triggering or Not Closing Items

**Symptoms:** Pushing a commit with `Fixes #42` succeeds, but `#42` stays open and has no commit link.

**Checks:**
1. Run `sudo -u lore lored doctor --db /var/lib/lore/lore.db --repos-dir /srv/git` and verify `repos-dir` counts your hook as Lore-managed (or re-install via `lored hook install`).
2. **Executable bit:** `ls -l /srv/git/<repo>.git/hooks/post-receive` must show `-rwxr-xr-x`. Fix with `chmod 0755`.
3. **Matching `--db` path:** Verify the hook points to the exact same `--db` file as `authorized_keys`.
4. **Matching repo name:** `basename "$(pwd)" .git` must match `items.repo`. If a bare repo directory is named differently, hardcode `--repo <name>` in that hook.
5. **Commit directive syntax:** Must match word-bounded `refs`/`ref`/`see`/`relate(s) to #ID` or `fix(es/ed)`/`close(s/d)`/`resolve(s/d) #ID`. Words like `prefixes #42` or `discloses #42` intentionally do not match.
6. **Check `stderr` warnings on push:** `lored ingest-hook` always exits `0` so it never blocks `git push`; warnings are printed to `stderr` (`remote: lored ingest-hook: warning: ...`).
7. **Re-run safely:** Because `commit_links` has `UNIQUE (item_id, repo, commit_sha)`, manually replaying a ref update into `lored ingest-hook` is idempotent.

---

## Split-VPS `lore-hook` & `lored ingest-push` Failures

`lore-hook` always exits `0` so it never blocks `git push`, surfacing diagnostics on `stderr` (`remote: lore-hook: warning: ...`). Run `lore-hook doctor --check-connectivity` on `git-vps` first to diagnose key/directory permissions, UID ownership, `known_hosts`, `~/.ssh/config` hazards, `safe.directory`, hook integrity, and SSH auth in one shot. See [split-vps.md](./split-vps.md) for single-user, no-`sudo`, and multi-user setup layouts.

| Symptom | Cause & Fix |
| :--- | :--- |
| `Permission denied (publickey)` or `Host key verification failed` | Verify the configured `--identity` private key is readable only by the pushing user (`0600`), its `.pub` line is in `/var/lib/lore/.ssh/authorized_keys` on `lore-vps`, and `lore-vps`'s host key is appended to the pushing user's `known_hosts` (`ssh-keyscan ... >>`). |
| `transport timed out after Ns` | Network latency or hung SSH session exceeded `--timeout` (default `15s`) or `--connect-timeout` (default `5s`). Test connectivity from `git-vps` with `ssh -T -o BatchMode=yes -o ConnectTimeout=5 -i <identity-key> lore@lore-vps.example.com` (add `-F /dev/null` or your `--ssh-config` path if set). |
| `UNPROTECTED PRIVATE KEY FILE` (OpenSSH) | Private key permissions are wider than `0600`. Run `chmod 0600 <key>`. |
| `invalid SSH identity file` (`lore-hook` pre-check) | `--identity` path is empty, missing, a directory, or unreadable by the pushing user (e.g., another user's `0600` key in a shared-home setup). Give each Linux user their own `0600` key (e.g., `$HOME/.lore-hook/keys/$(id -un).ed25519`) and register each `.pub` key on `lore-vps`. |
| `Bad owner or permissions on ~/.ssh/config` | Common in multi-user shared-`$HOME` deployments where `$HOME/.ssh/config` is owned by another UID. Pass `--ssh-config /dev/null` in `hooks/post-receive`, remove the shared `~/.ssh/config`, or use per-user `0600` SSH config files keyed by `$(id -un)`. |
| `fatal: detected dubious ownership in repository` (in `git log` / `git for-each-ref` warnings) | The bare repository is owned by another UID. Add the bare repo via `git config --global --add safe.directory /path/to/repo.git`. Directory wildcards (`/path/*`) require Git `>= 2.46`; on older Git (e.g., Debian 12's 2.39 or Ubuntu 24.04's 2.43), add each exact repo path or use `'*'` if all repos on the host are trusted. |
| `lore-hook: not found` during `git push` | Non-interactive SSH push sessions often omit `$HOME/.local/bin` from `PATH`. Invoke `lore-hook` with an explicit `$HOME/...` or absolute path in `hooks/post-receive`. |
| `GLIBC_2.xx not found` when running `lore-hook` on `git-vps` | Binary was dynamically linked against a newer `glibc` than `git-vps` provides. Cross-compile a static `musl` binary (`cargo build --release -p lore-hook --target x86_64-unknown-linux-musl`) or build on a matching Linux environment. |
| `server rejected push (version_mismatch)` | `lore-hook` on `git-vps` and `lored` on `lore-vps` were compiled with different `HOOK_PROTOCOL_VERSION` values. Upgrade `lore-hook` alongside `lored`. |
| `server rejected push (forbidden): push for repo '...' is not permitted by this key` | The deploy key's forced `lored ingest-push --repo <NAME>` allow-list does not match the pushed repo name. Update `--repo` in `authorized_keys` or remove it to allow all valid repos. |
| `missing SSH target host` | Pass `--host user@lore-vps` (or set `LORE_HOOK_HOST` / `LORE_HOOK_LOCAL_CMD`) in `hooks/post-receive`. |
| No server `--repos-dir` fallback or `lore-web` staleness badges | Expected in V1 split-VPS deployments where bare repos do not live on `lore-vps`. Developers still resolve `@ref`s and view staleness locally inside their Git clones. |

---

## Recovering Unsent `$EDITOR` Draft Files

Drafts are stored under `$TMPDIR` (default `/tmp`) as `lore-draft-<pid>-<nanos>-<attempt>.md` and are **never deleted** on failure or when a new item has an empty title with a non-empty body.

- **Inside the TUI:** When submission fails, the **Draft Preserved** modal shows the exact path.
  - Press `Enter` or `e` to re-open the draft with `<!-- LORE ERROR: ... -->` prepended at the top, fix the issue, and save to resubmit.
  - Press `Esc` or `q` to dismiss while keeping the file on disk (the path also appears in the footer).
- **From CLI (`lore new -e`):** Read the `draft preserved at '...'` path printed to `stderr`.
- **Finding older drafts:**
  ```bash
  ls -lt "${TMPDIR:-/tmp}"/lore-draft-*.md
  ```

---

## `@ref` Resolution Failures

| Error | Cause & Fix |
| :--- | :--- |
| `local repository has no HEAD commit` (unborn repo) | Repository has zero commits yet. Create an initial commit before using `@ref path:line`, or specify an explicit commit. |
| `server --repos-dir is not configured` | You referenced a file outside the matching local repo (or with an unpushed/unknown commit), and `lored` lacks `--repos-dir`. Add `--repos-dir /srv/git` to `authorized_keys` (or `LORE_LOCAL_CMD`). |
| `code ref has N lines, exceeding maximum of 60` | Narrow the range to 60 lines or fewer; `lore` strictly rejects oversized refs rather than truncating them. |
| `uncommitted local changes` warning | Non-fatal: `lore` always snapshots from `HEAD` (not dirty working-tree lines). Commit changes first if you want the edited lines captured. |
| Invalid path error | `@ref` paths must be repo-relative POSIX paths (no leading `/`, no `..` or `.`, no `\`). |

---

## TUI & Clipboard Quirks

- **Bare `lore` exits with TTY error:** `lore` refuses to start the TUI when `stdin` or `stdout` is piped. Use `lore ls`, `lore new`, `lore <id>`, or `lore digest` in scripts.
- **`y` prints `Sent 'Refs #N' via OSC 52 clipboard` but clipboard is empty:**
  - Inside `tmux`, enable OSC 52 passthrough in `~/.tmux.conf`:
    ```tmux
    set -s set-clipboard on
    ```
  - On Linux desktops without OSC 52 support, install `wl-clipboard` (`wl-copy`) on Wayland or `xclip`/`xsel` on X11.
- **No split pane in List View:** Terminals narrower than `120` columns collapse to single-pane mode by design. Widen the terminal to `>= 120` columns for List + Preview.

---

## `lore-web` Read-Only Web Companion Issues

| Symptom | Cause & Fix |
| :--- | :--- |
| `database is not initialized (run lored first)` | `lore-web` opens SQLite strictly read-only and never creates or migrates the schema. Run `lored` once against `--db` first. |
| `database schema version X is newer than supported version Y` | `lore-web` was built against an older `SCHEMA_VERSION` than `lored`. Upgrade `lore-web` alongside `lored`. |
| `GET /healthz` returns `503 unavailable` | Check that `--db` exists and that the `lore-web` user can read the DB file and access its parent directory for WAL/SHM files. |
| No `@ref` staleness badges shown | Set `--repos-dir` (or `LORE_REPOS_DIR`) to the directory containing `<repo>.git` bare repos and verify read permissions; missing/unreadable repos fail silently. |
| Unreachable from another host | `lore-web` defaults to `--bind 127.0.0.1:8080` (loopback only) because it has no built-in auth. Put it behind an authenticated TLS reverse proxy (Caddy/Nginx/Tailscale), or explicitly override `--bind` / `LORE_WEB_BIND` only on a trusted private interface. |
