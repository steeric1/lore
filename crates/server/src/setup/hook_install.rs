//! Bare-repo `hooks/post-receive` installer and tamper-aware surgical uninstaller.
//!
//! Embeds a SHA-256 checksum over the executable script body so hand-edited Lore
//! hooks are never silently overwritten or deleted unless `--force` is specified.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::setup::fs_tx::{RollbackGuard, get_mode};
use crate::setup::render_line_diff;
use crate::setup::validate::{
    resolve_lored_bin, sha256_hex, validate_embedded_path, validate_hook_repo_name,
};

/// Marker line identifying a Lore-managed `hooks/post-receive` script.
pub const HOOK_MANAGED_MARKER: &str = "# lore:managed:v1 kind=post-receive";

/// Header prefix for the SHA-256 body integrity checksum.
pub const HOOK_CHECKSUM_PREFIX: &str = "# lore:checksum=";

const HOOK_MODE: u32 = 0o755;

/// Classification of an existing `hooks/post-receive` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookFileState {
    ManagedValid { checksum: String },
    ManagedTampered,
    Custom,
}

/// Renders a tamper-evident Lore-managed `hooks/post-receive` script.
pub fn render_post_receive_hook(
    lored_bin: &str,
    db_path: &str,
    pinned_repo: Option<&str>,
) -> String {
    let body = match pinned_repo {
        Some(repo) => format!(
            "exec {lored_bin} ingest-hook \\\n  --db {db_path} \\\n  --repo {repo} \\\n  --git-dir \"$(pwd)\"\n"
        ),
        None => format!(
            "REPO_NAME=\"$(basename \"$(pwd)\" .git)\"\nexec {lored_bin} ingest-hook \\\n  --db {db_path} \\\n  --repo \"$REPO_NAME\" \\\n  --git-dir \"$(pwd)\"\n"
        ),
    };
    let checksum = sha256_hex(body.as_bytes());
    format!(
        "#!/bin/sh\n{HOOK_MANAGED_MARKER}\n# Managed by lored. Do not edit by hand; update via `lored hook install` or remove via `lored hook uninstall`.\n{HOOK_CHECKSUM_PREFIX}{checksum}\n{body}"
    )
}

/// Classifies an existing `hooks/post-receive` script by verifying marker and SHA-256 checksum.
pub fn classify_hook_file(content: &str) -> HookFileState {
    let mut saw_marker = false;
    let mut saw_any_lore_marker = false;
    let mut recorded_checksum: Option<&str> = None;
    let mut body_offset: Option<usize> = None;

    let mut pos = 0usize;
    for chunk in content.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        pos += chunk.len();

        if line == HOOK_MANAGED_MARKER {
            saw_marker = true;
            saw_any_lore_marker = true;
        } else if line.starts_with("# lore:managed:") {
            saw_any_lore_marker = true;
        } else if saw_marker && let Some(hex) = line.strip_prefix(HOOK_CHECKSUM_PREFIX) {
            recorded_checksum = Some(hex);
            body_offset = Some(pos);
            break;
        }
    }

    if !saw_any_lore_marker {
        return HookFileState::Custom;
    }
    if !saw_marker {
        return HookFileState::ManagedTampered;
    }
    let (Some(expected), Some(offset)) = (recorded_checksum, body_offset) else {
        return HookFileState::ManagedTampered;
    };
    let actual = sha256_hex(&content.as_bytes()[offset..]);
    if expected == actual {
        HookFileState::ManagedValid { checksum: actual }
    } else {
        HookFileState::ManagedTampered
    }
}

/// Returns `true` if `path` looks like a bare Git repository (not a working tree).
pub fn is_bare_git_repo(path: &Path) -> bool {
    path.is_dir()
        && path.join("HEAD").is_file()
        && path.join("objects").is_dir()
        && !path.join(".git").exists()
}

/// Resolves target bare repositories from explicit paths or `--all` under `--repos-dir`.
pub fn resolve_target_repos(
    explicit: &[PathBuf],
    all: bool,
    repos_dir: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    if all && !explicit.is_empty() {
        return Err("cannot combine --all with explicit repository paths".to_string());
    }
    if !all && explicit.is_empty() {
        return Err(
            "provide one or more bare repository paths, or pass --all with --repos-dir".to_string(),
        );
    }

    let raw_targets = if all {
        let dir = repos_dir.ok_or_else(|| {
            "--all requires --repos-dir <DIR> (or LORE_REPOS_DIR) to be set".to_string()
        })?;
        if !dir.is_dir() {
            return Err(format!(
                "--repos-dir '{}' does not exist or is not a directory",
                dir.display()
            ));
        }
        let mut found = Vec::new();
        let entries = fs::read_dir(dir)
            .map_err(|err| format!("failed to read --repos-dir '{}': {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                format!("failed to iterate --repos-dir '{}': {err}", dir.display())
            })?;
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
            return Err(format!(
                "no bare *.git repositories found in '{}'",
                dir.display()
            ));
        }
        found
    } else {
        for path in explicit {
            if !path.exists() {
                return Err(format!(
                    "repository path '{}' does not exist",
                    path.display()
                ));
            }
            if !path.is_dir() {
                return Err(format!(
                    "repository path '{}' is not a directory",
                    path.display()
                ));
            }
            if !is_bare_git_repo(path) {
                return Err(format!(
                    "path '{}' is not a bare Git repository (expected HEAD file, objects/ dir, and no .git subdir)",
                    path.display()
                ));
            }
        }
        explicit.to_vec()
    };

    // Deduplicate canonicalized paths while preserving order.
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_targets.len());
    for target in raw_targets {
        let key = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
        if seen.insert(key) {
            out.push(target);
        }
    }
    Ok(out)
}

/// Options for `lored hook install`.
#[derive(Debug, Clone)]
pub struct HookInstallOptions {
    pub repo_paths: Vec<PathBuf>,
    pub db_path: PathBuf,
    pub lored_bin: Option<PathBuf>,
    pub pinned_repo: Option<String>,
    pub force: bool,
    pub dry_run: bool,
}

/// Options for `lored hook uninstall`.
#[derive(Debug, Clone)]
pub struct HookUninstallOptions {
    pub repo_paths: Vec<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
}

#[derive(Debug)]
enum InstallAction {
    Create,
    UpdateManaged {
        before: String,
    },
    ChmodOnly {
        old_mode: u32,
    },
    ForceReplace {
        before: Option<String>,
        reason: &'static str,
    },
    SkipAlreadyInstalled,
}

struct PlannedInstall {
    hook_path: PathBuf,
    action: InstallAction,
}

fn refusal_message(hook_path: &Path, kind: &str, lored_bin: &str, db_path: &str) -> String {
    format!(
        "refusing to overwrite {kind} at '{}'.\n\
         To chain both hooks safely, buffer stdin so both receive all ref updates:\n\
         \n\
         #!/bin/sh\n\
         INPUT=\"$(cat)\"\n\
         printf '%s\\n' \"$INPUT\" | {lored_bin} ingest-hook --db {db_path} --repo \"$(basename \"$(pwd)\" .git)\" --git-dir \"$(pwd)\"\n\
         printf '%s\\n' \"$INPUT\" | /path/to/existing-hook\n\
         \n\
         Or preview and explicitly override with `--dry-run --force`.",
        hook_path.display()
    )
}

/// Installs Lore-managed `hooks/post-receive` scripts across one or more bare repos.
pub fn install_hooks(opts: &HookInstallOptions) -> Result<String, String> {
    install_hooks_internal(opts, None)
}

fn install_hooks_internal(
    opts: &HookInstallOptions,
    fail_on_step: Option<usize>,
) -> Result<String, String> {
    if opts.repo_paths.is_empty() {
        return Err("no target bare repositories specified".to_string());
    }
    let db = validate_embedded_path(&opts.db_path, "--db")?;
    let lored_bin = resolve_lored_bin(opts.lored_bin.as_deref())?;
    let pinned_repo = opts
        .pinned_repo
        .as_deref()
        .map(validate_hook_repo_name)
        .transpose()?;
    if pinned_repo.is_some() && opts.repo_paths.len() > 1 {
        return Err(
            "--repo <NAME> can only be used when installing into a single repository".to_string(),
        );
    }

    let script = render_post_receive_hook(&lored_bin, &db, pinned_repo.as_deref());

    // Phase 1: Read-only pre-flight across every target repo.
    let mut plans = Vec::with_capacity(opts.repo_paths.len());
    for repo in &opts.repo_paths {
        if !is_bare_git_repo(repo) {
            return Err(format!(
                "path '{}' is not a bare Git repository",
                repo.display()
            ));
        }
        let hook_path = repo.join("hooks").join("post-receive");
        let action = match fs::symlink_metadata(&hook_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => InstallAction::Create,
            Err(err) => {
                return Err(format!(
                    "failed to inspect '{}': {err}",
                    hook_path.display()
                ));
            }
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(format!(
                    "hook path '{}' exists and is not a regular file",
                    hook_path.display()
                ));
            }
            Ok(_) => {
                let bytes = fs::read(&hook_path)
                    .map_err(|err| format!("failed to read '{}': {err}", hook_path.display()))?;
                let old_mode = get_mode(&hook_path).map_err(|err| {
                    format!(
                        "failed to read permissions on '{}': {err}",
                        hook_path.display()
                    )
                })?;
                match String::from_utf8(bytes) {
                    Ok(existing) => {
                        if existing == script {
                            if (old_mode & 0o7777) == HOOK_MODE {
                                InstallAction::SkipAlreadyInstalled
                            } else {
                                InstallAction::ChmodOnly { old_mode }
                            }
                        } else {
                            match classify_hook_file(&existing) {
                                HookFileState::ManagedValid { .. } => {
                                    InstallAction::UpdateManaged { before: existing }
                                }
                                HookFileState::ManagedTampered => {
                                    if !opts.force {
                                        return Err(refusal_message(
                                            &hook_path,
                                            "hand-edited Lore hook (checksum mismatch)",
                                            &lored_bin,
                                            &db,
                                        ));
                                    }
                                    InstallAction::ForceReplace {
                                        before: Some(existing),
                                        reason: "hand-edited Lore hook",
                                    }
                                }
                                HookFileState::Custom => {
                                    if !opts.force {
                                        return Err(refusal_message(
                                            &hook_path,
                                            "existing custom (non-Lore) post-receive hook",
                                            &lored_bin,
                                            &db,
                                        ));
                                    }
                                    InstallAction::ForceReplace {
                                        before: Some(existing),
                                        reason: "custom hook",
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if !opts.force {
                            return Err(refusal_message(
                                &hook_path,
                                "existing non-UTF-8 post-receive hook",
                                &lored_bin,
                                &db,
                            ));
                        }
                        InstallAction::ForceReplace {
                            before: None,
                            reason: "non-UTF-8 hook",
                        }
                    }
                }
            }
        };
        plans.push(PlannedInstall { hook_path, action });
    }

    if opts.dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        for plan in &plans {
            match &plan.action {
                InstallAction::Create => {
                    let _ = writeln!(
                        out,
                        "Would create: {} (mode 0{:03o})",
                        plan.hook_path.display(),
                        HOOK_MODE
                    );
                    out.push_str(&render_line_diff(&plan.hook_path, None, Some(&script)));
                }
                InstallAction::UpdateManaged { before } => {
                    let _ = writeln!(
                        out,
                        "Would update Lore-managed hook: {} (mode 0{:03o})",
                        plan.hook_path.display(),
                        HOOK_MODE
                    );
                    out.push_str(&render_line_diff(
                        &plan.hook_path,
                        Some(before),
                        Some(&script),
                    ));
                }
                InstallAction::ChmodOnly { old_mode } => {
                    let _ = writeln!(
                        out,
                        "Would chmod: {} (0{:03o} -> 0{:03o}) [content already up to date]",
                        plan.hook_path.display(),
                        old_mode & 0o7777,
                        HOOK_MODE
                    );
                }
                InstallAction::ForceReplace { before, reason } => {
                    let _ = writeln!(
                        out,
                        "Would FORCE-replace ({reason}): {} (mode 0{:03o})",
                        plan.hook_path.display(),
                        HOOK_MODE
                    );
                    out.push_str(&render_line_diff(
                        &plan.hook_path,
                        before.as_deref(),
                        Some(&script),
                    ));
                }
                InstallAction::SkipAlreadyInstalled => {
                    let _ = writeln!(
                        out,
                        "Would skip (already installed, mode 0{:03o}): {}",
                        HOOK_MODE,
                        plan.hook_path.display()
                    );
                }
            }
        }
        return Ok(out);
    }

    // Phase 2: Transactional apply with LIFO rollback.
    let mut guard = RollbackGuard::new();
    let mut receipt = String::new();
    let _ = writeln!(receipt, "Post-receive hook install receipt:");

    for (idx, plan) in plans.iter().enumerate() {
        let step_res: Result<String, String> = (|| {
            if fail_on_step == Some(idx) {
                return Err(format!(
                    "injected failure at step {idx} ({})",
                    plan.hook_path.display()
                ));
            }
            match &plan.action {
                InstallAction::SkipAlreadyInstalled => Ok(format!(
                    "  skipped (already installed, 0{:03o}): {}",
                    HOOK_MODE,
                    plan.hook_path.display()
                )),
                InstallAction::ChmodOnly { old_mode } => {
                    guard
                        .set_file_mode(&plan.hook_path, HOOK_MODE)
                        .map_err(|e| format!("chmod '{}': {e}", plan.hook_path.display()))?;
                    Ok(format!(
                        "  chmod (0{:03o} -> 0{:03o}): {}",
                        old_mode & 0o7777,
                        HOOK_MODE,
                        plan.hook_path.display()
                    ))
                }
                InstallAction::Create
                | InstallAction::UpdateManaged { .. }
                | InstallAction::ForceReplace { .. } => {
                    if let Some(hooks_dir) = plan.hook_path.parent() {
                        guard.ensure_dir(hooks_dir, None).map_err(|e| {
                            format!("create hooks dir '{}': {e}", hooks_dir.display())
                        })?;
                    }
                    guard
                        .write_file_atomic(&plan.hook_path, script.as_bytes(), HOOK_MODE)
                        .map_err(|e| format!("write '{}': {e}", plan.hook_path.display()))?;
                    let label = match &plan.action {
                        InstallAction::Create => "installed",
                        InstallAction::UpdateManaged { .. } => "updated",
                        InstallAction::ForceReplace { .. } => "force-replaced",
                        _ => unreachable!(),
                    };
                    Ok(format!(
                        "  {label} (mode 0{:03o}): {}",
                        HOOK_MODE,
                        plan.hook_path.display()
                    ))
                }
            }
        })();

        match step_res {
            Ok(line) => {
                let _ = writeln!(receipt, "{line}");
            }
            Err(err) => {
                let rb = guard.rollback();
                if rb.is_empty() {
                    return Err(format!(
                        "hook install failed: {err} (all earlier changes in this invocation were rolled back)"
                    ));
                }
                return Err(format!(
                    "hook install failed: {err} (rollback errors: {})",
                    rb.join("; ")
                ));
            }
        }
    }

    guard.commit();
    Ok(receipt)
}

#[derive(Debug)]
enum UninstallAction {
    Remove {
        before: String,
    },
    ForceRemove {
        before: Option<String>,
        reason: &'static str,
    },
    SkipMissing,
}

struct PlannedUninstall {
    hook_path: PathBuf,
    action: UninstallAction,
}

/// Surgically removes Lore-managed `hooks/post-receive` scripts from one or more bare repos.
pub fn uninstall_hooks(opts: &HookUninstallOptions) -> Result<String, String> {
    if opts.repo_paths.is_empty() {
        return Err("no target bare repositories specified".to_string());
    }

    let mut plans = Vec::with_capacity(opts.repo_paths.len());
    for repo in &opts.repo_paths {
        if !is_bare_git_repo(repo) {
            return Err(format!(
                "path '{}' is not a bare Git repository",
                repo.display()
            ));
        }
        let hook_path = repo.join("hooks").join("post-receive");
        let action = match fs::symlink_metadata(&hook_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => UninstallAction::SkipMissing,
            Err(err) => {
                return Err(format!(
                    "failed to inspect '{}': {err}",
                    hook_path.display()
                ));
            }
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(format!(
                    "hook path '{}' exists and is not a regular file",
                    hook_path.display()
                ));
            }
            Ok(_) => {
                let bytes = fs::read(&hook_path)
                    .map_err(|err| format!("failed to read '{}': {err}", hook_path.display()))?;
                match String::from_utf8(bytes) {
                    Ok(existing) => match classify_hook_file(&existing) {
                        HookFileState::ManagedValid { .. } => {
                            UninstallAction::Remove { before: existing }
                        }
                        HookFileState::ManagedTampered => {
                            if !opts.force {
                                return Err(format!(
                                    "refusing to remove hand-edited Lore hook (checksum mismatch) at '{}'; inspect it and pass --force if you intend to delete it",
                                    hook_path.display()
                                ));
                            }
                            UninstallAction::ForceRemove {
                                before: Some(existing),
                                reason: "hand-edited Lore hook",
                            }
                        }
                        HookFileState::Custom => {
                            if !opts.force {
                                return Err(format!(
                                    "refusing to remove custom (non-Lore) hook at '{}'; pass --force only if you intend to delete it",
                                    hook_path.display()
                                ));
                            }
                            UninstallAction::ForceRemove {
                                before: Some(existing),
                                reason: "custom hook",
                            }
                        }
                    },
                    Err(_) => {
                        if !opts.force {
                            return Err(format!(
                                "refusing to remove non-UTF-8 hook at '{}'; pass --force only if you intend to delete it",
                                hook_path.display()
                            ));
                        }
                        UninstallAction::ForceRemove {
                            before: None,
                            reason: "non-UTF-8 hook",
                        }
                    }
                }
            }
        };
        plans.push(PlannedUninstall { hook_path, action });
    }

    if opts.dry_run {
        let mut out = String::new();
        let _ = writeln!(out, "DRY RUN — no files were modified.");
        for plan in &plans {
            match &plan.action {
                UninstallAction::Remove { before } => {
                    let _ = writeln!(
                        out,
                        "Would remove Lore-managed hook: {}",
                        plan.hook_path.display()
                    );
                    out.push_str(&render_line_diff(&plan.hook_path, Some(before), None));
                }
                UninstallAction::ForceRemove { before, reason } => {
                    let _ = writeln!(
                        out,
                        "Would FORCE-remove ({reason}): {}",
                        plan.hook_path.display()
                    );
                    out.push_str(&render_line_diff(&plan.hook_path, before.as_deref(), None));
                }
                UninstallAction::SkipMissing => {
                    let _ = writeln!(
                        out,
                        "Would skip (no post-receive hook): {}",
                        plan.hook_path.display()
                    );
                }
            }
        }
        return Ok(out);
    }

    let mut guard = RollbackGuard::new();
    let mut receipt = String::new();
    let _ = writeln!(receipt, "Post-receive hook uninstall receipt:");

    for plan in &plans {
        match &plan.action {
            UninstallAction::SkipMissing => {
                let _ = writeln!(receipt, "  skipped (missing): {}", plan.hook_path.display());
            }
            UninstallAction::Remove { .. } | UninstallAction::ForceRemove { .. } => {
                if let Err(err) = guard.remove_file(&plan.hook_path) {
                    let rb = guard.rollback();
                    if rb.is_empty() {
                        return Err(format!(
                            "hook uninstall failed at '{}': {err} (all earlier changes were rolled back)",
                            plan.hook_path.display()
                        ));
                    }
                    return Err(format!(
                        "hook uninstall failed at '{}': {err} (rollback errors: {})",
                        plan.hook_path.display(),
                        rb.join("; ")
                    ));
                }
                let verb = match &plan.action {
                    UninstallAction::ForceRemove { .. } => "force-removed",
                    _ => "removed",
                };
                let _ = writeln!(receipt, "  {verb}: {}", plan.hook_path.display());
            }
        }
    }

    guard.commit();
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn make_bare_repo(path: &Path) {
        fs::create_dir_all(path.join("objects")).unwrap();
        fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn render_and_classify_hook_detects_tampering() {
        let script =
            render_post_receive_hook("/usr/local/bin/lored", "/var/lib/lore/lore.db", None);
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(matches!(
            classify_hook_file(&script),
            HookFileState::ManagedValid { .. }
        ));

        let pinned = render_post_receive_hook(
            "/usr/local/bin/lored",
            "/var/lib/lore/lore.db",
            Some("billing"),
        );
        assert!(pinned.contains("--repo billing"));
        assert!(matches!(
            classify_hook_file(&pinned),
            HookFileState::ManagedValid { .. }
        ));

        let tampered = script.replace("--git-dir \"$(pwd)\"", "--git-dir /tmp/evil");
        assert_eq!(
            classify_hook_file(&tampered),
            HookFileState::ManagedTampered
        );

        let custom = "#!/bin/sh\necho custom\n";
        assert_eq!(classify_hook_file(custom), HookFileState::Custom);
    }

    #[test]
    fn install_rolls_back_earlier_repos_on_mid_apply_failure() {
        let tmp = TempDir::new().unwrap();
        let r1 = tmp.path().join("r1.git");
        let r2 = tmp.path().join("r2.git");
        make_bare_repo(&r1);
        make_bare_repo(&r2);

        let opts = HookInstallOptions {
            repo_paths: vec![r1.clone(), r2.clone()],
            db_path: tmp.path().join("lore.db"),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            pinned_repo: None,
            force: false,
            dry_run: false,
        };

        let err = install_hooks_internal(&opts, Some(1)).unwrap_err();
        assert!(err.contains("rolled back"));
        assert!(!r1.join("hooks/post-receive").exists());
        assert!(!r2.join("hooks/post-receive").exists());
    }

    #[test]
    fn install_and_uninstall_refuse_custom_and_tampered_unless_forced() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("billing.git");
        make_bare_repo(&repo);
        let hook = repo.join("hooks/post-receive");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\necho custom\n").unwrap();

        let err = install_hooks(&HookInstallOptions {
            repo_paths: vec![repo.clone()],
            db_path: tmp.path().join("lore.db"),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            pinned_repo: None,
            force: false,
            dry_run: false,
        })
        .unwrap_err();
        assert!(err.contains("custom"));
        assert!(err.contains("INPUT=\"$(cat)\""));
        assert!(err.contains("--force"));

        // Force install succeeds and sets 0755.
        install_hooks(&HookInstallOptions {
            repo_paths: vec![repo.clone()],
            db_path: tmp.path().join("lore.db"),
            lored_bin: Some(PathBuf::from("/usr/local/bin/lored")),
            pinned_repo: None,
            force: true,
            dry_run: false,
        })
        .unwrap();
        #[cfg(unix)]
        assert_eq!(get_mode(&hook).unwrap(), 0o755);

        // Tampering blocks uninstall unless forced.
        let edited = format!("{}\necho extra\n", fs::read_to_string(&hook).unwrap());
        fs::write(&hook, edited).unwrap();
        let u_err = uninstall_hooks(&HookUninstallOptions {
            repo_paths: vec![repo.clone()],
            force: false,
            dry_run: false,
        })
        .unwrap_err();
        assert!(u_err.contains("checksum mismatch"));
        assert!(hook.exists());

        uninstall_hooks(&HookUninstallOptions {
            repo_paths: vec![repo],
            force: true,
            dry_run: false,
        })
        .unwrap();
        assert!(!hook.exists());
    }
}
