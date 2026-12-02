//! `hedgesync mcp --http`: the MCP server over Streamable HTTP, at /mcp.
//!
//! Ways in:
//! - no authentication, only on a loopback address (other local programs can
//!   connect; browsers can't, thanks to host and origin checks),
//! - a fixed bearer token (--token), for scripts and single-user setups,
//! - OAuth 2.1 (--owner), with people signing in through IndieAuth; the
//!   token's scopes pick the tool groups an agent gets.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::server::{Scopes, Server};
use super::tools::{Group, Tools};

pub struct HttpOptions {
    pub host: String,
    pub port: u16,
    /// Where clients reach the server (an origin); default http://<host>:<port>.
    pub public_url: Option<String>,
    /// A fixed bearer token.
    pub token: Option<String>,
    /// Tool groups on offer.
    pub groups: Vec<Group>,
}

pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// "8788", "0.0.0.0:8788" or "[::1]:8788" to host and port.
pub fn parse_listen(spec: &str) -> Option<(String, u16)> {
    let spec = spec.trim();
    let (host, port) = if let Some(rest) = spec.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        (h.to_owned(), p)
    } else if let Some((h, p)) = spec.rsplit_once(':') {
        if h.contains(':') {
            return None;
        }
        (h.to_owned(), p)
    } else {
        ("127.0.0.1".to_owned(), spec)
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port.parse().ok()?))
}

#[derive(Clone)]
enum Auth {
    /// Loopback only, checked by host and origin.
    None,
    Token(Arc<str>),
}

#[derive(Clone)]
struct Gate {
    auth: Auth,
    groups: Vec<Group>,
}

/// Constant-time comparison, so the token can't be guessed byte by byte.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer(req: &Request) -> Option<&str> {
    let value = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

fn unauthorized(description: &str) -> Response {
    let body = json!({ "error": "invalid_token", "error_description": description }).to_string();
    let mut r = (StatusCode::UNAUTHORIZED, [(header::CONTENT_TYPE, "application/json")], body).into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer error=\"invalid_token\""));
    r
}

/// Checks the request's credentials and records which tools it may use.
async fn gate(State(gate): State<Gate>, mut req: Request, next: Next) -> Response {
    match &gate.auth {
        Auth::None => {}
        Auth::Token(expected) => {
            if !bearer(&req).is_some_and(|t| same(t.as_bytes(), expected.as_bytes())) {
                return unauthorized("Pass the server's token as a bearer token");
            }
        }
    }
    req.extensions_mut().insert(Scopes(gate.groups.clone()));
    next.run(req).await
}

pub struct Running {
    /// The MCP endpoint, as clients reach it.
    pub url: String,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    pub async fn close(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

/// Listen and serve until closed.
pub async fn serve(tools: Arc<Tools>, options: HttpOptions) -> Result<Running, String> {
    let listener = tokio::net::TcpListener::bind((options.host.as_str(), options.port))
        .await
        .map_err(|e| format!("Cannot listen on {}:{}: {e}", options.host, options.port))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let host_part = if options.host.contains(':') { format!("[{}]", options.host) } else { options.host.clone() };
    let public = options.public_url.clone().unwrap_or_else(|| format!("http://{host_part}:{port}"));
    let base =
        url::Url::parse(public.trim_end_matches('/')).map_err(|_| format!("Invalid --public-url \"{public}\""))?;
    if base.path() != "/" || base.query().is_some() {
        return Err("--public-url must be an origin, such as https://mcp.example.com (no path)".into());
    }
    let origin = base.origin().ascii_serialization();
    let resource = format!("{origin}/mcp");

    let auth = match &options.token {
        Some(t) => Auth::Token(t.as_str().into()),
        None => Auth::None,
    };
    let stop = CancellationToken::new();
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_cancellation_token(stop.child_token());
    config = match auth {
        // Without authentication a web page could reach a loopback server
        // through DNS rebinding or a cross-site request: only our own host
        // names and origins.
        Auth::None => {
            let mut hosts: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into(), "[::1]".into()];
            hosts.extend(base.host_str().map(str::to_owned));
            hosts.push(options.host.clone());
            config.with_allowed_hosts(hosts).with_allowed_origins([
                "http://localhost:*",
                "http://127.0.0.1:*",
                "http://[::1]:*",
                origin.as_str(),
            ])
        }
        _ => config.disable_allowed_hosts(),
    };
    let server_tools = tools.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Server::new(server_tools.clone(), None, true)),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let gate_state = Gate { auth, groups: options.groups.clone() };
    let welcome = format!("hedgesync MCP server. Connect your agent to {resource}\n");
    let app = Router::new()
        .nest_service("/mcp", mcp)
        .layer(axum::middleware::from_fn_with_state(gate_state, gate))
        .route("/", get(move || async move { ([(header::CONTENT_TYPE, "text/plain")], welcome) }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "Not found\n") });
    let shutdown = stop.clone();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).with_graceful_shutdown(async move { shutdown.cancelled().await }).await;
    });
    Ok(Running { url: resource, stop, task })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_specs() {
        assert_eq!(parse_listen("8788"), Some(("127.0.0.1".into(), 8788)));
        assert_eq!(parse_listen("0.0.0.0:80"), Some(("0.0.0.0".into(), 80)));
        assert_eq!(parse_listen("[::1]:9"), Some(("::1".into(), 9)));
        assert_eq!(parse_listen("::1:9"), None);
        assert_eq!(parse_listen("70000"), None);
        assert_eq!(parse_listen("x"), None);
    }

    #[test]
    fn loopback_hosts() {
        assert!(is_loopback("127.0.0.1") && is_loopback("localhost") && is_loopback("::1") && is_loopback("[::1]"));
        assert!(!is_loopback("0.0.0.0") && !is_loopback("example.com"));
    }
}
