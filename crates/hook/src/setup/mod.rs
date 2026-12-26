//! Transparent, idempotent, reversible `git-vps` deployment helpers for `lore-hook`.
//!
//! Covers all four documented split-VPS `git-vps` layouts (`system`, `user`,
//! `shared-home`, and `separate-home`) via `init`, `uninstall`, `install-hook`,
//! `uninstall-hook`, and `doctor`.

pub mod doctor;
pub mod fs_tx;
pub mod hook_install;
pub mod init;
pub mod known_hosts;
pub mod validate;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cli::Layout;
use crate::setup::fs_tx::normalized_parent;

/// Renders a simple, readable line-by-line diff preview for `--dry-run` and receipts.
pub fn render_line_diff(path: &Path, before: Option<&str>, after: Option<&str>) -> String {
    let mut out = String::new();
    let path_str = path.display();

    let before_label = if before.is_some() {
        format!("{path_str} (before)")
    } else {
        "/dev/null".to_string()
    };
    let after_label = if after.is_some() {
        format!("{path_str} (after)")
    } else {
        "/dev/null".to_string()
    };

    let _ = writeln!(out, "--- {before_label}");
    let _ = writeln!(out, "+++ {after_label}");

    let before_lines: Vec<&str> = before.map(|s| s.lines().collect()).unwrap_or_default();
    let after_lines: Vec<&str> = after.map(|s| s.lines().collect()).unwrap_or_default();

    let mut prefix = 0usize;
    while prefix < before_lines.len()
        && prefix < after_lines.len()
        && before_lines[prefix] == after_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (before_lines.len() - prefix)
        && suffix < (after_lines.len() - prefix)
        && before_lines[before_lines.len() - 1 - suffix]
            == after_lines[after_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let b_end = before_lines.len() - suffix;
    let a_end = after_lines.len() - suffix;

    for line in &before_lines[prefix..b_end] {
        let _ = writeln!(out, "-{line}");
    }
    for line in &after_lines[prefix..a_end] {
        let _ = writeln!(out, "+{line}");
    }

    if prefix == b_end && prefix == a_end {
        let _ = writeln!(out, "(no content changes)");
    }

    out
}

/// Returns the current process's effective UID.
#[cfg(unix)]
pub fn current_euid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:")
                && let Some(euid_str) = rest.split_whitespace().nth(1)
                && let Ok(uid) = euid_str.parse::<u32>()
            {
                return uid;
            }
        }
    }
    if let Ok(out) = Command::new("id").arg("-u").output()
        && out.status.success()
        && let Ok(uid) = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>()
    {
        return uid;
    }
    0
}

#[cfg(not(unix))]
pub fn current_euid() -> u32 {
    0
}

/// Returns the current OS username (`id -un`, falling back to `$USER`).
pub fn current_username() -> Result<String, String> {
    let raw = if let Ok(out) = Command::new("id").arg("-un").output()
        && out.status.success()
    {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        std::env::var("USER")
            .ok()
            .map(|u| u.trim().to_string())
            .unwrap_or_default()
    };

    if raw.is_empty() {
        return Err(
            "could not determine current username via `id -un` or $USER; pass --identity explicitly"
                .to_string(),
        );
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "current username '{raw}' contains unsafe characters; pass --identity explicitly"
        ));
    }
    Ok(raw)
}

/// Reads the non-empty `HOME` environment variable as a `PathBuf`.
pub fn resolve_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "HOME environment variable is not set; pass explicit path flags instead".to_string()
        })
}

/// Default filesystem paths and expected Unix directory modes for a `git-vps` layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLayoutPaths {
    pub key_dir: PathBuf,
    pub key_dir_mode: u32,
    pub identity: PathBuf,
    pub known_hosts: PathBuf,
    pub ssh_dir_mode: u32,
    pub username: String,
}

/// Resolves keypair and `known_hosts` paths plus expected directory modes for `layout`.
///
/// Only queries `$HOME` when a default path actually requires it, so `system` layout
/// and fully overridden invocations work even if `HOME` is unset.
pub fn resolve_layout_paths(
    layout: Layout,
    identity_override: Option<&Path>,
    keys_dir_override: Option<&Path>,
    known_hosts_override: Option<&Path>,
) -> Result<ResolvedLayoutPaths, String> {
    let username = current_username()?;

    let (identity, key_dir, key_dir_mode, ssh_dir_mode) = match layout {
        Layout::System => {
            let id = identity_override
                .map(Path::to_path_buf)
                .or_else(|| keys_dir_override.map(|d| d.join("id_ed25519")))
                .unwrap_or_else(|| PathBuf::from("/etc/lore-hook/id_ed25519"));
            let kdir = if identity_override.is_some() {
                normalized_parent(&id).to_path_buf()
            } else {
                keys_dir_override
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("/etc/lore-hook"))
            };
            (id, kdir, 0o700, 0o700)
        }
        Layout::User | Layout::SeparateHome => {
            let id = match identity_override {
                Some(p) => p.to_path_buf(),
                None => match keys_dir_override {
                    Some(d) => d.join("lore_hook_ed25519"),
                    None => resolve_home_dir()?.join(".ssh").join("lore_hook_ed25519"),
                },
            };
            let kdir = if identity_override.is_some() {
                normalized_parent(&id).to_path_buf()
            } else {
                keys_dir_override
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| normalized_parent(&id).to_path_buf())
            };
            (id, kdir, 0o700, 0o700)
        }
        Layout::SharedHome => {
            let kdir = match keys_dir_override {
                Some(d) => d.to_path_buf(),
                None => {
                    if let Some(id) = identity_override {
                        normalized_parent(id).to_path_buf()
                    } else {
                        resolve_home_dir()?.join(".lore-hook").join("keys")
                    }
                }
            };
            let id = match identity_override {
                Some(p) => p.to_path_buf(),
                None => kdir.join(format!("{username}.ed25519")),
            };
            (id, kdir, 0o1775, 0o755)
        }
    };

    let known_hosts = match known_hosts_override {
        Some(p) => p.to_path_buf(),
        None => match layout {
            Layout::System => PathBuf::from("/home/git/.ssh/known_hosts"),
            Layout::User | Layout::SharedHome | Layout::SeparateHome => {
                resolve_home_dir()?.join(".ssh").join("known_hosts")
            }
        },
    };

    Ok(ResolvedLayoutPaths {
        key_dir,
        key_dir_mode,
        identity,
        known_hosts,
        ssh_dir_mode,
        username,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_line_diff_create_modify_delete() {
        let p = Path::new("/tmp/test/file");
        let created = render_line_diff(p, None, Some("a\nb\n"));
        assert!(created.contains("--- /dev/null"));
        assert!(created.contains("+++ /tmp/test/file (after)"));
        assert!(created.contains("+a\n+b\n"));

        let modified = render_line_diff(p, Some("keep\nold\nend\n"), Some("keep\nnew\nend\n"));
        assert!(modified.contains("-old\n"));
        assert!(modified.contains("+new\n"));
        assert!(!modified.contains("-keep"));
        assert!(!modified.contains("+end"));

        let deleted = render_line_diff(p, Some("x\ny\n"), None);
        assert!(deleted.contains("+++ /dev/null"));
        assert!(deleted.contains("-x\n-y\n"));
    }

    #[test]
    fn resolve_layout_paths_modes_and_overrides() {
        let sys = resolve_layout_paths(Layout::System, None, None, None).unwrap();
        assert_eq!(sys.identity, PathBuf::from("/etc/lore-hook/id_ed25519"));
        assert_eq!(sys.key_dir, PathBuf::from("/etc/lore-hook"));
        assert_eq!(sys.key_dir_mode, 0o700);
        assert_eq!(sys.known_hosts, PathBuf::from("/home/git/.ssh/known_hosts"));
        assert_eq!(sys.ssh_dir_mode, 0o700);

        let shared = resolve_layout_paths(
            Layout::SharedHome,
            None,
            Some(Path::new("/srv/shared/keys")),
            Some(Path::new("/srv/shared/.ssh/known_hosts")),
        )
        .unwrap();
        assert_eq!(shared.key_dir, PathBuf::from("/srv/shared/keys"));
        assert_eq!(shared.key_dir_mode, 0o1775);
        assert_eq!(shared.ssh_dir_mode, 0o755);
        assert!(
            shared
                .identity
                .to_string_lossy()
                .ends_with(&format!("/srv/shared/keys/{}.ed25519", shared.username))
        );
    }
}
