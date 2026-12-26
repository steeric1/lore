use std::path::PathBuf;

use clap::Parser;

use crate::config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_MAX_COMMITS, DEFAULT_REMOTE_CMD, DEFAULT_TIMEOUT_SECS,
};

/// Command-line arguments for `lore-hook`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "lore-hook",
    version,
    about = "Lightweight Git post-receive hook forwarder for lore"
)]
pub struct Cli {
    /// SSH destination (`user@host` or SSH config alias) running `lored ingest-push`.
    #[arg(long, env = "LORE_HOOK_HOST")]
    pub host: Option<String>,

    /// Repository name matching lore `items.repo` (defaults to `--git-dir` basename without `.git`).
    #[arg(long, env = "LORE_HOOK_REPO")]
    pub repo: Option<String>,

    /// Path to the local bare Git repository directory.
    #[arg(long, env = "LORE_HOOK_GIT_DIR", default_value = ".")]
    pub git_dir: PathBuf,

    /// Remote command invoked over SSH (ignored if server `authorized_keys` enforces `command="..."`).
    #[arg(
        long,
        env = "LORE_HOOK_REMOTE_CMD",
        default_value = DEFAULT_REMOTE_CMD
    )]
    pub remote_cmd: String,

    /// Optional SSH private key path (`-i <path> -o IdentitiesOnly=yes`).
    #[arg(long, env = "LORE_HOOK_IDENTITY")]
    pub identity: Option<PathBuf>,

    /// Optional SSH client config file path (`-F <path>`).
    #[arg(long, env = "LORE_SSH_CONFIG")]
    pub ssh_config: Option<PathBuf>,

    /// SSH connection timeout in seconds (`-o ConnectTimeout=<secs>`).
    #[arg(
        long,
        env = "LORE_HOOK_CONNECT_TIMEOUT",
        default_value_t = DEFAULT_CONNECT_TIMEOUT_SECS
    )]
    pub connect_timeout: u64,

    /// Overall wall-clock transport timeout in seconds.
    #[arg(
        long,
        env = "LORE_HOOK_TIMEOUT",
        default_value_t = DEFAULT_TIMEOUT_SECS
    )]
    pub timeout: u64,

    /// Maximum number of commits collected and forwarded per push.
    #[arg(
        long,
        env = "LORE_HOOK_MAX_COMMITS",
        default_value_t = DEFAULT_MAX_COMMITS
    )]
    pub max_commits: usize,
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use clap::{CommandFactory, FromArgMatches};

    use super::*;

    fn parse_without_env<I, T>(args: I) -> Result<Cli, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let matches = Cli::command()
            .mut_args(|arg| arg.env(None::<&str>))
            .try_get_matches_from(args)?;
        Cli::from_arg_matches(&matches)
    }

    #[test]
    fn parses_defaults_and_explicit_flags() {
        let defaults = parse_without_env(["lore-hook"]).unwrap();
        assert_eq!(defaults.host, None);
        assert_eq!(defaults.repo, None);
        assert_eq!(defaults.git_dir, PathBuf::from("."));
        assert_eq!(defaults.remote_cmd, DEFAULT_REMOTE_CMD);
        assert_eq!(defaults.identity, None);
        assert_eq!(defaults.ssh_config, None);
        assert_eq!(defaults.connect_timeout, DEFAULT_CONNECT_TIMEOUT_SECS);
        assert_eq!(defaults.timeout, DEFAULT_TIMEOUT_SECS);
        assert_eq!(defaults.max_commits, DEFAULT_MAX_COMMITS);

        let full = parse_without_env([
            "lore-hook",
            "--host",
            "lore@lore-vps.example",
            "--repo",
            "billing",
            "--git-dir",
            "/srv/git/billing.git",
            "--remote-cmd",
            "/usr/local/bin/lored ingest-push",
            "--identity",
            "/etc/lore-hook/id_ed25519",
            "--ssh-config",
            "/etc/lore-hook/ssh_config",
            "--connect-timeout",
            "3",
            "--timeout",
            "10",
            "--max-commits",
            "500",
        ])
        .unwrap();
        assert_eq!(full.host.as_deref(), Some("lore@lore-vps.example"));
        assert_eq!(full.repo.as_deref(), Some("billing"));
        assert_eq!(full.git_dir, PathBuf::from("/srv/git/billing.git"));
        assert_eq!(full.remote_cmd, "/usr/local/bin/lored ingest-push");
        assert_eq!(
            full.identity,
            Some(PathBuf::from("/etc/lore-hook/id_ed25519"))
        );
        assert_eq!(
            full.ssh_config,
            Some(PathBuf::from("/etc/lore-hook/ssh_config"))
        );
        assert_eq!(full.connect_timeout, 3);
        assert_eq!(full.timeout, 10);
        assert_eq!(full.max_commits, 500);
    }

    #[test]
    fn rejects_invalid_numeric_flags() {
        assert!(parse_without_env(["lore-hook", "--connect-timeout", "abc"]).is_err());
        assert!(parse_without_env(["lore-hook", "--timeout", "-1"]).is_err());
        assert!(parse_without_env(["lore-hook", "--max-commits", "nope"]).is_err());
    }

    #[test]
    fn binds_expected_env_vars() {
        let cmd = Cli::command();
        let expected = [
            ("host", "LORE_HOOK_HOST"),
            ("repo", "LORE_HOOK_REPO"),
            ("git_dir", "LORE_HOOK_GIT_DIR"),
            ("remote_cmd", "LORE_HOOK_REMOTE_CMD"),
            ("identity", "LORE_HOOK_IDENTITY"),
            ("ssh_config", "LORE_SSH_CONFIG"),
            ("connect_timeout", "LORE_HOOK_CONNECT_TIMEOUT"),
            ("timeout", "LORE_HOOK_TIMEOUT"),
            ("max_commits", "LORE_HOOK_MAX_COMMITS"),
        ];
        for (arg_id, env_name) in expected {
            let arg = cmd
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .unwrap_or_else(|| panic!("missing CLI arg '{arg_id}'"));
            assert_eq!(
                arg.get_env(),
                Some(OsStr::new(env_name)),
                "unexpected env binding for arg '{arg_id}'"
            );
        }
    }
}
