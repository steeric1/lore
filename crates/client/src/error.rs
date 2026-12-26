//! Typed errors for `lore-client` library modules.

use std::path::PathBuf;
use std::time::Duration;

use lore_protocol::{ErrorCode, ProtocolError};
use thiserror::Error;

/// Configuration loading and command-target resolution errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file '{path}': {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid TOML in config file '{path}': {source}")]
    InvalidToml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error(
        "no server host configured; set LORE_HOST, LORE_LOCAL_CMD, or 'host' in ~/.config/lore/config.toml"
    )]
    MissingHost,

    #[error("invalid SSH host '{host}': {reason}")]
    InvalidHost { host: String, reason: &'static str },

    #[error("invalid LORE_SSH_CONFIG '{path}': {reason}")]
    InvalidSshConfig { path: String, reason: String },

    #[error("invalid local command '{input}': {reason}")]
    InvalidLocalCommand { input: String, reason: &'static str },

    #[error("invalid timeout '{value}': {reason}")]
    InvalidTimeout { value: String, reason: String },
}

/// Errors produced by `SshClient` NDJSON transport operations.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("failed to spawn server command: {0}")]
    Spawn(#[source] std::io::Error),

    #[error("transport I/O error: {0}")]
    Io(#[source] std::io::Error),

    #[error("failed to encode request JSON: {0}")]
    Encode(#[source] serde_json::Error),

    #[error("failed to decode server response JSON: {0}")]
    Decode(#[source] serde_json::Error),

    #[error("disconnected from server{}", format_stderr_suffix(.stderr))]
    Disconnected { stderr: String },

    #[error("timed out after {}{}", format_timeout_duration(*.timeout), format_stderr_suffix(.stderr))]
    TimedOut { timeout: Duration, stderr: String },

    #[error("protocol version mismatch: {0}")]
    VersionMismatch(String),

    #[error("unexpected response payload from server")]
    UnexpectedResponse,

    #[error("response req_id mismatch: expected {expected}, got {got}")]
    ReqIdMismatch { expected: u64, got: u64 },

    #[error("server error ({code}): {message}")]
    ServerError { code: ErrorCode, message: String },
}

fn format_stderr_suffix(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(" ({trimmed})")
    }
}

/// Formats a timeout duration concisely (e.g. `"12s"`, `"250ms"`, `"1.5s"`).
pub fn format_timeout_duration(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 && timeout.as_secs() > 0 {
        format!("{}s", timeout.as_secs())
    } else if timeout < Duration::from_secs(1) {
        format!("{}ms", timeout.as_millis())
    } else {
        format!("{:.1}s", timeout.as_secs_f64())
    }
}

/// Errors produced during `@ref` parsing or local Git resolution.
#[derive(Debug, Error)]
pub enum RefError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("cannot resolve '@ref {ref_key}': local repository has no HEAD commit")]
    NoLocalHead { ref_key: String },

    #[error("failed to resolve '@ref {ref_key}': file '{path}' not found at commit '{commit}'")]
    FileNotFound {
        ref_key: String,
        path: String,
        commit: String,
    },

    #[error("failed to resolve '@ref {ref_key}': file '{path}' is not valid UTF-8")]
    NonUtf8 { ref_key: String, path: String },

    #[error("git command failed while resolving '@ref {ref_key}': {detail}")]
    Git { ref_key: String, detail: String },
}

/// Errors produced when invoking `$EDITOR` for draft creation.
#[derive(Debug, Error)]
pub enum EditorError {
    #[error("invalid editor command '{input}': {reason}")]
    InvalidCommand { input: String, reason: &'static str },

    #[error("failed to create draft file: {0}")]
    CreateDraft(#[source] std::io::Error),

    #[error("failed to launch editor '{program}' (draft preserved at '{}'): {source}", draft_path.display())]
    Spawn {
        program: String,
        draft_path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("editor '{program}' exited with {status} (draft preserved at '{}')", draft_path.display())]
    NonZeroExit {
        program: String,
        status: String,
        draft_path: PathBuf,
    },

    #[error("failed to read draft file '{}': {source}", draft_path.display())]
    ReadDraft {
        draft_path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid frontmatter ({reason}) (draft preserved at '{}')", draft_path.display())]
    FrontmatterParse { reason: String, draft_path: PathBuf },

    #[error("file not found: '{}'", path.display())]
    FileNotFound { path: PathBuf },
}
