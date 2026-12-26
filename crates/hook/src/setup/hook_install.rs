//! Bare-repo `hooks/post-receive` installer and tamper-aware surgical uninstaller for `lore-hook`.
//!
//! Embeds a pure-Rust SHA-256 checksum over the executable script body so hand-edited
//! hooks are never silently overwritten or removed unless `--force` is specified.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cli::Layout;
use crate::setup::fs_tx::{RollbackGuard, get_mode};
use crate::setup::render_line_diff;
use crate::setup::validate::{
    sha256_hex, validate_embedded_abs_path, validate_embedded_home_or_abs_path,
    validate_embedded_remote_cmd, validate_hook_repo_name, validate_ssh_target,
};

/// Marker line prefix identifying a `lore-hook`-managed `hooks/post-receive` script.
pub const REMOTE_HOOK_MARKER_PREFIX: &str = "# lore:managed:v1 kind=post-receive tool=lore-hook";

/// Marker line written by Slice 1's `lored hook install` (single-VPS).
pub const LORED_HOOK_MARKER: &str = "# lore:managed:v1 kind=post-receive";

/// Header prefix for the SHA-256 body integrity checksum.
pub const HOOK_CHECKSUM_PREFIX: &str = "# lore:checksum=";

const HOOK_MODE: u32 = 0o755;

/// Classification of an existing `hooks/post-receive` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookFileState {
    ManagedValid {
        layout: Option<String>,
        checksum: String,
    },
    ManagedTampered,
    ManagedByLored,
    Custom,
}

/// Parameters for rendering a `lore-hook`-managed `hooks/post-receive` script.
#[derive(Debug, Clone)]
pub struct HookRenderSpec {
    pub layout: Layout,
    pub host: String,
    pub pinned_repo: Option<String>,
    pub hook_bin: Option<String>,
    pub identity: Option<String>,
    pub keys_dir: Option<String>,
    pub ssh_config: Option<String>,
    pub per_user_ssh_config: bool,
    pub remote_cmd: Option<String>,
    pub connect_timeout: Option<u64>,
    pub timeout: Option<u64>,
    pub max_commits: Option<usize>,
}

fn format_shell_path(path: &str) -> String {
    if path.contains('$') {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

fn validate_shared_home_template(raw: &str, flag_name: &str) -> Result<String, String> {
    if raw.contains("${USER_NAME}") {
        let substituted = raw.replace("${USER_NAME}", "user");
        validate_embedded_home_or_abs_path(&substituted, flag_name)?;
        return Ok(raw.to_string());
    }
    validate_embedded_home_or_abs_path(raw, flag_name)
}

/// Validates and renders a tamper-evident `lore-hook` `hooks/post-receive` script for `spec`.
pub fn render_remote_post_receive_hook(spec: &HookRenderSpec) -> Result<String, String> {
    if spec.per_user_ssh_config && spec.layout != Layout::SharedHome {
        return Err(
            "--per-user-ssh-config is only supported with --layout shared-home".to_string(),
        );
    }
    if spec.per_user_ssh_config && spec.ssh_config.is_some() {
        return Err("cannot combine --per-user-ssh-config with --ssh-config".to_string());
    }

    let host = validate_ssh_target(&spec.host)?;
    let pinned_repo = spec
        .pinned_repo
        .as_deref()
        .map(validate_hook_repo_name)
        .transpose()?;
    let remote_cmd = spec
        .remote_cmd
        .as_deref()
        .map(validate_embedded_remote_cmd)
        .transpose()?;

    if let Some(ct) = spec.connect_timeout
        && ct < 1
    {
        return Err("invalid --connect-timeout: must be >= 1 second".to_string());
    }
    if let Some(t) = spec.timeout
        && t < 1
    {
        return Err("invalid --timeout: must be >= 1 second".to_string());
    }
    if let Some(mc) = spec.max_commits
        && mc < 1
    {
        return Err("invalid --max-commits: must be >= 1".to_string());
    }

    let hook_bin = match spec.layout {
        Layout::System => {
            let raw = spec
                .hook_bin
                .as_deref()
                .unwrap_or("/usr/local/bin/lore-hook");
            validate_embedded_abs_path(Path::new(raw), "--hook-bin")?
        }
        Layout::User | Layout::SharedHome => {
            let raw = spec
                .hook_bin
                .as_deref()
                .unwrap_or("$HOME/.local/bin/lore-hook");
            validate_embedded_home_or_abs_path(raw, "--hook-bin")?
        }
        Layout::SeparateHome => {
            let Some(raw) = spec.hook_bin.as_deref() else {
                return Err(
                    "--layout separate-home requires --hook-bin <SHARED_ABS_PATH> (e.g. --hook-bin /opt/team/bin/lore-hook)"
                        .to_string(),
                );
            };
            if raw.starts_with("$HOME/") || raw == "$HOME" {
                return Err(
                    "--layout separate-home requires a shared absolute --hook-bin outside $HOME (e.g. /opt/team/bin/lore-hook)"
                        .to_string(),
                );
            }
            validate_embedded_abs_path(Path::new(raw), "--hook-bin")?
        }
    };

    let identity = match spec.layout {
        Layout::System => {
            let raw = spec
                .identity
                .as_deref()
                .unwrap_or("/etc/lore-hook/id_ed25519");
            validate_embedded_abs_path(Path::new(raw), "--identity")?
        }
        Layout::User | Layout::SeparateHome => {
            let raw = spec
                .identity
                .as_deref()
                .unwrap_or("$HOME/.ssh/lore_hook_ed25519");
            validate_embedded_home_or_abs_path(raw, "--identity")?
        }
        Layout::SharedHome => {
            if let Some(raw) = spec.identity.as_deref() {
                validate_shared_home_template(raw, "--identity")?
            } else if let Some(kdir) = spec.keys_dir.as_deref() {
                let valid_dir = validate_embedded_home_or_abs_path(kdir, "--keys-dir")?;
                let trimmed = valid_dir.trim_end_matches('/');
                format!("{trimmed}/${{USER_NAME}}.ed25519")
            } else {
                "$HOME/.lore-hook/keys/${USER_NAME}.ed25519".to_string()
            }
        }
    };

    let ssh_config = match spec.layout {
        Layout::SharedHome => {
            if spec.per_user_ssh_config {
                Some("$HOME/.lore-hook/ssh-config.${USER_NAME}".to_string())
            } else if let Some(raw) = spec.ssh_config.as_deref() {
                Some(validate_shared_home_template(raw, "--ssh-config")?)
            } else {
                Some("/dev/null".to_string())
            }
        }
        Layout::System | Layout::User | Layout::SeparateHome => spec
            .ssh_config
            .as_deref()
            .map(|raw| validate_embedded_home_or_abs_path(raw, "--ssh-config"))
            .transpose()?,
    };

    let mut body = String::new();
    if pinned_repo.is_none() {
        body.push_str("REPO_NAME=\"$(basename \"$(pwd)\" .git)\"\n");
    }
    let needs_username = identity.contains("${USER_NAME}")
        || ssh_config
            .as_deref()
            .is_some_and(|s| s.contains("${USER_NAME}"));
    if needs_username {
        body.push_str("USER_NAME=\"$(id -un)\"\n");
    }

    let _ = writeln!(body, "exec {} \\", format_shell_path(&hook_bin));
    let _ = writeln!(body, "  --host {host} \\");
    match pinned_repo {
        Some(ref repo) => {
            let _ = writeln!(body, "  --repo {repo} \\");
        }
        None => {
            body.push_str("  --repo \"$REPO_NAME\" \\\n");
        }
    }
    body.push_str("  --git-dir \"$(pwd)\" \\\n");
    let _ = write!(body, "  --identity {}", format_shell_path(&identity));

    if let Some(ref cfg) = ssh_config {
        let _ = write!(body, " \\\n  --ssh-config {}", format_shell_path(cfg));
    }
    if let Some(ref rcmd) = remote_cmd {
        let _ = write!(body, " \\\n  --remote-cmd \"{rcmd}\"");
    }
    if let Some(ct) = spec.connect_timeout {
        let _ = write!(body, " \\\n  --connect-timeout {ct}");
    }
    if let Some(t) = spec.timeout {
        let _ = write!(body, " \\\n  --timeout {t}");
    }
    if let Some(mc) = spec.max_commits {
        let _ = write!(body, " \\\n  --max-commits {mc}");
    }
    body.push('\n');

    let checksum = sha256_hex(body.as_bytes());
    Ok(format!(
        "#!/bin/sh\n{REMOTE_HOOK_MARKER_PREFIX} layout={}\n# Managed by lore-hook. Do not edit by hand; update via `lore-hook install-hook` or remove via `lore-hook uninstall-hook`.\n{HOOK_CHECKSUM_PREFIX}{checksum}\n{body}",
        spec.layout.as_str()
    ))
}

/// Classifies an existing `hooks/post-receive` script by marker and SHA-256 checksum.
pub fn classify_hook_file(content: &str) -> HookFileState {
    let mut saw_lore_hook_marker = false;
    let mut saw_lored_marker = false;
    let mut saw_any_lore_marker = false;
    let mut layout: Option<String> = None;
    let mut recorded_checksum: Option<&str> = None;
    let mut body_offset: Option<usize> = None;

    let mut pos = 0usize;
    for chunk in content.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        pos += chunk.len();

        if let Some(rest) = line.strip_prefix(REMOTE_HOOK_MARKER_PREFIX) {
            saw_lore_hook_marker = true;
            saw_any_lore_marker = true;
            for tok in rest.split_whitespace() {
                if let Some(val) = tok.strip_prefix("layout=")
                    && !val.is_empty()
                {
                    layout = Some(val.to_string());
                }
            }
        } else if line == LORED_HOOK_MARKER {
            saw_lored_marker = true;
            saw_any_lore_marker = true;
        } else if line.starts_with("# lore:managed:") {
            saw_any_lore_marker = true;
        } else if saw_lore_hook_marker && let Some(hex) = line.strip_prefix(HOOK_CHECKSUM_PREFIX) {
            recorded_checksum = Some(hex);
            body_offset = Some(pos);
            break;
        }
    }

    if !saw_any_lore_marker {
        return HookFileState::Custom;
    }
    if saw_lored_marker && !saw_lore_hook_marker {
        return HookFileState::ManagedByLored;
    }
    if !saw_lore_hook_marker {
        return HookFileState::ManagedTampered;
    }
    let (Some(expected), Some(offset)) = (recorded_checksum, body_offset) else {
        return HookFileState::ManagedTampered;
    };
    let actual = sha256_hex(&content.as_bytes()[offset..]);
    if expected == actual {
        HookFileState::ManagedValid {
            layout,
            checksum: actual,
        }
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
        let dir =
            repos_dir.ok_or_else(|| "--all requires --repos-dir <DIR> to be set".to_string())?;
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

/// Options for `lore-hook install-hook`.
#[derive(Debug, Clone)]
pub struct HookInstallOptions {
    pub repo_paths: Vec<PathBuf>,
    pub render: HookRenderSpec,
    pub force: bool,
    pub dry_run: bool,
}

/// Options for `lore-hook uninstall-hook`.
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

fn refusal_message(hook_path: &Path, kind: &str, host: &str) -> String {
    format!(
        "refusing to overwrite {kind} at '{}'.\n\
         To chain both hooks safely, buffer stdin so both receive all ref updates:\n\
         \n\
         #!/bin/sh\n\
         INPUT=\"$(cat)\"\n\
         printf '%s\\n' \"$INPUT\" | \"$HOME/.local/bin/lore-hook\" --host {host} --repo \"$(basename \"$(pwd)\" .git)\" --git-dir \"$(pwd)\"\n\
         printf '%s\\n' \"$INPUT\" | /path/to/existing-hook\n\
         \n\
         Or preview and explicitly override with `--dry-run --force`.",
        hook_path.display()
    )
}

/// Installs `lore-hook`-managed `hooks/post-receive` scripts across one or more bare repos.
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
    if opts.render.pinned_repo.is_some() && opts.repo_paths.len() > 1 {
        return Err(
            "--repo <NAME> can only be used when installing into a single repository".to_string(),
        );
    }

    let script = render_remote_post_receive_hook(&opts.render)?;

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
                                            "hand-edited lore-hook hook (checksum mismatch)",
                                            &opts.render.host,
                                        ));
                                    }
                                    InstallAction::ForceReplace {
                                        before: Some(existing),
                                        reason: "hand-edited lore-hook hook",
                                    }
                                }
                                HookFileState::ManagedByLored => {
                                    if !opts.force {
                                        return Err(refusal_message(
                                            &hook_path,
                                            "existing lored-managed post-receive hook",
                                            &opts.render.host,
                                        ));
                                    }
                                    InstallAction::ForceReplace {
                                        before: Some(existing),
                                        reason: "lored-managed hook",
                                    }
                                }
                                HookFileState::Custom => {
                                    if !opts.force {
                                        return Err(refusal_message(
                                            &hook_path,
                                            "existing custom (non-Lore) post-receive hook",
                                            &opts.render.host,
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
                                &opts.render.host,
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

/// Surgically removes `lore-hook`-managed `hooks/post-receive` scripts from bare repos.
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
                                    "refusing to remove hand-edited lore-hook hook (checksum mismatch) at '{}'; inspect it and pass --force if you intend to delete it",
                                    hook_path.display()
                                ));
                            }
                            UninstallAction::ForceRemove {
                                before: Some(existing),
                                reason: "hand-edited lore-hook hook",
                            }
                        }
                        HookFileState::ManagedByLored => {
                            if !opts.force {
                                return Err(format!(
                                    "refusing to remove lored-managed hook at '{}'; use `lored hook uninstall` or pass --force",
                                    hook_path.display()
                                ));
                            }
                            UninstallAction::ForceRemove {
                                before: Some(existing),
                                reason: "lored-managed hook",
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

    fn base_spec(layout: Layout) -> HookRenderSpec {
        HookRenderSpec {
            layout,
            host: "lore@lore-vps.example.com".to_string(),
            pinned_repo: None,
            hook_bin: None,
            identity: None,
            keys_dir: None,
            ssh_config: None,
            per_user_ssh_config: false,
            remote_cmd: None,
            connect_timeout: None,
            timeout: None,
            max_commits: None,
        }
    }

    #[test]
    fn renders_all_four_scenarios_correctly() {
        let sys = render_remote_post_receive_hook(&base_spec(Layout::System)).unwrap();
        assert!(sys.contains("exec /usr/local/bin/lore-hook \\"));
        assert!(sys.contains("--identity /etc/lore-hook/id_ed25519"));
        assert!(!sys.contains("--ssh-config"));
        assert!(matches!(
            classify_hook_file(&sys),
            HookFileState::ManagedValid {
                layout: Some(l), ..
            } if l == "system"
        ));

        let usr = render_remote_post_receive_hook(&base_spec(Layout::User)).unwrap();
        assert!(usr.contains("exec \"$HOME/.local/bin/lore-hook\" \\"));
        assert!(usr.contains("--identity \"$HOME/.ssh/lore_hook_ed25519\""));
        assert!(!usr.contains("--ssh-config"));

        let shared = render_remote_post_receive_hook(&base_spec(Layout::SharedHome)).unwrap();
        assert!(shared.contains("USER_NAME=\"$(id -un)\""));
        assert!(shared.contains("--identity \"$HOME/.lore-hook/keys/${USER_NAME}.ed25519\""));
        assert!(shared.contains("--ssh-config /dev/null"));

        let mut shared_cfg = base_spec(Layout::SharedHome);
        shared_cfg.per_user_ssh_config = true;
        let shared_per_user = render_remote_post_receive_hook(&shared_cfg).unwrap();
        assert!(
            shared_per_user.contains("--ssh-config \"$HOME/.lore-hook/ssh-config.${USER_NAME}\"")
        );

        // Separate home requires explicit shared --hook-bin outside $HOME.
        assert!(render_remote_post_receive_hook(&base_spec(Layout::SeparateHome)).is_err());
        let mut sep = base_spec(Layout::SeparateHome);
        sep.hook_bin = Some("$HOME/.local/bin/lore-hook".to_string());
        assert!(render_remote_post_receive_hook(&sep).is_err());
        sep.hook_bin = Some("/opt/team/bin/lore-hook".to_string());
        let sep_script = render_remote_post_receive_hook(&sep).unwrap();
        assert!(sep_script.contains("exec /opt/team/bin/lore-hook \\"));
        assert!(sep_script.contains("--identity \"$HOME/.ssh/lore_hook_ed25519\""));
        assert!(!sep_script.contains("--ssh-config"));
    }

    #[test]
    fn classify_detects_tampered_lored_and_custom() {
        let script = render_remote_post_receive_hook(&base_spec(Layout::System)).unwrap();
        let tampered = script.replace("--git-dir \"$(pwd)\"", "--git-dir /tmp/evil");
        assert_eq!(
            classify_hook_file(&tampered),
            HookFileState::ManagedTampered
        );

        let lored = "#!/bin/sh\n# lore:managed:v1 kind=post-receive\n# lore:checksum=abc\nexec /usr/local/bin/lored ingest-hook\n";
        assert_eq!(classify_hook_file(lored), HookFileState::ManagedByLored);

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
            render: base_spec(Layout::System),
            force: false,
            dry_run: false,
        };

        let err = install_hooks_internal(&opts, Some(1)).unwrap_err();
        assert!(err.contains("rolled back"));
        assert!(!r1.join("hooks/post-receive").exists());
        assert!(!r2.join("hooks/post-receive").exists());
    }
}
