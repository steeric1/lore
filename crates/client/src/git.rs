//! Local Git working-tree context detection.
//!
//! Derives `repo_name` from `git remote get-url origin` (stripping trailing `.git` and taking
//! the final path segment), falling back to the top-level directory name when no `origin`
//! remote exists. Detached `HEAD` yields `branch: None`; unborn repositories (zero commits)
//! preserve the branch via `symbolic-ref --short HEAD` while leaving `short_sha`/`full_sha`
//! as `None`.

use std::path::{Path, PathBuf};
use std::process::Command;

use lore_protocol::validate_repo_name;

/// Git metadata detected for the current local working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitContext {
    pub repo_root: PathBuf,
    pub repo_name: String,
    pub branch: Option<String>,
    pub short_sha: Option<String>,
    pub full_sha: Option<String>,
}

/// Extracts and validates a repository name from a Git remote URL or path.
pub fn extract_repo_name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    // Take the segment after the last '/' or ':' (handles ssh://, https://, git@host:org/repo.git).
    let segment = trimmed.rsplit(['/', ':']).next()?;
    let without_ext = segment.strip_suffix(".git").unwrap_or(segment);
    validate_repo_name(without_ext).ok()
}

fn run_git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Source used to derive [`GitContext::repo_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoNameSource {
    OriginRemote,
    DirectoryFallback,
}

impl RepoNameSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::OriginRemote => "origin",
            Self::DirectoryFallback => "dir fallback",
        }
    }
}

/// Detected Git context paired with diagnostic metadata for verbose logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGitContext {
    pub context: GitContext,
    pub repo_name_source: RepoNameSource,
}

impl DetectedGitContext {
    pub fn summary_line(&self) -> String {
        let branch = self.context.branch.as_deref().unwrap_or("(detached)");
        let sha = self.context.short_sha.as_deref().unwrap_or("(unborn)");
        format!(
            "repo={} ({}) branch={} sha={} root={}",
            self.context.repo_name,
            self.repo_name_source.label(),
            branch,
            sha,
            self.context.repo_root.display()
        )
    }
}

/// Detects Git context for `cwd` along with repo-name source diagnostics.
pub fn detect_git_context_verbose(cwd: &Path) -> Option<DetectedGitContext> {
    let root_str = run_git_stdout(cwd, &["rev-parse", "--show-toplevel"])?;
    let repo_root = PathBuf::from(root_str);

    let (repo_name, repo_name_source) =
        match run_git_stdout(&repo_root, &["remote", "get-url", "origin"])
            .and_then(|url| extract_repo_name_from_url(&url))
        {
            Some(name) => (name, RepoNameSource::OriginRemote),
            None => {
                let dir_name = repo_root.file_name()?.to_str()?;
                let stripped = dir_name.strip_suffix(".git").unwrap_or(dir_name);
                let name = validate_repo_name(stripped).ok()?;
                (name, RepoNameSource::DirectoryFallback)
            }
        };

    let branch = match run_git_stdout(&repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Some(name) if name == "HEAD" => None,
        Some(name) => Some(name),
        // Unborn repo (no commits yet): fall back to symbolic-ref.
        None => run_git_stdout(&repo_root, &["symbolic-ref", "--short", "HEAD"]),
    };

    let short_sha = run_git_stdout(&repo_root, &["rev-parse", "--short=12", "HEAD"]);
    let full_sha = run_git_stdout(&repo_root, &["rev-parse", "--verify", "HEAD^{commit}"]);

    Some(DetectedGitContext {
        context: GitContext {
            repo_root,
            repo_name,
            branch,
            short_sha,
            full_sha,
        },
        repo_name_source,
    })
}

/// Detects Git context for `cwd`, returning `None` outside any Git working tree.
pub fn detect_git_context(cwd: &Path) -> Option<GitContext> {
    detect_git_context_verbose(cwd).map(|d| d.context)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn extract_repo_name_from_urls() {
        assert_eq!(
            extract_repo_name_from_url("ssh://vps/srv/git/billing.git"),
            Some("billing".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("https://example.com/org/core-api.git/"),
            Some("core-api".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("git@vps.example.com:team/payments.git"),
            Some("payments".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("git@vps.example.com:solo"),
            Some("solo".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("/srv/git/lore_v2.git"),
            Some("lore_v2".to_string())
        );
        assert_eq!(extract_repo_name_from_url(""), None);
        assert_eq!(extract_repo_name_from_url("   "), None);
    }

    #[test]
    fn detect_git_context_states() {
        let outside = TempDir::new().unwrap();
        assert!(detect_git_context(outside.path()).is_none());

        let repo_parent = TempDir::new().unwrap();
        let repo_dir = repo_parent.path().join("my-service");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);

        // Unborn repo without origin remote.
        let unborn_det = detect_git_context_verbose(&repo_dir).expect("unborn context");
        assert_eq!(
            unborn_det.repo_name_source,
            RepoNameSource::DirectoryFallback
        );
        assert!(unborn_det.summary_line().contains("dir fallback"));
        assert!(unborn_det.summary_line().contains("(unborn)"));
        let unborn = unborn_det.context;
        assert_eq!(unborn.repo_name, "my-service");
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert_eq!(unborn.short_sha, None);
        assert_eq!(unborn.full_sha, None);

        // With commit and origin remote.
        std::fs::write(repo_dir.join("README.md"), "hello\n").unwrap();
        git(&repo_dir, &["add", "README.md"]);
        git(&repo_dir, &["commit", "-m", "init"]);
        git(
            &repo_dir,
            &["remote", "add", "origin", "ssh://vps/srv/git/billing.git"],
        );

        let nested = repo_dir.join("sub").join("dir");
        std::fs::create_dir_all(&nested).unwrap();
        let ctx_det = detect_git_context_verbose(&nested).expect("committed context");
        assert_eq!(ctx_det.repo_name_source, RepoNameSource::OriginRemote);
        assert!(ctx_det.summary_line().contains("repo=billing (origin)"));
        let ctx = ctx_det.context;
        assert_eq!(ctx.repo_name, "billing");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert!(ctx.short_sha.as_deref().is_some_and(|s| s.len() >= 7));
        assert!(ctx.full_sha.as_deref().is_some_and(|s| s.len() == 40));

        // Detached HEAD yields branch: None.
        let full_sha = ctx.full_sha.unwrap();
        git(&repo_dir, &["checkout", "--detach", &full_sha]);
        let detached = detect_git_context(&repo_dir).expect("detached context");
        assert_eq!(detached.branch, None);
        assert_eq!(detached.full_sha.as_deref(), Some(full_sha.as_str()));
    }
}
