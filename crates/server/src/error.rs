use lore_protocol::{ErrorCode, ProtocolError};
use thiserror::Error;

/// Typed errors returned by `lore-server` storage, git fallback, and dispatch layers.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{0}")]
    InvalidRequest(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("{0}")]
    RefTooLarge(String),

    #[error("{0}")]
    RefResolutionFailed(String),

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

impl From<ProtocolError> for ServerError {
    fn from(err: ProtocolError) -> Self {
        match err {
            ProtocolError::RefTooLarge { .. } => Self::RefTooLarge(err.to_string()),
            other => Self::InvalidRequest(other.to_string()),
        }
    }
}

impl ServerError {
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidRequest(_) => ErrorCode::InvalidRequest,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Forbidden(_) => ErrorCode::Forbidden,
            Self::RefTooLarge(_) => ErrorCode::RefTooLarge,
            Self::RefResolutionFailed(_) => ErrorCode::RefResolutionFailed,
            Self::Database(_) | Self::Io(_) | Self::Internal(_) => ErrorCode::InternalError,
        }
    }

    pub const fn is_internal(&self) -> bool {
        matches!(self, Self::Database(_) | Self::Io(_) | Self::Internal(_))
    }

    /// Returns a safe message suitable for sending over the NDJSON wire.
    pub fn client_message(&self) -> String {
        if self.is_internal() {
            "internal server error".to_string()
        } else {
            self.to_string()
        }
    }
}
