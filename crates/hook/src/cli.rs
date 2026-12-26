use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::config::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_MAX_COMMITS, DEFAULT_REMOTE_CMD, DEFAULT_TIMEOUT_SECS,
};
use crate::setup::init::DEFAULT_LORE_DB;

/// Deployment layout matching the four `git-vps` scenarios documented in `docs/deployment.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Layout {
    /// Scenario 1: single `git` user with `sudo` (`/usr/local/bin/lore-hook`, `/etc/lore-hook/id_ed25519`).
    System,
    /// Scenario 2: single user without `sudo` (`$HOME/.local/bin/lore-hook`, `$HOME/.ssh/lore_hook_ed25519`).
    User,
    /// Scenario 3a: multi-user without `sudo`, shared `$HOME` (`1775` keys dir, per-user `0600` keys).
    SharedHome,
    /// Scenario 3b: multi-user without `sudo`, separate `$HOME` directories and shared bare repos.
    SeparateHome,
}

impl Layout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::SharedHome => "shared-home",
            Self::SeparateHome => "separate-home",
        }
    }
}

/// Command-line arguments for `lore-hook`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "lore-hook",
    version,
    about = "Lightweight Git post-receive hook forwarder and git-vps setup helper for lore"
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

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Administrative subcommands for bootstrapping, managing hooks, rollback, and diagnostics on `git-vps`.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Bootstrap Ed25519 hook keypair and pin lore-vps host key in known_hosts.
    Init(InitArgs),
    /// Surgically remove Lore-managed hook keypair and/or known_hosts entries.
    Uninstall(UninstallArgs),
    /// Install executable Lore-managed `hooks/post-receive` script(s) into bare repo(s).
    InstallHook(InstallHookArgs),
    /// Surgically remove Lore-managed `hooks/post-receive` script(s) from bare repo(s).
    UninstallHook(UninstallHookArgs),
    /// Run read-only diagnostics on the git-vps environment.
    Doctor(DoctorArgs),
}

impl Command {
    /// Names of all administrative subcommands (used for exit-code boundary on parse errors).
    pub const SUBCOMMAND_NAMES: &'static [&'static str] = &[
        "init",
        "uninstall",
        "install-hook",
        "uninstall-hook",
        "doctor",
    ];
}

/// Arguments for `lore-hook init`.
#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    /// Deployment layout matching `docs/deployment.md` Scenarios 1, 2, 3a, and 3b.
    #[arg(long, value_enum, default_value_t = Layout::User)]
    pub layout: Layout,

    /// SSH destination (`user@host` or hostname) of `lore-vps`.
    #[arg(long)]
    pub host: Option<String>,

    /// SSH port on `lore-vps` (used for `ssh-keyscan` and `known_hosts`).
    #[arg(long, default_value_t = 22)]
    pub port: u16,

    /// Override private key path (`.pub` is derived by appending `.pub`).
    #[arg(long)]
    pub identity: Option<PathBuf>,

    /// Override keys directory path (useful for `--layout shared-home`).
    #[arg(long)]
    pub keys_dir: Option<PathBuf>,

    /// Override `known_hosts` file path.
    #[arg(long)]
    pub known_hosts: Option<PathBuf>,

    /// Label embedded in the printed `lored key add-hook --label ...` command.
    #[arg(long)]
    pub label: Option<String>,

    /// Optional repository name appended as `--repo <NAME>` to the printed `lored key add-hook` command.
    #[arg(long)]
    pub repo: Option<String>,

    /// Absolute path to `lore.db` on `lore-vps` embedded in the printed `lored key add-hook` command.
    #[arg(long, default_value = DEFAULT_LORE_DB)]
    pub lore_db: PathBuf,

    /// Scenario 3a step 1: create shared `1775` keys dir, `0755` `.ssh`, and pin `known_hosts`; skip keygen.
    #[arg(long, conflicts_with = "user_only")]
    pub shared_only: bool,

    /// Scenario 3a step 2: generate only the current user's `0600` keypair without modifying shared dirs.
    #[arg(long, conflicts_with = "shared_only")]
    pub user_only: bool,

    /// Provide `lore-vps` host key line directly instead of invoking `ssh-keyscan`.
    #[arg(long, conflicts_with_all = ["host_key_file", "skip_known_hosts"])]
    pub host_key: Option<String>,

    /// Read `lore-vps` host key line(s) from a file instead of invoking `ssh-keyscan`.
    #[arg(long, conflicts_with_all = ["host_key", "skip_known_hosts"])]
    pub host_key_file: Option<PathBuf>,

    /// Skip pinning `lore-vps`'s host key in `known_hosts`.
    #[arg(long, conflicts_with_all = ["host_key", "host_key_file"])]
    pub skip_known_hosts: bool,

    /// Preview planned paths, permissions, and diffs without modifying disk.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `lore-hook uninstall`.
#[derive(Debug, Clone, Args)]
pub struct UninstallArgs {
    /// Deployment layout matching `docs/deployment.md` Scenarios 1, 2, 3a, and 3b.
    #[arg(long, value_enum, default_value_t = Layout::User)]
    pub layout: Layout,

    /// SSH destination (`user@host` or hostname) whose Lore-managed `known_hosts` entry should be removed.
    #[arg(long)]
    pub host: Option<String>,

    /// SSH port on `lore-vps` used when pinning `known_hosts`.
    #[arg(long, default_value_t = 22)]
    pub port: u16,

    /// Override private key path to remove.
    #[arg(long)]
    pub identity: Option<PathBuf>,

    /// Override keys directory path.
    #[arg(long)]
    pub keys_dir: Option<PathBuf>,

    /// Override `known_hosts` file path.
    #[arg(long)]
    pub known_hosts: Option<PathBuf>,

    /// Optional label echoed in the printed `lored key remove --hook <label>` reminder.
    #[arg(long)]
    pub label: Option<String>,

    /// Scenario 3a convenience: remove only the current user's keypair and keep shared `known_hosts`.
    #[arg(long, conflicts_with = "keep_key")]
    pub user_only: bool,

    /// Keep the hook keypair on disk (remove only `known_hosts` entries).
    #[arg(long, conflicts_with = "keep_known_hosts")]
    pub keep_key: bool,

    /// Keep `known_hosts` entries on disk (remove only the hook keypair).
    #[arg(long, conflicts_with = "keep_key")]
    pub keep_known_hosts: bool,

    /// Allow deleting a keypair that does not contain the Lore-managed `.pub` comment marker.
    #[arg(long)]
    pub force: bool,

    /// Preview planned removals and diffs without modifying disk.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `lore-hook install-hook`.
#[derive(Debug, Clone, Args)]
pub struct InstallHookArgs {
    /// One or more bare Git repository paths (e.g. /srv/git/billing.git).
    #[arg(conflicts_with = "all")]
    pub repo_paths: Vec<PathBuf>,

    /// Discover all bare `*.git` repositories inside `--repos-dir`.
    #[arg(long, conflicts_with = "repo_paths")]
    pub all: bool,

    /// Parent directory containing bare `*.git` repositories (used with `--all`).
    #[arg(long, requires = "all")]
    pub repos_dir: Option<PathBuf>,

    /// Deployment layout matching `docs/deployment.md` Scenarios 1, 2, 3a, and 3b.
    #[arg(long, value_enum, default_value_t = Layout::User)]
    pub layout: Layout,

    /// SSH destination (`user@host` or alias) embedded in `hooks/post-receive`.
    #[arg(long)]
    pub host: String,

    /// Optional fixed repository name (only allowed when installing into a single repository).
    #[arg(long)]
    pub repo: Option<String>,

    /// Explicit `lore-hook` binary path embedded in the hook (required for `--layout separate-home`).
    #[arg(long)]
    pub hook_bin: Option<String>,

    /// Override `--identity` path embedded in `hooks/post-receive`.
    #[arg(long)]
    pub identity: Option<String>,

    /// Override shared keys directory for `--layout shared-home` (appends `/${USER_NAME}.ed25519`).
    #[arg(long, conflicts_with = "identity")]
    pub keys_dir: Option<String>,

    /// Override `--ssh-config` path embedded in `hooks/post-receive`.
    #[arg(long, conflicts_with = "per_user_ssh_config")]
    pub ssh_config: Option<String>,

    /// Scenario 3a option: emit `--ssh-config "$HOME/.lore-hook/ssh-config.${USER_NAME}"` instead of `/dev/null`.
    #[arg(long, conflicts_with = "ssh_config")]
    pub per_user_ssh_config: bool,

    /// Optional `--remote-cmd` override embedded in `hooks/post-receive`.
    #[arg(long)]
    pub remote_cmd: Option<String>,

    /// Optional `--connect-timeout` override embedded in `hooks/post-receive`.
    #[arg(long)]
    pub connect_timeout: Option<u64>,

    /// Optional `--timeout` override embedded in `hooks/post-receive`.
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Optional `--max-commits` override embedded in `hooks/post-receive`.
    #[arg(long)]
    pub max_commits: Option<usize>,

    /// Explicitly allow replacing an existing custom, `lored`-managed, or hand-edited hook.
    #[arg(long)]
    pub force: bool,

    /// Preview planned paths, permissions, and diffs without modifying disk.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `lore-hook uninstall-hook`.
#[derive(Debug, Clone, Args)]
pub struct UninstallHookArgs {
    /// One or more bare Git repository paths.
    #[arg(conflicts_with = "all")]
    pub repo_paths: Vec<PathBuf>,

    /// Discover all bare `*.git` repositories inside `--repos-dir`.
    #[arg(long, conflicts_with = "repo_paths")]
    pub all: bool,

    /// Parent directory containing bare `*.git` repositories (used with `--all`).
    #[arg(long, requires = "all")]
    pub repos_dir: Option<PathBuf>,

    /// Explicitly allow removing a non-Lore, `lored`-managed, or hand-edited hook.
    #[arg(long)]
    pub force: bool,

    /// Preview planned removals without modifying disk.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `lore-hook doctor`.
#[derive(Debug, Clone, Args)]
pub struct DoctorArgs {
    /// Optional bare Git repository path(s) to inspect.
    pub repo_paths: Vec<PathBuf>,

    /// Optional parent directory containing bare `*.git` repositories to inspect.
    #[arg(long)]
    pub repos_dir: Option<PathBuf>,

    /// Deployment layout matching `docs/deployment.md` Scenarios 1, 2, 3a, and 3b.
    #[arg(long, value_enum, default_value_t = Layout::User)]
    pub layout: Layout,

    /// SSH destination (`user@host` or hostname) to verify in `known_hosts` and connectivity probe.
    #[arg(long)]
    pub host: Option<String>,

    /// SSH port on `lore-vps` (used when checking `known_hosts`).
    #[arg(long, default_value_t = 22)]
    pub port: u16,

    /// Repository name used for `--check-connectivity` (recommended for repo-pinned deploy keys).
    #[arg(long)]
    pub repo: Option<String>,

    /// Override private key path to inspect.
    #[arg(long)]
    pub identity: Option<PathBuf>,

    /// Override keys directory path to inspect.
    #[arg(long)]
    pub keys_dir: Option<PathBuf>,

    /// Override `known_hosts` file path to inspect.
    #[arg(long)]
    pub known_hosts: Option<PathBuf>,

    /// Override SSH config file path to inspect (e.g. `/dev/null`).
    #[arg(long, conflicts_with = "per_user_ssh_config")]
    pub ssh_config: Option<PathBuf>,

    /// Scenario 3a option: inspect `$HOME/.lore-hook/ssh-config.<user>`.
    #[arg(long, conflicts_with = "ssh_config")]
    pub per_user_ssh_config: bool,

    /// Optional remote command used during `--check-connectivity`.
    #[arg(long)]
    pub remote_cmd: Option<String>,

    /// SSH connection timeout in seconds for `--check-connectivity`.
    #[arg(long, default_value_t = DEFAULT_CONNECT_TIMEOUT_SECS)]
    pub connect_timeout: u64,

    /// Overall wall-clock timeout in seconds for `--check-connectivity`.
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    pub timeout: u64,

    /// Send a non-mutating `commits: []` probe to `lored ingest-push` to verify auth and protocol version.
    #[arg(long)]
    pub check_connectivity: bool,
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
        assert!(defaults.command.is_none());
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
        assert!(full.command.is_none());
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
    fn parses_all_admin_subcommands_and_conflicts() {
        let init = parse_without_env([
            "lore-hook",
            "init",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            "--shared-only",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            init.command,
            Some(Command::Init(InitArgs {
                layout: Layout::SharedHome,
                shared_only: true,
                dry_run: true,
                ..
            }))
        ));
        assert!(parse_without_env(["lore-hook", "init", "--shared-only", "--user-only"]).is_err());
        assert!(
            parse_without_env([
                "lore-hook",
                "init",
                "--host-key",
                "a b c",
                "--skip-known-hosts"
            ])
            .is_err()
        );

        let uninstall = parse_without_env([
            "lore-hook",
            "uninstall",
            "--layout",
            "shared-home",
            "--user-only",
        ])
        .unwrap();
        assert!(matches!(
            uninstall.command,
            Some(Command::Uninstall(UninstallArgs {
                layout: Layout::SharedHome,
                user_only: true,
                ..
            }))
        ));

        let install_hook = parse_without_env([
            "lore-hook",
            "install-hook",
            "--layout",
            "separate-home",
            "--host",
            "lore@lore-vps.example.com",
            "--hook-bin",
            "/opt/team/bin/lore-hook",
            "--all",
            "--repos-dir",
            "/srv/git",
        ])
        .unwrap();
        assert!(matches!(
            install_hook.command,
            Some(Command::InstallHook(InstallHookArgs {
                layout: Layout::SeparateHome,
                all: true,
                ..
            }))
        ));

        let uninstall_hook = parse_without_env([
            "lore-hook",
            "uninstall-hook",
            "/srv/git/billing.git",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            uninstall_hook.command,
            Some(Command::UninstallHook(UninstallHookArgs {
                dry_run: true,
                ..
            }))
        ));

        let doctor = parse_without_env([
            "lore-hook",
            "doctor",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--check-connectivity",
            "/srv/git/billing.git",
        ])
        .unwrap();
        assert!(matches!(
            doctor.command,
            Some(Command::Doctor(DoctorArgs {
                layout: Layout::System,
                check_connectivity: true,
                ..
            }))
        ));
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
