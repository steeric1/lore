//! Transparent, idempotent, reversible VPS administration helpers for `lored`.
//!
//! Covers OpenSSH `authorized_keys` forced-command management (`key`), bare-repo
//! `post-receive` hook installation/removal (`hook`), and read-only environment
//! diagnostics (`doctor`).

pub mod authorized_keys;
pub mod doctor;
pub mod fs_tx;
pub mod hook_install;
pub mod validate;

use std::fmt::Write as _;
use std::path::Path;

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

    // Compute a minimal suffix/prefix trim to keep unchanged context compact.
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::render_line_diff;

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
}
