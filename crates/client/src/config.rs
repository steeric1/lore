//! Client configuration and transport command construction.
//!
//! # Precedence
//! 1. `LORE_LOCAL_CMD` (bypasses SSH and spawns the command directly for local tests/dev;
//!    ignores `LORE_SSH_CONFIG`).
//! 2. `LORE_HOST` (overrides `host` in `config.toml`).
//! 3. Config file at `$LORE_CONFIG`, `$XDG_CONFIG_HOME/lore/config.toml`, or
//!    `$HOME/.config/lore/config.toml` (on Windows, falls back to
//!    `%APPDATA%\lore\config.toml`, `$HOME/.config/lore/config.toml`, and
//!    `%USERPROFILE%\.config\lore\config.toml`).
//!
//! For SSH targets, optional `LORE_SSH_CONFIG` passes `-F <path>` to `ssh` after validating that
//! the path points to an existing, readable file.
//!
//! # SSH Invariant
//! SSH targets always invoke `ssh -T -o BatchMode=yes [-F <path>] <host> <remote_cmd>` so no PTY is
//! allocated and authentication prompts fail fast instead of hanging the client.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::error::ConfigError;
use crate::git::{OriginPolicySource, normalize_origin_hosts};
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
    pub allowed_origin_hosts: Vec<String>,
}

impl ResolvedTransport {
    /// Formats the startup verbose log line describing config resolution and exact argv.
    pub fn describe_config_log(&self) -> String {
        match &self.target {
            TransportTarget::Ssh {
                ssh_config: Some(path),
                ..
            } => format!(
                "config: {} + LORE_SSH_CONFIG ('{}') -> {}",
                self.source.describe(),
                path.display(),
                self.target.display_command()
            ),
            _ => format!(
                "config: {} -> {}",
                self.source.describe(),
                self.target.display_command()
            ),
        }
    }
}

/// Default remote command invoked over SSH when `remote_cmd` is unset.
pub const DEFAULT_REMOTE_CMD: &str = "lored";

/// On-disk TOML configuration (`~/.config/lore/config.toml`).
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
pub struct FileConfig {
    pub host: Option<String>,
    pub remote_cmd: Option<String>,
    #[serde(default)]
    pub allowed_origin_hosts: Vec<String>,
}

/// Returns the active `allowed_origin_hosts` policy and its source.
///
/// Server-advertised hosts (from `hello_ok`) override client `config.toml` when non-empty.
pub fn effective_allowed_origin_hosts<'a>(
    server_hosts: &'a [String],
    client_hosts: &'a [String],
) -> (&'a [String], OriginPolicySource) {
    if !server_hosts.is_empty() {
        (server_hosts, OriginPolicySource::Server)
    } else {
        (client_hosts, OriginPolicySource::Client)
    }
}

/// Resolved destination used to spawn a `lored` NDJSON session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportTarget {
    Ssh {
        host: String,
        remote_cmd: Option<String>,
        ssh_config: Option<PathBuf>,
    },
    LocalCommand {
        program: String,
        args: Vec<String>,
    },
}

impl TransportTarget {
    /// Builds the `std::process::Command` for this target.
    ///
    /// For SSH targets, always passes `-T`, `-o BatchMode=yes`, and optional `-F <ssh_config>`
    /// before `<host>` and `<remote_cmd>`.
    pub fn to_command(&self) -> Command {
        match self {
            Self::Ssh {
                host,
                remote_cmd,
                ssh_config,
            } => {
                let mut cmd = Command::new("ssh");
                cmd.args(["-T", "-o", "BatchMode=yes"]);
                if let Some(config_path) = ssh_config {
                    cmd.arg("-F").arg(config_path);
                }
                cmd.args([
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

    /// Returns the explicit `LORE_SSH_CONFIG` path when configured on an SSH target.
    pub fn ssh_config_path(&self) -> Option<&Path> {
        match self {
            Self::Ssh { ssh_config, .. } => ssh_config.as_deref(),
            Self::LocalCommand { .. } => None,
        }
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

/// Resolves the default config file path from explicit environment values.
///
/// Precedence:
/// 1. `LORE_CONFIG`
/// 2. `XDG_CONFIG_HOME/lore/config.toml`
/// 3. On Unix: `HOME/.config/lore/config.toml`.
///    On Windows: the first existing file among `APPDATA\lore\config.toml`,
///    `HOME/.config/lore/config.toml`, and `USERPROFILE\.config\lore\config.toml`,
///    falling back to the first non-empty candidate if none exist yet.
fn resolve_default_config_path_with_exists<F>(
    lore_config: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    appdata: Option<&OsStr>,
    userprofile: Option<&OsStr>,
    is_windows: bool,
    exists: F,
) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    if let Some(explicit) = lore_config.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("lore").join("config.toml"));
    }

    if !is_windows {
        return home.filter(|v| !v.is_empty()).map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("lore")
                .join("config.toml")
        });
    }

    let mut candidates = Vec::with_capacity(3);
    if let Some(ad) = appdata.filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(ad).join("lore").join("config.toml"));
    }
    if let Some(h) = home.filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(h)
                .join(".config")
                .join("lore")
                .join("config.toml"),
        );
    }
    if let Some(up) = userprofile.filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(up)
                .join(".config")
                .join("lore")
                .join("config.toml"),
        );
    }

    candidates
        .iter()
        .find(|path| exists(path))
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

/// Returns the default config file path using `$LORE_CONFIG`, `$XDG_CONFIG_HOME`, `$HOME`,
/// and (on Windows) `%APPDATA%` / `%USERPROFILE%`.
pub fn default_config_path() -> Option<PathBuf> {
    let lore_config = std::env::var_os("LORE_CONFIG");
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let (appdata, userprofile) = (std::env::var_os("APPDATA"), std::env::var_os("USERPROFILE"));
    #[cfg(not(windows))]
    let (appdata, userprofile): (Option<std::ffi::OsString>, Option<std::ffi::OsString>) =
        (None, None);

    resolve_default_config_path_with_exists(
        lore_config.as_deref(),
        xdg_config_home.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        userprofile.as_deref(),
        cfg!(windows),
        |p| p.is_file(),
    )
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

fn validate_ssh_config_path(raw: &str) -> Result<PathBuf, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidSshConfig {
            path: raw.to_string(),
            reason: "path cannot be empty (unset LORE_SSH_CONFIG to use the default SSH config)"
                .to_string(),
        });
    }

    let path = PathBuf::from(trimmed);
    let meta = std::fs::metadata(&path).map_err(|err| {
        let reason = if err.kind() == std::io::ErrorKind::NotFound {
            "file does not exist".to_string()
        } else {
            err.to_string()
        };
        ConfigError::InvalidSshConfig {
            path: raw.to_string(),
            reason,
        }
    })?;

    if meta.is_dir() {
        return Err(ConfigError::InvalidSshConfig {
            path: raw.to_string(),
            reason: "path is a directory, expected a file".to_string(),
        });
    }

    std::fs::File::open(&path).map_err(|err| ConfigError::InvalidSshConfig {
        path: raw.to_string(),
        reason: format!("file is not readable: {err}"),
    })?;

    Ok(path)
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
    env_ssh_config: Option<&str>,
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
        let allowed_origin_hosts = config_path
            .and_then(|path| read_file_config(path).ok())
            .map(|cfg| normalize_origin_hosts(cfg.allowed_origin_hosts))
            .unwrap_or_default();
        return Ok(ResolvedTransport {
            target: TransportTarget::LocalCommand {
                program: program.clone(),
                args: args.to_vec(),
            },
            source: TransportSource::LocalCommandEnv,
            allowed_origin_hosts,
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
    let ssh_config = env_ssh_config.map(validate_ssh_config_path).transpose()?;
    let allowed_origin_hosts = normalize_origin_hosts(file_cfg.allowed_origin_hosts);

    Ok(ResolvedTransport {
        target: TransportTarget::Ssh {
            host,
            remote_cmd,
            ssh_config,
        },
        source,
        allowed_origin_hosts,
    })
}

/// Resolves the transport target from explicit inputs for deterministic testing.
pub fn resolve_transport_target(
    config_path: Option<&Path>,
    env_local_cmd: Option<&str>,
    env_host: Option<&str>,
    env_ssh_config: Option<&str>,
) -> Result<TransportTarget, ConfigError> {
    resolve_transport_target_with_source(config_path, env_local_cmd, env_host, env_ssh_config)
        .map(|r| r.target)
}

/// Loads the transport target and its winning source from the current process environment.
pub fn load_transport_target_with_source() -> Result<ResolvedTransport, ConfigError> {
    let config_path = default_config_path();
    let local_cmd = std::env::var("LORE_LOCAL_CMD").ok();
    let env_host = std::env::var("LORE_HOST").ok();
    let env_ssh_config = match std::env::var("LORE_SSH_CONFIG") {
        Ok(val) => Some(val),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(raw)) => {
            return Err(ConfigError::InvalidSshConfig {
                path: raw.to_string_lossy().into_owned(),
                reason: "path is not valid UTF-8".to_string(),
            });
        }
    };
    resolve_transport_target_with_source(
        config_path.as_deref(),
        local_cmd.as_deref(),
        env_host.as_deref(),
        env_ssh_config.as_deref(),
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
        let target = resolve_transport_target(Some(&cfg_path), None, None, None).unwrap();
        assert_eq!(
            target,
            TransportTarget::Ssh {
                host: "lore@cfg.example".to_string(),
                remote_cmd: Some("/opt/lored --db /srv/lore.db".to_string()),
                ssh_config: None,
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
            resolve_transport_target(Some(&cfg_path), None, Some("alice@env.example"), None)
                .unwrap();
        assert_eq!(
            target,
            TransportTarget::Ssh {
                host: "alice@env.example".to_string(),
                remote_cmd: Some("/opt/lored --db /srv/lore.db".to_string()),
                ssh_config: None,
            }
        );

        // 3. Default remote_cmd when absent.
        let target = resolve_transport_target(None, None, Some("bob@vps.example"), None).unwrap();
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

        // 4. LORE_SSH_CONFIG passes -F <path> before <host> (including paths with spaces).
        let ssh_cfg = dir.path().join("my ssh config");
        std::fs::write(&ssh_cfg, "Host *\n").unwrap();
        let target = resolve_transport_target(
            Some(&cfg_path),
            None,
            Some("alice@env.example"),
            Some(&ssh_cfg.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(
            target,
            TransportTarget::Ssh {
                host: "alice@env.example".to_string(),
                remote_cmd: Some("/opt/lored --db /srv/lore.db".to_string()),
                ssh_config: Some(ssh_cfg.clone()),
            }
        );
        let cmd = target.to_command();
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-T"),
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("-F"),
                ssh_cfg.as_os_str(),
                OsStr::new("alice@env.example"),
                OsStr::new("/opt/lored --db /srv/lore.db"),
            ]
        );

        // 5. LORE_LOCAL_CMD wins over LORE_HOST, config.toml, and even invalid LORE_SSH_CONFIG.
        let target = resolve_transport_target(
            Some(&cfg_path),
            Some("/bin/lored --db '/tmp/test db.sqlite' --user dev"),
            Some("ignored@example"),
            Some("/nonexistent/ignored_ssh_config"),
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
    fn rejects_invalid_ssh_config_paths() {
        let dir = TempDir::new().unwrap();

        for empty in ["", "   \t  "] {
            match resolve_transport_target(None, None, Some("alice@env"), Some(empty)) {
                Err(ConfigError::InvalidSshConfig { reason, .. }) => {
                    assert!(reason.contains("cannot be empty"), "reason={reason:?}");
                }
                other => panic!("expected InvalidSshConfig for {empty:?}, got {other:?}"),
            }
        }

        let missing = dir.path().join("does-not-exist");
        match resolve_transport_target(
            None,
            None,
            Some("alice@env"),
            Some(&missing.to_string_lossy()),
        ) {
            Err(ConfigError::InvalidSshConfig { reason, .. }) => {
                assert!(reason.contains("does not exist"), "reason={reason:?}");
            }
            other => panic!("expected InvalidSshConfig for missing file, got {other:?}"),
        }

        match resolve_transport_target(
            None,
            None,
            Some("alice@env"),
            Some(&dir.path().to_string_lossy()),
        ) {
            Err(ConfigError::InvalidSshConfig { reason, .. }) => {
                assert!(reason.contains("directory"), "reason={reason:?}");
            }
            other => panic!("expected InvalidSshConfig for directory, got {other:?}"),
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = dir.path().join("unreadable_ssh_config");
            std::fs::write(&unreadable, "Host *\n").unwrap();
            let mut perms = std::fs::metadata(&unreadable).unwrap().permissions();
            perms.set_mode(0o000);
            std::fs::set_permissions(&unreadable, perms).unwrap();

            // Skip assertion only when running with privileges that can still open 0000 files.
            if std::fs::File::open(&unreadable).is_err() {
                match resolve_transport_target(
                    None,
                    None,
                    Some("alice@env"),
                    Some(&unreadable.to_string_lossy()),
                ) {
                    Err(ConfigError::InvalidSshConfig { reason, .. }) => {
                        assert!(reason.contains("not readable"), "reason={reason:?}");
                    }
                    other => panic!("expected InvalidSshConfig for unreadable, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn rejects_missing_and_option_like_hosts() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.toml");
        assert!(matches!(
            resolve_transport_target(Some(&missing), None, None, None),
            Err(ConfigError::MissingHost)
        ));
        assert!(matches!(
            resolve_transport_target(None, None, Some("-oProxyCommand=id"), None),
            Err(ConfigError::InvalidHost { .. })
        ));
        assert!(matches!(
            resolve_transport_target(None, None, Some("bad host"), None),
            Err(ConfigError::InvalidHost { .. })
        ));

        let bad_toml = dir.path().join("bad.toml");
        std::fs::write(&bad_toml, "host = [invalid").unwrap();
        assert!(matches!(
            resolve_transport_target(Some(&bad_toml), None, None, None),
            Err(ConfigError::InvalidToml { .. })
        ));
    }

    #[test]
    fn resolves_source_metadata_and_display_command() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, "host = \"lore@cfg.example\"\n").unwrap();

        let from_file =
            resolve_transport_target_with_source(Some(&cfg_path), None, None, None).unwrap();
        assert_eq!(
            from_file.source,
            TransportSource::ConfigFile(cfg_path.clone())
        );
        assert!(from_file.source.describe().contains("config.toml"));
        assert_eq!(
            from_file.target.display_command(),
            "ssh -T -o BatchMode=yes lore@cfg.example lored"
        );
        assert_eq!(
            from_file.describe_config_log(),
            format!(
                "config: config file '{}' -> ssh -T -o BatchMode=yes lore@cfg.example lored",
                cfg_path.display()
            )
        );

        let ssh_cfg = dir.path().join("custom_ssh_config");
        std::fs::write(&ssh_cfg, "Host *\n").unwrap();
        let from_env = resolve_transport_target_with_source(
            Some(&cfg_path),
            None,
            Some("alice@env"),
            Some(&ssh_cfg.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(from_env.source, TransportSource::HostEnv);
        assert_eq!(from_env.source.describe(), "LORE_HOST");
        let expected_cmd = from_env.target.display_command();
        assert!(expected_cmd.contains("-F"), "cmd={expected_cmd:?}");
        assert!(
            expected_cmd.contains(&ssh_cfg.display().to_string()),
            "cmd={expected_cmd:?}"
        );
        assert_eq!(
            from_env.describe_config_log(),
            format!(
                "config: LORE_HOST + LORE_SSH_CONFIG ('{}') -> {expected_cmd}",
                ssh_cfg.display()
            )
        );

        let from_local = resolve_transport_target_with_source(
            Some(&cfg_path),
            Some("lored --user dev"),
            None,
            Some("/missing/ignored"),
        )
        .unwrap();
        assert_eq!(from_local.source, TransportSource::LocalCommandEnv);
        assert_eq!(from_local.source.describe(), "LORE_LOCAL_CMD");
        assert_eq!(from_local.target.display_command(), "lored --user dev");
        assert_eq!(
            from_local.describe_config_log(),
            "config: LORE_LOCAL_CMD -> lored --user dev"
        );
    }

    #[test]
    fn default_config_path_precedence_unix_and_windows() {
        let explicit = OsStr::new("/custom/lore.toml");
        let xdg = OsStr::new("/xdg");
        let home = OsStr::new("/home/dev");
        let appdata = OsStr::new("C:\\Users\\dev\\AppData\\Roaming");
        let userprofile = OsStr::new("C:\\Users\\dev");

        // Unix precedence: LORE_CONFIG > XDG_CONFIG_HOME > HOME (ignores APPDATA/USERPROFILE).
        assert_eq!(
            resolve_default_config_path_with_exists(
                Some(explicit),
                Some(xdg),
                Some(home),
                Some(appdata),
                Some(userprofile),
                false,
                |_| false,
            ),
            Some(PathBuf::from(explicit))
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                Some(OsStr::new("")),
                Some(xdg),
                Some(home),
                Some(appdata),
                Some(userprofile),
                false,
                |_| false,
            ),
            Some(PathBuf::from(xdg).join("lore").join("config.toml"))
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                Some(home),
                Some(appdata),
                Some(userprofile),
                false,
                |_| false,
            ),
            Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("lore")
                    .join("config.toml")
            )
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                None,
                Some(appdata),
                Some(userprofile),
                false,
                |_| true,
            ),
            None
        );

        // Windows precedence: LORE_CONFIG > XDG_CONFIG_HOME > first existing among APPDATA, HOME, USERPROFILE.
        assert_eq!(
            resolve_default_config_path_with_exists(
                Some(explicit),
                Some(xdg),
                Some(home),
                Some(appdata),
                Some(userprofile),
                true,
                |_| true,
            ),
            Some(PathBuf::from(explicit))
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                Some(xdg),
                Some(home),
                Some(appdata),
                Some(userprofile),
                true,
                |_| true,
            ),
            Some(PathBuf::from(xdg).join("lore").join("config.toml"))
        );

        let home_cfg = PathBuf::from(home)
            .join(".config")
            .join("lore")
            .join("config.toml");
        let up_cfg = PathBuf::from(userprofile)
            .join(".config")
            .join("lore")
            .join("config.toml");
        let appdata_cfg = PathBuf::from(appdata).join("lore").join("config.toml");

        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                Some(home),
                Some(appdata),
                Some(userprofile),
                true,
                |p| p == home_cfg,
            ),
            Some(home_cfg.clone())
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                Some(home),
                Some(appdata),
                Some(userprofile),
                true,
                |p| p == up_cfg,
            ),
            Some(up_cfg.clone())
        );

        // When none exist yet: APPDATA > HOME > USERPROFILE.
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                Some(home),
                Some(appdata),
                Some(userprofile),
                true,
                |_| false,
            ),
            Some(appdata_cfg)
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                Some(home),
                None,
                Some(userprofile),
                true,
                |_| false,
            ),
            Some(home_cfg)
        );
        assert_eq!(
            resolve_default_config_path_with_exists(
                None,
                None,
                None,
                Some(OsStr::new("")),
                Some(userprofile),
                true,
                |_| false,
            ),
            Some(up_cfg)
        );
        assert_eq!(
            resolve_default_config_path_with_exists(None, None, None, None, None, true, |_| false),
            None
        );
    }

    #[test]
    fn allowed_origin_hosts_parsing_and_effective_precedence() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "host = \"lore@cfg.example\"\nallowed_origin_hosts = [\" Git-VPS.Example.com \", \"\", \"git-vps.example.com\"]\n",
        )
        .unwrap();

        let resolved =
            resolve_transport_target_with_source(Some(&cfg_path), None, None, None).unwrap();
        assert_eq!(resolved.allowed_origin_hosts, vec!["git-vps.example.com"]);

        // Also picked up when LORE_LOCAL_CMD is set (for local testing/dev).
        let local_resolved = resolve_transport_target_with_source(
            Some(&cfg_path),
            Some("lored --user dev"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            local_resolved.allowed_origin_hosts,
            vec!["git-vps.example.com"]
        );

        let server = vec!["server.corp".to_string()];
        let client = vec!["client.corp".to_string()];
        assert_eq!(
            effective_allowed_origin_hosts(&server, &client),
            (server.as_slice(), OriginPolicySource::Server)
        );
        assert_eq!(
            effective_allowed_origin_hosts(&[], &client),
            (client.as_slice(), OriginPolicySource::Client)
        );
    }
}
