# Operations & Add-Ons

Day-2 administration guides for `lore`: routine health checks, WAL-safe SQLite backups, Slack activity digests, the optional read-only `lore-web` companion, and safe upgrades.

- First-time `lored` server setup (single-VPS & split-VPS): [deployment.md](./deployment.md)
- Split-VPS (`git-vps` + `lore-vps`) setup: [split-vps.md](./split-vps.md)
- Back to [README.md](../README.md).

## Routine Health Checks

Both `doctor` subcommands are non-destructive and never modify `lore.db`, permissions, or config files (`lored doctor` only creates and immediately removes a temporary write-probe file in the DB directory to verify WAL writability):

```bash
# On the VPS (or lore-vps):
sudo -u lore lored doctor \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --authorized-keys /var/lib/lore/.ssh/authorized_keys
# (Omit --repos-dir on split-VPS lore-vps.)

# On git-vps (split-VPS only): sends a non-mutating `commits: []` probe over SSH
sudo -u git lore-hook doctor \
  --layout system \
  --host lore@lore-vps.example.com \
  --check-connectivity \
  /srv/git/billing.git
```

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
   # Split-VPS (lore-vps): use `-o lore -g lore -m 0640` (or `0600`) instead.
   sqlite3 /var/lib/lore/lore.db "PRAGMA integrity_check;"
   ```
3. Restore SSH access. The next `lored` invocation re-enables WAL mode cleanly.

---

## Slack Activity Digest via `cron`

Requires `jq` and `curl`. Create `/usr/local/bin/lore-slack-digest.sh` (`chmod 0750`):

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

*(Pass `--repo <NAME>` to `lored digest` to scope a digest to a single repository.)*

Example crontab entry (weekdays at 09:00 UTC):

```cron
SLACK_WEBHOOK_URL=https://hooks.slack.com/services/...
0 9 * * 1-5 /usr/local/bin/lore-slack-digest.sh
```

---

## Optional Read-Only Web Companion (`lore-web`)

`lore-web` serves a strictly read-only (`GET`/`HEAD`) mobile-first view of the same SQLite WAL database for phones and digest links (zero JavaScript, zero external requests; see [DESIGN.md](../DESIGN.md)).

### Install

#### Option A: Download prebuilt static Linux binary (recommended)

Static `musl` binaries for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/steeric1/lore/releases):

```bash
VERSION="0.2.1"
ARCH="$(uname -m)" # x86_64 or aarch64
ARCHIVE="lore-web-v${VERSION}-${ARCH}-unknown-linux-musl.tar.gz"
BASE_URL="https://github.com/steeric1/lore/releases/download/v${VERSION}"

curl -fsSLO "${BASE_URL}/${ARCHIVE}"
curl -fsSLO "${BASE_URL}/SHA256SUMS.txt"
sha256sum -c --ignore-missing SHA256SUMS.txt

tar -xzf "${ARCHIVE}" lore-web
sudo install -m 0755 lore-web /usr/local/bin/lore-web
/usr/local/bin/lore-web --version
```

#### Option B: Build from source

```bash
cargo build --release -p lore-web
sudo install -m 0755 target/release/lore-web /usr/local/bin/lore-web
/usr/local/bin/lore-web --version
```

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
- **Split-VPS note:** Without `--repos-dir` on `lore-vps`, `lore-web` works normally and omits `@ref` staleness badges (see [split-vps.md](./split-vps.md#intentional-v1-trade-offs-no---repos-dir-on-lore-vps)).
- **Health check & shutdown:** `GET /healthz` runs a read-only `SELECT 1` probe (`200 ok` / `503 unavailable`). `lore-web` handles `SIGINT` and `SIGTERM` for graceful shutdown.

Example run command:

```bash
/usr/local/bin/lore-web \
  --db /var/lib/lore/lore.db \
  --bind 127.0.0.1:8080 \
  --repos-dir /srv/git
```

---

## Safe Upgrade Procedure

Check the current version constants before deploying:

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
4. **If `HOOK_PROTOCOL_VERSION` changed (split-VPS):** upgrade `lore-hook` on `git-vps` alongside `lored` on `lore-vps` (swap atomically via `.new` + `mv`). Mismatched hooks receive `version_mismatch`, log a warning to `stderr`, and exit `0` without blocking `git push`.
5. **If `SCHEMA_VERSION` changed (and running `lore-web`):** upgrade `lore-web` atomically alongside `lored`, since `ReadOnlyStore` rejects databases newer than its compiled `SCHEMA_VERSION`.
6. **Verify:**
   - Run `sudo -u lore lored doctor --db /var/lib/lore/lore.db --authorized-keys /var/lib/lore/.ssh/authorized_keys` (add `--repos-dir /srv/git` on single-VPS).
   - Run `lore ls --all-repos` from a developer machine.
   - Confirm `lored digest --db /var/lib/lore/lore.db --since 1h` exits `0`.
   - If using `lore-hook`, run `lore-hook doctor --layout <LAYOUT> --host lore@lore-vps.example.com --check-connectivity /path/to/repo.git` on `git-vps`.
   - If using `lore-web`, confirm `GET /healthz` returns `200 ok`.
