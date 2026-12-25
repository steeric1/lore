//! Client configuration and transport command construction.
//!
//! # Precedence
//! 1. `LORE_LOCAL_CMD` (bypasses SSH and spawns the command directly for local tests/dev).
//! 2. `LORE_HOST` (overrides `host` in `config.toml`).
//! 3. Config file at `$LORE_CONFIG`, `$XDG_CONFIG_HOME/lore/config.toml`, or
//!    `$HOME/.config/lore/config.toml`.
//!
//! # SSH Invariant
//! SSH targets always invoke `ssh -T -o BatchMode=yes <host> <remote_cmd>` so no PTY is
//! allocated and authentication prompts fail fast instead of hanging the client.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::error::ConfigError;
use crate::verbose::format_command_display;

/// Precedence source that supplied the resolved transport target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportSource {
    LocalCommandEnv,
    HostEnv,
    ConfigFile(PathBuf),
}

impl TransportSource {
    pub fn describe(&self) -> String {
        match self {
            Self::LocalCommandEnv => "LORE_LOCAL_CMD".to_string(),
            Self::HostEnv => "LORE_HOST".to_string(),
            Self::ConfigFile(path) => format!("config file '{}'", path.display()),
        }
    }
}

/// Resolved transport target paired with the source that determined it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTransport {
    pub target: TransportTarget,
    pub source: TransportSource,
}

/// Default remote command invoked over SSH when `remote_cmd` is unset.
pub const DEFAULT_REMOTE_CMD: &str = "lored";

/// On-disk TOML configuration (`~/.config/lore/config.toml`).
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
pub struct FileConfig {
    pub host: Option<String>,
    pub remote_cmd: Option<String>,
}

/// Resolved destination used to spawn a `lored` NDJSON session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportTarget {
    Ssh {
        host: String,
        remote_cmd: Option<String>,
    },
    LocalCommand {
        program: String,
        args: Vec<String>,
    },
}

impl TransportTarget {
    /// Builds the `std::process::Command` for this target.
    ///
    /// For SSH targets, always passes `-T` and `-o BatchMode=yes`.
    pub fn to_command(&self) -> Command {
        match self {
            Self::Ssh { host, remote_cmd } => {
                let mut cmd = Command::new("ssh");
                cmd.args([
                    "-T",
                    "-o",
                    "BatchMode=yes",
                    host.as_str(),
                    remote_cmd.as_deref().unwrap_or(DEFAULT_REMOTE_CMD),
                ]);
                cmd
            }
            Self::LocalCommand { program, args } => {
                let mut cmd = Command::new(program);
                cmd.args(args);
                cmd
            }
        }
    }

    /// Formats the command line that will be spawned for this target.
    pub fn display_command(&self) -> String {
        format_command_display(&self.to_command())
    }
}

/// Splits a command string using POSIX-like single/double quotes and backslash escapes.
pub fn split_command_words(input: &str) -> Result<Vec<String>, ConfigError> {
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
                    let next = chars
                        .next()
                        .ok_or_else(|| ConfigError::InvalidLocalCommand {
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
                    let next = chars
                        .next()
                        .ok_or_else(|| ConfigError::InvalidLocalCommand {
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
        return Err(ConfigError::InvalidLocalCommand {
            input: input.to_string(),
            reason: "unclosed quote",
        });
    }

    if in_word {
        words.push(current);
    }

    Ok(words)
}

/// Returns the default config file path using `$LORE_CONFIG`, `$XDG_CONFIG_HOME`, or `$HOME`.
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("LORE_CONFIG")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("lore").join("config.toml"));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("lore")
                .join("config.toml"),
        );
    }
    None
}

fn validate_ssh_host(raw: &str) -> Result<String, ConfigError> {
    let host = raw.trim();
    if host.is_empty() {
        return Err(ConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot be empty",
        });
    }
    if host.starts_with('-') {
        return Err(ConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot start with '-'",
        });
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConfigError::InvalidHost {
            host: raw.to_string(),
            reason: "host cannot contain whitespace or control characters",
        });
    }
    Ok(host.to_string())
}

fn read_file_config(path: &Path) -> Result<FileConfig, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents).map_err(|source| ConfigError::InvalidToml {
            path: path.to_path_buf(),
            source,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(FileConfig::default()),
        Err(source) => Err(ConfigError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Resolves the transport target and records which source won precedence.
pub fn resolve_transport_target_with_source(
    config_path: Option<&Path>,
    env_local_cmd: Option<&str>,
    env_host: Option<&str>,
) -> Result<ResolvedTransport, ConfigError> {
    if let Some(raw_cmd) = env_local_cmd
        && !raw_cmd.trim().is_empty()
    {
        let words = split_command_words(raw_cmd)?;
        let Some((program, args)) = words.split_first() else {
            return Err(ConfigError::InvalidLocalCommand {
                input: raw_cmd.to_string(),
                reason: "command cannot be empty",
            });
        };
        return Ok(ResolvedTransport {
            target: TransportTarget::LocalCommand {
                program: program.clone(),
                args: args.to_vec(),
            },
            source: TransportSource::LocalCommandEnv,
        });
    }

    let file_cfg = match config_path {
        Some(path) => read_file_config(path)?,
        None => FileConfig::default(),
    };

    let (host_candidate, source) =
        if let Some(host) = env_host.map(str::trim).filter(|h| !h.is_empty()) {
            (host, TransportSource::HostEnv)
        } else if let Some(host) = file_cfg
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            let src_path = config_path
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("config.toml"));
            (host, TransportSource::ConfigFile(src_path))
        } else {
            return Err(ConfigError::MissingHost);
        };

    let host = validate_ssh_host(host_candidate)?;
    let remote_cmd = file_cfg
        .remote_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(ResolvedTransport {
        target: TransportTarget::Ssh { host, remote_cmd },
        source,
    })
}

/// Resolves the transport target from explicit inputs for deterministic testing.
pub fn resolve_transport_target(
    config_path: Option<&Path>,
    env_local_cmd: Option<&str>,
    env_host: Option<&str>,
) -> Result<TransportTarget, ConfigError> {
    resolve_transport_target_with_source(config_path, env_local_cmd, env_host).map(|r| r.target)
}

/// Loads the transport target and its winning source from the current process environment.
pub fn load_transport_target_with_source() -> Result<ResolvedTransport, ConfigError> {
    let config_path = default_config_path();
    let local_cmd = std::env::var("LORE_LOCAL_CMD").ok();
    let env_host = std::env::var("LORE_HOST").ok();
    resolve_transport_target_with_source(
        config_path.as_deref(),
        local_cmd.as_deref(),
        env_host.as_deref(),
    )
}

/// Loads the transport target from the current process environment and default config file.
pub fn load_transport_target() -> Result<TransportTarget, ConfigError> {
    load_transport_target_with_source().map(|r| r.target)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn split_command_words_handles_quotes_and_escapes() {
        assert_eq!(
            split_command_words(r#"./lored --db "/tmp/my db/lore.db" --user 'dev user'"#).unwrap(),
            vec![
                "./lored",
                "--db",
                "/tmp/my db/lore.db",
                "--user",
                "dev user"
            ]
        );
        assert_eq!(
            split_command_words(r#"cmd arg\ with\ space "a\"b""#).unwrap(),
            vec!["cmd", "arg with space", "a\"b"]
        );
        assert!(split_command_words(r#"cmd "unclosed"#).is_err());
        assert!(split_command_words(r#"cmd 'unclosed"#).is_err());
        assert!(split_command_words(r#"cmd trailing\"#).is_err());
    }

    #[test]
    fn resolve_precedence_and_ssh_argv() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "host = \"lore@cfg.example\"\nremote_cmd = \"/opt/lored --db /srv/lore.db\"\n",
        )
        .unwrap();

        // 1. Config file alone.
        let target = resolve_transport_target(Some(&cfg_path), None, None).unwrap();
        assert_eq!(
            target,
            TransportTarget::Ssh {
                host: "lore@cfg.example".to_string(),
                remote_cmd: Some("/opt/lored --db /srv/lore.db".to_string()),
            }
        );
        let cmd = target.to_command();
        assert_eq!(cmd.get_program(), OsStr::new("ssh"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("lore@cfg.example"),
                OsStr::new("/opt/lored --db /srv/lore.db"),
            ]
        );

        // 2. LORE_HOST overrides config.toml host.
        let target =
            resolve_transport_target(Some(&cfg_path), None, Some("alice@env.example")).unwrap();
        assert_eq!(
            target,
            TransportTarget::Ssh {
                host: "alice@env.example".to_string(),
                remote_cmd: Some("/opt/lored --db /srv/lore.db".to_string()),
            }
        );

        // 3. Default remote_cmd when absent.
        let target = resolve_transport_target(None, None, Some("bob@vps.example")).unwrap();
        let cmd = target.to_command();
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("bob@vps.example"),
                OsStr::new("lored"),
            ]
        );

        // 4. LORE_LOCAL_CMD wins over both LORE_HOST and config.toml.
        let target = resolve_transport_target(
            Some(&cfg_path),
            Some("/bin/lored --db '/tmp/test db.sqlite' --user dev"),
            Some("ignored@example"),
        )
        .unwrap();
        assert_eq!(
            target,
            TransportTarget::LocalCommand {
                program: "/bin/lored".to_string(),
                args: vec![
                    "--db".to_string(),
                    "/tmp/test db.sqlite".to_string(),
                    "--user".to_string(),
                    "dev".to_string(),
                ],
            }
        );
    }

    #[test]
    fn rejects_missing_and_option_like_hosts() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.toml");
        assert!(matches!(
            resolve_transport_target(Some(&missing), None, None),
            Err(ConfigError::MissingHost)
        ));
        assert!(matches!(
            resolve_transport_target(None, None, Some("-oProxyCommand=id")),
            Err(ConfigError::InvalidHost { .. })
        ));
        assert!(matches!(
            resolve_transport_target(None, None, Some("bad host")),
            Err(ConfigError::InvalidHost { .. })
        ));

        let bad_toml = dir.path().join("bad.toml");
        std::fs::write(&bad_toml, "host = [invalid").unwrap();
        assert!(matches!(
            resolve_transport_target(Some(&bad_toml), None, None),
            Err(ConfigError::InvalidToml { .. })
        ));
    }

    #[test]
    fn resolves_source_metadata_and_display_command() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, "host = \"lore@cfg.example\"\n").unwrap();

        let from_file = resolve_transport_target_with_source(Some(&cfg_path), None, None).unwrap();
        assert_eq!(
            from_file.source,
            TransportSource::ConfigFile(cfg_path.clone())
        );
        assert!(from_file.source.describe().contains("config.toml"));
        assert_eq!(
            from_file.target.display_command(),
            "ssh -T -o BatchMode=yes lore@cfg.example lored"
        );

        let from_env =
            resolve_transport_target_with_source(Some(&cfg_path), None, Some("alice@env")).unwrap();
        assert_eq!(from_env.source, TransportSource::HostEnv);
        assert_eq!(from_env.source.describe(), "LORE_HOST");

        let from_local =
            resolve_transport_target_with_source(Some(&cfg_path), Some("lored --user dev"), None)
                .unwrap();
        assert_eq!(from_local.source, TransportSource::LocalCommandEnv);
        assert_eq!(from_local.source.describe(), "LORE_LOCAL_CMD");
        assert_eq!(from_local.target.display_command(), "lored --user dev");
    }
}
