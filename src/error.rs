use std::fmt;

pub use ahi_agent::ErrorKind;

/// A failure a caller can show to a person. Panics are reserved for bugs.
#[derive(Debug, Clone)]
pub struct Error {
    message: String,
    kind: ErrorKind,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::Other,
        }
    }

    pub fn with_kind(message: impl Into<String>, kind: ErrorKind) -> Self {
        Self {
            message: message.into(),
            kind,
        }
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::with_kind(message, ErrorKind::Auth)
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::with_kind(message, ErrorKind::Transport)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::with_kind(message, ErrorKind::Protocol)
    }

    pub fn limit(message: impl Into<String>) -> Self {
        Self::with_kind(message, ErrorKind::Limit)
    }

    pub fn policy(message: impl Into<String>) -> Self {
        Self::with_kind(message, ErrorKind::Policy)
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
