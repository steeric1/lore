//! Ephemeral sandbox filesystem paths, workspace discovery, and slug/quoting helpers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use lore_protocol::validate_repo_name;

pub const DEFAULT_SANDBOX_DIR: &str = "/tmp/lore-sandbox";

#[derive(Debug, Clone)]
pub struct SandboxPaths {
    pub sandbox_dir: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
    pub repos_dir: PathBuf,
    pub bare_dir: PathBuf,
    pub push_worktree_dir: PathBuf,
}

impl SandboxPaths {
    pub fn new(sandbox_dir: PathBuf) -> Self {
        let db_path = sandbox_dir.join("lore.db");
        let config_path = sandbox_dir.join("config.toml");
        let repos_dir = sandbox_dir.join("repos");
        let bare_dir = sandbox_dir.join("bare");
        let push_worktree_dir = sandbox_dir.join("push-worktree");
        Self {
            sandbox_dir,
            db_path,
            config_path,
            repos_dir,
            bare_dir,
            push_worktree_dir,
        }
    }

    pub fn default_tmp() -> Self {
        Self::new(PathBuf::from(DEFAULT_SANDBOX_DIR))
    }
}

pub fn discover_workspace_root() -> Result<PathBuf> {
    if let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        && root.join("Cargo.toml").is_file()
        && root.join("crates").join("protocol").is_dir()
    {
        return Ok(root.to_path_buf());
    }

    let cwd = std::env::current_dir().context("resolve current working directory")?;
    for dir in cwd.ancestors() {
        if dir.join("Cargo.toml").is_file() && dir.join("crates").join("protocol").is_dir() {
            return Ok(dir.to_path_buf());
        }
    }

    bail!("could not locate lore workspace root containing Cargo.toml and crates/protocol")
}

/// Quotes a string as a single POSIX shell argument.
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Extracts and validates the repository name segment from an `owner/repo` slug.
pub fn repo_name_from_slug(slug: &str) -> Result<String> {
    let trimmed = slug.trim().trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let stripped = last.strip_suffix(".git").unwrap_or(last);
    validate_repo_name(stripped).with_context(|| format!("invalid repository slug '{slug}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_single_quote_escapes_embedded_quotes() {
        assert_eq!(shell_single_quote("/tmp/a/b"), "'/tmp/a/b'");
        assert_eq!(shell_single_quote("/tmp/it's/dir"), "'/tmp/it'\\''s/dir'");
    }

    #[test]
    fn repo_name_from_slug_strips_prefix_and_git_suffix() {
        assert_eq!(
            repo_name_from_slug("BurntSushi/ripgrep").unwrap(),
            "ripgrep"
        );
        assert_eq!(
            repo_name_from_slug(" ratatui/ratatui.git/ ").unwrap(),
            "ratatui"
        );
        assert_eq!(repo_name_from_slug("solo").unwrap(), "solo");
        assert!(repo_name_from_slug("").is_err());
        assert!(repo_name_from_slug("/").is_err());
        assert!(repo_name_from_slug("owner/bad name").is_err());
    }
}
