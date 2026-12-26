//! Read-only environment diagnostics (`lore-hook doctor`).
//!
//! Never modifies files, permissions, or remote `lore.db` state. Reports
//! actionable `[PASS]`, `[WARN]`, and `[FAIL]` checks covering `git`, `ssh`,
//! private key & directory permissions/ownership, `known_hosts`, OpenSSH
//! `$HOME/.ssh/config` ownership hazards, bare-repo `safe.directory` & hooks,
//! and optional non-mutating connectivity probing against `lored ingest-push`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use lore_protocol::{ErrorCode, HOOK_PROTOCOL_VERSION, HookPushRequest};

use crate::cli::Layout;
use crate::config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_REMOTE_CMD, DEFAULT_TIMEOUT_SECS, HookTransportTarget,
    infer_repo_name, split_command_words,
};
use crate::error::HookTransportError;
use crate::setup::fs_tx::{get_mode, get_uid, is_executable, normalized_parent};
use crate::setup::hook_install::{HookFileState, classify_hook_file, is_bare_git_repo};
use crate::setup::init::pubkey_path_for;
use crate::setup::known_hosts::{KnownHostsHostStatus, inspect_known_hosts_for_host};
use crate::setup::validate::{
    format_known_hosts_pattern, split_ssh_user_and_host, validate_embedded_remote_cmd,
    validate_hook_repo_name, validate_port, validate_ssh_target,
};
use crate::setup::{current_euid, resolve_home_dir, resolve_layout_paths};
use crate::transport::probe_ingest_push;

/// Severity status of a single `lore-hook doctor` check.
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
    pub layout: Layout,
    pub repo_paths: Vec<PathBuf>,
    pub repos_dir: Option<PathBuf>,
    pub host: Option<String>,
    pub port: u16,
    pub repo: Option<String>,
    pub identity: Option<PathBuf>,
    pub keys_dir: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
    pub ssh_config: Option<PathBuf>,
    pub per_user_ssh_config: bool,
    pub remote_cmd: Option<String>,
    pub connect_timeout: u64,
    pub timeout: u64,
    pub check_connectivity: bool,
    pub local_cmd: Option<String>,
}

/// Runs all read-only `git-vps` diagnostic checks using the current effective UID.
pub fn run_doctor(opts: &DoctorOptions) -> DoctorReport {
    run_doctor_with_uid(opts, current_euid())
}

/// Runs all read-only `git-vps` diagnostic checks against an explicit `current_uid`
/// (enabling deterministic UID-mismatch unit testing).
pub fn run_doctor_with_uid(opts: &DoctorOptions, current_uid: u32) -> DoctorReport {
    let mut checks = Vec::new();
    let has_local_cmd = opts
        .local_cmd
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty());

    checks.push(check_git());
    checks.push(check_ssh(has_local_cmd));

    if opts.per_user_ssh_config && opts.layout != Layout::SharedHome {
        checks.push(CheckResult {
            name: "ssh-config".to_string(),
            status: CheckStatus::Fail,
            detail: "--per-user-ssh-config is only supported with --layout shared-home".to_string(),
        });
    }

    let resolved_paths = match resolve_layout_paths(
        opts.layout,
        opts.identity.as_deref(),
        opts.keys_dir.as_deref(),
        opts.known_hosts.as_deref(),
    ) {
        Ok(p) => Some(p),
        Err(err) => {
            checks.push(CheckResult {
                name: "paths".to_string(),
                status: CheckStatus::Fail,
                detail: err,
            });
            None
        }
    };

    let host_pattern = match (opts.host.as_deref(), validate_port(opts.port)) {
        (Some(raw), Ok(port)) => match validate_ssh_target(raw)
            .and_then(|t| split_ssh_user_and_host(&t).map(|(_, h)| (t, h)))
        {
            Ok((target, hostname)) => Some((target, format_known_hosts_pattern(&hostname, port))),
            Err(err) => {
                checks.push(CheckResult {
                    name: "host".to_string(),
                    status: CheckStatus::Fail,
                    detail: err,
                });
                None
            }
        },
        (Some(_), Err(err)) => {
            checks.push(CheckResult {
                name: "port".to_string(),
                status: CheckStatus::Fail,
                detail: err,
            });
            None
        }
        (None, Ok(_)) => None,
        (None, Err(err)) => {
            checks.push(CheckResult {
                name: "port".to_string(),
                status: CheckStatus::Fail,
                detail: err,
            });
            None
        }
    };

    if let Some(ref paths) = resolved_paths {
        checks.push(check_identity_dir(opts.layout, &paths.key_dir));
        checks.push(check_identity(opts.layout, &paths.identity, current_uid));
        checks.push(check_ssh_dir(
            opts.layout,
            normalized_parent(&paths.known_hosts),
        ));
        checks.push(check_known_hosts(
            opts.layout,
            &paths.known_hosts,
            host_pattern.as_ref().map(|(_, p)| p.as_str()),
        ));

        if !(opts.per_user_ssh_config && opts.layout != Layout::SharedHome) {
            let effective_cfg = if opts.per_user_ssh_config {
                resolve_home_dir().ok().map(|h| {
                    h.join(".lore-hook")
                        .join(format!("ssh-config.{}", paths.username))
                })
            } else {
                opts.ssh_config.clone()
            };
            let explicit = opts.ssh_config.is_some() || opts.per_user_ssh_config;
            checks.push(check_ssh_config(
                opts.layout,
                effective_cfg.as_deref(),
                explicit,
                current_uid,
            ));
        }
    }

    let repos = collect_doctor_repos(&opts.repo_paths, opts.repos_dir.as_deref(), &mut checks);
    for repo in &repos {
        checks.extend(check_repo(opts.layout, repo, current_uid));
    }

    checks.push(check_connectivity(
        opts,
        resolved_paths.as_ref(),
        host_pattern.as_ref().map(|(t, _)| t.as_str()),
        &repos,
    ));

    DoctorReport { checks }
}

fn check_git() -> CheckResult {
    match Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => CheckResult {
            name: "git".to_string(),
            status: CheckStatus::Pass,
            detail: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        },
        _ => CheckResult {
            name: "git".to_string(),
            status: CheckStatus::Fail,
            detail: "git not found on PATH (required for bare-repo hooks)".to_string(),
        },
    }
}

fn check_ssh(has_local_cmd: bool) -> CheckResult {
    match Command::new("ssh").arg("-V").output() {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let ver = if !stderr.is_empty() { stderr } else { stdout };
            if out.status.success() || !ver.is_empty() {
                CheckResult {
                    name: "ssh".to_string(),
                    status: CheckStatus::Pass,
                    detail: ver,
                }
            } else {
                CheckResult {
                    name: "ssh".to_string(),
                    status: if has_local_cmd {
                        CheckStatus::Warn
                    } else {
                        CheckStatus::Fail
                    },
                    detail: "ssh returned non-zero status on `ssh -V`".to_string(),
                }
            }
        }
        Err(_) => CheckResult {
            name: "ssh".to_string(),
            status: if has_local_cmd {
                CheckStatus::Warn
            } else {
                CheckStatus::Fail
            },
            detail: "ssh not found on PATH (required to forward pushes to lore-vps)".to_string(),
        },
    }
}

fn check_identity_dir(layout: Layout, key_dir: &Path) -> CheckResult {
    if !key_dir.exists() {
        return CheckResult {
            name: "identity-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' does not exist (run `lore-hook init --layout {}`)",
                key_dir.display(),
                layout.as_str()
            ),
        };
    }
    if !key_dir.is_dir() {
        return CheckResult {
            name: "identity-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' is not a directory", key_dir.display()),
        };
    }
    let mode = match get_mode(key_dir) {
        Ok(m) => m & 0o7777,
        Err(err) => {
            return CheckResult {
                name: "identity-dir".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", key_dir.display()),
            };
        }
    };

    match layout {
        Layout::SharedHome => {
            if mode == 0o1775 {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("'{}' has mode 1775 (sticky bit set)", key_dir.display()),
                }
            } else if mode & 0o002 != 0 {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "'{}' is world-writable (mode 0{:04o}; run chmod 1775)",
                        key_dir.display(),
                        mode
                    ),
                }
            } else if mode & 0o020 != 0 && mode & 0o1000 == 0 {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "'{}' is group-writable without sticky bit (mode 0{:04o}; teammates could delete each other's keys — run chmod 1775)",
                        key_dir.display(),
                        mode
                    ),
                }
            } else {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Warn,
                    detail: format!(
                        "'{}' has mode 0{:04o} (recommended: 1775 for shared-home)",
                        key_dir.display(),
                        mode
                    ),
                }
            }
        }
        Layout::System | Layout::User | Layout::SeparateHome => {
            if mode == 0o700 {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("'{}' has mode 0700", key_dir.display()),
                }
            } else if mode & 0o022 != 0 {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "'{}' is group/world-writable (mode 0{:03o}; run chmod 0700)",
                        key_dir.display(),
                        mode
                    ),
                }
            } else {
                CheckResult {
                    name: "identity-dir".to_string(),
                    status: CheckStatus::Warn,
                    detail: format!(
                        "'{}' has mode 0{:03o} (recommended: 0700)",
                        key_dir.display(),
                        mode
                    ),
                }
            }
        }
    }
}

fn check_identity(layout: Layout, identity: &Path, current_uid: u32) -> CheckResult {
    let meta = match fs::symlink_metadata(identity) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return CheckResult {
                name: "identity".to_string(),
                status: CheckStatus::Fail,
                detail: format!(
                    "'{}' does not exist (run `lore-hook init --layout {}`)",
                    identity.display(),
                    layout.as_str()
                ),
            };
        }
        Err(err) => {
            return CheckResult {
                name: "identity".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect '{}': {err}", identity.display()),
            };
        }
    };

    if !meta.file_type().is_file() {
        return CheckResult {
            name: "identity".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' is not a regular file", identity.display()),
        };
    }

    let uid = match get_uid(identity) {
        Ok(u) => u,
        Err(err) => {
            return CheckResult {
                name: "identity".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect owner of '{}': {err}", identity.display()),
            };
        }
    };

    if uid != current_uid {
        return CheckResult {
            name: "identity".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is owned by UID {uid}, not current UID {current_uid} (each user needs their own 0600 key)",
                identity.display()
            ),
        };
    }

    let mode = match get_mode(identity) {
        Ok(m) => m & 0o7777,
        Err(err) => {
            return CheckResult {
                name: "identity".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", identity.display()),
            };
        }
    };

    if mode & 0o077 != 0 {
        return CheckResult {
            name: "identity".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' has overly permissive mode 0{:03o} (OpenSSH rejects group/world-accessible private keys — run chmod 0600)",
                identity.display(),
                mode
            ),
        };
    }

    if let Err(err) = fs::File::open(identity) {
        return CheckResult {
            name: "identity".to_string(),
            status: CheckStatus::Fail,
            detail: format!("'{}' is not readable: {err}", identity.display()),
        };
    }

    let pub_path = pubkey_path_for(identity);
    if !pub_path.exists() {
        return CheckResult {
            name: "identity".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' OK (mode 0{:03o}, uid {uid}), but sibling '{}' is missing",
                identity.display(),
                mode,
                pub_path.display()
            ),
        };
    }

    CheckResult {
        name: "identity".to_string(),
        status: CheckStatus::Pass,
        detail: format!(
            "'{}' readable (mode 0{:03o}, uid {uid})",
            identity.display(),
            mode
        ),
    }
}

fn check_ssh_dir(layout: Layout, ssh_dir: &Path) -> CheckResult {
    if !ssh_dir.exists() || !ssh_dir.is_dir() {
        return CheckResult {
            name: "ssh-dir".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' does not exist or is not a directory",
                ssh_dir.display()
            ),
        };
    }

    let mode = match get_mode(ssh_dir) {
        Ok(m) => m & 0o7777,
        Err(err) => {
            return CheckResult {
                name: "ssh-dir".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", ssh_dir.display()),
            };
        }
    };

    match layout {
        Layout::SharedHome => {
            if mode == 0o755 {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!(
                        "'{}' has mode 0755 (shared traversal OK)",
                        ssh_dir.display()
                    ),
                }
            } else if mode & 0o022 != 0 {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "'{}' is group/world-writable (mode 0{:03o}; run chmod 0755)",
                        ssh_dir.display(),
                        mode
                    ),
                }
            } else {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Warn,
                    detail: format!(
                        "'{}' has mode 0{:03o} (recommended: 0755 so teammates sharing $HOME can traverse it to read known_hosts)",
                        ssh_dir.display(),
                        mode
                    ),
                }
            }
        }
        Layout::System | Layout::User | Layout::SeparateHome => {
            if mode == 0o700 {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("'{}' has mode 0700", ssh_dir.display()),
                }
            } else if mode & 0o022 != 0 {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "'{}' is group/world-writable (mode 0{:03o}; run chmod 0700)",
                        ssh_dir.display(),
                        mode
                    ),
                }
            } else {
                CheckResult {
                    name: "ssh-dir".to_string(),
                    status: CheckStatus::Warn,
                    detail: format!(
                        "'{}' has mode 0{:03o} (recommended: 0700)",
                        ssh_dir.display(),
                        mode
                    ),
                }
            }
        }
    }
}

fn check_known_hosts(layout: Layout, path: &Path, host_pattern: Option<&str>) -> CheckResult {
    if !path.exists() {
        return CheckResult {
            name: "known-hosts".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' does not exist (run `lore-hook init --host <TARGET>`)",
                path.display()
            ),
        };
    }

    let mode = match get_mode(path) {
        Ok(m) => m & 0o7777,
        Err(err) => {
            return CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to inspect mode of '{}': {err}", path.display()),
            };
        }
    };

    if mode & 0o022 != 0 {
        return CheckResult {
            name: "known-hosts".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is group/world-writable (mode 0{:03o}; run chmod 0644)",
                path.display(),
                mode
            ),
        };
    }

    if layout == Layout::SharedHome && (mode & 0o044) == 0 {
        return CheckResult {
            name: "known-hosts".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is not readable by teammates sharing $HOME (mode 0{:03o}; run chmod 0644)",
                path.display(),
                mode
            ),
        };
    }

    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) => {
            return CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Fail,
                detail: format!("'{}' is not readable: {err}", path.display()),
            };
        }
    };

    if let Some(pattern) = host_pattern {
        match inspect_known_hosts_for_host(&content, pattern) {
            KnownHostsHostStatus::FoundManaged => CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Pass,
                detail: format!(
                    "'{}' readable (mode 0{:03o}; Lore-managed entry for '{pattern}' present)",
                    path.display(),
                    mode
                ),
            },
            KnownHostsHostStatus::FoundUnmanaged => CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Pass,
                detail: format!(
                    "'{}' readable (mode 0{:03o}; unmanaged entry for '{pattern}' present)",
                    path.display(),
                    mode
                ),
            },
            KnownHostsHostStatus::HashedOnly => CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Warn,
                detail: format!(
                    "'{}' contains only hashed entries; verify '{pattern}' with `ssh-keygen -F {pattern}`",
                    path.display()
                ),
            },
            KnownHostsHostStatus::Missing => CheckResult {
                name: "known-hosts".to_string(),
                status: CheckStatus::Fail,
                detail: format!(
                    "'{}' does not pin host key for '{pattern}' (run `lore-hook init --host <TARGET>`)",
                    path.display()
                ),
            },
        }
    } else {
        CheckResult {
            name: "known-hosts".to_string(),
            status: CheckStatus::Pass,
            detail: format!("'{}' readable (mode 0{:03o})", path.display(), mode),
        }
    }
}

fn check_ssh_config(
    layout: Layout,
    effective_cfg: Option<&Path>,
    explicit: bool,
    current_uid: u32,
) -> CheckResult {
    if let Some(cfg_path) = effective_cfg {
        if cfg_path == Path::new("/dev/null") {
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Pass,
                detail: "using /dev/null (bypasses ~/.ssh/config ownership checks)".to_string(),
            };
        }

        let meta = match fs::symlink_metadata(cfg_path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return CheckResult {
                    name: "ssh-config".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("'{}' does not exist", cfg_path.display()),
                };
            }
            Err(err) => {
                return CheckResult {
                    name: "ssh-config".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("failed to inspect '{}': {err}", cfg_path.display()),
                };
            }
        };

        if !meta.file_type().is_file() {
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Fail,
                detail: format!("'{}' is not a regular file", cfg_path.display()),
            };
        }

        let uid = get_uid(cfg_path).unwrap_or(u32::MAX);
        let mode = get_mode(cfg_path).unwrap_or(0o777) & 0o7777;
        if uid != current_uid && uid != 0 {
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Fail,
                detail: format!(
                    "OpenSSH will abort with 'Bad owner or permissions on {}' (owned by UID {uid}, current UID {current_uid}); pass --ssh-config /dev/null or use a per-user 0600 config",
                    cfg_path.display()
                ),
            };
        }
        if mode & 0o022 != 0 {
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Fail,
                detail: format!(
                    "OpenSSH will abort with 'Bad owner or permissions on {}' (mode 0{:03o}; run chmod 0600)",
                    cfg_path.display(),
                    mode
                ),
            };
        }
        if let Err(err) = fs::File::open(cfg_path) {
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Fail,
                detail: format!("'{}' is not readable: {err}", cfg_path.display()),
            };
        }

        return CheckResult {
            name: "ssh-config".to_string(),
            status: CheckStatus::Pass,
            detail: format!(
                "'{}' OK (mode 0{:03o}, uid {uid})",
                cfg_path.display(),
                mode
            ),
        };
    }

    if explicit {
        return CheckResult {
            name: "ssh-config".to_string(),
            status: CheckStatus::Fail,
            detail: "could not resolve per-user SSH config path (HOME is unset)".to_string(),
        };
    }

    // No --ssh-config specified: check $HOME/.ssh/config for shared-$HOME ownership trap.
    if let Ok(home) = resolve_home_dir() {
        let default_cfg = home.join(".ssh").join("config");
        if default_cfg.exists() {
            let uid = get_uid(&default_cfg).unwrap_or(u32::MAX);
            let mode = get_mode(&default_cfg).unwrap_or(0o777) & 0o7777;
            if uid != current_uid && uid != 0 {
                return CheckResult {
                    name: "ssh-config".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "OpenSSH will abort with 'Bad owner or permissions on {}' (owned by UID {uid}, current UID {current_uid}); pass --ssh-config /dev/null or use per-user 0600 configs",
                        default_cfg.display()
                    ),
                };
            }
            if mode & 0o022 != 0 {
                return CheckResult {
                    name: "ssh-config".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "OpenSSH will abort with 'Bad owner or permissions on {}' (mode 0{:03o}; run chmod 0600)",
                        default_cfg.display(),
                        mode
                    ),
                };
            }
            if layout == Layout::SharedHome {
                return CheckResult {
                    name: "ssh-config".to_string(),
                    status: CheckStatus::Warn,
                    detail: format!(
                        "'{}' exists in shared-$HOME layout; other UIDs will hit OpenSSH ownership errors unless hooks pass --ssh-config /dev/null or per-user configs",
                        default_cfg.display()
                    ),
                };
            }
            return CheckResult {
                name: "ssh-config".to_string(),
                status: CheckStatus::Pass,
                detail: format!(
                    "'{}' OK (mode 0{:03o}, uid {uid})",
                    default_cfg.display(),
                    mode
                ),
            };
        }
    }

    CheckResult {
        name: "ssh-config".to_string(),
        status: CheckStatus::Pass,
        detail: "no ~/.ssh/config present".to_string(),
    }
}

fn collect_doctor_repos(
    explicit: &[PathBuf],
    repos_dir: Option<&Path>,
    checks: &mut Vec<CheckResult>,
) -> Vec<PathBuf> {
    let mut raw = explicit.to_vec();
    if let Some(dir) = repos_dir {
        if !dir.is_dir() {
            checks.push(CheckResult {
                name: "repos-dir".to_string(),
                status: CheckStatus::Fail,
                detail: format!("'{}' does not exist or is not a directory", dir.display()),
            });
        } else {
            match fs::read_dir(dir) {
                Ok(entries) => {
                    let mut found = Vec::new();
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let is_git_suffix = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with(".git"));
                        if is_git_suffix && is_bare_git_repo(&path) {
                            found.push(path);
                        }
                    }
                    found.sort();
                    if found.is_empty() {
                        checks.push(CheckResult {
                            name: "repos-dir".to_string(),
                            status: CheckStatus::Warn,
                            detail: format!(
                                "'{}' contains 0 bare *.git repositories",
                                dir.display()
                            ),
                        });
                    } else {
                        checks.push(CheckResult {
                            name: "repos-dir".to_string(),
                            status: CheckStatus::Pass,
                            detail: format!(
                                "'{}' readable ({} bare repo(s))",
                                dir.display(),
                                found.len()
                            ),
                        });
                    }
                    raw.extend(found);
                }
                Err(err) => {
                    checks.push(CheckResult {
                        name: "repos-dir".to_string(),
                        status: CheckStatus::Fail,
                        detail: format!("'{}' is not readable: {err}", dir.display()),
                    });
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for repo in raw {
        let key = fs::canonicalize(&repo).unwrap_or_else(|_| repo.clone());
        if seen.insert(key) {
            out.push(repo);
        }
    }
    out
}

fn is_covered_by_safe_directory(repo: &Path, entries: &[String]) -> bool {
    let repo_canon = fs::canonicalize(repo).ok();
    let repo_str = repo.to_string_lossy();
    let repo_str = repo_str.trim_end_matches('/');

    for entry in entries {
        let trimmed = entry.trim();
        if trimmed == "*" {
            return true;
        }
        let pat = trimmed.trim_end_matches('/');
        if pat == repo_str {
            return true;
        }
        if let Some(ref c) = repo_canon
            && pat == c.to_string_lossy().trim_end_matches('/')
        {
            return true;
        }
        if let Some(prefix) = pat.strip_suffix("/*") {
            let prefix_clean = prefix.trim_end_matches('/');
            if repo_str.starts_with(prefix_clean)
                && repo_str.as_bytes().get(prefix_clean.len()) == Some(&b'/')
            {
                return true;
            }
            if let Some(ref c) = repo_canon {
                let cs = c.to_string_lossy();
                let cs = cs.trim_end_matches('/');
                if cs.starts_with(prefix_clean)
                    && cs.as_bytes().get(prefix_clean.len()) == Some(&b'/')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn extract_exec_binary(hook_content: &str) -> Option<String> {
    for line in hook_content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("exec ") {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_prefix('"') {
                let end = inner.find('"')?;
                return Some(inner[..end].to_string());
            }
            return rest
                .split_whitespace()
                .next()
                .map(|s| s.trim_end_matches('\\').to_string());
        }
    }
    None
}

fn expand_home_prefix(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("$HOME/")
        && let Ok(home) = resolve_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn check_repo(layout: Layout, repo: &Path, current_uid: u32) -> Vec<CheckResult> {
    let label = repo.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
    let mut results = Vec::new();

    if !is_bare_git_repo(repo) {
        results.push(CheckResult {
            name: format!("repo:{label}"),
            status: CheckStatus::Fail,
            detail: format!("'{}' is not a valid bare Git repository", repo.display()),
        });
        return results;
    }

    // 1. Git access & safe.directory / ownership check.
    let git_check = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["rev-parse", "--is-bare-repository"])
        .output();
    match git_check {
        Ok(out) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr.trim();
            if detail.to_ascii_lowercase().contains("dubious ownership") {
                results.push(CheckResult {
                    name: format!("repo:{label}"),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "Git refused '{}' (dubious ownership); run `git config --global --add safe.directory {}`",
                        repo.display(),
                        repo.display()
                    ),
                });
            } else {
                results.push(CheckResult {
                    name: format!("repo:{label}"),
                    status: CheckStatus::Fail,
                    detail: format!("git failed on '{}': {detail}", repo.display()),
                });
            }
        }
        Ok(_) => {
            let repo_uid = get_uid(repo).unwrap_or(current_uid);
            if repo_uid != current_uid {
                let safe_entries: Vec<String> = Command::new("git")
                    .args(["config", "--get-all", "safe.directory"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if !is_covered_by_safe_directory(repo, &safe_entries) {
                    results.push(CheckResult {
                        name: format!("repo:{label}"),
                        status: CheckStatus::Fail,
                        detail: format!(
                            "'{}' is owned by UID {repo_uid} (current UID {current_uid}) and is not in Git safe.directory; run `git config --global --add safe.directory {}`",
                            repo.display(),
                            repo.display()
                        ),
                    });
                } else if matches!(layout, Layout::SharedHome | Layout::SeparateHome) {
                    results.push(check_shared_repository_flag(label, repo));
                } else {
                    results.push(CheckResult {
                        name: format!("repo:{label}"),
                        status: CheckStatus::Pass,
                        detail: format!(
                            "'{}' valid bare repo (covered by safe.directory)",
                            repo.display()
                        ),
                    });
                }
            } else if matches!(layout, Layout::SharedHome | Layout::SeparateHome) {
                results.push(check_shared_repository_flag(label, repo));
            } else {
                results.push(CheckResult {
                    name: format!("repo:{label}"),
                    status: CheckStatus::Pass,
                    detail: format!("'{}' valid bare repo", repo.display()),
                });
            }
        }
        Err(err) => {
            results.push(CheckResult {
                name: format!("repo:{label}"),
                status: CheckStatus::Fail,
                detail: format!("failed to run git on '{}': {err}", repo.display()),
            });
        }
    }

    // 2. hooks/post-receive check.
    let hook_path = repo.join("hooks").join("post-receive");
    if !hook_path.exists() {
        results.push(CheckResult {
            name: format!("hook:{label}"),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' does not exist (run `lore-hook install-hook {}`)",
                hook_path.display(),
                repo.display()
            ),
        });
        return results;
    }

    let executable = is_executable(&hook_path).unwrap_or(false);
    if !executable {
        results.push(CheckResult {
            name: format!("hook:{label}"),
            status: CheckStatus::Fail,
            detail: format!(
                "'{}' is not executable (run chmod 0755)",
                hook_path.display()
            ),
        });
        return results;
    }

    match fs::read_to_string(&hook_path) {
        Ok(content) => match classify_hook_file(&content) {
            HookFileState::ManagedValid { .. } => {
                if let Some(exec_bin) = extract_exec_binary(&content) {
                    let expanded = expand_home_prefix(&exec_bin);
                    match is_executable(&expanded) {
                        Ok(true) => results.push(CheckResult {
                            name: format!("hook:{label}"),
                            status: CheckStatus::Pass,
                            detail: format!(
                                "'{}' valid Lore hook -> '{}'",
                                hook_path.display(),
                                expanded.display()
                            ),
                        }),
                        Ok(false) => results.push(CheckResult {
                            name: format!("hook:{label}"),
                            status: CheckStatus::Fail,
                            detail: format!(
                                "'{}' invokes '{}', which is not executable",
                                hook_path.display(),
                                expanded.display()
                            ),
                        }),
                        Err(_) => results.push(CheckResult {
                            name: format!("hook:{label}"),
                            status: CheckStatus::Fail,
                            detail: format!(
                                "'{}' invokes '{}', which does not exist",
                                hook_path.display(),
                                expanded.display()
                            ),
                        }),
                    }
                } else {
                    results.push(CheckResult {
                        name: format!("hook:{label}"),
                        status: CheckStatus::Warn,
                        detail: format!(
                            "'{}' is Lore-managed, but exec target binary could not be parsed",
                            hook_path.display()
                        ),
                    });
                }
            }
            HookFileState::ManagedTampered => results.push(CheckResult {
                name: format!("hook:{label}"),
                status: CheckStatus::Warn,
                detail: format!(
                    "'{}' is a hand-edited lore-hook script (checksum mismatch)",
                    hook_path.display()
                ),
            }),
            HookFileState::ManagedByLored => results.push(CheckResult {
                name: format!("hook:{label}"),
                status: CheckStatus::Warn,
                detail: format!(
                    "'{}' is managed by single-VPS `lored hook install`, not `lore-hook`",
                    hook_path.display()
                ),
            }),
            HookFileState::Custom => results.push(CheckResult {
                name: format!("hook:{label}"),
                status: CheckStatus::Warn,
                detail: format!(
                    "'{}' is a custom (non-Lore) executable hook",
                    hook_path.display()
                ),
            }),
        },
        Err(err) => results.push(CheckResult {
            name: format!("hook:{label}"),
            status: CheckStatus::Fail,
            detail: format!("failed to read '{}': {err}", hook_path.display()),
        }),
    }

    results
}

fn check_shared_repository_flag(label: &str, repo: &Path) -> CheckResult {
    let shared = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["config", "--get", "core.sharedRepository"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    if shared.is_empty() || shared.eq_ignore_ascii_case("false") || shared == "0" {
        CheckResult {
            name: format!("repo:{label}"),
            status: CheckStatus::Warn,
            detail: format!(
                "'{}' lacks core.sharedRepository=group (recommended for multi-user pushes: `git --git-dir {} config core.sharedRepository group`)",
                repo.display(),
                repo.display()
            ),
        }
    } else {
        CheckResult {
            name: format!("repo:{label}"),
            status: CheckStatus::Pass,
            detail: format!(
                "'{}' valid bare repo (core.sharedRepository={shared})",
                repo.display()
            ),
        }
    }
}

fn check_connectivity(
    opts: &DoctorOptions,
    resolved_paths: Option<&crate::setup::ResolvedLayoutPaths>,
    host: Option<&str>,
    repos: &[PathBuf],
) -> CheckResult {
    if !opts.check_connectivity {
        return CheckResult {
            name: "connectivity".to_string(),
            status: CheckStatus::Pass,
            detail: "skipped (pass --check-connectivity with --host to test SSH auth and lored ingest-push protocol)".to_string(),
        };
    }

    let (probe_repo, is_explicit) = if let Some(ref r) = opts.repo {
        match validate_hook_repo_name(r) {
            Ok(valid) => (valid, true),
            Err(err) => {
                return CheckResult {
                    name: "connectivity".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("invalid --repo value: {err}"),
                };
            }
        }
    } else if repos.len() == 1 {
        match infer_repo_name(&repos[0]) {
            Ok(name) => (name, true),
            Err(_) => ("lore-doctor-probe".to_string(), false),
        }
    } else {
        ("lore-doctor-probe".to_string(), false)
    };

    let target = if let Some(ref raw_cmd) = opts.local_cmd
        && !raw_cmd.trim().is_empty()
    {
        let words = match split_command_words(raw_cmd) {
            Ok(w) => w,
            Err(err) => {
                return CheckResult {
                    name: "connectivity".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("invalid LORE_HOOK_LOCAL_CMD: {err}"),
                };
            }
        };
        let Some((program, args)) = words.split_first() else {
            return CheckResult {
                name: "connectivity".to_string(),
                status: CheckStatus::Fail,
                detail: "LORE_HOOK_LOCAL_CMD cannot be empty".to_string(),
            };
        };
        HookTransportTarget::LocalCommand {
            program: program.clone(),
            args: args.to_vec(),
        }
    } else {
        let Some(host_str) = host else {
            return CheckResult {
                name: "connectivity".to_string(),
                status: CheckStatus::Fail,
                detail: "connectivity check requires --host <TARGET> (or LORE_HOOK_LOCAL_CMD)"
                    .to_string(),
            };
        };
        let remote_cmd_raw = opts.remote_cmd.as_deref().unwrap_or(DEFAULT_REMOTE_CMD);
        let remote_cmd = match validate_embedded_remote_cmd(remote_cmd_raw) {
            Ok(c) => c,
            Err(err) => {
                return CheckResult {
                    name: "connectivity".to_string(),
                    status: CheckStatus::Fail,
                    detail: err,
                };
            }
        };
        let identity = resolved_paths.map(|p| p.identity.clone());
        let ssh_config = if let Some(ref cfg) = opts.ssh_config {
            Some(cfg.clone())
        } else if opts.per_user_ssh_config
            && opts.layout == Layout::SharedHome
            && let Some(paths) = resolved_paths
            && let Ok(home) = resolve_home_dir()
        {
            Some(
                home.join(".lore-hook")
                    .join(format!("ssh-config.{}", paths.username)),
            )
        } else if opts.layout == Layout::SharedHome {
            Some(PathBuf::from("/dev/null"))
        } else {
            None
        };
        let connect_timeout_secs = if opts.connect_timeout >= 1 {
            opts.connect_timeout
        } else {
            DEFAULT_CONNECT_TIMEOUT_SECS
        };
        HookTransportTarget::Ssh {
            host: host_str.to_string(),
            remote_cmd,
            identity,
            ssh_config,
            connect_timeout_secs,
        }
    };

    let timeout_secs = if opts.timeout >= 1 {
        opts.timeout
    } else {
        DEFAULT_TIMEOUT_SECS
    };

    let req = HookPushRequest {
        protocol_version: HOOK_PROTOCOL_VERSION,
        repo: probe_repo.clone(),
        commits: vec![],
    };

    match probe_ingest_push(target.to_command(), &req, Duration::from_secs(timeout_secs)) {
        Ok(server_version) => CheckResult {
            name: "connectivity".to_string(),
            status: CheckStatus::Pass,
            detail: format!(
                "connected to lored ingest-push (hook protocol v{server_version}, repo '{probe_repo}' accepted, 0 writes)"
            ),
        },
        Err(HookTransportError::ServerError {
            code: ErrorCode::Forbidden,
            message,
        }) => {
            if is_explicit {
                CheckResult {
                    name: "connectivity".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("deploy key rejected repo '{probe_repo}': {message}"),
                }
            } else {
                CheckResult {
                    name: "connectivity".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!(
                        "connected to lored ingest-push (hook protocol v{HOOK_PROTOCOL_VERSION}); deploy key is repo-pinned ({message}) — pass --repo <NAME> to verify a specific repo"
                    ),
                }
            }
        }
        Err(HookTransportError::ServerError {
            code: ErrorCode::VersionMismatch,
            message,
        }) => CheckResult {
            name: "connectivity".to_string(),
            status: CheckStatus::Fail,
            detail: format!("hook protocol version mismatch: {message}"),
        },
        Err(err) => CheckResult {
            name: "connectivity".to_string(),
            status: CheckStatus::Fail,
            detail: format!("connectivity probe failed: {err}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::setup::fs_tx::set_mode;
    use crate::setup::known_hosts::format_known_hosts_marker;

    use super::*;

    const SAMPLE_KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    fn setup_healthy_dir(tmp: &Path, layout: Layout) -> (PathBuf, PathBuf, PathBuf) {
        let key_dir = tmp.join("keys");
        let ssh_dir = tmp.join(".ssh");
        fs::create_dir_all(&key_dir).unwrap();
        fs::create_dir_all(&ssh_dir).unwrap();
        set_mode(
            &key_dir,
            if layout == Layout::SharedHome {
                0o1775
            } else {
                0o700
            },
        )
        .unwrap();
        set_mode(
            &ssh_dir,
            if layout == Layout::SharedHome {
                0o755
            } else {
                0o700
            },
        )
        .unwrap();

        let id = key_dir.join("alice.ed25519");
        let pub_p = pubkey_path_for(&id);
        fs::write(&id, "fake-priv\n").unwrap();
        fs::write(&pub_p, format!("ssh-ed25519 {SAMPLE_KEY} alice\n")).unwrap();
        set_mode(&id, 0o600).unwrap();
        set_mode(&pub_p, 0o644).unwrap();

        let kh = ssh_dir.join("known_hosts");
        let marker = format_known_hosts_marker("lore-vps.example.com");
        fs::write(
            &kh,
            format!("lore-vps.example.com ssh-ed25519 {SAMPLE_KEY} {marker}\n"),
        )
        .unwrap();
        set_mode(&kh, 0o644).unwrap();

        (key_dir, id, kh)
    }

    fn base_opts(layout: Layout, key_dir: PathBuf, id: PathBuf, kh: PathBuf) -> DoctorOptions {
        DoctorOptions {
            layout,
            repo_paths: vec![],
            repos_dir: None,
            host: Some("lore@lore-vps.example.com".to_string()),
            port: 22,
            repo: None,
            identity: Some(id),
            keys_dir: Some(key_dir),
            known_hosts: Some(kh),
            ssh_config: None,
            per_user_ssh_config: false,
            remote_cmd: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT_SECS,
            timeout: DEFAULT_TIMEOUT_SECS,
            check_connectivity: false,
            local_cmd: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_catches_uid_mismatch_bad_key_perms_and_missing_sticky_bit() {
        let tmp = TempDir::new().unwrap();
        let (key_dir, id, kh) = setup_healthy_dir(tmp.path(), Layout::SharedHome);
        let opts = base_opts(Layout::SharedHome, key_dir.clone(), id.clone(), kh);
        let my_uid = current_euid();

        let healthy = run_doctor_with_uid(&opts, my_uid);
        assert!(!healthy.has_failures(), "{}", healthy.format_report());

        // Simulated UID mismatch on private key fails.
        let wrong_uid = run_doctor_with_uid(&opts, my_uid.wrapping_add(1));
        assert!(wrong_uid.has_failures());
        assert_eq!(
            wrong_uid
                .checks
                .iter()
                .find(|c| c.name == "identity")
                .unwrap()
                .status,
            CheckStatus::Fail
        );

        // Group-readable private key fails.
        set_mode(&id, 0o640).unwrap();
        let bad_key = run_doctor_with_uid(&opts, my_uid);
        assert_eq!(
            bad_key
                .checks
                .iter()
                .find(|c| c.name == "identity")
                .unwrap()
                .status,
            CheckStatus::Fail
        );
        set_mode(&id, 0o600).unwrap();

        // Shared-home keys dir missing sticky bit fails.
        set_mode(&key_dir, 0o775).unwrap();
        let no_sticky = run_doctor_with_uid(&opts, my_uid);
        assert_eq!(
            no_sticky
                .checks
                .iter()
                .find(|c| c.name == "identity-dir")
                .unwrap()
                .status,
            CheckStatus::Fail
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_catches_ssh_config_owner_mismatch_and_passes_with_dev_null() {
        let tmp = TempDir::new().unwrap();
        let (key_dir, id, kh) = setup_healthy_dir(tmp.path(), Layout::SharedHome);
        let cfg = tmp.path().join(".ssh").join("config");
        fs::write(&cfg, "Host *\n  BatchMode yes\n").unwrap();
        set_mode(&cfg, 0o600).unwrap();

        let mut opts = base_opts(Layout::SharedHome, key_dir, id, kh);
        opts.ssh_config = Some(cfg);
        let my_uid = current_euid();

        let bad_owner = run_doctor_with_uid(&opts, my_uid.wrapping_add(1));
        assert_eq!(
            bad_owner
                .checks
                .iter()
                .find(|c| c.name == "ssh-config")
                .unwrap()
                .status,
            CheckStatus::Fail
        );

        opts.ssh_config = Some(PathBuf::from("/dev/null"));
        let dev_null = run_doctor_with_uid(&opts, my_uid.wrapping_add(1));
        assert_eq!(
            dev_null
                .checks
                .iter()
                .find(|c| c.name == "ssh-config")
                .unwrap()
                .status,
            CheckStatus::Pass
        );
    }

    #[test]
    fn safe_directory_coverage_matching() {
        let repo = Path::new("/srv/shared/repos/team.git");
        assert!(is_covered_by_safe_directory(repo, &["*".to_string()]));
        assert!(is_covered_by_safe_directory(
            repo,
            &["/srv/shared/repos/team.git".to_string()]
        ));
        assert!(is_covered_by_safe_directory(
            repo,
            &["/srv/shared/repos/*".to_string()]
        ));
        assert!(!is_covered_by_safe_directory(
            repo,
            &["/srv/shared/repos/other.git".to_string()]
        ));
        assert!(!is_covered_by_safe_directory(
            repo,
            &["/srv/shared/repo/*".to_string()]
        ));
    }
}
