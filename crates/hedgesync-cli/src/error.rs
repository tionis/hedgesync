//! Errors as users see them: what went wrong and, where it helps, what to
//! do next. Under `--json` they are printed as `{"success": false, ...}`.

use hedgesync_core::{Error, ErrorKind};
use serde_json::{json, Value};

#[derive(Debug)]
pub struct CliError {
    pub message: String,
    pub hint: Option<String>,
    /// Extra fields for `--json` (e.g. the error kind).
    pub data: Value,
    /// The process's exit status.
    pub code: u8,
}

pub type Result<T, E = CliError> = std::result::Result<T, E>;

impl CliError {
    pub fn new(message: impl Into<String>) -> Self {
        CliError { message: message.into(), hint: None, data: json!({}), code: 1 }
    }

    /// Exit with this status and no message (e.g. an editor's own status).
    pub fn exit(code: u8) -> Self {
        CliError { code, ..CliError::silent() }
    }

    /// Exit with status 1 without another message (the command already
    /// reported what went wrong).
    pub fn silent() -> Self {
        CliError::new("")
    }

    pub fn is_silent(&self) -> bool {
        self.message.is_empty()
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn json(&self) -> Value {
        let mut v = json!({ "success": false, "error": self.message });
        if let Some(h) = &self.hint {
            v["hint"] = Value::from(h.clone());
        }
        if let Value::Object(extra) = &self.data {
            for (k, x) in extra {
                v[k] = x.clone();
            }
        }
        v
    }
}

impl From<Error> for CliError {
    fn from(e: Error) -> Self {
        let hint = match e.kind() {
            ErrorKind::Unauthorized => {
                Some("Log in with: hedgesync login <server> --from-browser firefox --save (or pass --cookie)")
            }
            ErrorKind::NotFound => Some("Check the URL and the note ID."),
            ErrorKind::IncompatibleServer => Some("hedgesync speaks HedgeDoc 1.10.4 or newer (1.x)."),
            ErrorKind::RateLimited => Some("The server is rate limiting; try again in a minute."),
            ErrorKind::Timeout | ErrorKind::Unavailable | ErrorKind::Transport => {
                Some("Check the server URL and your network connection.")
            }
            _ => None,
        };
        CliError {
            hint: hint.map(str::to_owned),
            data: json!({ "kind": e.kind().name() }),
            message: e.message,
            code: 1,
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::new(e.to_string())
    }
}
