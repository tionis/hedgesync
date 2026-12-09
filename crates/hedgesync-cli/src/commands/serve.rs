//! serve: an HTTP endpoint for writing into notes, so that scripts, Home
//! Assistant, CI or a phone shortcut can append to a note with one request.
//!
//! Only notes given with --note are reachable, by their names. Each note has
//! a task that owns its live session (opened on the first request, kept
//! open) and applies requests one at a time, so edits merge with what people
//! type at the same moment.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use clap::Args;
use hedgesync_core::note_ref::NoteRef;
use hedgesync_core::tokio_client::{AsyncClient, AsyncSession};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::commands::settings::{local_time, now_ms};
use crate::context::{note_arg, read_only_reason, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};
use crate::sections;

/// Largest request body accepted.
const MAX_BODY: usize = 1024 * 1024;

/// An HTTP endpoint for writing into notes (webhooks, scripts)
#[derive(Args)]
#[command(after_help = "Lets scripts, webhooks (Home Assistant, CI, monitoring) or a phone shortcut write
into notes with one HTTP request. Only the notes given with --note can be
reached, by their names. Edits are live: they merge with what people type and
show up in their editors at once.

ENDPOINTS:
  GET  /                          The note names
  GET  /notes/<name>              The note's text
  POST /notes/<name>/append       Add the body as new lines at the end
  POST /notes/<name>/prepend      Add the body at the start
  PUT  /notes/<name>              Replace the note's text

  Query: section=<heading> appends to (or, with PUT, replaces) that section
  instead of the whole note; stamp=1 puts the time in front (\"- 14:02 ...\").
  The body is plain text, JSON {\"text\": \"...\"} or a form field text=...

SECURITY:
  Requests need the token, as \"Authorization: Bearer <token>\" or ?token=.
  Without a token the server only listens on a loopback address (no token
  needed there); another --host requires one. Anyone with the token can write
  to the listed notes.

EXAMPLES:
  hedgesync serve --note ops=https://md.example.com/abc --token \"$TOKEN\" --host 0.0.0.0
  curl -H \"Authorization: Bearer $TOKEN\" --data-binary '- deploy finished' \\
    'http://box:8787/notes/ops/append?section=Timeline&stamp=1'")]
pub struct Serve {
    /// A note to serve, as NAME=URL (repeatable; a bare URL is named by its ID)
    #[arg(short, long = "note", value_name = "NAME=URL", required = true)]
    notes: Vec<String>,
    /// The port (0 picks a free one)
    #[arg(short, long, default_value_t = 8787)]
    port: u16,
    /// The address to listen on
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// The token requests need
    #[arg(long, env = "HEDGESYNC_SERVE_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

/// `name=url`, or a bare URL named by its note ID.
pub fn parse_note(spec: &str) -> Result<(String, NoteRef)> {
    let named = spec.split_once('=').filter(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
    });
    let url = named.map_or(spec, |(_, u)| u);
    let note = note_arg(url).map_err(|e| {
        CliError::new(format!("Invalid --note \"{spec}\": {}", e.message)).hint("Use --note <name>=<note-url>")
    })?;
    Ok((named.map_or_else(|| note.note_id.clone(), |(n, _)| n.to_owned()), note))
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn host_only(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    }
}

/// The time ("14:02") after a list marker, if any, at the start of the text.
pub fn stamped(text: &str, time: &str) -> String {
    let re = regex::Regex::new(r"^(\s*(?:[-*+]|\d+\.)\s+)?").unwrap();
    let n = re.find(text).map_or(0, |m| m.end());
    format!("{}{time} {}", &text[..n], &text[n..])
}

pub struct HttpError {
    status: StatusCode,
    body: Value,
}

impl HttpError {
    fn new(status: StatusCode, error: impl Into<String>) -> Self {
        HttpError { status, body: json!({ "ok": false, "error": error.into() }) }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.status, axum::Json(self.body)).into_response()
    }
}

/// A request's text: text/plain as is, JSON {"text": ...} (or a string), or a form field text=...
pub fn body_text(body: &[u8], content_type: &str) -> std::result::Result<String, HttpError> {
    let bad = |m: &str| HttpError::new(StatusCode::BAD_REQUEST, m);
    let ct = content_type.to_lowercase();
    if ct.contains("application/json") {
        let v: Value = serde_json::from_slice(body).map_err(|_| bad("Invalid JSON"))?;
        return match v {
            Value::String(s) => Ok(s),
            Value::Object(m) => m
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| bad("JSON body needs a \"text\" field")),
            _ => Err(bad("JSON body needs a \"text\" field")),
        };
    }
    if ct.contains("application/x-www-form-urlencoded") {
        return url::form_urlencoded::parse(body)
            .find(|(k, _)| k == "text")
            .map(|(_, v)| v.into_owned())
            .ok_or_else(|| bad("Form body needs a \"text\" field"));
    }
    String::from_utf8(body.to_vec()).map_err(|_| bad("The body is not UTF-8"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Get,
    Replace,
    Append,
    Prepend,
}

struct Request {
    action: Action,
    text: String,
    section: Option<String>,
    reply: oneshot::Sender<std::result::Result<String, HttpError>>,
}

/// The new text of a note for a request.
fn apply(doc: &str, action: Action, text: &str, section: Option<&str>) -> std::result::Result<String, HttpError> {
    let lines = format!("{}\n", text.trim_end_matches('\n'));
    if let Some(name) = section {
        let s = sections::find(doc, name)
            .ok_or_else(|| HttpError::new(StatusCode::NOT_FOUND, format!("No section \"{name}\" in the note")))?;
        return Ok(match action {
            Action::Replace => sections::replace(doc, &s, text),
            Action::Append => sections::append(doc, &s, text),
            _ => sections::prepend(doc, &s, text),
        });
    }
    Ok(match action {
        Action::Replace => text.to_owned(),
        Action::Append => {
            let sep = if doc.is_empty() || doc.ends_with('\n') { "" } else { "\n" };
            format!("{doc}{sep}{lines}")
        }
        _ => format!("{lines}{doc}"),
    })
}

fn session_error(e: hedgesync_core::Error) -> HttpError {
    let status = match e.kind() {
        hedgesync_core::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        hedgesync_core::ErrorKind::Forbidden | hedgesync_core::ErrorKind::Unauthorized => StatusCode::FORBIDDEN,
        _ => StatusCode::BAD_GATEWAY,
    };
    HttpError::new(status, e.to_string())
}

/// Owns a note's session and applies its requests in order.
async fn note_task(client: AsyncClient, note: NoteRef, mut rx: mpsc::Receiver<Request>) {
    let mut live: Option<AsyncSession> = None;
    loop {
        let req = tokio::select! {
            req = rx.recv() => match req {
                Some(r) => r,
                None => break,
            },
            event = async { live.as_mut().unwrap().next_event().await }, if live.is_some() => {
                // A session that stopped is opened again by the next request.
                if matches!(event, Err(_) | Ok(hedgesync_core::Event::Stopped(_))) {
                    live = None;
                }
                continue;
            }
        };
        if live.is_none() {
            match client.open(&note.note_id).await {
                Ok(l) => live = Some(l),
                Err(e) => {
                    let _ = req.reply.send(Err(session_error(e)));
                    continue;
                }
            }
        }
        let l = live.as_mut().unwrap();
        let result = handle(l, &req).await;
        let _ = req.reply.send(result);
    }
    if let Some(l) = live.as_mut() {
        let _ = l.flush(ACK_TIMEOUT).await;
    }
}

async fn handle(live: &mut AsyncSession, req: &Request) -> std::result::Result<String, HttpError> {
    if req.action == Action::Get {
        return Ok(live.text().to_owned());
    }
    if !live.can_edit() {
        let permission = live.note_info().permission.clone();
        let mut body =
            json!({ "ok": false, "error": format!("No edit permission for this note (permission: {permission})") });
        if let Some(h) = read_only_reason(&permission, live.server_url()) {
            body["hint"] = json!(h);
        }
        return Err(HttpError { status: StatusCode::FORBIDDEN, body });
    }
    let updated = apply(live.text(), req.action, &req.text, req.section.as_deref())?;
    live.set_text(&updated).map_err(session_error)?;
    live.flush(ACK_TIMEOUT).await.map_err(session_error)?;
    Ok(updated)
}

struct Shared {
    ctx: Context,
    token: Option<String>,
    names: Vec<String>,
    notes: BTreeMap<String, mpsc::Sender<Request>>,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn route(
    State(shared): State<Arc<Shared>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    let query: Vec<(String, String)> =
        uri.query().map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect()).unwrap_or_default();
    let param = |k: &str| query.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    if let Some(token) = &shared.token {
        let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
        let bearer = auth.get(..7).filter(|p| p.eq_ignore_ascii_case("bearer ")).map(|_| auth[7..].trim());
        let given = bearer.filter(|b| !b.is_empty()).map(str::to_owned).or_else(|| param("token")).unwrap_or_default();
        if !constant_time_eq(given.as_bytes(), token.as_bytes()) {
            return Err(HttpError::new(StatusCode::UNAUTHORIZED, "Missing or wrong token"));
        }
    } else {
        // Without a token, reject foreign Host / browser cross-site requests.
        if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
            if !is_loopback(host_only(host)) {
                return Err(HttpError::new(StatusCode::FORBIDDEN, "Foreign Host header"));
            }
        }
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let ok = url::Url::parse(origin).ok().and_then(|u| u.host_str().map(is_loopback)).unwrap_or(false);
            if !ok {
                return Err(HttpError::new(StatusCode::FORBIDDEN, "Cross-origin requests are not allowed"));
            }
        }
        if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if !matches!(site, "same-origin" | "same-site" | "none") {
                return Err(HttpError::new(StatusCode::FORBIDDEN, "Cross-site requests are not allowed"));
            }
        }
    }
    let parts: Vec<String> = uri.path().split('/').filter(|p| !p.is_empty()).map(percent_decode).collect();
    if parts.is_empty() && method == Method::GET {
        return Ok(axum::Json(json!({ "ok": true, "notes": shared.names })).into_response());
    }
    if parts.first().map(String::as_str) != Some("notes") || parts.len() < 2 || parts.len() > 3 {
        return Err(HttpError::new(StatusCode::NOT_FOUND, "Not found"));
    }
    let Some(tx) = shared.notes.get(&parts[1]) else {
        return Err(HttpError {
            status: StatusCode::NOT_FOUND,
            body: json!({ "ok": false, "error": format!("No note named \"{}\"", parts[1]), "notes": shared.names }),
        });
    };
    let action = match (parts.get(2).map(String::as_str), &method) {
        (None, &Method::GET) => Action::Get,
        (None | Some("replace"), &Method::PUT) => Action::Replace,
        (Some("append"), &Method::POST) => Action::Append,
        (Some("prepend"), &Method::POST) => Action::Prepend,
        _ => {
            return Err(HttpError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("{method} {} is not supported", uri.path()),
            ))
        }
    };
    let mut text = String::new();
    if action != Action::Get {
        let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        text = body_text(&body, ct)?;
        if param("stamp").as_deref() == Some("1") {
            text = stamped(&text, &local_time(now_ms(), "%H:%M"));
        }
    }
    let section = param("section").filter(|s| !s.is_empty());
    let (reply, rx) = oneshot::channel();
    let len = text.chars().count();
    let what = match action {
        Action::Get => "get",
        Action::Replace => "replace",
        Action::Append => "append",
        Action::Prepend => "prepend",
    };
    tx.send(Request { action, text, section: section.clone(), reply })
        .await
        .map_err(|_| HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "Shutting down"))?;
    let result =
        rx.await.map_err(|_| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "The note's session ended"))??;
    if action == Action::Get {
        return Ok(([(header::CONTENT_TYPE, "text/markdown; charset=utf-8")], result).into_response());
    }
    let ctx = &shared.ctx;
    let in_section = section.map(|s| format!(" § {s}")).unwrap_or_default();
    ctx.info(&format!(
        "{} {method} {}{in_section} {what} ({len} characters)",
        ctx.paint("2", &local_time(now_ms(), "%H:%M:%S")),
        parts[1]
    ));
    Ok(axum::Json(json!({ "ok": true, "length": result.chars().count() })).into_response())
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map_or_else(|| s.to_owned(), |(_, v)| v.into_owned())
}

impl Serve {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(self.run_async(ctx))
    }

    async fn run_async(self, ctx: &Context) -> Result<()> {
        let parsed = self.notes.iter().map(|s| parse_note(s)).collect::<Result<Vec<_>>>()?;
        let token = self.token.filter(|t| !t.is_empty());
        if token.is_none() && !is_loopback(&self.host) {
            return Err(CliError::new(format!("Listening on {} needs a token", self.host))
                .hint("Pass --token <t> or set HEDGESYNC_SERVE_TOKEN."));
        }
        let mut notes = BTreeMap::new();
        let mut tasks = Vec::new();
        let mut names = Vec::new();
        for (name, note) in parsed {
            if notes.contains_key(&name) {
                return Err(CliError::new(format!("Two --note entries are named \"{name}\"")));
            }
            let (tx, rx) = mpsc::channel(64);
            let client = ctx.async_client(&note.server_url, None)?;
            tasks.push(tokio::spawn(note_task(client, note, rx)));
            notes.insert(name.clone(), tx);
            names.push(name);
        }
        let shared = Arc::new(Shared { ctx: ctx.clone(), token: token.clone(), names: names.clone(), notes });
        let app = Router::new().fallback(route).layer(DefaultBodyLimit::max(MAX_BODY)).with_state(shared.clone());
        let bare_host = self.host.trim_start_matches('[').trim_end_matches(']');
        let addr = if bare_host.contains(':') {
            format!("[{bare_host}]:{}", self.port)
        } else {
            format!("{bare_host}:{}", self.port)
        };
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| CliError::new(format!("Cannot listen on {addr}: {e}")))?;
        let port = listener.local_addr().map_or(self.port, |a| a.port());
        let shown = if bare_host.contains(':') { format!("[{bare_host}]") } else { bare_host.to_owned() };
        ctx.result(json!({ "action": "serve", "host": self.host, "port": port, "notes": names }), || {
            let extra = format!(
                "({}{}; Ctrl+C stops)",
                names.join(", "),
                if token.is_some() { "; token required" } else { "" }
            );
            ctx.info(&format!("{} http://{shown}:{port} {}", ctx.paint("32", "✓ Serving"), ctx.paint("2", &extra)));
        });
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|e| CliError::new(format!("The server failed: {e}")))?;
        // Closing the channels lets each note task flush and end.
        drop(shared);
        for t in tasks {
            let _ = t.await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_and_stamps() {
        let (name, note) = parse_note("ops=https://md.example.com/abc").unwrap();
        assert_eq!((name.as_str(), note.note_id.as_str()), ("ops", "abc"));
        assert_eq!(parse_note("https://md.example.com/abc").unwrap().0, "abc");
        assert_eq!(stamped("- deploy", "14:02"), "- 14:02 deploy");
        assert_eq!(stamped("plain", "14:02"), "14:02 plain");
    }

    #[test]
    fn bodies() {
        assert_eq!(body_text(br#"{"text":"hi"}"#, "application/json").ok().unwrap(), "hi");
        assert_eq!(body_text(b"text=a+b%21", "application/x-www-form-urlencoded").ok().unwrap(), "a b!");
        assert_eq!(body_text(b"raw", "text/plain").ok().unwrap(), "raw");
        assert!(body_text(b"{}", "application/json").is_err());
    }
}
