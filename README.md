# lore

An issue and discussion tracker for small teams hosting bare Git repositories over SSH.

If you push to bare repos on a VPS and don't want to maintain a full web forge just to track bugs and design notes, `lore` gives you a CLI and TUI backed by a single SQLite file. Everything runs over the SSH setup you already have: no open HTTP ports, no custom user accounts, and no background daemon to keep alive.

## What it does

- Create, search, tag, and reply to issues and discussions from the CLI or an interactive TUI, opening `$EDITOR` for anything longer than a one-liner.
- Uses one global `#ID` sequence across all repositories (`#42`), so `lore 42` and commit messages never need a repo prefix.
- Snapshots referenced code (`@ref src/sync.rs:10-25`) on write, so rebases, squashes, or deleted files never break older threads.
- Links commits automatically from a bare-repo `post-receive` hook (`Refs #42` adds a link, `Fixes #42` closes the item).
- Includes activity digests for `cron`/Slack (`lored digest`) and an optional read-only web UI (`lore-web`) for reading threads on a phone.

## Binaries

Each machine only needs the binary for its role:

- `lore` — CLI and TUI for developer workstations (Linux, Windows).
- `lored` — Server binary for the VPS. Bundles SQLite and runs via OpenSSH forced commands.
- `lore-hook` *(optional)* — Lightweight `post-receive` forwarder for split-VPS setups where Git repos live on a separate host.
- `lore-web` *(optional)* — Read-only HTTP viewer for the same SQLite database.

Prebuilt static Linux (`x86_64`, `aarch64`) binaries and Windows (`x86_64`) `lore.exe` are published on [GitHub Releases](https://github.com/steeric1/lore/releases) with `SHA256SUMS.txt`.

## Quickstart

### Try it locally (no VPS needed)

Requires Rust 1.89+ and `git`:

```bash
cargo build --workspace

export LORE_LOCAL_CMD="$PWD/target/debug/lored --db /tmp/lore-demo.db --user $USER"

./target/debug/lore new --repo demo -t bug "Retry loop drops backoff"
./target/debug/lore ls --all-repos
./target/debug/lore 1 | cat          # piped output prints Markdown
./target/debug/lore                  # opens the TUI
```

To try a pre-populated sandbox with sample repos, `@ref` cards, and commit links:

```bash
cargo run -p seed-sandbox -- --offline
```

### Connect to a server

Install `lore` ([Linux & Windows prebuilt binaries](docs/user-guide.md#install-lore)) and set up `lored` on your VPS (see [docs/deployment.md](docs/deployment.md)), then create `~/.config/lore/config.toml`:

```toml
host = "lore@vps.example.com"
```

Then run `lore` from inside any Git repo:

```bash
lore new --ref src/lib.rs:10-25 -t bug "Fix retry backoff"
lore ls
lore
```

## Documentation

### Using & Deploying

- [User guide](docs/user-guide.md) — Installing `lore` ([Linux & Windows](docs/user-guide.md#install-lore)), CLI/TUI usage, `@ref` syntax, and commit linking
- [Server deployment](docs/deployment.md) — Installing [`lored`](docs/deployment.md#step-1--install-lored), configuring single-VPS or split-VPS, SSH keys, and bare-repo hooks
- [Split-VPS deployment](docs/split-vps.md) — Running [`lore-hook`](docs/split-vps.md#installing-lore-hook) on a separate Git host (including no-`sudo` and shared-home setups)
- [Operations & add-ons](docs/operations.md) — Backups, Slack cron digests, upgrades, and installing [`lore-web`](docs/operations.md#install)
- [Troubleshooting](docs/troubleshooting.md) — `doctor` diagnostics and fixes for common SSH, SQLite, and hook errors

### Architecture & Contributing

- [Architecture](docs/architecture.md) — Wire protocol, SQLite schema, and design boundaries
- [Development](docs/development.md) — Workspace layout, local workflow, and cutting releases
- [Testing](docs/testing.md) — Test suite, [visual sandbox](docs/testing.md#visual-stress-test-sandbox), and Docker VPS simulator
- [Web design spec](DESIGN.md) — Layout and styling for `lore-web`
- [Changelog](CHANGELOG.md) — Release history for `v0.1.0` and `v0.2.0`
