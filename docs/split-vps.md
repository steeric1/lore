# Split-VPS Deployment (`git-vps` + `lore-vps`)

When bare Git repositories live on a separate **`git-vps`** host from the **`lore-vps`** running `lored` and SQLite, deploy the lightweight `lore-hook` binary on `git-vps` and keep `lored` (and SQLite) strictly on `lore-vps`. No shared filesystem and no reverse SSH (`lore-vps` → `git-vps`) are required.

- Single-VPS setup instead? See [Server Deployment (`lored`)](./deployment.md).
- Try this exact dual-host topology locally with Docker Compose: `cargo run -p vps-sim -- --up --topology dual` (see [testing.md](./testing.md#docker-vps-simulator--e2e-suite)).
- Back to [README.md](../README.md).

**On this page:**

- [One-Way SSH Architecture & Least Privilege](#one-way-ssh-architecture--least-privilege)
- [Choosing a `git-vps` Layout](#choosing-a-git-vps-layout)
- [Installing `lore-hook`](#installing-lore-hook)
- [Scenario 1: Single `git` User (with `sudo`)](#scenario-1-single-git-user-with-sudo)
- [Scenario 2: Single User (No `sudo`)](#scenario-2-single-user-no-sudo)
- [Scenario 3a: Multi-User, Shared `$HOME` (No `sudo`)](#scenario-3a-multi-user-shared-home-no-sudo)
- [Scenario 3b: Multi-User, Separate `$HOME`s (No `sudo`)](#scenario-3b-multi-user-separate-homes-no-sudo)
- [Surgical Rollback](#surgical-rollback)
- [No-`sudo` Operational Notes](#no-sudo-operational-notes)
- [`lore-hook` CLI & Environment Reference](#lore-hook-cli--environment-reference)
- [Intentional V1 Trade-Offs (No `--repos-dir` on `lore-vps`)](#intentional-v1-trade-offs-no---repos-dir-on-lore-vps)

## One-Way SSH Architecture & Least Privilege

- SSH trust flows strictly **one way**: `git-vps` → `lore-vps`.
- Each hook deploy key on `git-vps` is locked down in `lore-vps`'s `/var/lib/lore/.ssh/authorized_keys` to **`lored ingest-push`**, which:
  - Only accepts `HookPushRequest` payloads (`HOOK_PROTOCOL_VERSION = 1`).
  - Cannot invoke `lored serve`, impersonate developers, or create/edit/delete arbitrary items or comments.
  - Optionally accepts `--repo <NAME>` to pin a deploy key to a single repository (rejecting any other repo with `forbidden`).

First set up `lore-vps` by following **Steps 1–3 and 5** of [Server Deployment (`lored`)](./deployment.md) using the **Split-VPS** options (skip `usermod -aG git lore`, create `/var/lib/lore` as `lore:lore` `0750` or `0700`, omit `--repos-dir`, and skip Step 4). Then configure `git-vps` and register its hook deploy key(s) below.

---

## Choosing a `git-vps` Layout

| Scenario | `--layout` | Access | `lore-hook` Binary | Private Key(s) | `known_hosts` / SSH Config | `lore-vps` Keys |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| [Scenario 1 — Single `git` user](#scenario-1-single-git-user-with-sudo) | `system` | `sudo` | `/usr/local/bin/lore-hook` | `/etc/lore-hook/id_ed25519` (`0600`) | `/home/git/.ssh/known_hosts` (`0644`) | 1 deploy key |
| [Scenario 2 — Single user](#scenario-2-single-user-no-sudo) | `user` *(default)* | No `sudo` | `$HOME/.local/bin/lore-hook` | `$HOME/.ssh/lore_hook_ed25519` (`0600`) | `$HOME/.ssh/known_hosts` (`0644`) | 1 deploy key |
| [Scenario 3a — Multi-user, shared `$HOME`](#scenario-3a-multi-user-shared-home-no-sudo) | `shared-home` | No `sudo` | `$HOME/.local/bin/lore-hook` (`0755`) | `$HOME/.lore-hook/keys/$(id -un).ed25519` (`0600` in `1775` dir) | Shared `$HOME/.ssh/known_hosts` (`0644`) + `--ssh-config /dev/null` (or `--per-user-ssh-config`) | 1 key per pushing user |
| [Scenario 3b — Multi-user, separate `$HOME`s](#scenario-3b-multi-user-separate-homes-no-sudo) | `separate-home` | No `sudo` | Shared dir (e.g., `/opt/team/bin/lore-hook`, `0755`) | Per-user `$HOME/.ssh/lore_hook_ed25519` (`0600`) | Per-user `$HOME/.ssh/known_hosts` & optional `~/.ssh/config` | 1 key per pushing user |

---

## Installing `lore-hook`

`lore-hook` has zero C, SQLite, `lore-server`, or `tokio` dependencies.

### Option A: Download prebuilt static Linux binary (recommended)

Static `musl` binaries for `x86_64` and `aarch64` are published on [GitHub Releases](https://github.com/steeric1/lore/releases) and avoid `glibc` mismatches on older or shared no-`sudo` `git-vps` hosts:

```bash
VERSION="0.2.2"
ARCH="$(uname -m)" # x86_64 or aarch64
ARCHIVE="lore-hook-v${VERSION}-${ARCH}-unknown-linux-musl.tar.gz"
BASE_URL="https://github.com/steeric1/lore/releases/download/v${VERSION}"

curl -fsSLO "${BASE_URL}/${ARCHIVE}"
curl -fsSLO "${BASE_URL}/SHA256SUMS.txt"
sha256sum -c --ignore-missing SHA256SUMS.txt

tar -xzf "${ARCHIVE}" lore-hook
# Then install to /usr/local/bin/lore-hook (with sudo) or $HOME/.local/bin/lore-hook (no sudo)
```

### Option B: Build from source

```bash
# Standard release build
cargo build --release -p lore-hook

# Static musl cross-compile (avoids glibc mismatch on older Linux git-vps hosts)
rustup target add x86_64-unknown-linux-musl
cargo build --release -p lore-hook --target x86_64-unknown-linux-musl
```

*(Use `aarch64-unknown-linux-musl` for ARM64 hosts.)*

All `lore-hook` setup and rollback commands support `--dry-run`, write atomically with LIFO rollback (zero `.bak` files), and refuse to overwrite or delete unmanaged keys, conflicting `known_hosts` entries, or custom/hand-edited hooks without `--force`.

---

## Scenario 1: Single `git` User (with `sudo`)

1. **Install `lore-hook` on `git-vps`:**
   ```bash
   sudo install -m 0755 target/release/lore-hook /usr/local/bin/lore-hook
   /usr/local/bin/lore-hook --version
   ```

2. **Bootstrap keypair & pin `lore-vps` host key (as `git`):**
   Create `/etc/lore-hook` owned by `git` first (since `git` cannot create directories under `/etc`), then run `init`:
   ```bash
   sudo install -d -o git -g git -m 0700 /etc/lore-hook
   sudo -u git lore-hook init --layout system --host lore@lore-vps.example.com --dry-run
   sudo -u git lore-hook init --layout system --host lore@lore-vps.example.com
   ```
   *(Pass `--repo <NAME>` to pin this key to one repo, or `--port <PORT>` if `lore-vps` uses a non-default SSH port.)*

3. **Register the printed public key on `lore-vps` (as `lore`):**
   Run the `lored key add-hook` command printed by `lore-hook init` as the `lore` user (prefixing `lored` with `sudo -u lore`):
   ```bash
   printf '%s\n' 'ssh-ed25519 AAAA... lore:managed:v1 kind=hook-key layout=system user=git' \
     | sudo -u lore lored key add-hook --db /var/lib/lore/lore.db --label git-vps --pubkey-stdin
   ```

4. **Install `hooks/post-receive` on `git-vps` (as `git`):**
   ```bash
   sudo -u git lore-hook install-hook \
     --layout system \
     --host lore@lore-vps.example.com \
     --repos-dir /srv/git --all --dry-run

   sudo -u git lore-hook install-hook \
     --layout system \
     --host lore@lore-vps.example.com \
     --repos-dir /srv/git --all
   ```

5. **Verify end-to-end without writing to `lore.db`:**
   ```bash
   sudo -u git lore-hook doctor \
     --layout system \
     --host lore@lore-vps.example.com \
     --check-connectivity \
     /srv/git/billing.git
   ```

---

## Scenario 2: Single User (No `sudo`)

1. **Install `lore-hook` under `$HOME/.local/bin`:**
   ```bash
   mkdir -p "$HOME/.local/bin"
   install -m 0755 target/release/lore-hook "$HOME/.local/bin/lore-hook"
   "$HOME/.local/bin/lore-hook" --version
   ```

2. **Bootstrap keypair & `known_hosts` (`--layout user` is the default):**
   ```bash
   "$HOME/.local/bin/lore-hook" init --layout user --host lore@lore-vps.example.com --dry-run
   "$HOME/.local/bin/lore-hook" init --layout user --host lore@lore-vps.example.com
   ```

3. **Register the printed `.pub` key on `lore-vps` (as `lore`):**
   Run the `lored key add-hook --db /var/lib/lore/lore.db --label git-vps --pubkey-stdin` command printed by `init` (add `--repo <NAME>` if repo-pinned).

4. **Install hook(s) using explicit `$HOME` paths:**
   ```bash
   "$HOME/.local/bin/lore-hook" install-hook \
     --layout user \
     --host lore@lore-vps.example.com \
     --repos-dir "$HOME/repos" --all
   ```

5. **Verify without writing to `lore.db`:**
   ```bash
   "$HOME/.local/bin/lore-hook" doctor \
     --layout user \
     --host lore@lore-vps.example.com \
     --check-connectivity \
     "$HOME/repos/billing.git"
   ```

---

## Scenario 3a: Multi-User, Shared `$HOME` (No `sudo`)

OpenSSH rejects group-readable private keys, and one user cannot read another user's `0600` key. In shared-`$HOME` teams, each pushing user keeps their own `0600` key inside a sticky-bit `1775` directory (`$HOME/.lore-hook/keys`), sharing `$HOME/.ssh` (`0755`) and `$HOME/.ssh/known_hosts` (`0644`).

1. **One-time shared bootstrap (run once by one teammate):**
   ```bash
   mkdir -p "$HOME/.local/bin"
   install -m 0755 target/release/lore-hook "$HOME/.local/bin/lore-hook"

   # Creates $HOME/.lore-hook/keys (1775), sets $HOME/.ssh (0755), pins lore-vps in known_hosts (0644)
   "$HOME/.local/bin/lore-hook" init --layout shared-home --shared-only --host lore@lore-vps.example.com
   ```

2. **Install the shared hook(s) (run once by the repo owner):**
   By default `--layout shared-home` emits `--ssh-config /dev/null` so OpenSSH does not abort with `Bad owner or permissions on ~/.ssh/config` when a different UID pushes:
   ```bash
   "$HOME/.local/bin/lore-hook" install-hook \
     --layout shared-home \
     --host lore@lore-vps.example.com \
     --repos-dir "$HOME/repos" --all
   ```
   *(If you need per-user SSH options such as a non-default `Port` or `ProxyJump`, pass `--per-user-ssh-config` and give each user a `0600` file at `$HOME/.lore-hook/ssh-config.$(id -un)`.)*

3. **Initialize shared bare repos and `safe.directory`:**
   - Ensure shared bare repos use `--shared=group` (`core.sharedRepository = group`).
   - Add `safe.directory` so Git (`>= 2.35.2`) allows pushing and hook reads across UIDs (when `$HOME` is shared, one entry in `$HOME/.gitconfig` covers everyone):
     ```bash
     # Works on all Git >= 2.35.2:
     git config --global --add safe.directory /path/to/repos/billing.git
     # Directory prefix wildcards require Git >= 2.46 (on Debian 12 / Ubuntu 24.04,
     # list exact repo paths or use '*' if all repos on the host are trusted):
     git config --global --add safe.directory '/path/to/repos/*'
     ```

4. **Per-user key setup (each teammate runs once as themselves):**
   ```bash
   "$HOME/.local/bin/lore-hook" init --layout shared-home --user-only --host lore@lore-vps.example.com
   ```
   Each teammate sends their printed `lored key add-hook --label git-vps-<username> --pubkey-stdin` command to the `lore-vps` admin to register (one line per pushing user).

5. **Verify as each teammate (read-only, `0 writes` on `lore.db`):**
   ```bash
   "$HOME/.local/bin/lore-hook" doctor \
     --layout shared-home \
     --host lore@lore-vps.example.com \
     --ssh-config /dev/null \
     --check-connectivity \
     /path/to/repos/billing.git
   ```

---

## Scenario 3b: Multi-User, Separate `$HOME`s (No `sudo`)

When each teammate has their own `$HOME` and pushes to shared bare repos:

1. Install `lore-hook` once into a shared group-readable directory (e.g., `/opt/team/bin/lore-hook`, `chmod 0755`).
2. Each teammate runs `init` under their own `$HOME` and adds `safe.directory` for the shared repos:
   ```bash
   /opt/team/bin/lore-hook init --layout separate-home --host lore@lore-vps.example.com
   git config --global --add safe.directory /path/to/repos/billing.git
   ```
   Register **every teammate's** printed `lored key add-hook --label git-vps-<username> --pubkey-stdin` line on `lore-vps`.
3. Install the shared hook(s) once using `--hook-bin` (required for `separate-home`):
   ```bash
   /opt/team/bin/lore-hook install-hook \
     --layout separate-home \
     --host lore@lore-vps.example.com \
     --hook-bin /opt/team/bin/lore-hook \
     /path/to/repos/billing.git
   ```
   No `--ssh-config /dev/null` is needed because each user owns their own `~/.ssh/config`.
4. Each teammate verifies with:
   ```bash
   /opt/team/bin/lore-hook doctor \
     --layout separate-home \
     --host lore@lore-vps.example.com \
     --check-connectivity \
     /path/to/repos/billing.git
   ```

---

## Surgical Rollback

Every command below supports `--dry-run` and preserves unrelated `known_hosts` entries, other users' keys, custom hooks, and unrelated `authorized_keys` lines:

```bash
# On git-vps: remove Lore-managed post-receive hook(s)
lore-hook uninstall-hook /path/to/repos/billing.git --dry-run
lore-hook uninstall-hook /path/to/repos/billing.git

# On git-vps: remove hook keypair + Lore-managed known_hosts entry for lore-vps
lore-hook uninstall --layout user --host lore@lore-vps.example.com --dry-run
lore-hook uninstall --layout user --host lore@lore-vps.example.com

# Scenario 3a: remove only one teammate's keypair while keeping shared known_hosts
lore-hook uninstall --layout shared-home --user-only

# On lore-vps (as lore): remove the corresponding deploy key
sudo -u lore lored key remove --hook git-vps --dry-run
sudo -u lore lored key remove --hook git-vps
```

*(Pass `--keep-key` or `--keep-known-hosts` to `lore-hook uninstall` to remove only one half.)*

---

## No-`sudo` Operational Notes

- **Minimal non-interactive `PATH`:** Non-interactive SSH push sessions often omit `$HOME/.local/bin`. `lore-hook install-hook` always embeds explicit `$HOME/...` or absolute paths in `hooks/post-receive`.
- **Binary portability:** Use a static `musl` build (`x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl`) if your workstation has a newer `glibc` than `git-vps`.
- **`safe.directory` & ownership:** Shared bare repos must have `core.sharedRepository = group` and a matching `safe.directory` entry on Git `>= 2.35.2` (wildcards `/path/*` require Git `>= 2.46`).
- **OpenSSH `~/.ssh/config` ownership trap:** In shared-`$HOME` setups, a `config` owned by one UID causes `Bad owner or permissions on ~/.ssh/config` for other UIDs unless hooks pass `--ssh-config /dev/null` or `--per-user-ssh-config`.
- **Never blocks `git push`:** `lore-hook` always invokes `ssh -T -o BatchMode=yes -o ConnectTimeout=<secs>` (plus `-i <key> -o IdentitiesOnly=yes` and `-F <ssh_config>` when set), skips spawning SSH completely when a push has zero new commits (empty input, delete-only push, no-op update, or already-reachable commit), logs warnings to `stderr`, and always exits `0` in post-receive mode.

---

<details>
<summary>Under the hood: exact files, markers & manual replay</summary>

### `lore-vps` `authorized_keys` lines

```text
# Any valid repository:
restrict,command="/usr/local/bin/lored ingest-push --db /var/lib/lore/lore.db" ssh-ed25519 AAAA... lore:managed:v1 role=hook label=git-vps

# Pinned to one repository:
restrict,command="/usr/local/bin/lored ingest-push --db /var/lib/lore/lore.db --repo billing" ssh-ed25519 AAAA... lore:managed:v1 role=hook label=git-vps-billing repo=billing
```

### `lore:managed:v1` markers written by `lore-hook`

- Generated `.pub` key comment: `lore:managed:v1 kind=hook-key layout=<layout> user=<user>`
- Pinned `known_hosts` comment: `lore:managed:v1 kind=known-hosts host=<pattern>`
- Installed `hooks/post-receive` header: `# lore:managed:v1 kind=post-receive tool=lore-hook layout=<layout>` plus `# lore:checksum=<sha256>`

### Example rendered hook (`--layout shared-home`)

```sh
#!/bin/sh
# lore:managed:v1 kind=post-receive tool=lore-hook layout=shared-home
# Managed by lore-hook. Do not edit by hand; update via `lore-hook install-hook` or remove via `lore-hook uninstall-hook`.
# lore:checksum=<sha256>
REPO_NAME="$(basename "$(pwd)" .git)"
USER_NAME="$(id -un)"
exec "$HOME/.local/bin/lore-hook" \
  --host lore@lore-vps.example.com \
  --repo "$REPO_NAME" \
  --git-dir "$(pwd)" \
  --identity "$HOME/.lore-hook/keys/${USER_NAME}.ed25519" \
  --ssh-config /dev/null
```

### Manual replay test

Note that `oldrev == newrev` is a no-op and skips spawning SSH. To test SSH ingestion manually (safe because `commit_links` deduplicates on `(item_id, repo, commit_sha)`):

```bash
HEAD_SHA="$(git --git-dir=/srv/git/billing.git rev-parse HEAD)"
printf '%040d %s refs/heads/main\n' 0 "$HEAD_SHA" \
  | /usr/local/bin/lore-hook \
      --host lore@lore-vps.example.com \
      --repo billing \
      --git-dir /srv/git/billing.git \
      --identity /etc/lore-hook/id_ed25519
echo "exit=$?"
```

</details>

---

## `lore-hook` CLI & Environment Reference

### Post-Receive Forwarder Mode (Default)

| Flag | Env Var | Default | Notes |
| :--- | :--- | :--- | :--- |
| `--host <TARGET>` | `LORE_HOOK_HOST` | — | SSH destination (`user@host` or alias); required unless `LORE_HOOK_LOCAL_CMD` is set |
| `--repo <NAME>` | `LORE_HOOK_REPO` | inferred from `--git-dir` | Repository name matching `items.repo` (strips trailing `.git`) |
| `--git-dir <PATH>` | `LORE_HOOK_GIT_DIR` | `.` | Path to local bare Git repository |
| `--remote-cmd <CMD>` | `LORE_HOOK_REMOTE_CMD` | `lored ingest-push` | Remote command passed to `ssh` (ignored when forced `command="..."` is set) |
| `--identity <PATH>` | `LORE_HOOK_IDENTITY` | — | Optional private key (`-i <path> -o IdentitiesOnly=yes`) |
| `--ssh-config <PATH>` | `LORE_SSH_CONFIG` | — | Optional SSH config file (`-F <path>`; accepts `/dev/null`) |
| `--connect-timeout <SECS>` | `LORE_HOOK_CONNECT_TIMEOUT` | `5` | SSH connect timeout (`-o ConnectTimeout=<SECS>`) |
| `--timeout <SECS>` | `LORE_HOOK_TIMEOUT` | `15` | Overall wall-clock timeout before killing the transport process |
| `--max-commits <N>` | `LORE_HOOK_MAX_COMMITS` | `2000` | Max commits collected and forwarded per push |
| *(env only)* | `LORE_HOOK_LOCAL_CMD` | — | Local command override for offline tests/dev (bypasses SSH) |

### Administrative Subcommands

Unlike default post-receive mode, administrative subcommands exit non-zero on error. Pass flags after the subcommand name.

| Subcommand | Key Flags | Purpose |
| :--- | :--- | :--- |
| `init` | `--layout`, `--host`, `--port`, `--identity`, `--keys-dir`, `--known-hosts`, `--label`, `--repo`, `--lore-db`, `--shared-only`, `--user-only`, `--host-key`, `--host-key-file`, `--skip-known-hosts`, `--dry-run` | Generate Ed25519 hook keypair, pin `lore-vps` host key in `known_hosts`, and print `lored key add-hook` command |
| `uninstall` | `--layout`, `--host`, `--port`, `--identity`, `--keys-dir`, `--known-hosts`, `--label`, `--user-only`, `--keep-key`, `--keep-known-hosts`, `--force`, `--dry-run` | Surgically remove Lore-managed hook keypair and/or `known_hosts` entries |
| `install-hook` | `[REPO_PATHS...]`, `--all`, `--repos-dir`, `--layout`, `--host`, `--repo`, `--hook-bin`, `--identity`, `--keys-dir`, `--ssh-config`, `--per-user-ssh-config`, `--remote-cmd`, `--connect-timeout`, `--timeout`, `--max-commits`, `--force`, `--dry-run` | Install checksummed `hooks/post-receive` script(s) into bare repo(s) |
| `uninstall-hook` | `[REPO_PATHS...]`, `--all`, `--repos-dir`, `--force`, `--dry-run` | Surgically remove Lore-managed `hooks/post-receive` script(s) |
| `doctor` | `[REPO_PATHS...]`, `--repos-dir`, `--layout`, `--host`, `--port`, `--repo`, `--identity`, `--keys-dir`, `--known-hosts`, `--ssh-config`, `--per-user-ssh-config`, `--remote-cmd`, `--connect-timeout`, `--timeout`, `--check-connectivity` | Read-only diagnostics (`git`, `ssh`, key/dir modes, UID ownership, `known_hosts`, `~/.ssh/config` trap, `safe.directory`, hook integrity, non-mutating `commits: []` connectivity probe) |

*(For offline tests, `LORE_HOOK_KEYSCAN_CMD` overrides `ssh-keyscan` in `lore-hook init`, and `LORE_HOOK_LOCAL_CMD` overrides `ssh` in `lore-hook doctor --check-connectivity`.)*

---

## Intentional V1 Trade-Offs (No `--repos-dir` on `lore-vps`)

Because bare repos do not exist on `lore-vps` and there is no reverse SSH (`lore-vps` → `git-vps`):

- **Developer `@ref` resolution & staleness:** Developers continue resolving `@ref` snapshots and viewing `@ref` staleness badges locally inside their Git clones as usual. Server-side `--repos-dir` `@ref` fallback (creating items from outside a Git clone or referencing commits missing locally) is unavailable.
- **`lore-web` companion:** Continues to work strictly read-only without `--repos-dir`, omitting `@ref` staleness badges for now. Remote staleness tracking (for example, pushing changed file paths from `lore-hook` in a future schema version) may be added in the future.
