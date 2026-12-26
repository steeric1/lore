use lore_protocol::ErrorCode;
use thiserror::Error;

/// Configuration and validation errors produced by `lore-hook`.
#[derive(Debug, Error)]
pub enum HookConfigError {
    #[error("missing SSH target host (pass --host or set LORE_HOOK_HOST / LORE_HOOK_LOCAL_CMD)")]
    MissingHost,

    #[error("invalid SSH host '{host}': {reason}")]
    InvalidHost { host: String, reason: &'static str },

    #[error("invalid remote command '{cmd}': {reason}")]
    InvalidRemoteCmd { cmd: String, reason: &'static str },

    #[error("invalid SSH identity file '{path}': {reason}")]
    InvalidIdentity { path: String, reason: String },

    #[error("invalid SSH config file '{path}': {reason}")]
    InvalidSshConfig { path: String, reason: String },

    #[error("invalid LORE_HOOK_LOCAL_CMD '{input}': {reason}")]
    InvalidLocalCommand { input: String, reason: &'static str },

    #[error("invalid {flag} value {value}: {reason}")]
    InvalidTimeout {
        flag: &'static str,
        value: u64,
        reason: &'static str,
    },

    #[error("invalid --max-commits value {value}: must be >= 1")]
    InvalidMaxCommits { value: usize },

    #[error("invalid repository name: {0}")]
    InvalidRepo(String),

    #[error("git directory '{path}' does not exist")]
    MissingGitDir { path: String },
}

/// Transport and wire errors returned when forwarding push batches to `lored ingest-push`.
#[derive(Debug, Error)]
pub enum HookTransportError {
    #[error("failed to spawn transport process: {0}")]
    Spawn(#[source] std::io::Error),

    #[error("failed to encode hook push request: {0}")]
    Encode(String),

    #[error("failed to decode server response: {0}")]
    Decode(String),

    #[error("transport I/O error: {0}")]
    Io(#[source] std::io::Error),

    #[error("{}", format_with_stderr("transport closed unexpectedly", stderr))]
    Disconnected { stderr: String },

    #[error("{}", format_timeout_error(*timeout_secs, stderr))]
    Timeout { timeout_secs: u64, stderr: String },

    #[error("server rejected push ({code}): {message}")]
    ServerError { code: ErrorCode, message: String },

    #[error("{}", format_nonzero_exit(*status, stderr))]
    NonZeroExit { status: i32, stderr: String },
}

fn format_with_stderr(prefix: &str, stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}: {trimmed}")
    }
}

fn format_timeout_error(timeout_secs: u64, stderr: &str) -> String {
    format_with_stderr(
        &format!("transport timed out after {timeout_secs}s"),
        stderr,
    )
}

fn format_nonzero_exit(status: i32, stderr: &str) -> String {
    format_with_stderr(&format!("transport exited with status {status}"), stderr)
}
