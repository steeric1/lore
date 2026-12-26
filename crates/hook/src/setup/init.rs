//! Keypair & `known_hosts` bootstrap (`lore-hook init`) and surgical rollback (`lore-hook uninstall`).
//!
//! Creates required directories with scenario-appropriate modes, generates a
//! passphrase-less Ed25519 keypair (`0600` private, `0644` public), pins the
//! `lore-vps` host key into `known_hosts` without overwriting existing entries,
//! and prints the exact copy-pasteable `lored key add-hook` command.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cli::Layout;
use crate::setup::fs_tx::{RollbackGuard, get_mode, normalized_parent, set_mode, unique_temp_path};
use crate::setup::known_hosts::{
    HostKeyEntry, KnownHostsAddPlan, KnownHostsHostStatus, inspect_known_hosts_for_host,
    parse_host_key_lines, plan_known_hosts_add, plan_known_hosts_remove, run_keyscan,
};
use crate::setup::validate::{
    format_known_hosts_pattern, parse_ssh_pubkey_line, sanitize_label_component,
    split_ssh_user_and_host, validate_embedded_abs_path, validate_hook_repo_name, validate_label,
    validate_port, validate_ssh_target,
};
use crate::setup::{render_line_diff, resolve_layout_paths};

/// Marker prefix embedded in generated Ed25519 `.pub` key comments.
pub const HOOK_KEY_MARKER_PREFIX: &str = "lore:managed:v1 kind=hook-key";

/// Default `lore-vps` SQLite DB path printed in `lored key add-hook` guidance.
pub const DEFAULT_LORE_DB: &str = "/var/lib/lore/lore.db";

const PRIVATE_KEY_MODE: u32 = 0o600;
const PUBLIC_KEY_MODE: u32 = 0o644;
const KNOWN_HOSTS_MODE: u32 = 0o644;

/// Appends `.pub` to `identity` without replacing existing extensions (e.g. `alice.ed25519` -> `alice.ed25519.pub`).
pub fn pubkey_path_for(identity: &Path) -> PathBuf {
    let mut os = OsString::from(identity.as_os_str());
    os.push(".pub");
    PathBuf::from(os)
}

/// Source used by `lore-hook init` to acquire `lore-vps`'s SSH host key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeySource {
    Keyscan,
    Inline(String),
    File(PathBuf),
    Skip,
}

/// Scope selector for Scenario 3a (`shared-home`) two-step bootstrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitScope {
    All,
    SharedOnly,
    UserOnly,
}

/// Options for `lore-hook init`.
#[derive(Debug, Clone)]
pub struct InitOptions {
    pub layout: Layout,
    pub host: Option<String>,
    pub port: u16,
    pub identity: Option<PathBuf>,
    pub keys_dir: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
    pub label: Option<String>,
    pub repo: Option<String>,
    pub lore_db: PathBuf,
    pub scope: InitScope,
    pub host_key_source: HostKeySource,
    pub dry_run: bool,
    pub keyscan_cmd: Option<String>,
}

/// Options for `lore-hook uninstall`.
#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub layout: Layout,
    pub host: Option<String>,
    pub port: u16,
    pub identity: Option<PathBuf>,
    pub keys_dir: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
    pub label: Option<String>,
    pub remove_key: bool,
    pub remove_known_hosts: bool,
    pub force: bool,
    pub dry_run: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitFailStep {
    AfterKeygen,
}

#[derive(Debug)]
enum KeyPlan {
    SkipScope,
    Generate {
        comment: String,
    },
    AlreadyExists {
        pubkey_line: String,
        chmod_private: Option<u32>,
        chmod_public: Option<u32>,
    },
}

#[derive(Debug)]
enum KnownHostsPlan {
    Skip,
    UserOnlyCheck {
        note: String,
    },
    Update {
        host_pattern: String,
        existing_content: Option<String>,
        add_plan: KnownHostsAddPlan,
        existing_mode: Option<u32>,
        need_ssh_dir: bool,
        ssh_dir_mode_change: Option<u32>,
    },
}

fn format_lored_add_hook_cmd(
    pubkey_line: &str,
    lore_db: &str,
    label: &str,
    repo: Option<&str>,
    port: u16,
) -> String {
    let mut cmd = format!(
        "printf '%s\\n' '{pubkey_line}' | lored key add-hook --db {lore_db} --label {label} --pubkey-stdin"
    );
    if let Some(r) = repo {
        let _ = write!(cmd, " --repo {r}");
    }
    if port != 22 {
        let _ = write!(
            cmd,
            "\n# Note: non-default SSH port {port} configured; ensure git-vps SSH config sets `Port {port}` (or use --per-user-ssh-config in shared-home)."
        );
    }
    cmd
}

fn format_apply_err(msg: &str, rollback_errors: &[String]) -> String {
    if rollback_errors.is_empty() {
        format!("{msg} (all earlier changes in this invocation were rolled back)")
    } else {
        format!("{msg} (rollback errors: {})", rollback_errors.join("; "))
    }
}

fn generate_ed25519_keypair(
    key_dir: &Path,
    identity: &Path,
    pub_path: &Path,
    comment: &str,
) -> Result<String, String> {
    let tmp_key = unique_temp_path(key_dir, "keygen");
    let tmp_pub = pubkey_path_for(&tmp_key);

    let output = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(&tmp_key)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("failed to run ssh-keygen: {err}"))?;

    if !output.status.success() {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return if detail.is_empty() {
            Err(format!("ssh-keygen failed (exit {})", output.status))
        } else {
            Err(format!("ssh-keygen failed: {detail}"))
        };
    }

    let pub_raw = fs::read_to_string(&tmp_pub).map_err(|err| {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        format!("failed to read generated public key: {err}")
    })?;
    let parsed = parse_ssh_pubkey_line(&pub_raw).map_err(|err| {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        format!("generated public key failed validation: {err}")
    })?;

    if let Err(err) = set_mode(&tmp_key, PRIVATE_KEY_MODE) {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        return Err(format!("failed to set mode 0600 on private key: {err}"));
    }
    if let Err(err) = set_mode(&tmp_pub, PUBLIC_KEY_MODE) {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        return Err(format!("failed to set mode 0644 on public key: {err}"));
    }

    if let Err(err) = fs::rename(&tmp_key, identity) {
        let _ = fs::remove_file(&tmp_key);
        let _ = fs::remove_file(&tmp_pub);
        return Err(format!(
            "failed to move generated private key to '{}': {err}",
            identity.display()
        ));
    }
    if let Err(err) = fs::rename(&tmp_pub, pub_path) {
        let _ = fs::remove_file(identity);
        let _ = fs::remove_file(&tmp_pub);
        return Err(format!(
            "failed to move generated public key to '{}': {err}",
            pub_path.display()
        ));
    }

    Ok(parsed.to_openssh_line())
}

fn read_existing_file(path: &Path, label: &str) -> Result<Option<(String, u32)>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "{label} path '{}' exists and is not a regular file",
                    path.display()
                ));
            }
            let content = fs::read_to_string(path)
                .map_err(|err| format!("failed to read {label} '{}': {err}", path.display()))?;
            let mode = get_mode(path).map_err(|err| {
                format!(
                    "failed to inspect permissions on {label} '{}': {err}",
                    path.display()
                )
            })?;
            Ok(Some((content, mode)))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!(
            "failed to inspect {label} '{}': {err}",
            path.display()
        )),
    }
}

fn acquire_host_keys(
    source: &HostKeySource,
    hostname: &str,
    port: u16,
    host_pattern: &str,
    keyscan_cmd: Option<&str>,
) -> Result<Vec<HostKeyEntry>, String> {
    match source {
        HostKeySource::Keyscan => run_keyscan(hostname, port, keyscan_cmd),
        HostKeySource::Inline(line) => parse_host_key_lines(line, host_pattern),
        HostKeySource::File(path) => {
            let content = fs::read_to_string(path).map_err(|err| {
                format!("failed to read --host-key-file '{}': {err}", path.display())
            })?;
            parse_host_key_lines(&content, host_pattern)
        }
        HostKeySource::Skip => Ok(Vec::new()),
    }
}

/// Executes `lore-hook init` across all documented `git-vps` layouts.
pub fn run_init(opts: &InitOptions) -> Result<String, String> {
    run_init_internal(opts, None)
}

fn run_init_internal(
    opts: &InitOptions,
    fail_on_step: Option<InitFailStep>,
) -> Result<String, String> {
    if opts.scope != InitScope::All && opts.layout != Layout::SharedHome {
        return Err(
            "--shared-only and --user-only are only supported with --layout shared-home"
                .to_string(),
        );
    }

    let port = validate_port(opts.port)?;
    let lore_db = validate_embedded_abs_path(&opts.lore_db, "--lore-db")?;
    let repo = opts
        .repo
        .as_deref()
        .map(validate_hook_repo_name)
        .transpose()?;

    let host_info = match opts.host.as_deref() {
        Some(raw) => {
            let validated = validate_ssh_target(raw)?;
            let (_user, hostname) = split_ssh_user_and_host(&validated)?;
            let pattern = format_known_hosts_pattern(&hostname, port);
            Some((validated, hostname, pattern))
        }
        None => {
            if opts.scope != InitScope::UserOnly
                && !matches!(opts.host_key_source, HostKeySource::Skip)
            {
                return Err(
                    "missing --host <TARGET> (pass --host or --skip-known-hosts / --user-only)"
                        .to_string(),
                );
            }
            None
        }
    };

    let paths = resolve_layout_paths(
        opts.layout,
        opts.identity.as_deref(),
        opts.keys_dir.as_deref(),
        opts.known_hosts.as_deref(),
    )?;

    let label = match opts.label.as_deref() {
        Some(raw) => validate_label(raw)?,
        None => match opts.layout {
            Layout::System | Layout::User => "git-vps".to_string(),
            Layout::SharedHome | Layout::SeparateHome => {
                format!("git-vps-{}", sanitize_label_component(&paths.username))
            }
        },
    };

    let pub_path = pubkey_path_for(&paths.identity);
    let ssh_dir = normalized_parent(&paths.known_hosts);

    // Phase 1: read-only pre-flight.
    let key_dir_existed = paths.key_dir.exists();
    if key_dir_existed && !paths.key_dir.is_dir() {
        return Err(format!(
            "keys directory '{}' exists and is not a directory",
            paths.key_dir.display()
        ));
    }
    let key_dir_old_mode = if key_dir_existed {
        Some(get_mode(&paths.key_dir).map_err(|err| {
            format!(
                "failed to inspect permissions on '{}': {err}",
                paths.key_dir.display()
            )
        })?)
    } else {
        None
    };

    if opts.scope == InitScope::UserOnly && !key_dir_existed {
        return Err(format!(
            "shared keys directory '{}' does not exist yet; run `lore-hook init --layout shared-home --shared-only --host <TARGET>` first",
            paths.key_dir.display()
        ));
    }

    let key_plan = if opts.scope == InitScope::SharedOnly {
        KeyPlan::SkipScope
    } else {
        let priv_exists = paths.identity.exists();
        let pub_exists = pub_path.exists();
        match (priv_exists, pub_exists) {
            (true, true) => {
                let pub_raw = fs::read_to_string(&pub_path).map_err(|err| {
                    format!(
                        "failed to read existing public key '{}': {err}",
                        pub_path.display()
                    )
                })?;
                let parsed = parse_ssh_pubkey_line(&pub_raw).map_err(|err| {
                    format!(
                        "existing public key '{}' is invalid: {err}",
                        pub_path.display()
                    )
                })?;
                let priv_mode = get_mode(&paths.identity).map_err(|err| {
                    format!(
                        "failed to inspect mode on '{}': {err}",
                        paths.identity.display()
                    )
                })?;
                let pub_mode = get_mode(&pub_path).map_err(|err| {
                    format!("failed to inspect mode on '{}': {err}", pub_path.display())
                })?;
                KeyPlan::AlreadyExists {
                    pubkey_line: parsed.to_openssh_line(),
                    chmod_private: ((priv_mode & 0o7777) != PRIVATE_KEY_MODE).then_some(priv_mode),
                    chmod_public: ((pub_mode & 0o7777) != PUBLIC_KEY_MODE).then_some(pub_mode),
                }
            }
            (true, false) => {
                return Err(format!(
                    "private key '{}' exists without matching public key '{}'; refusing to overwrite",
                    paths.identity.display(),
                    pub_path.display()
                ));
            }
            (false, true) => {
                return Err(format!(
                    "public key '{}' exists without matching private key '{}'; refusing to overwrite",
                    pub_path.display(),
                    paths.identity.display()
                ));
            }
            (false, false) => KeyPlan::Generate {
                comment: format!(
                    "{HOOK_KEY_MARKER_PREFIX} layout={} user={}",
                    opts.layout.as_str(),
                    paths.username
                ),
            },
        }
    };

    let known_hosts_plan = if opts.scope == InitScope::UserOnly {
        let note = match read_existing_file(&paths.known_hosts, "known_hosts") {
            Ok(Some((content, _mode))) => {
                if let Some((_, _, ref pattern)) = host_info {
                    match inspect_known_hosts_for_host(&content, pattern) {
                        KnownHostsHostStatus::FoundManaged
                        | KnownHostsHostStatus::FoundUnmanaged => {
                            format!(
                                "verified '{}' contains host key for '{pattern}'",
                                paths.known_hosts.display()
                            )
                        }
                        KnownHostsHostStatus::HashedOnly => {
                            format!(
                                "warning: '{}' contains only hashed entries; verify '{pattern}' with `ssh-keygen -F {pattern}`",
                                paths.known_hosts.display()
                            )
                        }
                        KnownHostsHostStatus::Missing => {
                            format!(
                                "warning: '{}' does not contain host key for '{pattern}' yet; have the shared $HOME owner run `lore-hook init --layout shared-home --shared-only --host ...`",
                                paths.known_hosts.display()
                            )
                        }
                    }
                } else {
                    format!(
                        "verified shared '{}' is readable",
                        paths.known_hosts.display()
                    )
                }
            }
            Ok(None) => format!(
                "warning: shared '{}' does not exist yet; have the shared $HOME owner run `lore-hook init --layout shared-home --shared-only --host ...`",
                paths.known_hosts.display()
            ),
            Err(err) => format!("warning: {err}"),
        };
        KnownHostsPlan::UserOnlyCheck { note }
    } else if matches!(opts.host_key_source, HostKeySource::Skip) {
        KnownHostsPlan::Skip
    } else {
        let (_target, hostname, host_pattern) =
            host_info.as_ref().expect("host_info validated above");
        let ssh_dir_existed = ssh_dir.exists();
        if ssh_dir_existed && !ssh_dir.is_dir() {
            return Err(format!(
                "SSH directory '{}' exists and is not a directory",
                ssh_dir.display()
            ));
        }
        let ssh_dir_old_mode = if ssh_dir_existed {
            Some(get_mode(ssh_dir).map_err(|err| {
                format!(
                    "failed to inspect permissions on '{}': {err}",
                    ssh_dir.display()
                )
            })?)
        } else {
            None
        };
        let ssh_dir_mode_change = ssh_dir_old_mode.filter(|m| (m & 0o7777) != paths.ssh_dir_mode);

        let existing = read_existing_file(&paths.known_hosts, "known_hosts")?;
        let existing_content = existing.as_ref().map(|(c, _)| c.clone());
        let existing_mode = existing.as_ref().map(|(_, m)| *m);

        let entries = acquire_host_keys(
            &opts.host_key_source,
            hostname,
            port,
            host_pattern,
            opts.keyscan_cmd.as_deref(),
        )?;
        let add_plan = plan_known_hosts_add(existing_content.as_deref(), &entries)?;

        KnownHostsPlan::Update {
            host_pattern: host_pattern.clone(),
            existing_content,
            add_plan,
            existing_mode,
            need_ssh_dir: !ssh_dir_existed,
            ssh_dir_mode_change,
        }
    };

    // Only manage key_dir permissions in All / SharedOnly scopes when mode differs.
    let need_key_dir_create = opts.scope != InitScope::UserOnly && !key_dir_existed;
    let key_dir_chmod = if opts.scope != InitScope::UserOnly {
        key_dir_old_mode.filter(|m| (m & 0o7777) != paths.key_dir_mode)
    } else {
        None
    };

    // Phase 2: --dry-run preview.
    if opts.dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        let _ = writeln!(out, "Layout: {}", opts.layout.as_str());

        if need_key_dir_create {
            let _ = writeln!(
                out,
                "Would create keys directory: {} (mode 0{:04o})",
                paths.key_dir.display(),
                paths.key_dir_mode
            );
        } else if let Some(old) = key_dir_chmod {
            let _ = writeln!(
                out,
                "Would chmod keys directory: {} (0{:04o} -> 0{:04o})",
                paths.key_dir.display(),
                old & 0o7777,
                paths.key_dir_mode
            );
        } else if opts.scope != InitScope::UserOnly {
            let _ = writeln!(
                out,
                "Would skip keys directory: {} (already mode 0{:04o})",
                paths.key_dir.display(),
                paths.key_dir_mode
            );
        }

        match &key_plan {
            KeyPlan::SkipScope => {
                let _ = writeln!(out, "Would skip key generation (--shared-only).");
            }
            KeyPlan::Generate { comment } => {
                let _ = writeln!(
                    out,
                    "Would generate Ed25519 keypair: {} (0600) and {} (0644)",
                    paths.identity.display(),
                    pub_path.display()
                );
                let _ = writeln!(out, "  comment: {comment}");
            }
            KeyPlan::AlreadyExists {
                chmod_private,
                chmod_public,
                ..
            } => {
                let _ = writeln!(
                    out,
                    "Would skip key generation: {} already exists",
                    paths.identity.display()
                );
                if let Some(old) = chmod_private {
                    let _ = writeln!(
                        out,
                        "Would chmod private key: {} (0{:03o} -> 0600)",
                        paths.identity.display(),
                        old & 0o7777
                    );
                }
                if let Some(old) = chmod_public {
                    let _ = writeln!(
                        out,
                        "Would chmod public key: {} (0{:03o} -> 0644)",
                        pub_path.display(),
                        old & 0o7777
                    );
                }
            }
        }

        match &known_hosts_plan {
            KnownHostsPlan::Skip => {
                let _ = writeln!(out, "Would skip known_hosts (--skip-known-hosts).");
            }
            KnownHostsPlan::UserOnlyCheck { note } => {
                let _ = writeln!(out, "known_hosts: {note}");
            }
            KnownHostsPlan::Update {
                existing_content,
                add_plan,
                existing_mode,
                need_ssh_dir,
                ssh_dir_mode_change,
                ..
            } => {
                if *need_ssh_dir {
                    let _ = writeln!(
                        out,
                        "Would create SSH directory: {} (mode 0{:04o})",
                        ssh_dir.display(),
                        paths.ssh_dir_mode
                    );
                } else if let Some(old) = ssh_dir_mode_change {
                    let _ = writeln!(
                        out,
                        "Would chmod SSH directory: {} (0{:04o} -> 0{:04o})",
                        ssh_dir.display(),
                        old & 0o7777,
                        paths.ssh_dir_mode
                    );
                }
                if let Some(ref updated) = add_plan.new_content {
                    let verb = if existing_content.is_some() {
                        "Would update known_hosts"
                    } else {
                        "Would create known_hosts"
                    };
                    let _ = writeln!(
                        out,
                        "{verb}: {} (mode 0{:03o})",
                        paths.known_hosts.display(),
                        KNOWN_HOSTS_MODE
                    );
                    out.push_str(&render_line_diff(
                        &paths.known_hosts,
                        existing_content.as_deref(),
                        Some(updated.as_str()),
                    ));
                } else {
                    for skipped in &add_plan.skipped_existing {
                        let _ = writeln!(
                            out,
                            "Would skip known_hosts entry (already present): {skipped}"
                        );
                    }
                    if let Some(old) = existing_mode
                        && (old & 0o7777) != KNOWN_HOSTS_MODE
                    {
                        let _ = writeln!(
                            out,
                            "Would chmod known_hosts: {} (0{:03o} -> 0{:03o})",
                            paths.known_hosts.display(),
                            old & 0o7777,
                            KNOWN_HOSTS_MODE
                        );
                    }
                }
            }
        }

        match &key_plan {
            KeyPlan::AlreadyExists { pubkey_line, .. } => {
                let _ = writeln!(out, "\nNext step on lore-vps:");
                let _ = writeln!(
                    out,
                    "  {}",
                    format_lored_add_hook_cmd(pubkey_line, &lore_db, &label, repo.as_deref(), port)
                );
            }
            KeyPlan::Generate { .. } => {
                let _ = writeln!(out, "\nNext step on lore-vps (after apply):");
                let _ = writeln!(
                    out,
                    "  {}",
                    format_lored_add_hook_cmd(
                        "<generated-public-key>",
                        &lore_db,
                        &label,
                        repo.as_deref(),
                        port
                    )
                );
            }
            KeyPlan::SkipScope => {}
        }

        return Ok(out);
    }

    // Phase 3: transactional apply with LIFO rollback.
    let mut guard = RollbackGuard::new();
    let mut receipt = String::new();
    let _ = writeln!(
        receipt,
        "lore-hook init receipt (layout: {}):",
        opts.layout.as_str()
    );

    if opts.scope != InitScope::UserOnly {
        match guard.ensure_dir(&paths.key_dir, Some(paths.key_dir_mode)) {
            Ok(outcome) if outcome.created => {
                let _ = writeln!(
                    receipt,
                    "  created dir:  {} (mode 0{:04o})",
                    paths.key_dir.display(),
                    paths.key_dir_mode
                );
            }
            Ok(outcome) => {
                if let (Some(old), Some(new)) = (outcome.old_mode, outcome.new_mode) {
                    let _ = writeln!(
                        receipt,
                        "  chmod dir:    {} (0{:04o} -> 0{:04o})",
                        paths.key_dir.display(),
                        old & 0o7777,
                        new & 0o7777
                    );
                } else {
                    let _ = writeln!(
                        receipt,
                        "  skipped dir:  {} (already mode 0{:04o})",
                        paths.key_dir.display(),
                        paths.key_dir_mode
                    );
                }
            }
            Err(err) => {
                let rb = guard.rollback();
                return Err(format_apply_err(
                    &format!(
                        "failed to prepare keys directory '{}': {err}",
                        paths.key_dir.display()
                    ),
                    &rb,
                ));
            }
        }
    }

    let generated_or_existing_pubkey = match &key_plan {
        KeyPlan::SkipScope => {
            let _ = writeln!(receipt, "  skipped key:  --shared-only");
            None
        }
        KeyPlan::Generate { comment } => {
            let pubkey_line =
                match generate_ed25519_keypair(&paths.key_dir, &paths.identity, &pub_path, comment)
                {
                    Ok(line) => line,
                    Err(err) => {
                        let rb = guard.rollback();
                        return Err(format_apply_err(&err, &rb));
                    }
                };
            guard.record_created_file(paths.identity.clone());
            guard.record_created_file(pub_path.clone());
            let _ = writeln!(
                receipt,
                "  created key:  {} (mode 0600)",
                paths.identity.display()
            );
            let _ = writeln!(
                receipt,
                "  created pub:  {} (mode 0644)",
                pub_path.display()
            );
            Some(pubkey_line)
        }
        KeyPlan::AlreadyExists {
            pubkey_line,
            chmod_private,
            chmod_public,
        } => {
            let _ = writeln!(
                receipt,
                "  skipped key:  {} (already exists)",
                paths.identity.display()
            );
            if let Some(old) = chmod_private {
                if let Err(err) = guard.set_file_mode(&paths.identity, PRIVATE_KEY_MODE) {
                    let rb = guard.rollback();
                    return Err(format_apply_err(
                        &format!(
                            "failed to chmod private key '{}': {err}",
                            paths.identity.display()
                        ),
                        &rb,
                    ));
                }
                let _ = writeln!(
                    receipt,
                    "  chmod key:    {} (0{:03o} -> 0600)",
                    paths.identity.display(),
                    old & 0o7777
                );
            }
            if let Some(old) = chmod_public {
                if let Err(err) = guard.set_file_mode(&pub_path, PUBLIC_KEY_MODE) {
                    let rb = guard.rollback();
                    return Err(format_apply_err(
                        &format!("failed to chmod public key '{}': {err}", pub_path.display()),
                        &rb,
                    ));
                }
                let _ = writeln!(
                    receipt,
                    "  chmod pub:    {} (0{:03o} -> 0644)",
                    pub_path.display(),
                    old & 0o7777
                );
            }
            Some(pubkey_line.clone())
        }
    };

    if fail_on_step == Some(InitFailStep::AfterKeygen) {
        let rb = guard.rollback();
        return Err(format_apply_err("injected failure after keygen", &rb));
    }

    match &known_hosts_plan {
        KnownHostsPlan::Skip => {
            let _ = writeln!(receipt, "  skipped known_hosts: --skip-known-hosts");
        }
        KnownHostsPlan::UserOnlyCheck { note } => {
            let _ = writeln!(receipt, "  known_hosts:  {note}");
        }
        KnownHostsPlan::Update {
            host_pattern,
            existing_content,
            add_plan,
            existing_mode,
            ..
        } => {
            // In shared-home, avoid touching ssh_dir/known_hosts when the host key is already pinned
            // and readable (prevents EPERM when teammate #2 runs init without --user-only).
            let already_pinned = add_plan.new_content.is_none();
            let can_skip_shared_ssh_dir = already_pinned
                && opts.layout == Layout::SharedHome
                && ssh_dir.exists()
                && existing_mode.is_some_and(|m| (m & 0o044) != 0);

            if !can_skip_shared_ssh_dir {
                match guard.ensure_dir(ssh_dir, Some(paths.ssh_dir_mode)) {
                    Ok(outcome) if outcome.created => {
                        let _ = writeln!(
                            receipt,
                            "  created dir:  {} (mode 0{:04o})",
                            ssh_dir.display(),
                            paths.ssh_dir_mode
                        );
                    }
                    Ok(outcome) => {
                        if let (Some(old), Some(new)) = (outcome.old_mode, outcome.new_mode) {
                            let _ = writeln!(
                                receipt,
                                "  chmod dir:    {} (0{:04o} -> 0{:04o})",
                                ssh_dir.display(),
                                old & 0o7777,
                                new & 0o7777
                            );
                        }
                    }
                    Err(err) => {
                        let rb = guard.rollback();
                        let hint = if opts.layout == Layout::SharedHome
                            && err.kind() == io::ErrorKind::PermissionDenied
                        {
                            " (have the shared $HOME owner run `lore-hook init --layout shared-home --shared-only --host ...`)"
                        } else {
                            ""
                        };
                        return Err(format_apply_err(
                            &format!(
                                "failed to prepare SSH directory '{}': {err}{hint}",
                                ssh_dir.display()
                            ),
                            &rb,
                        ));
                    }
                }
            }

            if let Some(ref updated) = add_plan.new_content {
                if let Err(err) = guard.write_file_atomic(
                    &paths.known_hosts,
                    updated.as_bytes(),
                    KNOWN_HOSTS_MODE,
                ) {
                    let rb = guard.rollback();
                    let hint = if opts.layout == Layout::SharedHome
                        && err.kind() == io::ErrorKind::PermissionDenied
                    {
                        " (have the shared $HOME owner run `lore-hook init --layout shared-home --shared-only --host ...`)"
                    } else {
                        ""
                    };
                    return Err(format_apply_err(
                        &format!(
                            "failed to update known_hosts '{}': {err}{hint}",
                            paths.known_hosts.display()
                        ),
                        &rb,
                    ));
                }
                let verb = if existing_content.is_some() {
                    "updated"
                } else {
                    "created"
                };
                let _ = writeln!(
                    receipt,
                    "  {verb} known_hosts: {} (mode 0{:03o}, host '{host_pattern}')",
                    paths.known_hosts.display(),
                    KNOWN_HOSTS_MODE
                );
                for line in &add_plan.added_lines {
                    let _ = writeln!(receipt, "    + {line}");
                }
            } else {
                for skipped in &add_plan.skipped_existing {
                    let _ = writeln!(
                        receipt,
                        "  skipped known_hosts: already present ({skipped})"
                    );
                }
                if !can_skip_shared_ssh_dir
                    && let Some(old) = existing_mode
                    && (old & 0o7777) != KNOWN_HOSTS_MODE
                {
                    if let Err(err) = guard.set_file_mode(&paths.known_hosts, KNOWN_HOSTS_MODE) {
                        let rb = guard.rollback();
                        return Err(format_apply_err(
                            &format!(
                                "failed to chmod known_hosts '{}': {err}",
                                paths.known_hosts.display()
                            ),
                            &rb,
                        ));
                    }
                    let _ = writeln!(
                        receipt,
                        "  chmod known_hosts: {} (0{:03o} -> 0{:03o})",
                        paths.known_hosts.display(),
                        old & 0o7777,
                        KNOWN_HOSTS_MODE
                    );
                }
            }
        }
    }

    guard.commit();

    if let Some(pubkey_line) = generated_or_existing_pubkey {
        let _ = writeln!(receipt, "\nPublic key:\n  {pubkey_line}");
        let _ = writeln!(receipt, "\nRun on lore-vps to register this hook key:");
        let _ = writeln!(
            receipt,
            "  {}",
            format_lored_add_hook_cmd(&pubkey_line, &lore_db, &label, repo.as_deref(), port)
        );
    }

    Ok(receipt)
}

fn has_managed_key_marker(pub_path: &Path) -> Result<bool, String> {
    if !pub_path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(pub_path)
        .map_err(|err| format!("failed to read public key '{}': {err}", pub_path.display()))?;
    let parsed = parse_ssh_pubkey_line(&content)
        .map_err(|err| format!("invalid public key '{}': {err}", pub_path.display()))?;
    Ok(parsed
        .comment
        .as_deref()
        .is_some_and(|c| c.contains(HOOK_KEY_MARKER_PREFIX)))
}

/// Surgically removes Lore-managed hook keypair and/or Lore-managed `known_hosts` entries.
pub fn run_uninstall(opts: &UninstallOptions) -> Result<String, String> {
    let port = validate_port(opts.port)?;
    let label = opts.label.as_deref().map(validate_label).transpose()?;

    let host_pattern = if opts.remove_known_hosts {
        let raw_host = opts.host.as_deref().ok_or_else(|| {
            "missing --host <TARGET> (pass --host or --keep-known-hosts / --user-only)".to_string()
        })?;
        let validated = validate_ssh_target(raw_host)?;
        let (_user, hostname) = split_ssh_user_and_host(&validated)?;
        Some(format_known_hosts_pattern(&hostname, port))
    } else {
        None
    };

    let paths = resolve_layout_paths(
        opts.layout,
        opts.identity.as_deref(),
        opts.keys_dir.as_deref(),
        opts.known_hosts.as_deref(),
    )?;
    let pub_path = pubkey_path_for(&paths.identity);

    // Phase 1: pre-flight checks.
    let mut keys_to_remove: Vec<PathBuf> = Vec::new();
    let mut forced_unmanaged_key = false;
    if opts.remove_key {
        let priv_exists = paths.identity.exists();
        let pub_exists = pub_path.exists();
        if priv_exists || pub_exists {
            let is_managed = has_managed_key_marker(&pub_path).unwrap_or(false);
            if !is_managed && !opts.force {
                return Err(format!(
                    "keypair at '{}' does not contain the Lore managed marker ('{HOOK_KEY_MARKER_PREFIX}') in '{}'; refusing to delete an unmanaged key without --force",
                    paths.identity.display(),
                    pub_path.display()
                ));
            }
            if !is_managed {
                forced_unmanaged_key = true;
            }
            if priv_exists {
                keys_to_remove.push(paths.identity.clone());
            }
            if pub_exists {
                keys_to_remove.push(pub_path.clone());
            }
        }
    }

    let kh_plan = if let Some(ref pattern) = host_pattern {
        match read_existing_file(&paths.known_hosts, "known_hosts")? {
            Some((content, mode)) => {
                let rm = plan_known_hosts_remove(&content, pattern);
                Some((pattern.clone(), content, mode, rm))
            }
            None => None,
        }
    } else {
        None
    };

    if opts.dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        if opts.remove_key {
            if keys_to_remove.is_empty() {
                let _ = writeln!(
                    out,
                    "Would skip keypair removal (not found): {}",
                    paths.identity.display()
                );
            } else {
                let tag = if forced_unmanaged_key {
                    "FORCE-remove (unmanaged)"
                } else {
                    "remove"
                };
                for path in &keys_to_remove {
                    let _ = writeln!(out, "Would {tag}: {}", path.display());
                }
            }
        } else {
            let _ = writeln!(out, "Would keep keypair (--keep-key).");
        }

        match &kh_plan {
            Some((pattern, before, mode, rm)) => {
                if let Some(ref after) = rm.new_content {
                    let _ = writeln!(
                        out,
                        "Would surgically remove {} Lore-managed known_hosts line(s) for '{pattern}' from {} (preserving mode 0{:03o}):",
                        rm.removed_lines.len(),
                        paths.known_hosts.display(),
                        mode & 0o7777
                    );
                    out.push_str(&render_line_diff(
                        &paths.known_hosts,
                        Some(before),
                        Some(after),
                    ));
                } else {
                    let _ = writeln!(
                        out,
                        "Would skip known_hosts: no Lore-managed entries found for '{pattern}' in {}",
                        paths.known_hosts.display()
                    );
                }
            }
            None if opts.remove_known_hosts => {
                let _ = writeln!(
                    out,
                    "Would skip known_hosts (file does not exist): {}",
                    paths.known_hosts.display()
                );
            }
            None => {
                let _ = writeln!(out, "Would keep known_hosts.");
            }
        }
        return Ok(out);
    }

    let mut guard = RollbackGuard::new();
    let mut receipt = String::new();
    let _ = writeln!(receipt, "lore-hook uninstall receipt:");

    if opts.remove_key {
        if keys_to_remove.is_empty() {
            let _ = writeln!(
                receipt,
                "  skipped keypair (not found): {}",
                paths.identity.display()
            );
        } else {
            for path in &keys_to_remove {
                if let Err(err) = guard.remove_file(path) {
                    let rb = guard.rollback();
                    return Err(format_apply_err(
                        &format!("failed to remove '{}': {err}", path.display()),
                        &rb,
                    ));
                }
                let verb = if forced_unmanaged_key {
                    "force-removed"
                } else {
                    "removed"
                };
                let _ = writeln!(receipt, "  {verb}: {}", path.display());
            }
        }
    } else {
        let _ = writeln!(receipt, "  kept keypair: --keep-key");
    }

    if let Some((pattern, _before, mode, rm)) = &kh_plan {
        if let Some(ref after) = rm.new_content {
            if let Err(err) = guard.write_file_atomic(&paths.known_hosts, after.as_bytes(), *mode) {
                let rb = guard.rollback();
                return Err(format_apply_err(
                    &format!(
                        "failed to update known_hosts '{}': {err}",
                        paths.known_hosts.display()
                    ),
                    &rb,
                ));
            }
            let _ = writeln!(
                receipt,
                "  removed {} Lore-managed known_hosts line(s) for '{pattern}' from {} (preserved mode 0{:03o})",
                rm.removed_lines.len(),
                paths.known_hosts.display(),
                mode & 0o7777
            );
            for line in &rm.removed_lines {
                let _ = writeln!(receipt, "    - {line}");
            }
        } else {
            let _ = writeln!(
                receipt,
                "  skipped known_hosts: no Lore-managed entries for '{pattern}' in {}",
                paths.known_hosts.display()
            );
        }
    } else if opts.remove_known_hosts {
        let _ = writeln!(
            receipt,
            "  skipped known_hosts (not found): {}",
            paths.known_hosts.display()
        );
    } else {
        let _ = writeln!(receipt, "  kept known_hosts");
    }

    guard.commit();

    if opts.remove_key && !keys_to_remove.is_empty() {
        let _ = writeln!(
            receipt,
            "\nRemember to remove the corresponding key on lore-vps:"
        );
        if let Some(lbl) = label {
            let _ = writeln!(receipt, "  lored key remove --hook {lbl}");
        } else {
            let _ = writeln!(receipt, "  lored key remove --hook <label>");
        }
    }

    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn pubkey_path_preserves_dots_in_filename() {
        assert_eq!(
            pubkey_path_for(Path::new("/srv/shared/keys/alice.ed25519")),
            PathBuf::from("/srv/shared/keys/alice.ed25519.pub")
        );
        assert_eq!(
            pubkey_path_for(Path::new("/etc/lore-hook/id_ed25519")),
            PathBuf::from("/etc/lore-hook/id_ed25519.pub")
        );
    }

    #[test]
    fn init_rolls_back_generated_keypair_and_created_dir_on_mid_apply_failure() {
        let tmp = TempDir::new().unwrap();
        let key_dir = tmp.path().join("keys");
        let identity = key_dir.join("alice.ed25519");
        let kh = tmp.path().join(".ssh").join("known_hosts");

        let opts = InitOptions {
            layout: Layout::SharedHome,
            host: Some("lore@lore-vps.example.com".to_string()),
            port: 22,
            identity: Some(identity.clone()),
            keys_dir: Some(key_dir.clone()),
            known_hosts: Some(kh.clone()),
            label: Some("git-vps-alice".to_string()),
            repo: None,
            lore_db: PathBuf::from(DEFAULT_LORE_DB),
            scope: InitScope::All,
            host_key_source: HostKeySource::Skip,
            dry_run: false,
            keyscan_cmd: None,
        };

        let err = run_init_internal(&opts, Some(InitFailStep::AfterKeygen)).unwrap_err();
        assert!(err.contains("rolled back"), "err={err}");
        assert!(!identity.exists());
        assert!(!pubkey_path_for(&identity).exists());
        assert!(!key_dir.exists());
        assert!(!kh.exists());
    }

    #[test]
    fn uninstall_refuses_unmanaged_key_unless_forced() {
        let tmp = TempDir::new().unwrap();
        let id = tmp.path().join("personal_ed25519");
        let pub_p = pubkey_path_for(&id);
        fs::write(&id, "fake-priv\n").unwrap();
        fs::write(
            &pub_p,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl me@laptop\n",
        )
        .unwrap();

        let err = run_uninstall(&UninstallOptions {
            layout: Layout::User,
            host: None,
            port: 22,
            identity: Some(id.clone()),
            keys_dir: None,
            known_hosts: None,
            label: None,
            remove_key: true,
            remove_known_hosts: false,
            force: false,
            dry_run: false,
        })
        .unwrap_err();
        assert!(err.contains("--force"), "err={err}");
        assert!(id.exists());
        assert!(pub_p.exists());

        run_uninstall(&UninstallOptions {
            layout: Layout::User,
            host: None,
            port: 22,
            identity: Some(id.clone()),
            keys_dir: None,
            known_hosts: None,
            label: Some("git-vps".to_string()),
            remove_key: true,
            remove_known_hosts: false,
            force: true,
            dry_run: false,
        })
        .unwrap();
        assert!(!id.exists());
        assert!(!pub_p.exists());
    }
}
