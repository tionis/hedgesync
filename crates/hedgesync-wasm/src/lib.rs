//! hedgesync-core for JavaScript hosts (the Obsidian plugin). The host owns
//! the websocket, HTTP and timers; this owns the protocol, OT and merging.
//! Structured values cross the boundary as JSON strings (see `js/session.mjs`).

use hedgesync_core::session::Resync;
use hedgesync_core::{Action, Error, ErrorKind, Event, Session, SessionConfig, Timestamp};
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;

fn ts(now: f64) -> Timestamp {
    Timestamp::from_millis(now.max(0.0) as u64)
}

fn js_error(e: Error) -> JsError {
    JsError::new(&json!({ "kind": kind_name(e.kind()), "message": e.message }).to_string())
}

fn kind_name(kind: ErrorKind) -> &'static str {
    match kind {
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

fn parse_kind(name: &str) -> ErrorKind {
    match name {
        "unauthorized" => ErrorKind::Unauthorized,
        "forbidden" => ErrorKind::Forbidden,
        "not_found" => ErrorKind::NotFound,
        "incompatible_server" => ErrorKind::IncompatibleServer,
        "timeout" => ErrorKind::Timeout,
        "cancelled" => ErrorKind::Cancelled,
        _ => ErrorKind::Transport,
    }
}

fn error_json(e: &Error) -> Value {
    json!({ "kind": kind_name(e.kind()), "message": e.message })
}

#[wasm_bindgen]
pub struct WasmSession {
    inner: Session,
}

#[wasm_bindgen]
impl WasmSession {
    #[wasm_bindgen(constructor)]
    pub fn new(server_url: String, note_id: String, signed_in: bool, ack_timeout_ms: f64, now: f64) -> WasmSession {
        let mut config = SessionConfig::new(server_url, note_id);
        config.signed_in = signed_in;
        config.ack_timeout = std::time::Duration::from_millis(ack_timeout_ms as u64);
        WasmSession { inner: Session::new(config, ts(now)) }
    }

    #[wasm_bindgen(js_name = socketUrl)]
    pub fn socket_url(&self) -> String {
        self.inner.socket_url()
    }

    /// `{"type":"connect"}`, `{"type":"send","frame":…}`, `{"type":"close"}`, or undefined.
    #[wasm_bindgen(js_name = pollAction)]
    pub fn poll_action(&mut self) -> Option<String> {
        self.inner.poll_action().map(|a| {
            match a {
                Action::Connect => json!({ "type": "connect" }),
                Action::Send(frame) => json!({ "type": "send", "frame": frame }),
                Action::Close => json!({ "type": "close" }),
            }
            .to_string()
        })
    }

    #[wasm_bindgen(js_name = pollEvent)]
    pub fn poll_event(&mut self) -> Option<String> {
        self.inner.poll_event().map(|e| {
            match e {
                Event::Ready { revision } => json!({ "type": "ready", "revision": revision }),
                Event::Remote { client_id, operation } => {
                    json!({ "type": "remote", "clientId": client_id, "operation": operation.to_json() })
                }
                Event::Resynced(r) => json!({ "type": "resynced", "outcome": match r {
                    Resync::Reset => "reset",
                    Resync::Acked => "acked",
                    Resync::Resent => "resent",
                    Resync::Rebased => "rebased",
                    Resync::Discarded => "discarded",
                } }),
                Event::Synchronized => json!({ "type": "synchronized" }),
                Event::NoteInfo(i) => json!({
                    "type": "noteInfo", "title": i.title, "permission": i.permission, "owner": i.owner,
                }),
                Event::Disconnected { error, retry_at } => {
                    json!({ "type": "disconnected", "error": error_json(&error), "retryAt": retry_at.as_millis() })
                }
                Event::Deleted => json!({ "type": "deleted" }),
                Event::Presence => json!({ "type": "presence" }),
                Event::Stopped(error) => json!({ "type": "stopped", "error": error_json(&error) }),
            }
            .to_string()
        })
    }

    #[wasm_bindgen(js_name = nextDeadline)]
    pub fn next_deadline(&self) -> Option<f64> {
        self.inner.next_deadline().map(|t| t.as_millis() as f64)
    }

    #[wasm_bindgen(js_name = handleOpen)]
    pub fn handle_open(&mut self, now: f64) {
        self.inner.handle_open(ts(now));
    }

    #[wasm_bindgen(js_name = handleFrame)]
    pub fn handle_frame(&mut self, frame: &str, now: f64) {
        self.inner.handle_frame(frame, ts(now));
    }

    #[wasm_bindgen(js_name = handleClose)]
    pub fn handle_close(&mut self, kind: &str, message: String, now: f64) {
        self.inner.handle_close(Error::new(parse_kind(kind), message), ts(now));
    }

    #[wasm_bindgen(js_name = handleTimeout)]
    pub fn handle_timeout(&mut self, now: f64) {
        self.inner.handle_timeout(ts(now));
    }

    pub fn stop(&mut self) {
        self.inner.stop_by_caller();
    }

    pub fn text(&self) -> String {
        self.inner.text().to_owned()
    }

    pub fn revision(&self) -> f64 {
        self.inner.revision() as f64
    }

    #[wasm_bindgen(js_name = isSynchronized)]
    pub fn is_synchronized(&self) -> bool {
        self.inner.is_synchronized()
    }

    #[wasm_bindgen(js_name = setText)]
    pub fn set_text(&mut self, text: &str, now: f64) -> Result<(), JsError> {
        self.inner.set_text(text, ts(now)).map_err(js_error)
    }

    /// `{"text":…,"mergedOthers":bool}`
    pub fn merge(&mut self, base: &str, local: &str, now: f64) -> Result<String, JsError> {
        let m = self.inner.merge(base, local, ts(now)).map_err(js_error)?;
        Ok(json!({ "text": m.text, "mergedOthers": m.merged_others, "conflicts": conflicts(&m) }).to_string())
    }

    #[wasm_bindgen(js_name = replaceIfUnchanged)]
    pub fn replace_if_unchanged(&mut self, base: &str, local: &str, now: f64) -> Result<bool, JsError> {
        self.inner.replace_if_unchanged(base, local, ts(now)).map_err(js_error)
    }

    /// Everyone connected to the note: `[{"id","userId","login","name",
    /// "color","photo","cursor":{"line","ch"}|null,"idle","self"}]`, with
    /// cursor columns in UTF-16 code units.
    pub fn users(&self) -> String {
        let own = self.inner.own_user().map(|u| u.id.clone());
        let users: Vec<Value> = self
            .inner
            .users()
            .map(|u| {
                json!({
                    "id": u.id, "userId": u.user_id, "login": u.login, "name": u.name, "color": u.color,
                    "photo": u.photo, "cursor": u.cursor.map(|c| json!({ "line": c.line, "ch": c.ch })),
                    "idle": u.idle, "self": Some(&u.id) == own.as_ref(),
                })
            })
            .collect();
        Value::Array(users).to_string()
    }

    /// Show others this session's cursor (zero-based line, column in UTF-16
    /// code units); call without arguments to hide it.
    #[wasm_bindgen(js_name = setCursor)]
    pub fn set_cursor(&mut self, line: Option<u32>, ch: Option<u32>) {
        let cursor = line.zip(ch).map(|(line, ch)| hedgesync_core::Cursor { line, ch });
        self.inner.set_cursor(cursor);
    }
}

/// The pure merge: `{"text","mergedOthers","operation"}`.
#[wasm_bindgen]
pub fn merge(base: &str, local: &str, current: &str) -> Result<String, JsError> {
    let m = hedgesync_core::merge::merge(base, local, current).map_err(|e| js_error(e.into()))?;
    Ok(json!({
        "text": m.text, "mergedOthers": m.merged_others, "conflicts": conflicts(&m), "operation": m.operation.to_json(),
    })
    .to_string())
}

/// Conflict ranges as `[start, end]` in UTF-16 units of the base, JavaScript's string offsets.
fn conflicts(m: &hedgesync_core::Merge) -> Value {
    Value::Array(m.conflict_ranges_utf16().into_iter().map(|r| json!([r.start, r.end])).collect())
}
