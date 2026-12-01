//! Errors, by kind, so callers can map them to their own codes. Messages
//! never contain cookies or other credentials.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// No session, or the session expired: log in again.
    Unauthorized,
    /// Signed in but not allowed, including edits HedgeDoc silently dropped.
    Forbidden,
    NotFound,
    /// Socket.IO 2 (HedgeDoc 1.10.3 or older) or another server we can't talk to.
    IncompatibleServer,
    RateLimited,
    /// The server answered but can't serve now (5xx, maintenance).
    Unavailable,
    /// Unexpected messages, or client and server disagree about the document.
    Protocol,
    /// Network or TLS failure.
    Transport,
    Timeout,
    /// The note is larger than the caller's limit.
    TooLarge,
    /// The caller cancelled.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl From<crate::operation::OtError> for Error {
    fn from(e: crate::operation::OtError) -> Self {
        Error::new(ErrorKind::Protocol, format!("operation does not fit the document: {e}"))
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
