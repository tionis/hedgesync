//! What both clients (blocking and tokio) share: configuration, TLS, and
//! the websocket handshake request.

use std::sync::Arc;
use std::time::Duration;

use tungstenite::client::IntoClientRequest;

use crate::error::{Error, ErrorKind, Result};
use crate::session::Backoff;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub server_url: String,
    /// The `Cookie` header value of a signed-in session, if any. Without one
    /// the client asks the server for an anonymous session.
    pub cookie: Option<String>,
    pub http_timeout: Duration,
    pub connect_timeout: Duration,
    pub ack_timeout: Duration,
    pub reconnect: Option<Backoff>,
    pub max_note_len: Option<usize>,
    /// Extra headers for every HTTP request and the websocket handshake.
    pub headers: Vec<(String, String)>,
}

impl ClientConfig {
    pub fn new(server_url: impl Into<String>) -> Self {
        Self {
            server_url: server_url.into().trim_end_matches('/').to_owned(),
            cookie: None,
            http_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(15),
            ack_timeout: Duration::from_secs(10),
            reconnect: Some(Backoff::default()),
            max_note_len: None,
            headers: Vec::new(),
        }
    }
}

/// The websocket handshake request: the socket URL with the cookie and the
/// extra headers.
pub(crate) fn ws_request(
    url: &str,
    cookie: &str,
    headers: &[(String, String)],
) -> Result<tungstenite::handshake::client::Request> {
    let mut request =
        url.into_client_request().map_err(|e| Error::new(ErrorKind::Transport, format!("bad socket URL: {e}")))?;
    let cookie = cookie
        .parse()
        .map_err(|_| Error::new(ErrorKind::Unauthorized, "the session cookie is not a valid header value"))?;
    for (name, value) in headers {
        let name = tungstenite::http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Error::new(ErrorKind::Protocol, format!("invalid header name: {name}")))?;
        let value =
            value.parse().map_err(|_| Error::new(ErrorKind::Protocol, format!("invalid value for header {name}")))?;
        request.headers_mut().insert(name, value);
    }
    request.headers_mut().insert("cookie", cookie);
    Ok(request)
}

/// Why a websocket handshake answered with an HTTP status failed.
pub(crate) fn handshake_status_error(status: u16) -> Error {
    match status {
        400 => Error::new(
            ErrorKind::IncompatibleServer,
            "the server refused the Socket.IO 4 handshake; HedgeDoc 1.10.4 or newer is required",
        ),
        _ => crate::api::status_error(status, "open the realtime connection"),
    }
}

pub(crate) fn rustls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::new(ErrorKind::Transport, format!("could not set up TLS: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}

/// TLS for the websocket: rustls on ring with the Mozilla roots from
/// webpki-roots, the same stack reqwest's `rustls-tls` uses for HTTP.
#[cfg(feature = "blocking")]
pub(crate) fn tls_connector() -> Result<tungstenite::Connector> {
    Ok(tungstenite::Connector::Rustls(rustls_config()?))
}

pub(crate) fn http_error(e: reqwest::Error) -> Error {
    let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::Transport };
    // reqwest errors carry the URL, never headers, so no cookie leaks here.
    Error::new(kind, e.to_string())
}
