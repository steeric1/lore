# Server Deployment (`lored`)

This guide sets up the VPS hosting `lored` and SQLite (with OpenSSH forced commands) for **both** deployment topologies:

- **Single-VPS:** `lored` and your bare Git repositories (`/srv/git`) live on the same server — follow **Steps 1–5**.
- **Split-VPS (`lore-vps`):** `lored` runs on its own server while bare Git repositories live on a separate `git-vps` — follow **Steps 1–3 and 5** using the **Split-VPS** options, skip Step 4, then continue to [Split-VPS Deployment](./split-vps.md) to configure `lore-hook` on `git-vps`.

No HTTP ports, no custom auth, and no background daemon are required.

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

`lored` statically bundles SQLite (with FTS5) via `rusqlite`. Requires OpenSSH on the VPS; `git` on `PATH` is required only on **Single-VPS** (for `ingest-hook` and `--repos-dir` fallback).

### Option A: Download prebuilt static Linux binary (recommended)

Static `musl` binaries for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/steeric1/lore/releases) and run on older Linux VPSes without `glibc` mismatches:

```bash
VERSION="0.2.2"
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

### Single-VPS

Create a dedicated `lore` system user with read access to your bare repos (here via the shared `git` group) and a setgid `2770` data directory so both `lored` (SSH) and `git` (`post-receive` hooks) can update SQLite WAL/SHM files:

```bash
sudo useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore
sudo usermod -aG git lore
sudo install -d -o lore -g git -m 2770 /var/lib/lore
```

> **OpenSSH `StrictModes yes` note:** OpenSSH's default `StrictModes yes` rejects group-writable home directories (`2770`). If SSH refuses `lore`'s key, keep `/var/lib/lore` at `0750 lore:lore` and store the database in a `2770 lore:git` subdirectory (for example, `/var/lib/lore/data/lore.db`, updating `--db` in the commands below accordingly).

### Split-VPS (`lore-vps`)

No `git` group is needed on `lore-vps` because bare Git repositories live on `git-vps` and `lore-hook` connects over SSH as the `lore` user, so only `lore` accesses `/var/lib/lore`:

```bash
sudo useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore
sudo install -d -o lore -g lore -m 0750 /var/lib/lore
```

*(Mode `0700` works equally well if no other local group member needs read access.)*

> Keep `/var/lib/lore` on a local filesystem—never on NFS or network mounts where SQLite WAL shared-memory locking is unreliable.

---

## Step 3 — Register Developer SSH Keys

**Server admin (on the `lored` VPS):** Run once per developer via `sudo -u lore` so `/var/lib/lore/.ssh/authorized_keys` remains owned by `lore:lore` (`0600`) with `.ssh` at `0700`.

Preview the change with `--dry-run`, then apply:

```bash
# Preview diff without modifying disk (omit --repos-dir on Split-VPS)
sudo -u lore lored key add-dev \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --user <USERNAME> \
  --pubkey <PATH_TO_PUBKEY> \
  --dry-run

# Apply (omit --repos-dir on Split-VPS)
sudo -u lore lored key add-dev \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --user <USERNAME> \
  --pubkey <PATH_TO_PUBKEY>
```

**Replace before running:**

- `<USERNAME>` — the author name recorded on issues and comments created with this key (e.g., `alice`).
- `<PATH_TO_PUBKEY>` — path to that developer's SSH public key (`.pub`) readable by the `lore` user (or replace `--pubkey <PATH_TO_PUBKEY>` with `--pubkey-stdin` to pipe or paste the key directly without file-permission issues).
- `--repos-dir /srv/git` — **Single-VPS only** (adjust if your bare repos live elsewhere; omit completely on **Split-VPS**).

Useful options:

- `--pubkey-stdin` instead of `--pubkey <PATH>` when piping keys directly.
- `--label <LABEL>` to allow multiple keys per developer (e.g., `--label laptop`).
- `--legacy-ssh-options` for older OpenSSH versions that do not support `restrict`.
- `sudo -u lore lored key list` to inspect Lore-managed and unmanaged entries.

**Each developer (on their workstation):** Add `~/.config/lore/config.toml` (or `%APPDATA%\lore\config.toml` on Windows), replacing `<YOUR_VPS_HOST>` with the `lored` VPS hostname:

```toml
host = "lore@<YOUR_VPS_HOST>"
```

Using a non-default SSH port or SSH config alias? See [Custom SSH Ports & Options](./user-guide.md#custom-ssh-ports--options) (`~/.ssh/config` `Host` alias or `ssh://lore@<YOUR_VPS_HOST>:<PORT>`).

<details>
<summary>Under the hood & manual format</summary>

`lored key add-dev` appends a single forced-command line with a `lore:managed:v1` comment marker (OpenSSH ignores any client-supplied `remote_cmd` when `command="..."` is set). For example, with `--user alice`:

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

## Step 4 — Install Bare-Repo `post-receive` Hooks (Single-VPS Only)

> **Split-VPS setup?** Skip this step—bare Git repositories live on `git-vps`. Finish [Step 5](#step-5--verify-with-lored-doctor) below (omitting `--repos-dir`), then continue to [Split-VPS Deployment](./split-vps.md) to configure `lore-hook` on `git-vps` and register its deploy key on `lore-vps`.

**Server admin (on the VPS, as the `git` user owning `/srv/git`):** Preview across all `*.git` repos under `/srv/git`, then apply:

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
sudo -u git lored hook install --db /var/lib/lore/lore.db /srv/git/<REPO>.git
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

`lored doctor` is non-destructive (it never creates or modifies `lore.db`, permissions, or config files; it only creates and immediately removes a temporary write-probe file in the DB directory to verify WAL writability). It checks SQLite `journal_mode=wal` and `PRAGMA quick_check`, `git`, `--repos-dir` bare-repo hooks, `lored.toml` (`--config`), and `.ssh`/`authorized_keys` permissions and forced-command binaries:

**Server admin (on the `lored` VPS):** Omit `--repos-dir /srv/git` on **Split-VPS**.

```bash
sudo -u lore lored doctor \
  --db /var/lib/lore/lore.db \
  --repos-dir /srv/git \
  --authorized-keys /var/lib/lore/.ssh/authorized_keys
```

**Developer workstation:** Smoke-test the SSH connection:

```bash
lore ls --all-repos
```

*(Note: on a brand-new server before the first `lore` command runs, `lored doctor` reports `[WARN] db` because `lore.db` is created on first run—it will not create the database itself. If you want to restrict Git auto-detection server-wide, see [Optional Server Config (`/var/lib/lore/lored.toml`)](#optional-server-config-varlibloreloredtoml) below.)*

---

## Offboarding & Surgical Rollback

Every removal command supports `--dry-run` and leaves unrelated entries untouched:

```bash
# Remove a developer's key (pass --label <LABEL> or --all when multiple keys exist)
sudo -u lore lored key remove --dev <USERNAME> --dry-run
sudo -u lore lored key remove --dev <USERNAME>

# Or remove by public key file / stdin
sudo -u lore lored key remove --pubkey <PATH_TO_PUBKEY>

# Single-VPS only: remove Lore-managed post-receive hooks (refuses custom or hand-edited hooks without --force)
sudo -u git lored hook uninstall --repos-dir /srv/git --all --dry-run
sudo -u git lored hook uninstall --repos-dir /srv/git --all
```

For **Split-VPS** hook and deploy-key removal (`lore-hook uninstall-hook` and `lored key remove --hook <LABEL>`), see [Split-VPS Surgical Rollback](./split-vps.md#surgical-rollback).

Existing issues, comments, and commit links authored by a removed user remain intact.

---

## `lored` CLI & Environment Reference

### Flags & Environment Variables

| Flag | Env Var | Scope | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `--db <PATH>` | `LORE_DB` | Global | `lore.db` | SQLite database path (`key add-dev`/`add-hook` and `hook install` require an **absolute path**) |
| `--repos-dir <DIR>` | `LORE_REPOS_DIR` | Global | none | Bare-repo directory (`<repo>.git`) for `@ref` fallback & `hook --all` (must be an **absolute path** for `key add-dev` and `hook install`) |
| `--config <PATH>` | `LORE_SERVER_CONFIG` | `serve` & `doctor` | `<db_dir>/lored.toml` | Optional server TOML config (currently supports `allowed_origin_hosts`) |
| `--allowed-origin-hosts <HOST>` | `LORE_ALLOWED_ORIGIN_HOSTS` | `serve` only | from `lored.toml` | Repeatable or comma-separated hosts advertised in `hello_ok` (pass `""` to clear `lored.toml`; overrides `lored.toml` and client `config.toml`) |
| `--user <USER>` | `USER` | `serve` only | — | Authenticated identity for `serve` (default subcommand) |
| `--authorized-keys <PATH>` | `LORE_AUTHORIZED_KEYS` | `key` & `doctor` | `$HOME/.ssh/authorized_keys` (`key`); skipped if unset (`doctor`) | Target `authorized_keys` file (must be passed *after* the subcommand) |

### Subcommands

| Subcommand | Purpose |
| :--- | :--- |
| `serve` *(default)* | NDJSON server over `stdin`/`stdout` |
| `key add-dev` / `add-hook` / `remove` / `list` | Manage forced-command `authorized_keys` entries (`--lored-bin <PATH>` overrides auto-detected binary path; `--legacy-ssh-options` works on both `add-dev` and `add-hook`) |
| `hook install` / `uninstall` | Install or remove checksummed `hooks/post-receive` scripts (`--lored-bin <PATH>` overrides auto-detected binary path on `install`) |
| `doctor` | Non-destructive environment and SSH sanity diagnostics |
| `ingest-hook` / `ingest-push` / `digest` | Local hook, split-VPS remote hook receiver, and activity digest |

### Optional Server Config (`/var/lib/lore/lored.toml`)

To steer all clients away from accidentally filing issues from unrelated Git clones without adding flags to every line in `authorized_keys`, place a `lored.toml` file next to `lore.db` (e.g., `/var/lib/lore/lored.toml`):

```toml
allowed_origin_hosts = ["git-vps.example.com"]
```

When set, `lored` advertises this list during the `hello_ok` handshake and clients use it instead of their local `allowed_origin_hosts` (explicit `--repo <name>` / frontmatter `repo:` buckets like `ops` continue to work). *(Note: this is an accident guardrail, not a server-side security boundary.)*

Operational notes:

- **Precedence:** `--allowed-origin-hosts` / `LORE_ALLOWED_ORIGIN_HOSTS` overrides `<db_dir>/lored.toml` directly without reading it (pass `""` to disable the server policy). An explicit `--config` / `LORE_SERVER_CONFIG` is always read and validated even if `--allowed-origin-hosts` is also passed.
- **Strict validation:** Unknown keys (such as a typo like `allowed_origin_host`) and invalid TOML fail fast on startup. A missing default `<db_dir>/lored.toml` is ignored (no server policy); a missing explicit `--config` fails.
- **Empty list:** Setting `allowed_origin_hosts = []` disables the server policy (clients fall back to their local `config.toml`).
- **Diagnostics:** `lored doctor` validates `<db_dir>/lored.toml` (or `--config`), failing on invalid TOML/unknown keys and warning on malformed host entries (such as URL schemes, paths, wildcards, brackets, or `:port`).

---

## Next Steps

- **Separate Git & Lore servers?** Continue to [Split-VPS Deployment](./split-vps.md).
- **Backups, Slack cron digests, `lore-web`, and upgrades:** See [Operations & Add-Ons](./operations.md).
- **Something not working?** Start with [Troubleshooting & Runbook](./troubleshooting.md).
