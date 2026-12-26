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
```

Install `lored` (and optionally `lore-web`) on the VPS atomically:

```bash
sudo install -m 0755 target/release/lored /usr/local/bin/lored
/usr/local/bin/lored --version

# Optional:
sudo install -m 0755 target/release/lore-web /usr/local/bin/lore-web
/usr/local/bin/lore-web --version
```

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

Global flags work across `serve` (default), `digest`, and `ingest-hook`:

| Flag | Env Var | Default | Notes |
| :--- | :--- | :--- | :--- |
| `--db <PATH>` | `LORE_DB` | `lore.db` | Path to SQLite database |
| `--user <USER>` | `USER` | — | Required for `serve` |
| `--repos-dir <DIR>` | `LORE_REPOS_DIR` | none | Directory containing `<repo>.git` bare repos for fallback `@ref` resolution |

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
4. **If `SCHEMA_VERSION` changed (and running `lore-web`):** upgrade `lore-web` atomically alongside `lored`, since `ReadOnlyStore` rejects databases newer than its compiled `SCHEMA_VERSION`.
5. **Verify:** Run `lore ls --all-repos` from a developer machine, confirm `lored digest --since 1h` exits `0`, and (if running `lore-web`) check `GET /healthz` returns `200 ok`.
