# Changelog

All notable changes to `lore` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.2] - 2026-12-26

### Added

- Configurable cross-platform `SshClient` connect and per-RPC timeout (`timeout_secs` in `config.toml` or `LORE_TIMEOUT_SECS`, range `1..=3600`, default `12s`; plus `LORE_LOCAL_TIMEOUT_MS`, `LORE_LOCAL_BACKOFF_MS`, and `LORE_LOCAL_SLOW_GRACE_MS` overrides scoped strictly to `LORE_LOCAL_CMD` testing). One-shot CLI commands fail fast on timeout while preserving `$EDITOR` drafts on disk.
- Automatic TUI reconnect with exponential backoff (`2s → 4s → 8s → 16s → 30s`, up to 5 attempts before settling into manual-only mode; only `hello_ok` resets the budget), double-`R` confirmation to skip remaining cooldown without resetting backoff position, yellow `◌ waiting…` indicator after a `1.5s` grace period on slow reads, sticky-red disconnect indicator, and prompt child process cancellation (`<= 50ms`) on TUI shutdown.

### Changed

- Unified TUI operational refresh, timeout, and retry status into the bottom status bar (removing the separate inline `"refreshing…"` label in Thread View) and guaranteed timed-out write RPCs are never replayed automatically (`$EDITOR` drafts stay on disk and inline mutations warn the user to verify after reconnecting).

### Documentation

- Documented `timeout_secs` / `LORE_TIMEOUT_SECS`, TUI backoff and write-safety behavior, recommended OpenSSH keepalive/`ControlMaster` client settings, and `sshd_config` / `ufw limit` timeout troubleshooting across `docs/user-guide.md`, `docs/troubleshooting.md`, `docs/architecture.md`, and `docs/testing.md`.

## [0.2.1] - 2026-12-26

### Added

- `lored doctor` `config` check validating `<db_dir>/lored.toml` (or `--config`), failing on invalid TOML or unknown keys and warning on malformed `allowed_origin_hosts` entries (URL schemes, paths, wildcards, brackets, or `:port`; IPv6 literals are allowed).

### Changed

- Refined `lored` server configuration precedence and validation: `--allowed-origin-hosts` / `LORE_ALLOWED_ORIGIN_HOSTS` now overrides `<db_dir>/lored.toml` directly without reading it and accepts `""` to clear the policy; explicit `--config` / `LORE_SERVER_CONFIG` is always loaded and validated; `ServerFileConfig` rejects unknown keys (`#[serde(deny_unknown_fields)]`); and `--config` / `--allowed-origin-hosts` are scoped to `serve` (+ `doctor` for `--config`) instead of silently ignored on other subcommands.

### Documentation

- Audited and updated all guides (`README.md`, `docs/*.md`, `DESIGN.md`, `AGENTS.md`, `SPEC.md`), fixing Rust MSRV (`1.89+`), split-VPS Scenario 1 `/etc/lore-hook` creation, `lore-hook doctor` upgrade command, and `allowed_origin_hosts` coverage and troubleshooting, and added `CHANGELOG.md`.

## [0.2.0] - 2026-12-26

### Added

- Origin host policy (`allowed_origin_hosts`) via client `config.toml`, server `<db_dir>/lored.toml` / `--config`, and `--allowed-origin-hosts` / `LORE_ALLOWED_ORIGIN_HOSTS` advertised in `hello_ok`, with offline `ssh -G` alias resolution.

### Fixed

- Eliminated transient `0 items` empty-state flash in the TUI before the initial list loads.

### Documentation

- Expanded configuration, deployment, troubleshooting, and README documentation.

## [0.1.0] - 2026-12-26

### Added

- Initial release of `lore` (CLI + Ratatui TUI, `$EDITOR` draft safety, immutable `@ref` snapshots, FTS5 search, and verbose `-v`/`L` logs).
- Initial release of `lored` (NDJSON over OpenSSH forced commands, SQLite WAL + FTS5, `ingest-hook`, `ingest-push`, `digest`, and `key`/`hook`/`doctor` setup helpers).
- Initial release of `lore-hook` (split-VPS `post-receive` forwarder and setup helpers across `system`, `user`, `shared-home`, and `separate-home` layouts).
- Initial release of `lore-web` (optional strictly read-only, mobile-first HTTP companion).
- Automated release workflow publishing static Linux (`x86_64`, `aarch64`) and Windows (`x86_64` client) binaries with `SHA256SUMS.txt`.

[Unreleased]: https://github.com/steeric1/lore/compare/v0.2.2...HEAD
[0.2.2]: https://github.com/steeric1/lore/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/steeric1/lore/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/steeric1/lore/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/steeric1/lore/releases/tag/v0.1.0
