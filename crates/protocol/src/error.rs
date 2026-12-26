use thiserror::Error;

/// Typed validation and parsing errors produced by `lore-protocol`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid item kind '{0}'; expected 'issue' or 'discussion'")]
    InvalidItemKind(String),

    #[error("invalid item status '{0}'; expected 'open' or 'closed'")]
    InvalidItemStatus(String),

    #[error("invalid commit action '{0}'; expected 'refs' or 'fixes'")]
    InvalidCommitAction(String),

    #[error("invalid digest format '{0}'; expected 'text' or 'slack-mrkdwn'")]
    InvalidDigestFormat(String),

    #[error("invalid duration '{input}': {reason}")]
    InvalidDuration { input: String, reason: &'static str },

    #[error("invalid tag '{input}': {reason}")]
    InvalidTag { input: String, reason: &'static str },

    #[error("invalid repo name '{input}': {reason}")]
    InvalidRepoName { input: String, reason: &'static str },

    #[error("invalid repo-relative path '{input}': {reason}")]
    InvalidRepoPath { input: String, reason: &'static str },

    #[error("invalid @ref spec '{input}': {reason}")]
    InvalidRefSpec { input: String, reason: &'static str },

    #[error("invalid code ref: {reason}")]
    InvalidCodeRef { reason: &'static str },

    #[error("code ref has {count} lines, exceeding maximum of {max}")]
    RefTooLarge { count: usize, max: usize },

    #[error("code ref out of range for '{path}': {detail}")]
    CodeRefOutOfRange { path: String, detail: String },

    #[error("invalid hook push request: {reason}")]
    InvalidHookPush { reason: String },
}
