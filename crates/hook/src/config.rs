use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use lore_protocol::validate_repo_name;

use crate::cli::Cli;
use crate::error::HookConfigError;

/// Default remote command executed over SSH when no forced command overrides it.
pub const DEFAULT_REMOTE_CMD: &str = "lored ingest-push";

/// Default SSH connect timeout in seconds (`-o ConnectTimeout=5`).
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Default overall transport wall-clock timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 15;

/// Default maximum number of commits forwarded per push.
pub const DEFAULT_MAX_COMMITS: usize = 2000;

/// Transport destination for sending `HookPushRequest` NDJSON batches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookTransportTarget {
    Ssh {
        host: String,
        remote_cmd: String,
        identity: Option<PathBuf>,
        ssh_config: Option<PathBuf>,
        connect_timeout_secs: u64,
    },
    LocalCommand {
        program: String,
        args: Vec<String>,
    },
}

impl HookTransportTarget {
    /// Builds the `std::process::Command` for this target.
    ///
    /// SSH targets always pass `-T`, `-o BatchMode=yes`, and `-o ConnectTimeout=<secs>`.
    pub fn to_command(&self) -> Command {
        match self {
            Self::Ssh {
                host,
                remote_cmd,
                identity,
                ssh_config,
                connect_timeout_secs,
            } => {
                let mut cmd = Command::new("ssh");
                cmd.args([
                    "-T",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    &format!("ConnectTimeout={connect_timeout_secs}"),
                ]);
                if let Some(identity_path) = identity {
                    cmd.arg("-i").arg(identity_path);
                    cmd.args(["-o", "IdentitiesOnly=yes"]);
                }
                if let Some(config_path) = ssh_config {
                    cmd.arg("-F").arg(config_path);
                }
                cmd.arg(host).arg(remote_cmd);
                cmd
            }
            Self::LocalCommand { program, args } => {
                let mut cmd = Command::new(program);
                cmd.args(args);
                cmd
            }
        }
    }
}

/// Validated runtime configuration for `lore-hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHookConfig {
    pub repo: String,
    pub git_dir: PathBuf,
    pub target: HookTransportTarget,
    pub timeout: Duration,
    pub max_commits: usize,
}

/// Splits a command string using POSIX-like single/double quotes and backslash escapes.
pub fn split_command_words(input: &str) -> Result<Vec<String>, HookConfigError> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    let next =
                        chars
                            .next()
                            .ok_or_else(|| HookConfigError::InvalidLocalCommand {
                                input: input.to_string(),
                                reason: "trailing backslash inside double quotes",
                            })?;
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                }
                other => current.push(other),
            },
            Some(_) => unreachable!("only single and double quotes are pushed"),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                '\\' => {
                    let next =
                        chars
                            .next()
                            .ok_or_else(|| HookConfigError::InvalidLocalCommand {
                                input: input.to_string(),
                                reason: "trailing backslash escape",
                            })?;
                    current.push(next);
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                other => {
                    current.push(other);
                    in_word = true;
                }
            },
        }
    }

    if quote.is_some() {
        return Err(HookConfigError::InvalidLocalCommand {
            input: input.to_string(),
            reason: "unclosed quote",
        });
    }

    if in_word {
        words.push(current);
    }

    Ok(words)
}

fn validate_ssh_host(raw: &str) -> Result<String, HookConfigError> {
    let host = raw.trim();
    if host.is_empty() {
        return Err(HookConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot be empty",
        });
    }
    if host.starts_with('-') {
        return Err(HookConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot start with '-'",
        });
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(HookConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot contain whitespace or control characters",
        });
    }
    Ok(host.to_string())
}

fn validate_remote_cmd(raw: &str) -> Result<String, HookConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HookConfigError::InvalidRemoteCmd {
            cmd: raw.to_string(),
            reason: "remote command cannot be empty",
        });
    }
    if trimmed.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n')) {
        return Err(HookConfigError::InvalidRemoteCmd {
            cmd: raw.to_string(),
            reason: "remote command cannot contain NUL, CR, or LF",
        });
    }
    Ok(trimmed.to_string())
}

fn validate_readable_file(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("path cannot be empty".to_string());
    }
    let meta = std::fs::metadata(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            "file does not exist".to_string()
        } else {
            err.to_string()
        }
    })?;
    if meta.is_dir() {
        return Err("path is a directory, expected a file".to_string());
    }
    std::fs::File::open(path).map_err(|err| format!("file is not readable: {err}"))?;
    Ok(path.to_path_buf())
}

/// Infers a repository name from a bare Git directory path by stripping a trailing `.git`.
pub fn infer_repo_name(git_dir: &Path) -> Result<String, HookConfigError> {
    let canonical = std::fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let Some(file_name) = canonical.file_name().and_then(|n| n.to_str()) else {
        return Err(HookConfigError::InvalidRepo(format!(
            "cannot infer repo name from git dir '{}'",
            git_dir.display()
        )));
    };
    let stripped = file_name.strip_suffix(".git").unwrap_or(file_name);
    validate_repo_name(stripped).map_err(|err| HookConfigError::InvalidRepo(err.to_string()))
}

/// Validates CLI flags and optional `LORE_HOOK_LOCAL_CMD` override into a [`ResolvedHookConfig`].
pub fn resolve_hook_config(
    cli: &Cli,
    env_local_cmd: Option<&str>,
) -> Result<ResolvedHookConfig, HookConfigError> {
    if cli.connect_timeout < 1 {
        return Err(HookConfigError::InvalidTimeout {
            flag: "--connect-timeout",
            value: cli.connect_timeout,
            reason: "must be >= 1 second",
        });
    }
    if cli.timeout < 1 {
        return Err(HookConfigError::InvalidTimeout {
            flag: "--timeout",
            value: cli.timeout,
            reason: "must be >= 1 second",
        });
    }
    if cli.max_commits < 1 {
        return Err(HookConfigError::InvalidMaxCommits {
            value: cli.max_commits,
        });
    }
    if !cli.git_dir.exists() {
        return Err(HookConfigError::MissingGitDir {
            path: cli.git_dir.display().to_string(),
        });
    }

    let repo = match cli.repo.as_deref() {
        Some(raw) => {
            validate_repo_name(raw).map_err(|err| HookConfigError::InvalidRepo(err.to_string()))?
        }
        None => infer_repo_name(&cli.git_dir)?,
    };

    let target = if let Some(raw_cmd) = env_local_cmd
        && !raw_cmd.trim().is_empty()
    {
        let words = split_command_words(raw_cmd)?;
        let Some((program, args)) = words.split_first() else {
            return Err(HookConfigError::InvalidLocalCommand {
                input: raw_cmd.to_string(),
                reason: "command cannot be empty",
            });
        };
        HookTransportTarget::LocalCommand {
            program: program.clone(),
            args: args.to_vec(),
        }
    } else {
        let raw_host = cli.host.as_deref().ok_or(HookConfigError::MissingHost)?;
        let host = validate_ssh_host(raw_host)?;
        let remote_cmd = validate_remote_cmd(&cli.remote_cmd)?;
        let identity = match cli.identity.as_deref() {
            Some(path) => Some(validate_readable_file(path).map_err(|reason| {
                HookConfigError::InvalidIdentity {
                    path: path.display().to_string(),
                    reason,
                }
            })?),
            None => None,
        };
        let ssh_config = match cli.ssh_config.as_deref() {
            Some(path) => Some(validate_readable_file(path).map_err(|reason| {
                HookConfigError::InvalidSshConfig {
                    path: path.display().to_string(),
                    reason,
                }
            })?),
            None => None,
        };
        HookTransportTarget::Ssh {
            host,
            remote_cmd,
            identity,
            ssh_config,
            connect_timeout_secs: cli.connect_timeout,
        }
    };

    Ok(ResolvedHookConfig {
        repo,
        git_dir: cli.git_dir.clone(),
        target,
        timeout: Duration::from_secs(cli.timeout),
        max_commits: cli.max_commits,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use tempfile::TempDir;

    use super::*;

    fn base_cli(git_dir: PathBuf) -> Cli {
        Cli {
            host: Some("lore@lore-vps.example".to_string()),
            repo: None,
            git_dir,
            remote_cmd: DEFAULT_REMOTE_CMD.to_string(),
            identity: None,
            ssh_config: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT_SECS,
            timeout: DEFAULT_TIMEOUT_SECS,
            max_commits: DEFAULT_MAX_COMMITS,
            command: None,
        }
    }

    #[test]
    fn ssh_argv_and_local_cmd_precedence() {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("billing.git");
        std::fs::create_dir_all(&bare).unwrap();
        let key = dir.path().join("id_ed25519");
        std::fs::write(&key, "fake-key").unwrap();
        let ssh_cfg = dir.path().join("ssh_config");
        std::fs::write(&ssh_cfg, "Host *\n").unwrap();

        // Defaults + inferred repo name.
        let cfg = resolve_hook_config(&base_cli(bare.clone()), None).unwrap();
        assert_eq!(cfg.repo, "billing");
        let cmd = cfg.target.to_command();
        assert_eq!(cmd.get_program(), OsStr::new("ssh"));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("-o"),
                OsStr::new("ConnectTimeout=5"),
                OsStr::new("lore@lore-vps.example"),
                OsStr::new("lored ingest-push"),
            ]
        );

        // Full SSH options including identity, ssh_config, custom timeout and remote_cmd.
        let mut full = base_cli(bare.clone());
        full.repo = Some("custom-repo".to_string());
        full.identity = Some(key.clone());
        full.ssh_config = Some(ssh_cfg.clone());
        full.connect_timeout = 3;
        full.remote_cmd = "/opt/lored ingest-push".to_string();
        let cfg = resolve_hook_config(&full, None).unwrap();
        assert_eq!(cfg.repo, "custom-repo");
        assert_eq!(
            cfg.target.to_command().get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("-o"),
                OsStr::new("ConnectTimeout=3"),
                OsStr::new("-i"),
                key.as_os_str(),
                OsStr::new("-o"),
                OsStr::new("IdentitiesOnly=yes"),
                OsStr::new("-F"),
                ssh_cfg.as_os_str(),
                OsStr::new("lore@lore-vps.example"),
                OsStr::new("/opt/lored ingest-push"),
            ]
        );

        // LORE_HOOK_LOCAL_CMD ignores missing host, invalid identity, and invalid ssh_config.
        let mut local_cli = base_cli(bare);
        local_cli.host = None;
        local_cli.identity = Some(dir.path().join("missing-key"));
        local_cli.ssh_config = Some(dir.path().join("missing-config"));
        let cfg = resolve_hook_config(
            &local_cli,
            Some(r#"/usr/local/bin/lored ingest-push --db "/tmp/my db.sqlite""#),
        )
        .unwrap();
        assert_eq!(
            cfg.target,
            HookTransportTarget::LocalCommand {
                program: "/usr/local/bin/lored".to_string(),
                args: vec![
                    "ingest-push".to_string(),
                    "--db".to_string(),
                    "/tmp/my db.sqlite".to_string(),
                ],
            }
        );
    }

    #[test]
    fn validates_hosts_paths_timeouts_and_repo() {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("core.git");
        std::fs::create_dir_all(&bare).unwrap();

        let mut cli = base_cli(bare.clone());
        cli.host = None;
        assert!(matches!(
            resolve_hook_config(&cli, None),
            Err(HookConfigError::MissingHost)
        ));

        for bad_host in ["", "   ", "-oProxyCommand=id", "bad host"] {
            let mut c = base_cli(bare.clone());
            c.host = Some(bad_host.to_string());
            assert!(
                matches!(
                    resolve_hook_config(&c, None),
                    Err(HookConfigError::InvalidHost { .. })
                ),
                "expected InvalidHost for {bad_host:?}"
            );
        }

        let mut c = base_cli(bare.clone());
        c.remote_cmd = "lored\ningest-push".to_string();
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidRemoteCmd { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.identity = Some(dir.path().join("missing-key"));
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidIdentity { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.identity = Some(dir.path().to_path_buf());
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidIdentity { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.ssh_config = Some(dir.path().join("missing-cfg"));
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidSshConfig { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.connect_timeout = 0;
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidTimeout { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.timeout = 0;
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidTimeout { .. })
        ));

        let mut c = base_cli(bare.clone());
        c.max_commits = 0;
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidMaxCommits { value: 0 })
        ));

        let mut c = base_cli(bare.clone());
        c.repo = Some("../escape".to_string());
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::InvalidRepo(_))
        ));

        let c = base_cli(dir.path().join("does-not-exist.git"));
        assert!(matches!(
            resolve_hook_config(&c, None),
            Err(HookConfigError::MissingGitDir { .. })
        ));

        assert!(split_command_words("cmd 'unclosed").is_err());
        assert!(split_command_words("cmd trailing\\").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn accepts_dev_null_ssh_config() {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("billing.git");
        std::fs::create_dir_all(&bare).unwrap();

        let mut cli = base_cli(bare);
        cli.ssh_config = Some(PathBuf::from("/dev/null"));

        let cfg =
            resolve_hook_config(&cli, None).expect("/dev/null should be accepted as --ssh-config");
        assert_eq!(
            cfg.target.to_command().get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("-o"),
                OsStr::new("ConnectTimeout=5"),
                OsStr::new("-F"),
                OsStr::new("/dev/null"),
                OsStr::new("lore@lore-vps.example"),
                OsStr::new("lored ingest-push"),
            ]
        );
    }
}
