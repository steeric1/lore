//! Read-only environment diagnostics (`lored doctor`).
//!
//! Never creates missing databases or modifies permissions. Reports actionable
//! `[PASS]`, `[WARN]`, and `[FAIL]` checks covering SQLite WAL storage, `git`,
//! optional `--repos-dir`, `lored.toml` (`--config`), and optional
//! `authorized_keys` / `.ssh` sanity.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::db::SCHEMA_VERSION;
use crate::setup::authorized_keys::{ManagedKeyMeta, parse_marker};
use crate::setup::fs_tx::{get_mode, is_executable, normalized_parent, unique_temp_path};
use crate::setup::hook_install::{HookFileState, classify_hook_file, is_bare_git_repo};
use crate::setup::validate::{extract_forced_command, tokenize_authorized_keys_line};

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Severity status of a single `lored doctor` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// Outcome of a single diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

/// Aggregated report returned by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<CheckResult>,
}

impl DoctorReport {
    pub fn count(&self, status: CheckStatus) -> usize {
        self.checks.iter().filter(|c| c.status == status).count()
    }

    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }

    pub fn format_report(&self) -> String {
        let mut out = String::new();
        for check in &self.checks {
            let _ = writeln!(
                out,
                "[{}] {:<16} {}",
                check.status.label(),
                check.name,
                check.detail
            );
        }
        let pass = self.count(CheckStatus::Pass);
        let warn = self.count(CheckStatus::Warn);
        let fail = self.count(CheckStatus::Fail);
        let _ = writeln!(
            out,
            "Summary: {pass} passed, {warn} warnings, {fail} failed"
        );
        out
    }
}

/// Options for [`run_doctor`].
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub db: PathBuf,
    pub repos_dir: Option<PathBuf>,
    pub authorized_keys: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

/// Runs all read-only Lore VPS diagnostic checks.
pub fn run_doctor(opts: &DoctorOptions) -> DoctorReport {
    let mut checks = vec![
        check_db_dir(&opts.db),
        check_db(&opts.db),
        check_git(opts.repos_dir.is_some()),
        check_repos_dir(opts.repos_dir.as_deref()),
        check_server_config(&opts.db, opts.config.as_deref()),
    ];

    if let Some(ref ak_path) = opts.authorized_keys {
        checks.push(check_ssh_dir(ak_path));
        checks.push(check_authorized_keys(ak_path, &opts.db));
    } else {
        checks.push(CheckResult {
            name: "authorized-keys".to_string(),
            status: CheckStatus::Pass,
            detail: "not specified (pass --authorized-keys <PATH> to inspect OpenSSH setup)"
                .to_string(),
        });
    }

    DoctorReport { checks }
}

fn check_server_config(db_path: &Path, explicit_config: Option<&Path>) -> CheckResult {
    let loaded = match crate::server::load_server_file_config(db_path, explicit_config) {
        Ok(cfg) => cfg,
        Err(err) => {
            return CheckResult {
                name: "config".to_string(),
                status: CheckStatus::Fail,
                detail: err.to_string(),
            };
        }
    };

    if !loaded.exists {
        return CheckResult {
            name: "config".to_string(),
            status: CheckStatus::Pass,
            detail: format!(
                "not configured (optional; '{}' not present)",
                loaded.path.display()
            ),
        };
    }

    let hosts = crate::server::normalize_allowed_origin_hosts(loaded.config.allowed_origin_hosts);
    let mut warnings = Vec::new();
    for host in &hosts {
        if let Some(reason) = crate::server::validate_origin_host_sanity(host) {
            warnings.push(format!("'{host}': {reason}"));
        }
    }

    if !warnings.is_empty() {
        CheckResult {
            name: "config".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' — suspicious allowed_origin_hosts entry: {}",
                loaded.path.display(),
                warnings.join("; ")
            ),
        }
    } else if hosts.is_empty() {
        CheckResult {
            name: "config".to_string(),
            status: CheckStatus::Pass,
            detail: format!(
                "'{}' (allowed_origin_hosts: empty — no server policy)",
                loaded.path.display()
            ),
        }
    } else {
        CheckResult {
            name: "config".to_string(),
            status: CheckStatus::Pass,
            detail: format!(
                "'{}' (allowed_origin_hosts: {})",
                loaded.path.display(),
                hosts.join(", ")
            ),
        }
    }
}

fn check_db_dir(db_path: &Path) -> CheckResult {
    let parent = normalized_parent(db_path);
    if !parent.exists() {
        return CheckResult {
            name: "db-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "database directory '{}' does not exist (create it with writable permissions for -wal/-shm files)",
                parent.display()
            ),
        };
    }
    if !parent.is_dir() {
        return CheckResult {
            name: "db-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "database parent path '{}' is not a directory",
                parent.display()
            ),
        };
    }

    let probe = unique_temp_path(parent, "doctor-write-probe");
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            CheckResult {
                name: "db-dir".to_string(),
                status: CheckStatus::Pass,
                detail: format!(
                    "'{}' exists and is writable (-wal/-shm OK)",
                    parent.display()
                ),
            }
        }
        Err(err) => CheckResult {
            name: "db-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is not writable by current user (required for SQLite -wal/-shm): {err}",
                parent.display()
            ),
        },
    }
}

fn check_db(db_path: &Path) -> CheckResult {
    if !db_path.exists() {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' does not exist yet (will be created on first lored run)",
                db_path.display()
            ),
        };
    }

    let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(err) => {
            return CheckResult {
                name: "db".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to open '{}' read-only: {err}", db_path.display()),
            };
        }
    };
    let _ = conn.busy_timeout(BUSY_TIMEOUT);
    if let Err(err) = conn.execute_batch("PRAGMA query_only = ON;") {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Fail,
            detail: format!("failed to set query_only on '{}': {err}", db_path.display()),
        };
    }

    let writable = OpenOptions::new().read(true).write(true).open(db_path);
    if let Err(err) = writable {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is readable but not writable by current user: {err}",
                db_path.display()
            ),
        };
    }

    let user_version: i64 = match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(err) => {
            return CheckResult {
                name: "db".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to query PRAGMA user_version: {err}"),
            };
        }
    };

    if user_version > SCHEMA_VERSION {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "schema version {user_version} is newer than this lored binary supports ({SCHEMA_VERSION})"
            ),
        };
    }

    let journal_mode: String = match conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)) {
        Ok(m) => m,
        Err(err) => {
            return CheckResult {
                name: "db".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to query PRAGMA journal_mode: {err}"),
            };
        }
    };

    let quick_check: String = match conn.query_row("PRAGMA quick_check", [], |r| r.get(0)) {
        Ok(s) => s,
        Err(err) => {
            return CheckResult {
                name: "db".to_string(),
                status: CheckStatus::Fail,
                detail: format!("PRAGMA quick_check failed: {err}"),
            };
        }
    };

    if !quick_check.eq_ignore_ascii_case("ok") {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Fail,
            detail: format!("PRAGMA quick_check reported issues: {quick_check}"),
        };
    }

    if user_version == 0 {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' is uninitialized (user_version=0, journal_mode={journal_mode}); run lored once to initialize schema",
                db_path.display()
            ),
        };
    }

    if !journal_mode.eq_ignore_ascii_case("wal") {
        return CheckResult {
            name: "db".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' has schema v{user_version}, quick_check=ok, but journal_mode={journal_mode} (expected wal; next write will enable WAL)",
                db_path.display()
            ),
        };
    }

    CheckResult {
        name: "db".to_string(),
        status: CheckStatus::Pass,
        detail: format!(
            "'{}' readable & writable (schema v{user_version}, journal_mode=wal, quick_check=ok)",
            db_path.display()
        ),
    }
}

fn check_git(repos_dir_configured: bool) -> CheckResult {
    match Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
            CheckResult {
                name: "git".to_string(),
                status: CheckStatus::Pass,
                detail: ver,
            }
        }
        _ => {
            if repos_dir_configured {
                CheckResult {
                    name: "git".to_string(),
                    status: CheckStatus::Fail,
                    detail: "git not found on PATH (required for --repos-dir fallback and single-VPS ingest-hook)"
                        .to_string(),
                }
            } else {
                CheckResult {
                    name: "git".to_string(),
                    status: CheckStatus::Warn,
                    detail: "git not found on PATH (optional for split-VPS lore-vps without --repos-dir, required for single-VPS ingest-hook)"
                        .to_string(),
                }
            }
        }
    }
}

fn check_repos_dir(repos_dir: Option<&Path>) -> CheckResult {
    let Some(dir) = repos_dir else {
        return CheckResult {
            name: "repos-dir".to_string(),
            status: CheckStatus::Pass,
            detail: "not configured (expected for split-VPS lore-vps; server-side @ref fallback disabled)"
                .to_string(),
        };
    };

    if !dir.exists() {
        return CheckResult {
            name: "repos-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' does not exist", dir.display()),
        };
    }
    if !dir.is_dir() {
        return CheckResult {
            name: "repos-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' is not a directory", dir.display()),
        };
    }

    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            return CheckResult {
                name: "repos-dir".to_string(),
                status: CheckStatus::Fail,
                detail: format!("'{}' is not readable: {err}", dir.display()),
            };
        }
    };

    let mut total_repos = 0usize;
    let mut managed_hooks = 0usize;
    let mut custom_or_tampered_hooks = 0usize;
    let mut missing_hooks = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        let is_git_suffix = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".git"));
        if !is_git_suffix || !is_bare_git_repo(&path) {
            continue;
        }
        total_repos += 1;
        let hook_path = path.join("hooks").join("post-receive");
        match fs::read_to_string(&hook_path) {
            Ok(content) => match classify_hook_file(&content) {
                HookFileState::ManagedValid { .. } => managed_hooks += 1,
                HookFileState::ManagedTampered | HookFileState::Custom => {
                    custom_or_tampered_hooks += 1;
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => missing_hooks += 1,
            Err(_) => custom_or_tampered_hooks += 1,
        }
    }

    if total_repos == 0 {
        return CheckResult {
            name: "repos-dir".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' is readable but contains 0 bare *.git repositories",
                dir.display()
            ),
        };
    }

    CheckResult {
        name: "repos-dir".to_string(),
        status: CheckStatus::Pass,
        detail: format!(
            "'{}' readable ({total_repos} bare repo(s): {managed_hooks} Lore hook, {custom_or_tampered_hooks} custom/edited, {missing_hooks} without hook)",
            dir.display()
        ),
    }
}

fn check_ssh_dir(ak_path: &Path) -> CheckResult {
    let dir = normalized_parent(ak_path);
    if !dir.exists() || !dir.is_dir() {
        return CheckResult {
            name: "ssh-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' does not exist or is not a directory", dir.display()),
        };
    }
    let mode = match get_mode(dir) {
        Ok(m) => m & 0o777,
        Err(err) => {
            return CheckResult {
                name: "ssh-dir".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", dir.display()),
            };
        }
    };

    if mode == 0o700 {
        CheckResult {
            name: "ssh-dir".to_string(),
            status: CheckStatus::Pass,
            detail: format!("'{}' has mode 0700", dir.display()),
        }
    } else if mode & 0o022 != 0 {
        CheckResult {
            name: "ssh-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' has overly permissive mode 0{:03o} (group/world-writable; OpenSSH StrictModes rejects it — run chmod 0700)",
                dir.display(),
                mode
            ),
        }
    } else {
        CheckResult {
            name: "ssh-dir".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' has mode 0{:03o} (recommended: 0700)",
                dir.display(),
                mode
            ),
        }
    }
}

fn extract_db_arg(command: &str) -> Option<&str> {
    let mut parts = command.split_whitespace();
    while let Some(tok) = parts.next() {
        if tok == "--db" {
            return parts.next();
        }
        if let Some(val) = tok.strip_prefix("--db=") {
            return Some(val);
        }
    }
    None
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    a == b
}

fn check_authorized_keys(ak_path: &Path, expected_db: &Path) -> CheckResult {
    if !ak_path.exists() {
        return CheckResult {
            name: "authorized-keys".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' does not exist yet (run `lored key add-dev` or `lored key add-hook`)",
                ak_path.display()
            ),
        };
    }

    let mode = match get_mode(ak_path) {
        Ok(m) => m & 0o777,
        Err(err) => {
            return CheckResult {
                name: "authorized-keys".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", ak_path.display()),
            };
        }
    };

    let content = match fs::read_to_string(ak_path) {
        Ok(c) => c,
        Err(err) => {
            return CheckResult {
                name: "authorized-keys".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to read '{}': {err}", ak_path.display()),
            };
        }
    };

    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if mode & 0o022 != 0 {
        errors.push(format!(
            "mode 0{:03o} is group/world-writable (run chmod 0600)",
            mode
        ));
    } else if mode != 0o600 {
        warnings.push(format!("mode 0{:03o} (recommended: 0600)", mode));
    }

    let mut seen_keys: HashMap<String, usize> = HashMap::new();
    let mut dev_count = 0usize;
    let mut hook_count = 0usize;
    let mut unmanaged_count = 0usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some(tok) = tokenize_authorized_keys_line(line) else {
            continue;
        };

        let id = tok.identity_key();
        if let Some(prev_line) = seen_keys.insert(id, line_no) {
            errors.push(format!(
                "duplicate public key at lines {prev_line} and {line_no}"
            ));
        }

        match tok.comment.as_deref().map(parse_marker) {
            Some(Ok(Some(meta))) => {
                match meta {
                    ManagedKeyMeta::Dev { .. } => dev_count += 1,
                    ManagedKeyMeta::Hook { .. } => hook_count += 1,
                }
                match tok.options.as_deref().and_then(extract_forced_command) {
                    Some(cmd) => {
                        let Some(bin_str) = cmd.split_whitespace().next() else {
                            errors.push(format!("line {line_no}: empty forced command"));
                            continue;
                        };
                        let bin_path = Path::new(bin_str);
                        match is_executable(bin_path) {
                            Ok(true) => {}
                            Ok(false) => errors.push(format!(
                                "line {line_no}: forced command binary '{bin_str}' is not executable"
                            )),
                            Err(_) => errors.push(format!(
                                "line {line_no}: forced command binary '{bin_str}' does not exist"
                            )),
                        }
                        if let Some(cmd_db) = extract_db_arg(&cmd)
                            && !paths_match(Path::new(cmd_db), expected_db)
                        {
                            warnings.push(format!(
                                "line {line_no}: forced command --db '{cmd_db}' differs from checked --db '{}'",
                                expected_db.display()
                            ));
                        }
                    }
                    None => {
                        errors.push(format!(
                            "line {line_no}: Lore-managed entry is missing command=\"...\""
                        ));
                    }
                }
            }
            Some(Err(err)) => {
                errors.push(format!("line {line_no}: malformed Lore marker: {err}"));
            }
            _ => {
                unmanaged_count += 1;
            }
        }
    }

    let summary = format!(
        "'{}' (mode 0{:03o}; {dev_count} dev, {hook_count} hook, {unmanaged_count} unmanaged)",
        ak_path.display(),
        mode
    );

    if !errors.is_empty() {
        let mut detail = format!("{summary} — {}", errors.join("; "));
        if !warnings.is_empty() {
            let _ = write!(detail, "; warnings: {}", warnings.join("; "));
        }
        CheckResult {
            name: "authorized-keys".to_string(),
            status: CheckStatus::Fail,
            detail,
        }
    } else if !warnings.is_empty() {
        CheckResult {
            name: "authorized-keys".to_string(),
            status: CheckStatus::Warn,
            detail: format!("{summary} — {}", warnings.join("; ")),
        }
    } else {
        CheckResult {
            name: "authorized-keys".to_string(),
            status: CheckStatus::Pass,
            detail: summary,
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::db::Store;
    use crate::setup::authorized_keys::{AddDevKeyOptions, SshOptionsMode, add_dev_key};
    use crate::setup::fs_tx::set_mode;
    use crate::setup::validate::parse_public_key;

    use super::*;

    const SAMPLE_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl alice@one";

    #[test]
    fn doctor_missing_db_warns_without_creating_file() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("missing.db");
        let report = run_doctor(&DoctorOptions {
            db: db.clone(),
            repos_dir: None,
            authorized_keys: None,
            config: None,
        });
        assert!(!db.exists());
        assert!(!report.has_failures());
        let db_check = report.checks.iter().find(|c| c.name == "db").unwrap();
        assert_eq!(db_check.status, CheckStatus::Warn);
        let repos_check = report
            .checks
            .iter()
            .find(|c| c.name == "repos-dir")
            .unwrap();
        assert_eq!(repos_check.status, CheckStatus::Pass);
        assert!(repos_check.detail.contains("split-VPS"));
        let config_check = report.checks.iter().find(|c| c.name == "config").unwrap();
        assert_eq!(config_check.status, CheckStatus::Pass);
        assert!(config_check.detail.contains("not configured"));
    }

    #[test]
    fn doctor_detects_healthy_and_broken_ssh_entries() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("lore.db");
        let _store = Store::open(&db).unwrap();
        let ak = tmp.path().join(".ssh").join("authorized_keys");
        let lored_bin = std::env::current_exe().unwrap();

        add_dev_key(&AddDevKeyOptions {
            authorized_keys: ak.clone(),
            db_path: db.clone(),
            repos_dir: None,
            lored_bin: Some(lored_bin),
            user: "alice".to_string(),
            label: None,
            pubkey: parse_public_key(SAMPLE_KEY).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: false,
        })
        .unwrap();

        let healthy = run_doctor(&DoctorOptions {
            db: db.clone(),
            repos_dir: None,
            authorized_keys: Some(ak.clone()),
            config: None,
        });
        assert!(!healthy.has_failures(), "{}", healthy.format_report());
        assert_eq!(healthy.count(CheckStatus::Warn), 0);

        // Overly permissive modes fail.
        set_mode(ak.parent().unwrap(), 0o777).unwrap();
        set_mode(&ak, 0o666).unwrap();
        let bad_perms = run_doctor(&DoctorOptions {
            db: db.clone(),
            repos_dir: None,
            authorized_keys: Some(ak.clone()),
            config: None,
        });
        assert!(bad_perms.has_failures());
        assert_eq!(
            bad_perms
                .checks
                .iter()
                .find(|c| c.name == "ssh-dir")
                .unwrap()
                .status,
            CheckStatus::Fail
        );
        assert_eq!(
            bad_perms
                .checks
                .iter()
                .find(|c| c.name == "authorized-keys")
                .unwrap()
                .status,
            CheckStatus::Fail
        );
    }

    #[test]
    fn doctor_validates_server_config_and_warns_on_suspicious_hosts() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("lore.db");
        let cfg = tmp.path().join("lored.toml");

        // Valid config including IPv6 literal passes cleanly.
        fs::write(
            &cfg,
            "allowed_origin_hosts = [\"git.example.com\", \"::1\"]\n",
        )
        .unwrap();
        let ok = check_server_config(&db, None);
        assert_eq!(ok.status, CheckStatus::Pass, "{ok:?}");
        assert!(ok.detail.contains("git.example.com, ::1"), "{ok:?}");

        // Malformed host entries warn.
        for bad in [
            "https://git.example.com",
            "git.example.com/org",
            "*.example.com",
            "git.example.com:2222",
            "[::1]",
        ] {
            fs::write(&cfg, format!("allowed_origin_hosts = [\"{bad}\"]\n")).unwrap();
            let warn = check_server_config(&db, None);
            assert_eq!(warn.status, CheckStatus::Warn, "host={bad}: {warn:?}");
        }

        // Invalid TOML and unknown keys fail.
        fs::write(&cfg, "allowed_origin_hosts = [broken").unwrap();
        assert_eq!(check_server_config(&db, None).status, CheckStatus::Fail);

        fs::write(&cfg, "allowed_origin_host = [\"git.example.com\"]\n").unwrap();
        let unknown = check_server_config(&db, None);
        assert_eq!(unknown.status, CheckStatus::Fail, "{unknown:?}");
        assert!(unknown.detail.contains("unknown field"), "{unknown:?}");

        // Missing explicit config fails.
        let missing = tmp.path().join("nope.toml");
        assert_eq!(
            check_server_config(&db, Some(&missing)).status,
            CheckStatus::Fail
        );
    }
}
