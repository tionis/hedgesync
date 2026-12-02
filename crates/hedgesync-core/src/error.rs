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

impl ErrorKind {
    pub const ALL: [ErrorKind; 11] = [
        ErrorKind::Unauthorized,
        ErrorKind::Forbidden,
        ErrorKind::NotFound,
        ErrorKind::IncompatibleServer,
        ErrorKind::RateLimited,
        ErrorKind::Unavailable,
        ErrorKind::Protocol,
        ErrorKind::Transport,
        ErrorKind::Timeout,
        ErrorKind::TooLarge,
        ErrorKind::Cancelled,
    ];

    /// The kind as a snake_case name (`not_found`), for JSON and other
    /// languages.
    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::Unauthorized => "unauthorized",
            ErrorKind::Forbidden => "forbidden",
            ErrorKind::NotFound => "not_found",
            ErrorKind::IncompatibleServer => "incompatible_server",
            ErrorKind::RateLimited => "rate_limited",
            ErrorKind::Unavailable => "unavailable",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Transport => "transport",
            ErrorKind::Timeout => "timeout",
            ErrorKind::TooLarge => "too_large",
            ErrorKind::Cancelled => "cancelled",
        }
    }

    /// The kind with this [`name`](ErrorKind::name).
    pub fn from_name(name: &str) -> Option<ErrorKind> {
        ErrorKind::ALL.into_iter().find(|k| k.name() == name)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_names_roundtrip() {
        for kind in ErrorKind::ALL {
            assert_eq!(ErrorKind::from_name(kind.name()), Some(kind));
        }
        assert_eq!(ErrorKind::from_name("nope"), None);
    }
}
