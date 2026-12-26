# Deployment & VPS Administration

This guide covers building release binaries, configuring `lored` on a VPS with OpenSSH forced commands, installing bare-repo `post-receive` hooks, scheduling Slack digests, optionally deploying the read-only `lore-web` companion, taking WAL-safe backups, and performing safe upgrades.

Back to [README.md](../README.md).

## Prerequisites

- VPS running Linux/Unix with OpenSSH and `git` on `PATH` (required by `ingest-hook` and `--repos-dir` fallback).
- `sqlite3` CLI on the VPS for online WAL-safe backups and integrity checks.
- `jq` and `curl` if enabling the Slack webhook cron job.

---

## Building Release Binaries

Build `lored` for the VPS and `lore` for developer workstations:

```bash
# VPS binary (bundles SQLite + FTS5 statically via rusqlite "bundled")
cargo build --release -p lore-server

# Developer client binary
cargo build --release -p lore-client

# Optional read-only web companion binary
cargo build --release -p lore-web

# Optional lightweight remote post-receive hook binary (for split-VPS Git host)
cargo build --release -p lore-hook
```

Install `lored` (and optionally `lore-web`) on the VPS atomically:

```bash
sudo install -m 0755 target/release/lored /usr/local/bin/lored
/usr/local/bin/lored --version

# Optional:
sudo install -m 0755 target/release/lore-web /usr/local/bin/lore-web
/usr/local/bin/lore-web --version
```

For split-VPS deployments, install `target/release/lore-hook` on the **Git VPS** instead of `lored` (see [Split-VPS Deployment (`git-vps` + `lore-vps`)](#split-vps-deployment-git-vps--lore-vps) below).

---

## VPS User & SQLite Data Directory

Create a dedicated `lore` system user and data directory. If bare Git repositories live under a separate user (e.g. `git`), give `lore` read access to those repos (or share a group) so `--repos-dir` fallback works, and ensure the user running `git push` hooks can write to `/var/lib/lore` (for `lore.db`, `lore.db-wal`, and `lore.db-shm`).

```bash
# Example: shared `git` group so both SSH `lore` and bare-repo hooks share access
sudo useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore
sudo usermod -aG git lore          # allows lore to read /srv/git/*.git
sudo install -d -o lore -g git -m 2770 /var/lib/lore
```

If developers push directly as the `git` user, `g+rwX` + setgid (`2770`) on `/var/lib/lore` ensures `lored ingest-hook` can open the WAL database and create/update `-wal` and `-shm` files. Do **not** place the SQLite database on NFS or other network filesystems where WAL shared-memory locking is unreliable.

---

## WAL-Safe Online Backup & Restore

SQLite runs in `WAL` mode, so **never back up by copying `lore.db` alone**—recent writes may still sit in `lore.db-wal`.

### Online Backup

Use `sqlite3`'s online backup API (safe while `lored` is serving requests):

```bash
sudo install -d -o lore -g lore -m 0750 /var/backups/lore

BACKUP="/var/backups/lore/lore-$(date -u +%Y%m%dT%H%M%SZ).db"
sqlite3 /var/lib/lore/lore.db ".backup '$BACKUP'"
sqlite3 "$BACKUP" "PRAGMA integrity_check;"
```

### Restore Procedure

1. Temporarily block SSH access to `lored` (e.g., move `/var/lib/lore/.ssh/authorized_keys` aside or pause the hook).
2. Remove stale WAL/SHM files alongside the target database:
   ```bash
   sudo rm -f /var/lib/lore/lore.db-wal /var/lib/lore/lore.db-shm
   sudo install -o lore -g git -m 0660 /var/backups/lore/<chosen>.db /var/lib/lore/lore.db
   sqlite3 /var/lib/lore/lore.db "PRAGMA integrity_check;"
   ```
3. Restore SSH access. The next `lored` invocation re-enables WAL mode cleanly.

---

## OpenSSH `authorized_keys` Forced Commands

Authentication is handled entirely by OpenSSH; user identity comes from `--user <name>` on the forced command line.

Add one line per developer to `/var/lib/lore/.ssh/authorized_keys` (`chmod 0600`, parent `.ssh` `chmod 0700`):

```text
restrict,command="/usr/local/bin/lored --db /var/lib/lore/lore.db --user alice --repos-dir /srv/git" ssh-ed25519 AAAA... alice@laptop
restrict,command="/usr/local/bin/lored --db /var/lib/lore/lore.db --user bob --repos-dir /srv/git" ssh-ed25519 AAAA... bob@workstation
```

For older OpenSSH versions without `restrict`, spell out the flags explicitly:

```text
no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty,command="/usr/local/bin/lored --db /var/lib/lore/lore.db --user alice --repos-dir /srv/git" ssh-ed25519 AAAA... alice@laptop
```

- **Onboarding:** Append the developer's public key with a unique `--user <name>`. Give them `host = "lore@<vps>"` for `~/.config/lore/config.toml`.
- **Offboarding:** Delete that key line from `authorized_keys`. Existing issues, comments, and commit links attributed to that user remain intact.
- **Note on `remote_cmd`:** When `command="..."` is set in `authorized_keys`, OpenSSH always runs that forced command and ignores any client-supplied `remote_cmd`.

### `lored` Server CLI & Environment Variables

Global flags work across `serve` (default), `digest`, `ingest-hook`, and `ingest-push`:

| Flag | Env Var | Default | Notes |
| :--- | :--- | :--- | :--- |
| `--db <PATH>` | `LORE_DB` | `lore.db` | Path to SQLite database |
| `--user <USER>` | `USER` | — | Required for `serve` (not used by `digest`, `ingest-hook`, or `ingest-push`) |
| `--repos-dir <DIR>` | `LORE_REPOS_DIR` | none | Directory containing `<repo>.git` bare repos for fallback `@ref` resolution (`serve` only) |

---

## Bare-Repo `post-receive` Hook & `--repos-dir` Fallback

### How `--repos-dir` Fallback Works

When a client submits an unresolved `@ref` (for example, creating an item from outside a Git clone, or referencing a commit missing locally), `lored` looks up `<repos-dir>/<repo>.git` and runs `git --git-dir=<bare> show <commit>:<path>`. Repository names are validated (`[A-Za-z0-9._-]`, not `.`/`..`, max 128 chars) so they cannot escape `--repos-dir`.

### Installing `hooks/post-receive`

Create `/srv/git/<repo>.git/hooks/post-receive` (`chmod 0755`):

```sh
#!/bin/sh
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lored ingest-hook \
  --db /var/lib/lore/lore.db \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)"
```

If a repo already has a `post-receive` hook, buffer `stdin` to a temp variable/file or call `lored ingest-hook` without `exec` so both hooks receive the `<oldrev> <newrev> <refname>` lines.

To install across all existing bare repos without an existing hook:

```bash
for repo in /srv/git/*.git; do
  hook="$repo/hooks/post-receive"
  if [ -e "$hook" ]; then
    echo "skip (exists): $hook"
    continue
  fi
  cat > "$hook" <<'EOF'
#!/bin/sh
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lored ingest-hook \
  --db /var/lib/lore/lore.db \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)"
EOF
  chmod 0755 "$hook"
  echo "installed: $hook"
done
```

### Verifying the Hook

Test `lored ingest-hook` directly on a bare repo without modifying history:

```bash
HEAD_SHA="$(git --git-dir=/srv/git/billing.git rev-parse HEAD)"
printf '%s %s refs/heads/main\n' "$HEAD_SHA" "$HEAD_SHA" \
  | /usr/local/bin/lored ingest-hook \
      --db /var/lib/lore/lore.db \
      --repo billing \
      --git-dir /srv/git/billing.git
echo "exit=$?"
```

`lored ingest-hook` always exits `0` on missing `#ID`s or non-fatal parse errors and writes warnings to `stderr`, so it never blocks `git push`.

---

## Split-VPS Deployment (`git-vps` + `lore-vps`)

When bare Git repositories live on a separate **Git VPS** from the **Lore VPS** running `lored` and SQLite, deploy `lore-hook` on `git-vps` and keep `lored` (and bundled SQLite) strictly on `lore-vps`. No shared filesystem or reverse SSH (`lore-vps` → `git-vps`) is required.

To try this exact split-host topology locally over Docker Compose with ephemeral SSH keys, run `cargo run -p vps-sim -- --up --topology dual` (see [testing.md](./testing.md#docker-vps-simulator--e2e-suite)).

### One-Way SSH Architecture & Least Privilege

- SSH trust flows strictly **one way**: `git-vps` → `lore-vps`.
- The dedicated hook deploy key on `git-vps` is restricted in `/var/lib/lore/.ssh/authorized_keys` on `lore-vps` to **`lored ingest-push`**, which:
  - Only deserializes `HookPushRequest` payloads (`HOOK_PROTOCOL_VERSION = 1`).
  - Cannot invoke `lored serve`, impersonate developers, or create/edit/delete arbitrary items or comments.
  - Optionally accepts `--repo <NAME>` to pin a deploy key to a single repository (rejecting pushes for any other repo with `forbidden`).

### 1. Configure the Hook Deploy Key (`git-vps` → `lore-vps`)

On **`git-vps`**, generate a dedicated Ed25519 key (no passphrase so `BatchMode=yes` succeeds) and pin `lore-vps`'s host key:

```bash
sudo install -d -o git -g git -m 0700 /etc/lore-hook
sudo -u git ssh-keygen -t ed25519 -N '' -C 'lore-hook@git-vps' -f /etc/lore-hook/id_ed25519
sudo -u git sh -c 'ssh-keyscan -t ed25519 lore-vps.example.com > /home/git/.ssh/known_hosts'
sudo chmod 0644 /home/git/.ssh/known_hosts
sudo cat /etc/lore-hook/id_ed25519.pub
```

On **`lore-vps`**, append that public key to `/var/lib/lore/.ssh/authorized_keys` (`chmod 0600`) with a forced `lored ingest-push` command:

```text
# Allow pushing commit links for any valid repository:
restrict,command="/usr/local/bin/lored ingest-push --db /var/lib/lore/lore.db" ssh-ed25519 AAAA... lore-hook@git-vps

# Or pin this deploy key to a single repository:
restrict,command="/usr/local/bin/lored ingest-push --db /var/lib/lore/lore.db --repo billing" ssh-ed25519 AAAA... lore-hook@git-vps-billing
```

### 2. Install `lore-hook` & `hooks/post-receive` on `git-vps`

```bash
sudo install -m 0755 target/release/lore-hook /usr/local/bin/lore-hook
/usr/local/bin/lore-hook --version
```

Create `/srv/git/<repo>.git/hooks/post-receive` (`chmod 0755`):

```sh
#!/bin/sh
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lore-hook \
  --host lore@lore-vps.example.com \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)" \
  --identity /etc/lore-hook/id_ed25519
```

`lore-hook` always invokes `ssh -T -o BatchMode=yes -o ConnectTimeout=<secs>` (plus `-i <key> -o IdentitiesOnly=yes` and `-F <ssh_config>` when set), skips spawning SSH completely when a push has zero new commits (empty input, delete-only push, no-op update, or branch pointing at an already-reachable commit), logs warnings to `stderr` (`remote: lore-hook: warning: ...`), and always exits `0` so it never blocks `git push`.

### `lore-hook` CLI Flags & Environment Variables

| Flag | Env Var | Default | Notes |
| :--- | :--- | :--- | :--- |
| `--host <TARGET>` | `LORE_HOOK_HOST` | — | SSH destination (`user@host` or alias); required unless `LORE_HOOK_LOCAL_CMD` is set |
| `--repo <NAME>` | `LORE_HOOK_REPO` | inferred from `--git-dir` | Repository name matching `items.repo` (strips trailing `.git`) |
| `--git-dir <PATH>` | `LORE_HOOK_GIT_DIR` | `.` | Path to local bare Git repository |
| `--remote-cmd <CMD>` | `LORE_HOOK_REMOTE_CMD` | `lored ingest-push` | Remote command passed to `ssh` (ignored when forced `command="..."` is set) |
| `--identity <PATH>` | `LORE_HOOK_IDENTITY` | — | Optional private key (`-i <path> -o IdentitiesOnly=yes`) |
| `--ssh-config <PATH>` | `LORE_SSH_CONFIG` | — | Optional SSH config file (`-F <path>`) |
| `--connect-timeout <SECS>` | `LORE_HOOK_CONNECT_TIMEOUT` | `5` | SSH connect timeout (`-o ConnectTimeout=<SECS>`) |
| `--timeout <SECS>` | `LORE_HOOK_TIMEOUT` | `15` | Overall wall-clock timeout before killing the transport process |
| `--max-commits <N>` | `LORE_HOOK_MAX_COMMITS` | `2000` | Max commits collected and forwarded per push |
| *(env only)* | `LORE_HOOK_LOCAL_CMD` | — | Local command override for offline tests/dev (bypasses SSH) |

### Verifying `lore-hook`

Replay `HEAD` safely (idempotent) without modifying history:

```bash
HEAD_SHA="$(git --git-dir=/srv/git/billing.git rev-parse HEAD)"
printf '%s %s refs/heads/main\n' "$HEAD_SHA" "$HEAD_SHA" \
  | /usr/local/bin/lore-hook \
      --host lore@lore-vps.example.com \
      --repo billing \
      --git-dir /srv/git/billing.git \
      --identity /etc/lore-hook/id_ed25519
echo "exit=$?"
```

Note that `oldrev == newrev` is a no-op and skips spawning SSH; to test SSH end-to-end, pass `<40 zeros> <HEAD_SHA> refs/heads/main` (safe because `commit_links` deduplicates on `(item_id, repo, commit_sha)`).

### Intentional V1 Trade-Offs (No `--repos-dir` on `lore-vps`)

Because bare repos do not exist on `lore-vps` and there is no reverse SSH (`lore-vps` → `git-vps`):

- **Developer `@ref` resolution & staleness:** Developers continue resolving `@ref` snapshots and viewing `@ref` staleness badges locally inside their Git clones as usual. Server-side `--repos-dir` `@ref` fallback (creating items from outside a Git clone or referencing commits missing locally) is unavailable.
- **`lore-web` companion:** Continues to work strictly read-only without `--repos-dir`, omitting `@ref` staleness badges for now. Remote staleness tracking (for example, pushing changed file paths from `lore-hook` in a future schema version) may be added later.

---

## Slack Activity Digest via `cron`

Create `/usr/local/bin/lore-slack-digest.sh` (`chmod 0750`):

```sh
#!/bin/sh
set -eu

MSG="$(/usr/local/bin/lored digest \
  --db /var/lib/lore/lore.db \
  --since 24h \
  --format slack-mrkdwn)"

# Quiet days produce empty output; skip posting.
[ -n "$MSG" ] || exit 0

curl -fsS -X POST \
  -H 'Content-type: application/json' \
  --data "$(printf '%s' "$MSG" | jq -Rs '{text: .}')" \
  "$SLACK_WEBHOOK_URL"
```

Example crontab entry (weekdays at 09:00 UTC):

```cron
SLACK_WEBHOOK_URL=https://hooks.slack.com/services/...
0 9 * * 1-5 /usr/local/bin/lore-slack-digest.sh
```

---

## Optional Read-Only Web Companion (`lore-web`)

`lore-web` serves a strictly read-only (`GET`/`HEAD`) view of the same SQLite WAL database for phones and digest links.

### CLI Flags & Environment Variables

| Flag | Env Var | Default | Notes |
| :--- | :--- | :--- | :--- |
| `--db <PATH>` | `LORE_DB` | `lore.db` | Path to SQLite database (opened strictly read-only) |
| `--bind <ADDR>` | `LORE_WEB_BIND` | `127.0.0.1:8080` | Socket address to bind (loopback by default) |
| `--repos-dir <DIR>` | `LORE_REPOS_DIR` | none | Optional directory containing `<repo>.git` bare repos for `@ref` staleness badges |

### Security, Initialization & Operations

- **Loopback default & reverse proxy:** `lore-web` has **no built-in authentication** and binds `127.0.0.1:8080` by default. Always expose it only through an authenticated TLS reverse proxy (e.g., Caddy, Nginx, or Tailscale).
- **Initialize the database first:** `lore-web` opens SQLite with `SQLITE_OPEN_READ_ONLY` + `query_only = ON` and never runs migrations. Run `lored` once first so the schema (`user_version = 1`) exists, or `lore-web` will fail fast on startup.
- **Permissions:** Run `lore-web` as the `lore` user (or a member of the shared `git` group) with access to `/var/lib/lore` (for `lore.db`, `-wal`, and `-shm`) and read access to `/srv/git` if `--repos-dir` is enabled.
- **Health check & shutdown:** `GET /healthz` runs a read-only `SELECT 1` probe (`200 ok` / `503 unavailable`). `lore-web` handles `SIGINT` and `SIGTERM` for graceful shutdown.

Example run command:

```bash
/usr/local/bin/lore-web \
  --db /var/lib/lore/lore.db \
  --bind 127.0.0.1:8080 \
  --repos-dir /srv/git
```

---

## Safe Upgrade Procedure (`PROTOCOL_VERSION` Changes)

Check the current constants before deploying:

- Wire protocol version: `PROTOCOL_VERSION` in [crates/protocol/src/types.rs](../crates/protocol/src/types.rs) (currently `1`).
- Remote hook wire protocol version: `HOOK_PROTOCOL_VERSION` in [crates/protocol/src/hook.rs](../crates/protocol/src/hook.rs) (currently `1`).
- SQLite schema version: `SCHEMA_VERSION` in [crates/server/src/db.rs](../crates/server/src/db.rs) (currently `1`).

Upgrade steps:

1. **Take an online backup** using `sqlite3 ... ".backup ..."` and verify `PRAGMA integrity_check;`.
2. **Stage and swap `lored` atomically** (avoids `Text file busy` while active SSH sessions run):
   ```bash
   sudo install -m 0755 lored /usr/local/bin/lored.new
   sudo mv /usr/local/bin/lored.new /usr/local/bin/lored
   ```
   Already-open sessions finish on the old inode; new SSH connections start the new binary and run any pending schema migration inside an `IMMEDIATE` transaction.
3. **If `PROTOCOL_VERSION` changed:** upgrade developer `lore` binaries at the same time. Mismatched clients fail cleanly at the `hello` handshake with `version_mismatch` without touching the database.
4. **If `HOOK_PROTOCOL_VERSION` changed (split-VPS deployments):** upgrade `lore-hook` on `git-vps` alongside `lored` on `lore-vps`. Mismatched hooks receive `version_mismatch`, log a warning to `stderr`, and exit `0` without blocking `git push`.
5. **If `SCHEMA_VERSION` changed (and running `lore-web`):** upgrade `lore-web` atomically alongside `lored`, since `ReadOnlyStore` rejects databases newer than its compiled `SCHEMA_VERSION`.
6. **Verify:** Run `lore ls --all-repos` from a developer machine, confirm `lored digest --since 1h` exits `0`, and (if running `lore-web`) check `GET /healthz` returns `200 ok`.
