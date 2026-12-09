//! hedgesync-core for JavaScript hosts (the Obsidian plugin). The host owns
//! the websocket, HTTP and timers; this owns the protocol, OT, merging and
//! the HTTP API's requests and answers. Structured values cross the boundary
//! as JSON strings (see `js/host.mjs`); errors are thrown as `Error`s whose
//! message is `{"kind","message"}`. Text offsets are UTF-16 code units,
//! JavaScript's string indices, as in ot.js operations.

use std::time::Duration;

use hedgesync_core::api::{Api, CreateNote, HttpResponse, PublicView};
use hedgesync_core::session::{Backoff, Resync};
use hedgesync_core::{Action, Error, ErrorKind, Event, Session, SessionConfig, TextOperation, Timestamp};
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;

fn ts(now: f64) -> Timestamp {
    Timestamp::from_millis(now.max(0.0) as u64)
}

fn js_error(e: Error) -> JsError {
    JsError::new(&json!({ "kind": e.kind().name(), "message": e.message }).to_string())
}

/// Kinds the host reports for its transport; unknown names count as transport errors.
fn parse_kind(name: &str) -> ErrorKind {
    ErrorKind::from_name(name).unwrap_or(ErrorKind::Transport)
}

fn error_json(e: &Error) -> Value {
    json!({ "kind": e.kind().name(), "message": e.message })
}

#[wasm_bindgen]
pub struct WasmSession {
    inner: Session,
}

#[wasm_bindgen]
impl WasmSession {
    /// `options`: `{"serverUrl","noteId","signedIn"?,"ackTimeoutMs"?,
    /// "connectTimeoutMs"?,"reconnect"?: bool (default true),"maxNoteLen"?}`.
    #[wasm_bindgen(constructor)]
    pub fn new(options: &str, now: f64) -> Result<WasmSession, JsError> {
        let o: Value = serde_json::from_str(options).map_err(|e| JsError::new(&format!("bad options: {e}")))?;
        let s = |k: &str| o[k].as_str().map(str::to_owned);
        let ms = |k: &str| o[k].as_f64().map(|v| Duration::from_millis(v.max(0.0) as u64));
        let mut config = SessionConfig::new(
            s("serverUrl").ok_or_else(|| JsError::new("serverUrl is missing"))?,
            s("noteId").ok_or_else(|| JsError::new("noteId is missing"))?,
        );
        config.signed_in = o["signedIn"].as_bool().unwrap_or(false);
        if let Some(d) = ms("ackTimeoutMs") {
            config.ack_timeout = d;
        }
        if let Some(d) = ms("connectTimeoutMs") {
            config.connect_timeout = d;
        }
        config.reconnect = o["reconnect"].as_bool().unwrap_or(true).then(Backoff::default);
        config.max_note_len = o["maxNoteLen"].as_u64().map(|n| n.min(usize::MAX as u64) as usize);
        Ok(WasmSession { inner: Session::new(config, ts(now)) })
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
                    "lastChangeUser": i.last_change_user, "updateTime": i.update_time,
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

    /// The document has loaded and the session hasn't stopped.
    #[wasm_bindgen(js_name = isReady)]
    pub fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    #[wasm_bindgen(js_name = isStopped)]
    pub fn is_stopped(&self) -> bool {
        self.inner.is_stopped()
    }

    /// Whether the note's permission lets this session edit.
    #[wasm_bindgen(js_name = canEdit)]
    pub fn can_edit(&self) -> bool {
        self.inner.can_edit()
    }

    /// `{"title","permission","owner","lastChangeUser","updateTime"}`
    #[wasm_bindgen(js_name = noteInfo)]
    pub fn note_info(&self) -> String {
        let i = self.inner.note_info();
        json!({ "title": i.title, "permission": i.permission, "owner": i.owner,
            "lastChangeUser": i.last_change_user, "updateTime": i.update_time })
        .to_string()
    }

    /// Apply a local edit (an ot.js operation as JSON) and send it.
    pub fn submit(&mut self, operation: &str, now: f64) -> Result<(), JsError> {
        let op = parse_operation(operation)?;
        self.inner.submit(op, ts(now)).map_err(js_error)
    }

    /// Ask to change the note's permission (owner only). HedgeDoc doesn't
    /// answer refusals: wait for a `noteInfo` event with the new permission.
    #[wasm_bindgen(js_name = setPermission)]
    pub fn set_permission(&mut self, permission: &str) -> Result<(), JsError> {
        self.inner.set_permission(permission).map_err(js_error)
    }

    /// Ask to delete the note (owner only); a `deleted` event confirms.
    #[wasm_bindgen(js_name = deleteNote)]
    pub fn delete_note(&mut self) -> Result<(), JsError> {
        self.inner.delete_note().map_err(js_error)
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

fn parse_operation(json: &str) -> Result<TextOperation, JsError> {
    let v: Value = serde_json::from_str(json).map_err(|e| JsError::new(&format!("bad operation: {e}")))?;
    TextOperation::from_json(&v).map_err(|e| js_error(e.into()))
}

fn operations_error(e: hedgesync_core::operation::OtError) -> JsError {
    js_error(e.into())
}

/// The smallest operation turning `a` into `b` (lines first, then
/// characters), as ot.js JSON.
#[wasm_bindgen]
pub fn diff(a: &str, b: &str) -> String {
    hedgesync_core::diff::diff(a, b).to_json().to_string()
}

/// `[a', b']` such that `apply(apply(s, a), b') == apply(apply(s, b), a')`;
/// on equal positions `a`'s inserts go first.
#[wasm_bindgen]
pub fn transform(a: &str, b: &str) -> Result<String, JsError> {
    let (a2, b2) = TextOperation::transform(&parse_operation(a)?, &parse_operation(b)?).map_err(operations_error)?;
    Ok(json!([a2.to_json(), b2.to_json()]).to_string())
}

/// `a` then `b` as one operation.
#[wasm_bindgen]
pub fn compose(a: &str, b: &str) -> Result<String, JsError> {
    Ok(parse_operation(a)?.compose(&parse_operation(b)?).map_err(operations_error)?.to_json().to_string())
}

/// The text after applying `operation`.
#[wasm_bindgen]
pub fn apply(operation: &str, text: &str) -> Result<String, JsError> {
    parse_operation(operation)?.apply(text).map_err(operations_error)
}

/// An HTTP API call, described as JSON: `{"serverUrl","cookie"?,
/// "maxNoteLen"?,"call",...}` with `call` one of `anonymousSession`,
/// `download` / `info` / `revisions` / `publishedName` (`noteId`),
/// `publicUrl` (`noteId`, `view`: `published`|`slides`), `revision`
/// (`noteId`, `time`), `create` (`text`, `alias`?), `profile`, `history`,
/// `setHistoryPinned` (`noteId`, `pinned`), `export`, `conventions` (the
/// server's `headerStyle`, `uploads` and `uploadTypes`).
struct CallSpec(Value);

impl CallSpec {
    fn parse(json: &str) -> Result<Self, JsError> {
        serde_json::from_str(json).map(CallSpec).map_err(|e| JsError::new(&format!("bad call: {e}")))
    }

    fn str(&self, k: &str) -> Result<&str, JsError> {
        self.0[k].as_str().ok_or_else(|| JsError::new(&format!("the call needs {k}")))
    }

    fn api(&self) -> Result<Api, JsError> {
        let mut api = Api::new(self.str("serverUrl")?, self.0["cookie"].as_str().map(str::to_owned));
        api.max_note_len = self.0["maxNoteLen"].as_u64().map(|n| n.min(usize::MAX as u64) as usize);
        Ok(api)
    }

    /// Build the call and, given an answer, finish it into a JSON result.
    fn run(&self, response: Option<&HttpResponse>) -> Result<Value, JsError> {
        let api = self.api()?;
        macro_rules! go {
            ($call:expr, $out:expr) => {{
                let call = $call;
                match response {
                    None => Ok(request_json(call.request())),
                    Some(r) => call.finish(r).map($out).map_err(js_error),
                }
            }};
        }
        match self.str("call")? {
            "anonymousSession" => go!(api.anonymous_session(), Value::from),
            "download" => go!(api.download(self.str("noteId")?), Value::from),
            "info" => go!(api.info(self.str("noteId")?), |i| json!({
                "title": i.title, "description": i.description, "viewCount": i.view_count,
                "createTime": i.create_time, "updateTime": i.update_time,
            })),
            "publishedName" => go!(api.published_name(self.str("noteId")?), Value::from),
            "publicUrl" => {
                let view = match self.0["view"].as_str() {
                    Some("slides") => PublicView::Slides,
                    _ => PublicView::Published,
                };
                go!(api.public_url(self.str("noteId")?, view), Value::from)
            }
            "revisions" => go!(api.revisions(self.str("noteId")?), |rs| {
                Value::Array(rs.iter().map(|r| json!({ "time": r.time, "length": r.length })).collect())
            }),
            "revision" => {
                let time = self.0["time"].as_i64().ok_or_else(|| JsError::new("the call needs time"))?;
                go!(api.revision(self.str("noteId")?, time), Value::from)
            }
            "create" => {
                let note = CreateNote { text: self.str("text")?, alias: self.0["alias"].as_str(), permission: None };
                go!(api.create(&note), |n| json!({ "serverUrl": n.server_url, "noteId": n.note_id, "url": n.url() }))
            }
            "profile" => go!(api.profile(), |p| json!({ "id": p.id, "name": p.name, "photo": p.photo })),
            "history" => go!(api.history(), |h| {
                Value::Array(
                    h.iter()
                        .map(|e| json!({ "id": e.id, "title": e.title, "time": e.time, "tags": e.tags, "pinned": e.pinned }))
                        .collect(),
                )
            }),
            "setHistoryPinned" => {
                let pinned = self.0["pinned"].as_bool().ok_or_else(|| JsError::new("the call needs pinned"))?;
                go!(api.set_history_pinned(self.str("noteId")?, pinned), |()| Value::Null)
            }
            "export" => go!(api.export(), Value::from),
            "conventions" => go!(api.server_config(), |config| {
                let c = hedgesync_core::markdown::Conventions::from_config(&config);
                let style = match c.header_style {
                    hedgesync_core::markdown::HeaderStyle::KeepCase => "keep-case",
                    hedgesync_core::markdown::HeaderStyle::LowerCase => "lower-case",
                    hedgesync_core::markdown::HeaderStyle::Gfm => "gfm",
                };
                json!({ "headerStyle": style, "uploads": c.uploads, "uploadTypes": c.upload_types })
            }),
            other => Err(JsError::new(&format!("unknown call {other}"))),
        }
    }
}

fn request_json(r: &hedgesync_core::api::HttpRequest) -> Value {
    json!({
        "method": r.method, "url": r.url,
        "headers": r.headers.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect::<serde_json::Map<_, _>>(),
        "body": r.body.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()),
    })
}

/// The request for an API call: `{"method","url","headers":{...},"body"?}`.
/// Send it without following redirects.
#[wasm_bindgen(js_name = apiRequest)]
pub fn api_request(call: &str) -> Result<String, JsError> {
    Ok(CallSpec::parse(call)?.run(None)?.to_string())
}

/// The call's result (JSON) from the server's answer: `status`, `headers`
/// as `[[name, value], ...]` (one pair per `Set-Cookie`), and the body.
#[wasm_bindgen(js_name = apiResult)]
pub fn api_result(call: &str, status: u16, headers: &str, body: &[u8]) -> Result<String, JsError> {
    let headers: Vec<(String, String)> =
        serde_json::from_str(headers).map_err(|e| JsError::new(&format!("bad headers: {e}")))?;
    let response = HttpResponse { status, headers, body: body.to_vec() };
    Ok(CallSpec::parse(call)?.run(Some(&response))?.to_string())
}

// ---------------------------------------------------------------------------
// Links: the same translation Vulcan's routes use (`hedgesync_core::links`),
// over a vault the host describes through callbacks.

#[wasm_bindgen(typescript_custom_section)]
const LINK_HOST_TS: &str = r#"
/** The host's vault, as the link translation asks about it. Lookups answer null or undefined for "none". */
export interface LinkHost {
    resolve(source: string, target: string, wiki: boolean): string | null | undefined;
    noteUrl(path: string): string | null | undefined;
    noteFor(noteId: string): string | null | undefined;
    /** A JSON array of the note's heading texts. */
    headingTexts(path: string): string | null | undefined;
    linkTarget(source: string, path: string): string;
    style(): "wikilink" | "markdown";
    uploadUrl(path: string): string | null | undefined;
    uploadFile(source: string, url: string): string | null | undefined;
}
"#;

#[wasm_bindgen]
extern "C" {
    /// The host's vault, as an object with these methods (see
    /// `hedgesync_core::links::LinkHost`): `resolve(source, target, wiki)`,
    /// `noteUrl(path)`, `noteFor(noteId)`, `headingTexts(path)` (a JSON
    /// array of strings, or null), `linkTarget(source, path)`, `style()`
    /// (`wikilink` or `markdown`), `uploadUrl(path)`, `uploadFile(source,
    /// url)`. Lookups answer null or undefined for "none".
    #[wasm_bindgen(typescript_type = "LinkHost")]
    pub type LinkHostJs;

    #[wasm_bindgen(method, catch)]
    fn resolve(this: &LinkHostJs, source: &str, target: &str, wiki: bool) -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(method, catch, js_name = noteUrl)]
    fn note_url(this: &LinkHostJs, path: &str) -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(method, catch, js_name = noteFor)]
    fn note_for(this: &LinkHostJs, note_id: &str) -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(method, catch, js_name = headingTexts)]
    fn heading_texts(this: &LinkHostJs, path: &str) -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(method, catch, js_name = linkTarget)]
    fn link_target(this: &LinkHostJs, source: &str, path: &str) -> Result<String, JsValue>;
    #[wasm_bindgen(method, catch)]
    fn style(this: &LinkHostJs) -> Result<String, JsValue>;
    #[wasm_bindgen(method, catch, js_name = uploadUrl)]
    fn upload_url(this: &LinkHostJs, path: &str) -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(method, catch, js_name = uploadFile)]
    fn upload_file(this: &LinkHostJs, source: &str, url: &str) -> Result<Option<String>, JsValue>;
}

/// Wraps [`LinkHostJs`] so any exception thrown by a JS callback is captured
/// instead of unwinding through Rust without running destructors.
struct CaughtHost<'a> {
    inner: &'a LinkHostJs,
    error: std::cell::RefCell<Option<String>>,
}

impl<'a> CaughtHost<'a> {
    fn new(inner: &'a LinkHostJs) -> Self {
        Self { inner, error: std::cell::RefCell::new(None) }
    }

    fn catch<T>(&self, res: Result<T, JsValue>) -> Option<T> {
        match res {
            Ok(v) => Some(v),
            Err(e) => {
                let mut slot = self.error.borrow_mut();
                if slot.is_none() {
                    *slot = Some(e.as_string().unwrap_or_else(|| format!("{e:?}")));
                }
                None
            }
        }
    }

    fn check(&self) -> Result<(), JsError> {
        match self.error.borrow_mut().take() {
            Some(msg) => Err(JsError::new(&msg)),
            None => Ok(()),
        }
    }
}

impl hedgesync_core::links::LinkHost for CaughtHost<'_> {
    fn resolve(&self, source: &str, target: &str, wiki: bool) -> Option<String> {
        self.catch(LinkHostJs::resolve(self.inner, source, target, wiki)).flatten()
    }
    fn note_url(&self, path: &str) -> Option<String> {
        self.catch(LinkHostJs::note_url(self.inner, path)).flatten()
    }
    fn note_for(&self, note_id: &str) -> Option<String> {
        self.catch(LinkHostJs::note_for(self.inner, note_id)).flatten()
    }
    fn heading_texts(&self, path: &str) -> Option<Vec<String>> {
        let json = self.catch(LinkHostJs::heading_texts(self.inner, path)).flatten()?;
        serde_json::from_str(&json).ok()
    }
    fn link_target(&self, source: &str, path: &str) -> String {
        self.catch(LinkHostJs::link_target(self.inner, source, path)).unwrap_or_else(|| path.to_owned())
    }
    fn style(&self) -> hedgesync_core::links::LinkStyle {
        match self.catch(LinkHostJs::style(self.inner)).as_deref() {
            Some("markdown") => hedgesync_core::links::LinkStyle::Markdown,
            _ => hedgesync_core::links::LinkStyle::Wikilink,
        }
    }
    fn upload_url(&self, path: &str) -> Option<String> {
        self.catch(LinkHostJs::upload_url(self.inner, path)).flatten()
    }
    fn upload_file(&self, source: &str, url: &str) -> Option<String> {
        self.catch(LinkHostJs::upload_file(self.inner, source, url)).flatten()
    }
}

/// `{"serverUrl","headerStyle"?}`: the server (normalized) and its
/// `linkifyHeaderStyle`.
fn link_options(options: &str) -> Result<(String, hedgesync_core::markdown::HeaderStyle), JsError> {
    let v: Value = serde_json::from_str(options).map_err(|e| JsError::new(&format!("bad options: {e}")))?;
    let server = v["serverUrl"].as_str().ok_or_else(|| JsError::new("options need a serverUrl"))?;
    let server = hedgesync_core::note_ref::normalize_server_url(server).map_err(|e| JsError::new(&e.to_string()))?;
    let style = v["headerStyle"].as_str().and_then(hedgesync_core::markdown::HeaderStyle::parse).unwrap_or_default();
    Ok((server, style))
}

/// A pair from [`render_links`] or [`agree_links`]; opaque to the host
/// (its offsets are UTF-8 bytes).
fn parse_pair(pair: &str) -> Result<hedgesync_core::translate::Rendering, JsError> {
    let v: Value = serde_json::from_str(pair).map_err(|e| JsError::new(&format!("bad pair: {e}")))?;
    let text = |k: &str| v[k].as_str().map(str::to_owned).ok_or_else(|| JsError::new("bad pair"));
    let spans = serde_json::from_value(v["spans"].clone()).map_err(|e| JsError::new(&format!("bad pair: {e}")))?;
    hedgesync_core::translate::Rendering::from_parts(text("host")?, text("remote")?, spans)
        .map_err(|e| JsError::new(&format!("bad pair: {e}")))
}

fn pair_json(pair: &hedgesync_core::translate::Rendering) -> Value {
    json!({ "host": pair.host(), "remote": pair.remote(), "spans": pair.spans() })
}

/// The host body `body` of the note `path` as HedgeDoc should hold it:
/// `{"remote","pair","warnings"}`, where `pair` is to be kept (as the
/// string it is) for [`pull_links`] once HedgeDoc holds `remote`.
#[wasm_bindgen]
pub fn render_links(host: &LinkHostJs, options: &str, path: &str, body: &str) -> Result<String, JsError> {
    let (server_url, header_style) = link_options(options)?;
    let caught = CaughtHost::new(host);
    let links = hedgesync_core::links::Links { host: &caught, server_url: &server_url, header_style };
    let (rendering, warnings) = links.render(path, body);
    caught.check()?;
    Ok(json!({ "remote": rendering.remote(), "pair": pair_json(&rendering).to_string(), "warnings": warnings })
        .to_string())
}

/// HedgeDoc's new text `remote` in host terms, from the pair both sides
/// last agreed on: untouched text comes back as the host wrote it, and only
/// changed text is unrendered.
#[wasm_bindgen]
pub fn pull_links(host: &LinkHostJs, options: &str, path: &str, pair: &str, remote: &str) -> Result<String, JsError> {
    let (server_url, header_style) = link_options(options)?;
    let caught = CaughtHost::new(host);
    let links = hedgesync_core::links::Links { host: &caught, server_url: &server_url, header_style };
    let pair = if pair.is_empty() { hedgesync_core::translate::Rendering::default() } else { parse_pair(pair)? };
    if pair.remote() == remote {
        return Ok(pair.host().to_owned());
    }
    let out = links.pull(path, &pair, remote);
    caught.check()?;
    Ok(out)
}

/// The pair of the host text `host_text` and HedgeDoc's `remote` agreed on
/// now (after a pull, a push or a merge), as a string to keep.
#[wasm_bindgen]
pub fn agree_links(
    host: &LinkHostJs,
    options: &str,
    path: &str,
    host_text: &str,
    remote: &str,
) -> Result<String, JsError> {
    let (server_url, header_style) = link_options(options)?;
    let caught = CaughtHost::new(host);
    let links = hedgesync_core::links::Links { host: &caught, server_url: &server_url, header_style };
    let (rendering, _) = links.render(path, host_text);
    caught.check()?;
    Ok(pair_json(&hedgesync_core::links::agree(rendering, host_text, remote)).to_string())
}

/// The files other than notes that `body` embeds, as a JSON array of vault
/// paths (to upload before rendering).
#[wasm_bindgen]
pub fn embedded_files(host: &LinkHostJs, options: &str, path: &str, body: &str) -> Result<String, JsError> {
    let (server_url, header_style) = link_options(options)?;
    let caught = CaughtHost::new(host);
    let links = hedgesync_core::links::Links { host: &caught, server_url: &server_url, header_style };
    let files = links.embedded_files(path, body);
    caught.check()?;
    Ok(json!(files).to_string())
}
