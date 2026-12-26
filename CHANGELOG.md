# Changelog

All notable changes to `lore` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

[Unreleased]: https://github.com/steeric1/lore/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/steeric1/lore/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/steeric1/lore/releases/tag/v0.1.0
