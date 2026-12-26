//! OpenSSH `authorized_keys` forced-command management (`lored key ...`).
//!
//! Uses self-documenting markers in the key comment field, enforces safe Unix
//! permissions (`0700` on `.ssh`, `0600` on `authorized_keys`), updates files
//! atomically with zero `.bak` files, and supports surgical rollback.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::setup::fs_tx::{RollbackGuard, get_mode, normalized_parent};
use crate::setup::render_line_diff;
use crate::setup::validate::{
    ParsedPublicKey, parse_public_key, resolve_lored_bin, tokenize_authorized_keys_line,
    validate_embedded_path, validate_hook_repo_name, validate_label, validate_username,
};

/// Current marker prefix written into Lore-managed `authorized_keys` comment fields.
pub const MANAGED_PREFIX: &str = "lore:managed:v1";

/// Explicit OpenSSH restriction options for older OpenSSH versions without `restrict`.
pub const LEGACY_SSH_OPTIONS: &str =
    "no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty";

/// Default OpenSSH restriction option (OpenSSH >= 7.2).
pub const MODERN_SSH_OPTIONS: &str = "restrict";

const SSH_DIR_MODE: u32 = 0o700;
const AUTHORIZED_KEYS_MODE: u32 = 0o600;

/// Style of OpenSSH forced-command restriction options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshOptionsMode {
    Modern,
    Legacy,
}

impl SshOptionsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modern => MODERN_SSH_OPTIONS,
            Self::Legacy => LEGACY_SSH_OPTIONS,
        }
    }
}

/// Parsed metadata from a Lore-managed `authorized_keys` marker comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedKeyMeta {
    Dev { user: String, label: Option<String> },
    Hook { label: String, repo: Option<String> },
}

/// Formats a Lore-managed marker comment string.
pub fn format_marker(meta: &ManagedKeyMeta) -> String {
    match meta {
        ManagedKeyMeta::Dev { user, label: None } => {
            format!("{MANAGED_PREFIX} role=dev user={user}")
        }
        ManagedKeyMeta::Dev {
            user,
            label: Some(label),
        } => format!("{MANAGED_PREFIX} role=dev user={user} label={label}"),
        ManagedKeyMeta::Hook { label, repo: None } => {
            format!("{MANAGED_PREFIX} role=hook label={label}")
        }
        ManagedKeyMeta::Hook {
            label,
            repo: Some(repo),
        } => format!("{MANAGED_PREFIX} role=hook label={label} repo={repo}"),
    }
}

/// Parses a Lore-managed marker from an `authorized_keys` comment field.
///
/// Returns `Ok(None)` for unmanaged comments, `Ok(Some(meta))` for valid
/// `lore:managed:v1` markers, and `Err(...)` for malformed or unsupported
/// `lore:managed:*` markers.
pub fn parse_marker(comment: &str) -> Result<Option<ManagedKeyMeta>, String> {
    let tokens: Vec<&str> = comment.split_whitespace().collect();
    let Some(marker_pos) = tokens.iter().position(|t| t.starts_with("lore:managed:")) else {
        return Ok(None);
    };
    let version_tok = tokens[marker_pos];
    if version_tok != MANAGED_PREFIX {
        return Err(format!(
            "unsupported Lore managed marker version '{version_tok}'"
        ));
    }

    let mut role: Option<&str> = None;
    let mut user: Option<&str> = None;
    let mut label: Option<&str> = None;
    let mut repo: Option<&str> = None;

    for tok in &tokens[marker_pos + 1..] {
        let Some((k, v)) = tok.split_once('=') else {
            return Err(format!(
                "malformed Lore managed marker token '{tok}' (expected key=value)"
            ));
        };
        match k {
            "role" => {
                if role.replace(v).is_some() {
                    return Err("duplicate 'role' field in Lore managed marker".to_string());
                }
            }
            "user" => {
                if user.replace(v).is_some() {
                    return Err("duplicate 'user' field in Lore managed marker".to_string());
                }
            }
            "label" => {
                if label.replace(v).is_some() {
                    return Err("duplicate 'label' field in Lore managed marker".to_string());
                }
            }
            "repo" => {
                if repo.replace(v).is_some() {
                    return Err("duplicate 'repo' field in Lore managed marker".to_string());
                }
            }
            other => {
                return Err(format!("unknown field '{other}' in Lore managed marker"));
            }
        }
    }

    match role {
        Some("dev") => {
            if repo.is_some() {
                return Err("unexpected 'repo' field on role=dev marker".to_string());
            }
            let raw_user = user.ok_or("missing 'user' field on role=dev marker")?;
            let valid_user = validate_username(raw_user)?;
            let valid_label = label.map(validate_label).transpose()?;
            Ok(Some(ManagedKeyMeta::Dev {
                user: valid_user,
                label: valid_label,
            }))
        }
        Some("hook") => {
            if user.is_some() {
                return Err("unexpected 'user' field on role=hook marker".to_string());
            }
            let raw_label = label.ok_or("missing 'label' field on role=hook marker")?;
            let valid_label = validate_label(raw_label)?;
            let valid_repo = repo.map(validate_hook_repo_name).transpose()?;
            Ok(Some(ManagedKeyMeta::Hook {
                label: valid_label,
                repo: valid_repo,
            }))
        }
        Some(other) => Err(format!("unknown role '{other}' in Lore managed marker")),
        None => Err("missing 'role' field in Lore managed marker".to_string()),
    }
}

/// Resolves the target `authorized_keys` path (explicit or `$HOME/.ssh/authorized_keys`).
pub fn resolve_authorized_keys_path(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            "HOME environment variable is not set; pass --authorized-keys <PATH> explicitly"
                .to_string()
        })?;
    Ok(PathBuf::from(home).join(".ssh").join("authorized_keys"))
}

/// Reads and validates a single OpenSSH public key from a file or `stdin`.
pub fn read_pubkey_input(
    pubkey_path: Option<&Path>,
    from_stdin: bool,
) -> Result<ParsedPublicKey, String> {
    let raw = if from_stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| format!("failed to read public key from stdin: {err}"))?;
        buf
    } else if let Some(path) = pubkey_path {
        fs::read_to_string(path)
            .map_err(|err| format!("failed to read public key file '{}': {err}", path.display()))?
    } else {
        return Err("provide either --pubkey <PATH> or --pubkey-stdin".to_string());
    };
    parse_public_key(&raw)
}

/// Options for `lored key add-dev`.
#[derive(Debug, Clone)]
pub struct AddDevKeyOptions {
    pub authorized_keys: PathBuf,
    pub db_path: PathBuf,
    pub repos_dir: Option<PathBuf>,
    pub lored_bin: Option<PathBuf>,
    pub user: String,
    pub label: Option<String>,
    pub pubkey: ParsedPublicKey,
    pub ssh_options: SshOptionsMode,
    pub dry_run: bool,
}

/// Options for `lored key add-hook`.
#[derive(Debug, Clone)]
pub struct AddHookKeyOptions {
    pub authorized_keys: PathBuf,
    pub db_path: PathBuf,
    pub lored_bin: Option<PathBuf>,
    pub label: String,
    pub repo: Option<String>,
    pub pubkey: ParsedPublicKey,
    pub ssh_options: SshOptionsMode,
    pub dry_run: bool,
}

/// Selector for `lored key remove`.
#[derive(Debug, Clone)]
pub enum KeyRemoveSelector {
    Dev {
        user: String,
        label: Option<String>,
        all: bool,
    },
    Hook {
        label: String,
    },
    PubKey(ParsedPublicKey),
}

/// Options for `lored key remove`.
#[derive(Debug, Clone)]
pub struct RemoveKeyOptions {
    pub authorized_keys: PathBuf,
    pub selector: KeyRemoveSelector,
    pub dry_run: bool,
}

/// Adds a forced-command developer key entry to `authorized_keys`.
pub fn add_dev_key(opts: &AddDevKeyOptions) -> Result<String, String> {
    let user = validate_username(&opts.user)?;
    let label = opts.label.as_deref().map(validate_label).transpose()?;
    let db = validate_embedded_path(&opts.db_path, "--db")?;
    let repos_dir = opts
        .repos_dir
        .as_deref()
        .map(|p| validate_embedded_path(p, "--repos-dir"))
        .transpose()?;
    let lored_bin = resolve_lored_bin(opts.lored_bin.as_deref())?;

    let mut command = format!("{lored_bin} --db {db} --user {user}");
    if let Some(dir) = repos_dir {
        let _ = write!(command, " --repos-dir {dir}");
    }

    let meta = ManagedKeyMeta::Dev { user, label };
    let new_line = format!(
        "{},command=\"{}\" {} {} {}",
        opts.ssh_options.as_str(),
        command,
        opts.pubkey.key_type,
        opts.pubkey.key_data,
        format_marker(&meta)
    );

    apply_add_key(
        &opts.authorized_keys,
        &opts.pubkey,
        &meta,
        &new_line,
        opts.dry_run,
    )
}

/// Adds a forced-command split-VPS hook deploy key entry (`lored ingest-push`) to `authorized_keys`.
pub fn add_hook_key(opts: &AddHookKeyOptions) -> Result<String, String> {
    let label = validate_label(&opts.label)?;
    let repo = opts
        .repo
        .as_deref()
        .map(validate_hook_repo_name)
        .transpose()?;
    let db = validate_embedded_path(&opts.db_path, "--db")?;
    let lored_bin = resolve_lored_bin(opts.lored_bin.as_deref())?;

    let mut command = format!("{lored_bin} ingest-push --db {db}");
    if let Some(ref r) = repo {
        let _ = write!(command, " --repo {r}");
    }

    let meta = ManagedKeyMeta::Hook { label, repo };
    let new_line = format!(
        "{},command=\"{}\" {} {} {}",
        opts.ssh_options.as_str(),
        command,
        opts.pubkey.key_type,
        opts.pubkey.key_data,
        format_marker(&meta)
    );

    apply_add_key(
        &opts.authorized_keys,
        &opts.pubkey,
        &meta,
        &new_line,
        opts.dry_run,
    )
}

fn identity_conflict_hint(meta: &ManagedKeyMeta, existing: &ManagedKeyMeta) -> Option<String> {
    match (meta, existing) {
        (
            ManagedKeyMeta::Dev {
                user: u1,
                label: l1,
            },
            ManagedKeyMeta::Dev {
                user: u2,
                label: l2,
            },
        ) if u1 == u2 && l1 == l2 => {
            if let Some(lbl) = l1 {
                Some(format!(
                    "a Lore-managed dev key already exists for user '{u1}' with label '{lbl}'; choose a different --label or run `lored key remove --dev {u1} --label {lbl}` first"
                ))
            } else {
                Some(format!(
                    "a Lore-managed dev key already exists for user '{u1}' without a label; pass --label <name> to add another key for '{u1}' or run `lored key remove --dev {u1}` first"
                ))
            }
        }
        (ManagedKeyMeta::Hook { label: l1, .. }, ManagedKeyMeta::Hook { label: l2, .. })
            if l1 == l2 =>
        {
            Some(format!(
                "a Lore-managed hook key with label '{l1}' already exists; choose a different --label or run `lored key remove --hook {l1}` first"
            ))
        }
        _ => None,
    }
}

fn apply_add_key(
    target: &Path,
    pubkey: &ParsedPublicKey,
    meta: &ManagedKeyMeta,
    new_line: &str,
    dry_run: bool,
) -> Result<String, String> {
    let parent_dir = normalized_parent(target);
    let dir_existed = parent_dir.exists();
    if dir_existed && !parent_dir.is_dir() {
        return Err(format!(
            "parent path '{}' exists and is not a directory",
            parent_dir.display()
        ));
    }
    let dir_old_mode = if dir_existed {
        Some(get_mode(parent_dir).map_err(|e| {
            format!(
                "failed to read permissions on '{}': {e}",
                parent_dir.display()
            )
        })?)
    } else {
        None
    };

    let existing_content = match fs::symlink_metadata(target) {
        Ok(m) => {
            if !m.file_type().is_file() {
                return Err(format!(
                    "target '{}' exists and is not a regular file",
                    target.display()
                ));
            }
            Some(
                fs::read_to_string(target)
                    .map_err(|e| format!("failed to read '{}': {e}", target.display()))?,
            )
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("failed to inspect '{}': {e}", target.display())),
    };
    let file_old_mode =
        if existing_content.is_some() {
            Some(get_mode(target).map_err(|e| {
                format!("failed to read permissions on '{}': {e}", target.display())
            })?)
        } else {
            None
        };

    let target_identity = pubkey.identity_key();
    let mut exact_present = false;

    if let Some(ref content) = existing_content {
        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let Some(tok) = tokenize_authorized_keys_line(trimmed) else {
                continue;
            };
            let existing_meta = match tok.comment.as_deref().map(parse_marker) {
                Some(Ok(m)) => m,
                Some(Err(err)) => {
                    // Unrelated malformed marker shouldn't stop checking duplicates, unless same key.
                    if tok.identity_key() == target_identity {
                        return Err(format!(
                            "line {line_no} of '{}' already contains this public key with a malformed Lore marker: {err}",
                            target.display()
                        ));
                    }
                    None
                }
                None => None,
            };

            if tok.identity_key() == target_identity {
                if trimmed == new_line {
                    exact_present = true;
                    continue;
                }
                if existing_meta.is_some() {
                    return Err(format!(
                        "line {line_no} of '{}' already contains this public key with different Lore options/marker:\n  {trimmed}\nremove it first with `lored key remove --pubkey ...`",
                        target.display()
                    ));
                }
                return Err(format!(
                    "line {line_no} of '{}' already contains this public key in an unmanaged entry:\n  {trimmed}\nrefusing to add a duplicate (OpenSSH honors the first matching line)",
                    target.display()
                ));
            }

            if let Some(ref em) = existing_meta
                && let Some(hint) = identity_conflict_hint(meta, em)
            {
                return Err(format!(
                    "conflict at line {line_no} of '{}': {hint}",
                    target.display()
                ));
            }
        }
    }

    let need_dir_create = !dir_existed;
    let need_dir_chmod = dir_old_mode.is_some_and(|m| (m & 0o7777) != SSH_DIR_MODE);
    let need_file_write = !exact_present;
    let need_file_chmod =
        exact_present && file_old_mode.is_some_and(|m| (m & 0o7777) != AUTHORIZED_KEYS_MODE);

    if !need_dir_create && !need_dir_chmod && !need_file_write && !need_file_chmod {
        let mut msg = String::new();
        let prefix = if dry_run { "DRY RUN — " } else { "" };
        let _ = writeln!(
            msg,
            "{prefix}No changes needed: entry already present in '{}' (skipped).",
            target.display()
        );
        let _ = writeln!(
            msg,
            "  dir:  {} (0{:03o})",
            parent_dir.display(),
            SSH_DIR_MODE
        );
        let _ = writeln!(
            msg,
            "  file: {} (0{:03o})",
            target.display(),
            AUTHORIZED_KEYS_MODE
        );
        let _ = writeln!(msg, "  line: {new_line}");
        return Ok(msg);
    }

    let new_content = if need_file_write {
        let mut buf = existing_content.clone().unwrap_or_default();
        if !buf.is_empty() && !buf.ends_with('\n') {
            buf.push('\n');
        }
        buf.push_str(new_line);
        buf.push('\n');
        Some(buf)
    } else {
        None
    };

    if dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        if need_dir_create {
            let _ = writeln!(
                out,
                "Would create directory: {} (mode 0{:03o})",
                parent_dir.display(),
                SSH_DIR_MODE
            );
        } else if need_dir_chmod {
            let _ = writeln!(
                out,
                "Would chmod directory: {} (0{:03o} -> 0{:03o})",
                parent_dir.display(),
                dir_old_mode.unwrap_or(0) & 0o7777,
                SSH_DIR_MODE
            );
        }
        if let Some(ref updated) = new_content {
            let action = if existing_content.is_some() {
                "Would update file"
            } else {
                "Would create file"
            };
            let _ = writeln!(
                out,
                "{action}: {} (mode 0{:03o})",
                target.display(),
                AUTHORIZED_KEYS_MODE
            );
            out.push_str(&render_line_diff(
                target,
                existing_content.as_deref(),
                Some(updated.as_str()),
            ));
        } else if need_file_chmod {
            let _ = writeln!(
                out,
                "Would chmod file: {} (0{:03o} -> 0{:03o}) [entry already present]",
                target.display(),
                file_old_mode.unwrap_or(0) & 0o7777,
                AUTHORIZED_KEYS_MODE
            );
        }
        return Ok(out);
    }

    let mut guard = RollbackGuard::new();
    let dir_outcome = match guard.ensure_dir(parent_dir, Some(SSH_DIR_MODE)) {
        Ok(outcome) => outcome,
        Err(err) => {
            let rb = guard.rollback();
            return Err(format_apply_err(
                &format!(
                    "failed to prepare directory '{}': {err}",
                    parent_dir.display()
                ),
                &rb,
            ));
        }
    };

    if let Some(ref updated) = new_content {
        if let Err(err) = guard.write_file_atomic(target, updated.as_bytes(), AUTHORIZED_KEYS_MODE)
        {
            let rb = guard.rollback();
            return Err(format_apply_err(
                &format!("failed to write '{}': {err}", target.display()),
                &rb,
            ));
        }
    } else if need_file_chmod && let Err(err) = guard.set_file_mode(target, AUTHORIZED_KEYS_MODE) {
        let rb = guard.rollback();
        return Err(format_apply_err(
            &format!("failed to chmod '{}': {err}", target.display()),
            &rb,
        ));
    }

    guard.commit();

    let mut receipt = String::new();
    let _ = writeln!(receipt, "Applied authorized_keys update:");
    if dir_outcome.created {
        let _ = writeln!(
            receipt,
            "  created dir:  {} (mode 0{:03o})",
            parent_dir.display(),
            SSH_DIR_MODE
        );
    } else if let (Some(old), Some(new)) = (dir_outcome.old_mode, dir_outcome.new_mode) {
        let _ = writeln!(
            receipt,
            "  chmod dir:    {} (0{:03o} -> 0{:03o})",
            parent_dir.display(),
            old & 0o7777,
            new & 0o7777
        );
    }
    if new_content.is_some() {
        let verb = if existing_content.is_some() {
            "updated file"
        } else {
            "created file"
        };
        let _ = writeln!(
            receipt,
            "  {verb}: {} (mode 0{:03o})",
            target.display(),
            AUTHORIZED_KEYS_MODE
        );
        let _ = writeln!(receipt, "  added line:   {new_line}");
    } else {
        let _ = writeln!(
            receipt,
            "  skipped line: already present in {}",
            target.display()
        );
        if need_file_chmod {
            let _ = writeln!(
                receipt,
                "  chmod file:   {} (0{:03o} -> 0{:03o})",
                target.display(),
                file_old_mode.unwrap_or(0) & 0o7777,
                AUTHORIZED_KEYS_MODE
            );
        }
    }
    Ok(receipt)
}

/// Surgically removes matching Lore-managed line(s) from `authorized_keys`.
///
/// Preserves all surrounding comments, blank lines, unmanaged entries, other
/// Lore-managed entries, and the existing file permissions.
pub fn remove_keys(opts: &RemoveKeyOptions) -> Result<String, String> {
    let target = &opts.authorized_keys;
    if !target.exists() {
        return Err(format!(
            "authorized_keys file '{}' does not exist",
            target.display()
        ));
    }

    let content = fs::read_to_string(target)
        .map_err(|e| format!("failed to read '{}': {e}", target.display()))?;
    let old_mode = get_mode(target)
        .map_err(|e| format!("failed to read permissions on '{}': {e}", target.display()))?;
    let had_trailing_newline = content.ends_with('\n');

    let lines: Vec<&str> = content.split('\n').collect();
    // If content ends with '\n', split('\n') produces a trailing empty segment.
    let line_slice = if had_trailing_newline {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };

    let mut matched_indices: Vec<usize> = Vec::new();
    let mut matched_labels: Vec<String> = Vec::new();
    let mut matched_unmanaged_pubkey = false;

    for (idx, raw_line) in line_slice.iter().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some(tok) = tokenize_authorized_keys_line(line) else {
            continue;
        };
        let meta = match tok.comment.as_deref().map(parse_marker) {
            Some(Ok(Some(m))) => Some(m),
            _ => None,
        };

        match &opts.selector {
            KeyRemoveSelector::Dev {
                user,
                label,
                all: _,
            } => {
                if let Some(ManagedKeyMeta::Dev {
                    user: mu,
                    label: ml,
                }) = &meta
                    && mu == user
                    && (label.is_none() || ml == label)
                {
                    matched_indices.push(idx);
                    matched_labels.push(ml.clone().unwrap_or_else(|| "<unlabeled>".to_string()));
                }
            }
            KeyRemoveSelector::Hook { label } => {
                if let Some(ManagedKeyMeta::Hook { label: ml, .. }) = &meta
                    && ml == label
                {
                    matched_indices.push(idx);
                    matched_labels.push(ml.clone());
                }
            }
            KeyRemoveSelector::PubKey(pk) => {
                if tok.identity_key() == pk.identity_key() {
                    if meta.is_some() {
                        matched_indices.push(idx);
                    } else {
                        matched_unmanaged_pubkey = true;
                    }
                }
            }
        }
    }

    if matched_indices.is_empty() {
        if matched_unmanaged_pubkey {
            return Err(format!(
                "matching public key in '{}' is unmanaged (no Lore marker); refusing to remove non-Lore entry",
                target.display()
            ));
        }
        return Err(format!(
            "no Lore-managed entry matching selector found in '{}'",
            target.display()
        ));
    }

    if let KeyRemoveSelector::Dev {
        user,
        label: None,
        all: false,
    } = &opts.selector
        && matched_indices.len() > 1
    {
        return Err(format!(
            "multiple Lore-managed dev keys match user '{user}' (labels: {}); pass --label <LABEL> to remove one or --all to remove all {}",
            matched_labels.join(", "),
            matched_indices.len()
        ));
    }

    let mut kept_lines = Vec::with_capacity(line_slice.len().saturating_sub(matched_indices.len()));
    let mut removed_lines = Vec::with_capacity(matched_indices.len());
    for (idx, raw_line) in line_slice.iter().enumerate() {
        if matched_indices.contains(&idx) {
            removed_lines.push((*raw_line).strip_suffix('\r').unwrap_or(raw_line));
        } else {
            kept_lines.push(*raw_line);
        }
    }

    let mut new_content = kept_lines.join("\n");
    if !new_content.is_empty() && had_trailing_newline {
        new_content.push('\n');
    }

    if opts.dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        let _ = writeln!(
            out,
            "Would surgically remove {} line(s) from {} (preserving mode 0{:03o}):",
            removed_lines.len(),
            target.display(),
            old_mode & 0o7777
        );
        out.push_str(&render_line_diff(
            target,
            Some(&content),
            Some(&new_content),
        ));
        return Ok(out);
    }

    let mut guard = RollbackGuard::new();
    if let Err(err) = guard.write_file_atomic(target, new_content.as_bytes(), old_mode) {
        let rb = guard.rollback();
        return Err(format_apply_err(
            &format!("failed to update '{}': {err}", target.display()),
            &rb,
        ));
    }
    guard.commit();

    let mut receipt = String::new();
    let _ = writeln!(
        receipt,
        "Removed {} Lore-managed line(s) from {} (preserved mode 0{:03o}):",
        removed_lines.len(),
        target.display(),
        old_mode & 0o7777
    );
    for line in removed_lines {
        let _ = writeln!(receipt, "  - {line}");
    }
    Ok(receipt)
}

/// Formats a human-readable inventory of Lore-managed and unmanaged entries in `authorized_keys`.
pub fn list_keys(path: &Path) -> Result<String, String> {
    if !path.exists() {
        return Ok(format!(
            "authorized_keys file '{}' does not exist yet.\n",
            path.display()
        ));
    }
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let mode = get_mode(path).ok();

    let mut out = String::new();
    match mode {
        Some(m) => {
            let _ = writeln!(
                out,
                "authorized_keys: {} (mode 0{:03o})",
                path.display(),
                m & 0o7777
            );
        }
        None => {
            let _ = writeln!(out, "authorized_keys: {}", path.display());
        }
    }

    let mut dev_count = 0usize;
    let mut hook_count = 0usize;
    let mut unmanaged_count = 0usize;
    let mut malformed_count = 0usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some(tok) = tokenize_authorized_keys_line(line) else {
            continue;
        };
        let opts_kind = match tok.options.as_deref() {
            Some(opts) if opts.starts_with("restrict,") => "restrict",
            Some(opts) if opts.contains("no-port-forwarding") => "legacy",
            Some(_) => "custom-opts",
            None => "none",
        };
        let short_key = if tok.key_data.len() <= 20 {
            tok.key_data.clone()
        } else {
            format!(
                "{}...{}",
                &tok.key_data[..10],
                &tok.key_data[tok.key_data.len() - 6..]
            )
        };

        match tok.comment.as_deref().map(parse_marker) {
            Some(Ok(Some(ManagedKeyMeta::Dev { user, label }))) => {
                dev_count += 1;
                let lbl = label
                    .as_deref()
                    .map(|l| format!(" label={l}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  L{line_no:<3} [DEV ] user={user}{lbl} opts={opts_kind} {} {short_key}",
                    tok.key_type
                );
            }
            Some(Ok(Some(ManagedKeyMeta::Hook { label, repo }))) => {
                hook_count += 1;
                let repo_str = repo
                    .as_deref()
                    .map(|r| format!(" repo={r}"))
                    .unwrap_or_else(|| " repo=*".to_string());
                let _ = writeln!(
                    out,
                    "  L{line_no:<3} [HOOK] label={label}{repo_str} opts={opts_kind} {} {short_key}",
                    tok.key_type
                );
            }
            Some(Err(err)) => {
                malformed_count += 1;
                let _ = writeln!(
                    out,
                    "  L{line_no:<3} [ERR ] malformed Lore marker: {err} ({} {short_key})",
                    tok.key_type
                );
            }
            _ => {
                unmanaged_count += 1;
                let comment_note = tok
                    .comment
                    .as_deref()
                    .map(|c| format!(" {c}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  L{line_no:<3} [USER] unmanaged {} {short_key}{comment_note}",
                    tok.key_type
                );
            }
        }
    }

    let _ = writeln!(
        out,
        "Summary: {dev_count} dev, {hook_count} hook, {unmanaged_count} unmanaged, {malformed_count} malformed"
    );
    Ok(out)
}

fn format_apply_err(primary: &str, rollback_errors: &[String]) -> String {
    if rollback_errors.is_empty() {
        format!("{primary} (earlier changes in this invocation were rolled back)")
    } else {
        format!(
            "{primary} (rollback encountered errors: {})",
            rollback_errors.join("; ")
        )
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const KEY1: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl alice@one";
    const KEY2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB bob@two";
    const KEY3: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC hook@three";
    const KEY4: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD other@four";

    #[test]
    fn marker_round_trip_and_malformed_detection() {
        let dev = ManagedKeyMeta::Dev {
            user: "alice".to_string(),
            label: Some("laptop".to_string()),
        };
        let s = format_marker(&dev);
        assert_eq!(s, "lore:managed:v1 role=dev user=alice label=laptop");
        assert_eq!(parse_marker(&s).unwrap(), Some(dev));

        let hook = ManagedKeyMeta::Hook {
            label: "git-vps-dev1".to_string(),
            repo: Some("billing".to_string()),
        };
        let hs = format_marker(&hook);
        assert_eq!(
            hs,
            "lore:managed:v1 role=hook label=git-vps-dev1 repo=billing"
        );
        assert_eq!(parse_marker(&hs).unwrap(), Some(hook));

        assert_eq!(parse_marker("alice@laptop").unwrap(), None);
        assert!(parse_marker("lore:managed:v2 role=dev user=alice").is_err());
        assert!(parse_marker("lore:managed:v1 role=dev").is_err());
        assert!(parse_marker("lore:managed:v1 role=hook").is_err());
        assert!(parse_marker("lore:managed:v1 role=dev user=alice repo=x").is_err());
        assert!(parse_marker("lore:managed:v1 role=admin user=alice").is_err());
        assert!(parse_marker("lore:managed:v1 role=dev user=alice extra=1").is_err());
        assert!(parse_marker("lore:managed:v1 role=dev user=alice user=bob").is_err());
    }

    #[test]
    fn add_dev_dry_run_apply_idempotent_and_multi_key() {
        let tmp = TempDir::new().unwrap();
        let ak = tmp.path().join(".ssh").join("authorized_keys");
        let db = tmp.path().join("lore.db");

        // Dry run creates nothing.
        let dry = add_dev_key(&AddDevKeyOptions {
            authorized_keys: ak.clone(),
            db_path: db.clone(),
            repos_dir: Some(tmp.path().join("repos")),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            user: "alice".to_string(),
            label: Some("laptop".to_string()),
            pubkey: parse_public_key(KEY1).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: true,
        })
        .unwrap();
        assert!(dry.contains("DRY RUN"));
        assert!(!tmp.path().join(".ssh").exists());

        // Apply creates 0700 dir and 0600 file.
        let receipt = add_dev_key(&AddDevKeyOptions {
            authorized_keys: ak.clone(),
            db_path: db.clone(),
            repos_dir: Some(tmp.path().join("repos")),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            user: "alice".to_string(),
            label: Some("laptop".to_string()),
            pubkey: parse_public_key(KEY1).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: false,
        })
        .unwrap();
        assert!(receipt.contains("created dir"));
        assert!(receipt.contains("created file"));
        #[cfg(unix)]
        {
            assert_eq!(get_mode(&tmp.path().join(".ssh")).unwrap(), 0o700);
            assert_eq!(get_mode(&ak).unwrap(), 0o600);
        }

        // Re-run is idempotent no-op.
        let noop = add_dev_key(&AddDevKeyOptions {
            authorized_keys: ak.clone(),
            db_path: db.clone(),
            repos_dir: Some(tmp.path().join("repos")),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            user: "alice".to_string(),
            label: Some("laptop".to_string()),
            pubkey: parse_public_key(KEY1).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: false,
        })
        .unwrap();
        assert!(noop.contains("No changes needed"));

        // Second labeled key for same user succeeds with legacy options.
        add_dev_key(&AddDevKeyOptions {
            authorized_keys: ak.clone(),
            db_path: db.clone(),
            repos_dir: None,
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            user: "alice".to_string(),
            label: Some("desktop".to_string()),
            pubkey: parse_public_key(KEY2).unwrap(),
            ssh_options: SshOptionsMode::Legacy,
            dry_run: false,
        })
        .unwrap();

        let text = fs::read_to_string(&ak).unwrap();
        assert!(text.contains("restrict,command="));
        assert!(
            text.contains(
                "no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty,command="
            )
        );

        // Removing without --label or --all fails safely when multiple keys exist.
        assert!(
            remove_keys(&RemoveKeyOptions {
                authorized_keys: ak.clone(),
                selector: KeyRemoveSelector::Dev {
                    user: "alice".to_string(),
                    label: None,
                    all: false,
                },
                dry_run: false,
            })
            .is_err()
        );

        // Removing just laptop preserves desktop.
        remove_keys(&RemoveKeyOptions {
            authorized_keys: ak.clone(),
            selector: KeyRemoveSelector::Dev {
                user: "alice".to_string(),
                label: Some("laptop".to_string()),
                all: false,
            },
            dry_run: false,
        })
        .unwrap();
        let after = fs::read_to_string(&ak).unwrap();
        assert!(!after.contains("label=laptop"));
        assert!(after.contains("label=desktop"));
    }

    #[test]
    fn hook_multi_key_and_unmanaged_conflict_and_surgical_remove() {
        let tmp = TempDir::new().unwrap();
        let ssh_dir = tmp.path().join(".ssh");
        fs::create_dir(&ssh_dir).unwrap();
        let ak = ssh_dir.join("authorized_keys");
        // Pre-existing file WITHOUT trailing newline and with comment + unmanaged key.
        fs::write(&ak, format!("# admin key\n\n{KEY4}")).unwrap();
        crate::setup::fs_tx::set_mode(&ak, 0o640).unwrap();

        // Adding unmanaged duplicate pubkey must fail.
        assert!(
            add_hook_key(&AddHookKeyOptions {
                authorized_keys: ak.clone(),
                db_path: tmp.path().join("lore.db"),
                lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
                label: "dup".to_string(),
                repo: None,
                pubkey: parse_public_key(KEY4).unwrap(),
                ssh_options: SshOptionsMode::Modern,
                dry_run: false,
            })
            .is_err()
        );

        add_hook_key(&AddHookKeyOptions {
            authorized_keys: ak.clone(),
            db_path: tmp.path().join("lore.db"),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            label: "git-vps-dev1".to_string(),
            repo: None,
            pubkey: parse_public_key(KEY1).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: false,
        })
        .unwrap();
        add_hook_key(&AddHookKeyOptions {
            authorized_keys: ak.clone(),
            db_path: tmp.path().join("lore.db"),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            label: "git-vps-billing".to_string(),
            repo: Some("billing".to_string()),
            pubkey: parse_public_key(KEY3).unwrap(),
            ssh_options: SshOptionsMode::Modern,
            dry_run: false,
        })
        .unwrap();

        let listed = list_keys(&ak).unwrap();
        assert!(listed.contains("[HOOK] label=git-vps-dev1 repo=*"));
        assert!(listed.contains("[HOOK] label=git-vps-billing repo=billing"));
        assert!(listed.contains("[USER] unmanaged"));

        // Refuse to remove unmanaged pubkey.
        assert!(
            remove_keys(&RemoveKeyOptions {
                authorized_keys: ak.clone(),
                selector: KeyRemoveSelector::PubKey(parse_public_key(KEY4).unwrap()),
                dry_run: false,
            })
            .is_err()
        );

        // Remove hook by label, preserving unmanaged line + comment + blank line + other hook.
        remove_keys(&RemoveKeyOptions {
            authorized_keys: ak.clone(),
            selector: KeyRemoveSelector::Hook {
                label: "git-vps-dev1".to_string(),
            },
            dry_run: false,
        })
        .unwrap();
        let after = fs::read_to_string(&ak).unwrap();
        assert!(after.starts_with(&format!("# admin key\n\n{KEY4}\n")));
        assert!(!after.contains("git-vps-dev1"));
        assert!(after.contains("git-vps-billing"));
        // File mode stays 0600 (set during add_hook_key) on surgical remove.
        #[cfg(unix)]
        assert_eq!(get_mode(&ak).unwrap(), 0o600);
    }
}
