# Deployment (Single-VPS Quickstart)

Deploying `lore` on a single VPS takes about 5 minutes: one static binary (`lored`), one SQLite database file, and OpenSSH forced commands. No HTTP ports, no custom auth, and no background daemon required.

- **Bare Git repos on a separate VPS?** See [Split-VPS Deployment](./split-vps.md) (`lore-hook` + `lored ingest-push`).
- **Backups, Slack cron digests, `lore-web`, or upgrades?** See [Operations & Add-Ons](./operations.md).
- Back to [README.md](../README.md).

## Safety Guarantees

The built-in `lored key`, `lored hook`, and `lored doctor` helpers are designed to be safe on existing servers:

- **Preview first:** Every mutating subcommand supports `--dry-run` with a line-by-line diff preview.
- **Atomic writes & rollback:** Updates write to a sibling temp file, fsync, enforce Unix permissions, and rename into place (zero `.bak` files). Multi-step failures roll back cleanly in LIFO order.
- **Never clobbers existing config:** Managed `authorized_keys` lines carry `lore:managed:v1` markers, and managed `hooks/post-receive` scripts carry a SHA-256 integrity checksum (`# lore:checksum=...`). Unmanaged keys and custom or hand-edited hooks are refused unless you explicitly pass `--force`.
- **Surgical rollback:** `lored key remove` and `lored hook uninstall` touch only Lore-managed entries and preserve surrounding lines and permissions.

---

## Step 1 — Install `lored`

`lored` statically bundles SQLite (with FTS5) via `rusqlite`. Requires `git` on `PATH` (for `ingest-hook` and `--repos-dir` fallback) and OpenSSH on the VPS.

### Option A: Download prebuilt static Linux binary (recommended)

Static `musl` binaries for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/steeric1/lore/releases) and run on older Linux VPSes without `glibc` mismatches:

```bash
VERSION="0.1.0"
ARCH="$(uname -m)" # x86_64 or aarch64
ARCHIVE="lored-v${VERSION}-${ARCH}-unknown-linux-musl.tar.gz"
BASE_URL="https://github.com/steeric1/lore/releases/download/v${VERSION}"

curl -fsSLO "${BASE_URL}/${ARCHIVE}"
curl -fsSLO "${BASE_URL}/SHA256SUMS.txt"
sha256sum -c --ignore-missing SHA256SUMS.txt

tar -xzf "${ARCHIVE}" lored
sudo install -m 0755 lored /usr/local/bin/lored
/usr/local/bin/lored --version
```

### Option B: Build from source

Build on the server (or a matching Linux host) and install atomically:

```bash
cargo build --release -p lore-server
sudo install -m 0755 target/release/lored /usr/local/bin/lored
/usr/local/bin/lored --version
```

---

## Step 2 — Create the `lore` User & Data Directory

Create a dedicated `lore` system user with read access to your bare repos (here via the shared `git` group) and a setgid `2770` data directory so both `lored` (SSH) and `git` (`post-receive` hooks) can update SQLite WAL/SHM files:

```bash
sudo useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore
sudo usermod -aG git lore
sudo install -d -o lore -g git -m 2770 /var/lib/lore
```

> Keep `/var/lib/lore` on a local filesystem—never on NFS or network mounts where SQLite WAL shared-memory locking is unreliable.

---

## Step 3 — Register Developer SSH Keys

Always run `lored key` as the `lore` user so `/var/lib/lore/.ssh/authorized_keys` remains owned by `lore:lore` (`0600`) with `.ssh` at `0700`.

Preview the change with `--dry-run`, then apply:

```bash
# Preview diff without modifying disk
sudo -u lore lored key add-dev \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --user alice \
  --pubkey alice.pub \
  --dry-run

# Apply
sudo -u lore lored key add-dev \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --user alice \
  --pubkey alice.pub
```

Useful options:

- `--pubkey-stdin` instead of `--pubkey <PATH>` when piping keys directly.
- `--label <LABEL>` to allow multiple keys per developer (e.g., `--label laptop`).
- `--legacy-ssh-options` for older OpenSSH versions that do not support `restrict`.
- `sudo -u lore lored key list` to inspect Lore-managed and unmanaged entries.

On their workstation, each developer adds `~/.config/lore/config.toml`:

```toml
host = "lore@vps.example.com"
```

<details>
<summary>Under the hood & manual format</summary>

`lored key add-dev` appends a single forced-command line with a `lore:managed:v1` comment marker (OpenSSH ignores any client-supplied `remote_cmd` when `command="..."` is set):

```text
restrict,command="/usr/local/bin/lored --db /var/lib/lore/lore.db --user alice --repos-dir /srv/git" ssh-ed25519 AAAA... lore:managed:v1 role=dev user=alice
```

With `--legacy-ssh-options`, `restrict` is replaced by:

```text
no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty
```

With `--label laptop`, the trailing marker appends `label=laptop`.

</details>

---

## Step 4 — Install Bare-Repo `post-receive` Hooks

Run `lored hook install` as the user that owns the bare repositories (e.g., `git`). Preview across all `*.git` repos under `/srv/git`, then apply:

```bash
# Preview across all bare *.git repositories
sudo -u git lored hook install \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --all \
  --dry-run

# Apply
sudo -u git lored hook install \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --all
```

To target specific repositories instead of `--all`, pass explicit paths (and optionally `--repo <NAME>` when targeting a single repository whose directory name differs from `items.repo`):

```bash
sudo -u git lored hook install --db /var/lib/lore/lore.db /srv/git/billing.git
```

<details>
<summary>Under the hood, custom-hook chaining & <code>--repos-dir</code> fallback</summary>

`lored hook install` writes an executable (`0755`) script containing a SHA-256 checksum over the script body:

```sh
#!/bin/sh
# lore:managed:v1 kind=post-receive
# Managed by lored. Do not edit by hand; update via `lored hook install` or remove via `lored hook uninstall`.
# lore:checksum=<sha256>
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lored ingest-hook \
  --db /var/lib/lore/lore.db \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)"
```

- **Chaining with an existing hook:** If a repo already has a custom `post-receive` hook, `lored hook install` refuses to overwrite it and prints a `stdin`-buffering snippet so both hooks receive all ref updates:
  ```sh
  #!/bin/sh
  INPUT="$(cat)"
  printf '%s\n' "$INPUT" | /usr/local/bin/lored ingest-hook --db /var/lib/lore/lore.db --repo "$(basename "$(pwd)" .git)" --git-dir "$(pwd)"
  printf '%s\n' "$INPUT" | /path/to/existing-hook
  ```
- **Idempotency & safety:** `lored ingest-hook` deduplicates on `(item_id, repo, commit_sha)`, logs warnings to `stderr`, and always exits `0` so it never blocks `git push`.
- **`--repos-dir` fallback:** When a client submits an unresolved `@ref` (e.g., outside a Git clone or for an unknown commit), `lored` resolves `<repos-dir>/<repo>.git` via `git show`. Repository names are validated (`[A-Za-z0-9._-]`, max 128 chars) so they cannot escape `--repos-dir`.

</details>

---

## Step 5 — Verify with `lored doctor`

`lored doctor` is strictly read-only—it checks database directory writability (`-wal`/`-shm`), SQLite `journal_mode=wal` and `PRAGMA quick_check`, `git`, `--repos-dir` bare-repo hooks, and `.ssh`/`authorized_keys` permissions and forced-command binaries:

```bash
sudo -u lore lored doctor \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --authorized-keys /var/lib/lore/.ssh/authorized_keys
```

Then smoke-test from a developer workstation:

```bash
lore ls --all-repos
```

*(Note: on a brand-new server before the first `lore` command runs, `lored doctor` reports `[WARN] db` because `lore.db` is created on first run—it will not create the database itself.)*

---

## Offboarding & Surgical Rollback

Every removal command supports `--dry-run` and leaves unrelated entries untouched:

```bash
# Remove a developer's key (pass --label <LABEL> or --all when multiple keys exist)
sudo -u lore lored key remove --dev alice --dry-run
sudo -u lore lored key remove --dev alice

# Or remove by public key file / stdin
sudo -u lore lored key remove --pubkey alice.pub

# Remove Lore-managed post-receive hooks (refuses custom or hand-edited hooks without --force)
sudo -u git lored hook uninstall --repos-dir /srv/git --all --dry-run
sudo -u git lored hook uninstall --repos-dir /srv/git --all
```

Existing issues, comments, and commit links authored by a removed user remain intact.

---

## `lored` CLI & Environment Reference

| Flag / Subcommand | Env Var | Default | Purpose |
| :--- | :--- | :--- | :--- |
| `--db <PATH>` | `LORE_DB` | `lore.db` | Global SQLite database path |
| `--repos-dir <DIR>` | `LORE_REPOS_DIR` | none | Global bare-repo directory (`<repo>.git`) for `@ref` fallback & `hook --all` |
| `--user <USER>` | `USER` | — | Authenticated identity for `serve` (default subcommand) |
| `--authorized-keys <PATH>` | `LORE_AUTHORIZED_KEYS` | `$HOME/.ssh/authorized_keys` | Override target file for `key` and `doctor` |
| `key add-dev` / `add-hook` / `remove` / `list` | — | — | Manage forced-command `authorized_keys` entries |
| `hook install` / `uninstall` | — | — | Install or remove checksummed `hooks/post-receive` scripts |
| `doctor` | — | — | Read-only environment and SSH sanity diagnostics |
| `ingest-hook` / `ingest-push` / `digest` | — | — | Local hook, split-VPS remote hook receiver, and activity digest |

---

## Next Steps

- **Separate Git & Lore servers?** Continue to [Split-VPS Deployment](./split-vps.md).
- **Backups, Slack cron digests, `lore-web`, and upgrades:** See [Operations & Add-Ons](./operations.md).
- **Something not working?** Start with [Troubleshooting & Runbook](./troubleshooting.md).
