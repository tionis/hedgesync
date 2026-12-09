//! An in-process HedgeDoc 1 stand-in for tests, on a random localhost port.
//!
//! It speaks the realtime protocol (Engine.IO 4 / Socket.IO over a
//! websocket, ot.js operations) and the HTTP routes hedgesync uses, and
//! follows HedgeDoc 1.10's rules where they matter to clients:
//!
//! - a note is found by alias, long ID (base64url of its UUID) or short ID;
//! - only the editor page (`GET /{id}`) creates a missing note, and only in
//!   FreeURL mode; every action route and the realtime connection answer
//!   404 on a miss;
//! - `/{id}/publish` redirects to `/s/{alias}`, or `/s/{shortid}` without one;
//! - edits a session may not make are dropped without an answer, as are
//!   permission changes and deletes by anyone but the owner;
//! - private notes are visible to their owner only, limited and protected
//!   ones to signed-in sessions.
//!
//! Sessions: the cookie `connect.sid=good` belongs to account `u1`; add
//! more with [`TestServer::sign_in`]. Fault hooks: [`TestServer::edit`]
//! (a concurrent edit by someone else), [`TestServer::drop_operations`],
//! [`TestServer::fail_next_operation`] and [`TestServer::disconnect_all`].
//!
//! No async runtime: one thread per connection. Dropping the server stops it.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hedgesync_core::diff::diff;
use hedgesync_core::socketio::{self, Packet};
use hedgesync_core::TextOperation;
use serde_json::{json, Value};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

/// What the server allows, as HedgeDoc's configuration does.
#[derive(Debug, Clone)]
pub struct Config {
    /// `allowFreeURL`: opening `/{name}` for a missing note creates it under
    /// that alias, and `POST /new/{alias}` works.
    pub free_url: bool,
    /// `allowAnonymous`: sessions that aren't signed in may create notes.
    pub allow_anonymous: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { free_url: false, allow_anonymous: true }
    }
}

/// A note to put on the server before a test.
#[derive(Debug, Clone)]
pub struct NoteSpec<'a> {
    /// Without one the note is reachable by its long and short IDs only.
    pub alias: Option<&'a str>,
    pub text: &'a str,
    pub permission: &'a str,
    /// Account ID of the owner.
    pub owner: Option<&'a str>,
}

impl Default for NoteSpec<'_> {
    fn default() -> Self {
        Self { alias: None, text: "", permission: "freely", owner: None }
    }
}

/// The names a note can be reached by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteIds {
    pub alias: Option<String>,
    /// base64url of the UUID, as HedgeDoc 1 puts it in note URLs.
    pub long_id: String,
    pub short_id: String,
}

impl NoteIds {
    /// The name HedgeDoc uses in URLs: the alias, else the long ID.
    pub fn name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.long_id)
    }
}

/// How the next edit sent to a note fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Drop the sender's connection without applying the edit.
    DisconnectBeforeApply,
    /// Apply the edit (others see it) but drop the sender's connection
    /// before the acknowledgment.
    DisconnectAfterApply,
}

struct Note {
    uuid: [u8; 16],
    short_id: String,
    alias: Option<String>,
    text: String,
    operations: Vec<TextOperation>,
    permission: String,
    owner: Option<String>,
    revisions: Vec<(i64, String)>,
    created: String,
    updated: String,
    view_count: u64,
    deleted: bool,
    drop_operations: bool,
    fault: Option<Fault>,
    authors: Value,
    authorship: Value,
}

impl Note {
    fn ids(&self) -> NoteIds {
        NoteIds { alias: self.alias.clone(), long_id: base64url(&self.uuid), short_id: self.short_id.clone() }
    }

    fn title(&self) -> String {
        self.text
            .lines()
            .find_map(|l| l.strip_prefix("# "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("Untitled")
            .to_owned()
    }

    fn may_view(&self, user: Option<&str>) -> bool {
        match self.permission.as_str() {
            "private" => user.is_some() && user == self.owner.as_deref(),
            "limited" | "protected" => user.is_some(),
            _ => true,
        }
    }

    fn may_edit(&self, user: Option<&str>) -> bool {
        match self.permission.as_str() {
            "freely" => true,
            "editable" | "limited" => user.is_some(),
            _ => user.is_some() && user == self.owner.as_deref(),
        }
    }
}

enum Out {
    Frame(String),
    Close,
}

struct Conn {
    note: usize,
    tx: Sender<Out>,
    /// Account ID, for signed-in sessions.
    user: Option<String>,
    color: String,
    cursor: Value,
}

impl Conn {
    /// The user as HedgeDoc describes it (`buildUserOutData`).
    fn out(&self, sid: &str) -> Value {
        json!({
            "id": sid, "login": self.user.is_some(), "userid": self.user,
            "name": self.user.clone().unwrap_or_else(|| format!("Guest {sid}")),
            "color": self.color, "photo": null, "cursor": self.cursor, "idle": false, "type": "xs",
        })
    }
}

struct HistoryItem {
    id: String,
    title: String,
    time: i64,
    tags: Vec<String>,
    pinned: bool,
}

struct State {
    config: Config,
    notes: Vec<Note>,
    sessions: HashMap<String, String>,
    history: HashMap<String, Vec<HistoryItem>>,
    conns: HashMap<String, Conn>,
    counter: u64,
    /// Login name to (password, account).
    accounts: HashMap<String, (String, String)>,
    /// Uploaded images, in order: (file name, content type, bytes).
    uploads: Vec<(String, String, Vec<u8>)>,
}

impl State {
    fn find(&self, name: &str) -> Option<usize> {
        let by_uuid = unbase64url(name);
        self.notes.iter().position(|n| {
            !n.deleted
                && (n.alias.as_deref() == Some(name)
                    || by_uuid.as_ref().is_some_and(|u| u[..] == n.uuid[..])
                    || (n.short_id == name && (7..=14).contains(&name.len())))
        })
    }

    fn user(&self, cookie: Option<&str>) -> Option<String> {
        let sid = session_id(cookie)?;
        self.sessions.get(sid).cloned()
    }

    fn create(&mut self, alias: Option<&str>, text: &str, permission: &str, owner: Option<&str>) -> usize {
        self.counter += 1;
        let n = self.counter;
        let mut uuid = [0u8; 16];
        uuid[..8].copy_from_slice(&0x1234_5678_9abc_4def_u64.to_be_bytes());
        uuid[8..].copy_from_slice(&(0x8000_0000_0000_0000 | n).to_be_bytes());
        let time = format!("2026-01-01T00:00:{:02}.{:03}Z", (n / 1000) % 60, n % 1000);
        self.notes.push(Note {
            uuid,
            short_id: format!("short{n:05}"),
            alias: alias.map(str::to_owned),
            text: text.to_owned(),
            operations: Vec::new(),
            permission: permission.to_owned(),
            owner: owner.map(str::to_owned),
            revisions: Vec::new(),
            created: time.clone(),
            updated: time,
            view_count: 0,
            deleted: false,
            drop_operations: false,
            fault: None,
            authors: json!({}),
            authorship: json!([]),
        });
        self.notes.len() - 1
    }

    fn broadcast(&self, note: usize, except: Option<&str>, frame: &str) {
        for (sid, c) in &self.conns {
            if c.note == note && Some(sid.as_str()) != except {
                let _ = c.tx.send(Out::Frame(frame.to_owned()));
            }
        }
    }

    fn online_users(&self, note: usize) -> String {
        let users: Vec<Value> = self.conns.iter().filter(|(_, c)| c.note == note).map(|(sid, c)| c.out(sid)).collect();
        socketio::event("online users", &[json!({ "users": users })])
    }

    /// A session left: tell the others, as HedgeDoc does.
    fn leave(&mut self, sid: &str) {
        if let Some(conn) = self.conns.remove(sid) {
            self.broadcast(conn.note, None, &socketio::event("client_left", &[Value::from(sid)]));
            self.broadcast(conn.note, None, &self.online_users(conn.note));
        }
    }

    fn close_all(&self, note: usize) {
        for c in self.conns.values().filter(|c| c.note == note) {
            let _ = c.tx.send(Out::Close);
        }
    }

    fn info(&self, note: usize) -> Value {
        let n = &self.notes[note];
        json!({
            "title": n.title(), "permission": n.permission, "owner": n.owner,
            "lastchangeuser": null, "authors": n.authors, "authorship": n.authorship,
            "createtime": n.created, "updatetime": n.updated, "docmaxlength": 100000,
        })
    }

    fn visit(&mut self, user: Option<&str>, note: usize) {
        let Some(user) = user else { return };
        let (id, title) = (self.notes[note].ids().name().to_owned(), self.notes[note].title());
        let items = self.history.entry(user.to_owned()).or_default();
        items.retain(|h| h.id != id);
        items.insert(0, HistoryItem { id, title, time: 1_767_225_600_000, tags: Vec::new(), pinned: false });
    }
}

struct Shared {
    state: Mutex<State>,
    stop: AtomicBool,
}

pub struct TestServer {
    url: String,
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl TestServer {
    pub fn start() -> TestServer {
        Self::start_with(Config::default())
    }

    pub fn start_with(config: Config) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a localhost port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let mut sessions = HashMap::new();
        sessions.insert("good".to_owned(), "u1".to_owned());
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                config,
                notes: Vec::new(),
                sessions,
                history: HashMap::new(),
                accounts: HashMap::new(),
                uploads: Vec::new(),
                conns: HashMap::new(),
                counter: 0,
            }),
            stop: AtomicBool::new(false),
        });
        let accept_shared = shared.clone();
        let accept = std::thread::spawn(move || {
            while !accept_shared.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = accept_shared.clone();
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &shared);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        TestServer { url, shared, accept: Some(accept) }
    }

    /// `http://127.0.0.1:<port>`
    pub fn url(&self) -> &str {
        &self.url
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    fn index(&self, name: &str) -> usize {
        self.state().find(name).unwrap_or_else(|| panic!("no note named {name:?}"))
    }

    /// Make `connect.sid=<value>` a session of account `user`.
    pub fn sign_in(&self, value: &str, user: &str) {
        self.state().sessions.insert(value.to_owned(), user.to_owned());
    }

    /// An account that can log in with `login` (email or LDAP name) and
    /// `password`; sessions from it belong to `user`.
    pub fn add_account(&self, login: &str, password: &str, user: &str) {
        self.state().accounts.insert(login.to_owned(), (password.to_owned(), user.to_owned()));
    }

    /// Whether the session with this `connect.sid` value is signed in.
    pub fn is_signed_in(&self, sid: &str) -> bool {
        self.state().sessions.contains_key(sid)
    }

    /// The account's history: the note names visited, newest first.
    pub fn history(&self, user: &str) -> Vec<String> {
        self.state().history.get(user).map(|h| h.iter().map(|h| h.id.clone()).collect()).unwrap_or_default()
    }

    /// Stores an upload as if a user had pasted it; returns its URL.
    pub fn add_upload(&self, name: &str, content_type: &str, data: &[u8]) -> String {
        let mut state = self.state();
        state.uploads.push((name.to_owned(), content_type.to_owned(), data.to_vec()));
        let segment = hedgesync_core::note_ref::encode_uri_component(&format!("{}-{name}", state.uploads.len()));
        format!("{}/uploads/{segment}", self.url())
    }

    /// Images uploaded so far: (file name, content type, bytes).
    pub fn uploads(&self) -> Vec<(String, String, Vec<u8>)> {
        self.state().uploads.clone()
    }

    /// A freely editable note reachable by `alias`.
    pub fn add_note(&self, alias: &str, text: &str) -> NoteIds {
        self.add(&NoteSpec { alias: Some(alias), text, ..Default::default() })
    }

    pub fn add(&self, spec: &NoteSpec<'_>) -> NoteIds {
        let mut state = self.state();
        let i = state.create(spec.alias, spec.text, spec.permission, spec.owner);
        state.notes[i].ids()
    }

    /// The note's IDs, `None` if no (undeleted) note has this name.
    pub fn ids(&self, name: &str) -> Option<NoteIds> {
        let state = self.state();
        state.find(name).map(|i| state.notes[i].ids())
    }

    pub fn text(&self, name: &str) -> Option<String> {
        let state = self.state();
        state.find(name).map(|i| state.notes[i].text.clone())
    }

    pub fn revision(&self, name: &str) -> usize {
        let i = self.index(name);
        self.state().notes[i].operations.len()
    }

    pub fn permission(&self, name: &str) -> String {
        let i = self.index(name);
        self.state().notes[i].permission.clone()
    }

    /// Notes on the server (deleted ones not counted).
    pub fn note_count(&self) -> usize {
        self.state().notes.iter().filter(|n| !n.deleted).count()
    }

    /// Sessions connected to the note.
    pub fn connections(&self, name: &str) -> usize {
        let i = self.index(name);
        self.state().conns.values().filter(|c| c.note == i).count()
    }

    /// Someone else edits the note: the change is applied and sent to every
    /// connected session as a remote operation.
    pub fn edit(&self, name: &str, new_text: &str) {
        let i = self.index(name);
        let op = diff(&self.state().notes[i].text, new_text);
        if !op.is_noop() {
            self.push_operation(i, op);
        }
    }

    /// Like [`TestServer::edit`], with the exact operation, built on an
    /// empty one: `server.edit_with("n", |op| op.insert("a").retain(3))`.
    pub fn edit_with(&self, name: &str, build: impl FnOnce(&mut TextOperation) -> &mut TextOperation) {
        let i = self.index(name);
        let mut op = TextOperation::new();
        build(&mut op);
        self.push_operation(i, op);
    }

    fn push_operation(&self, i: usize, op: TextOperation) {
        let mut state = self.state();
        let note = &mut state.notes[i];
        note.text = op.apply(&note.text).expect("the operation fits the note");
        note.operations.push(op.clone());
        let frame = socketio::event(
            "operation",
            &[Value::from("injected"), Value::from(note.operations.len()), op.to_json(), Value::Null],
        );
        state.broadcast(i, None, &frame);
    }

    /// Forget the note's edit history, as HedgeDoc does when the last
    /// session leaves a note: revisions count from 0 again and
    /// `get_operations` no longer returns the earlier edits.
    pub fn forget_history(&self, name: &str) {
        let i = self.index(name);
        self.state().notes[i].operations.clear();
    }

    /// Drop every edit sent to the note without an answer, as HedgeDoc does
    /// for sessions without write access.
    pub fn drop_operations(&self, name: &str, drop: bool) {
        let i = self.index(name);
        self.state().notes[i].drop_operations = drop;
    }

    /// Make the next edit sent to the note fail this way.
    pub fn fail_next_operation(&self, name: &str, fault: Fault) {
        let i = self.index(name);
        self.state().notes[i].fault = Some(fault);
    }

    /// Drop every session connected to the note.
    pub fn disconnect_all(&self, name: &str) {
        let i = self.index(name);
        self.state().close_all(i);
    }

    /// Add a saved revision (HedgeDoc saves them periodically).
    pub fn add_revision(&self, name: &str, time: i64, text: &str) {
        let i = self.index(name);
        self.state().notes[i].revisions.push((time, text.to_owned()));
    }

    /// Set the authorship HedgeDoc sends with `refresh`: `authors` maps
    /// user IDs to profiles, `authorship` is a list of
    /// `[userId, start, end, createdAt, updatedAt]`. Not kept up to date.
    pub fn set_authorship(&self, name: &str, authors: Value, authorship: Value) {
        let i = self.index(name);
        let mut state = self.state();
        state.notes[i].authors = authors;
        state.notes[i].authorship = authorship;
    }

    /// Delete the note as its owner would: sessions get `delete` and are dropped.
    pub fn delete(&self, name: &str) {
        let i = self.index(name);
        let mut state = self.state();
        delete_note(&mut state, i);
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

fn delete_note(state: &mut State, i: usize) {
    state.notes[i].deleted = true;
    state.broadcast(i, None, &socketio::event("delete", &[]));
    state.close_all(i);
}

// ---- HTTP ----

struct Request {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_len = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        if let Ok(httparse::Status::Complete(len)) = req.parse(&buf) {
            break len;
        }
        if buf.len() > 1 << 20 {
            return Ok(None);
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(&buf).ok();
    let target = req.path.unwrap_or("/").to_owned();
    let (path, query) =
        target.split_once('?').map_or((target.clone(), String::new()), |(p, q)| (p.to_owned(), q.to_owned()));
    let headers: HashMap<String, String> = req
        .headers
        .iter()
        .map(|h| (h.name.to_ascii_lowercase(), String::from_utf8_lossy(h.value).into_owned()))
        .collect();
    let method = req.method.unwrap_or("GET").to_owned();
    let mut body = buf[head_len..].to_vec();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    while body.len() < len {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(Some(Request { method, path, query, headers, body }))
}

fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        101 => "Switching Protocols",
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if status != 101 {
        // Like HedgeDoc (saveUninitialized), every answer carries a session cookie.
        if !headers.iter().any(|(k, _)| *k == "set-cookie") {
            head.push_str("set-cookie: connect.sid=anon; Path=/; HttpOnly\r\n");
        }
        head.push_str(&format!("content-length: {}\r\nconnection: close\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// The `connect.sid` value in a Cookie header.
fn session_id(cookie: Option<&str>) -> Option<&str> {
    cookie?.split(';').find_map(|part| part.trim().strip_prefix("connect.sid="))
}

fn user_token(sid: &str) -> String {
    format!("token-{sid}")
}

/// An `application/x-www-form-urlencoded` body or query string.
fn parse_form(body: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(&k.replace('+', " ")), decode(&v.replace('+', " "))))
        .collect()
}

/// The `image` part of a multipart upload: file name, content type, bytes.
fn parse_upload(req: &Request) -> Option<(String, String, Vec<u8>)> {
    let boundary = req.headers.get("content-type")?.split("boundary=").nth(1)?.trim().to_owned();
    let body = &req.body;
    let find = |hay: &[u8], needle: &[u8], from: usize| {
        hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from)
    };
    let head_end = find(body, b"\r\n\r\n", 0)? + 4;
    let head = String::from_utf8_lossy(&body[..head_end]);
    if !head.contains("name=\"image\"") {
        return None;
    }
    let name = head.split("filename=\"").nth(1)?.split('"').next()?.to_owned();
    let content_type = head.split("Content-Type: ").nth(1)?.lines().next()?.trim().to_owned();
    let end = find(body, format!("\r\n--{boundary}--").as_bytes(), head_end)?;
    Some((name, content_type, body[head_end..end].to_vec()))
}

fn decode(segment: &str) -> String {
    hedgesync_core::note_ref::decode_uri_component(segment).unwrap_or_else(|| segment.to_owned())
}

fn handle_connection(mut stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let Some(req) = read_request(&mut stream)? else { return Ok(()) };
    if req.path.starts_with("/socket.io") {
        return realtime(stream, req, shared);
    }
    let (status, headers, body) = route(&req, shared);
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    respond(&mut stream, status, &headers, &body)
}

type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn text(status: u16, body: &str) -> Answer {
    (status, vec![("content-type", "text/plain".into())], body.as_bytes().to_vec())
}

fn json_answer(v: Value) -> Answer {
    (200, vec![("content-type", "application/json".into())], v.to_string().into_bytes())
}

fn redirect(to: String) -> Answer {
    (302, vec![("location", to)], Vec::new())
}

fn route(req: &Request, shared: &Shared) -> Answer {
    let mut state = shared.state.lock().unwrap();
    let user = state.user(req.headers.get("cookie").map(String::as_str));
    let segments: Vec<String> = req.path.split('/').filter(|s| !s.is_empty()).map(decode).collect();
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    let method = req.method.as_str();
    match (method, segs.as_slice()) {
        ("GET", ["config"]) => {
            let token = session_id(req.headers.get("cookie").map(String::as_str)).map(user_token).unwrap_or_default();
            let script = format!(
                "window.domain = 'localhost'\nwindow.urlpath = ''\nwindow.version = '1.10.8'\nwindow.enableUploads = 'registered'\nwindow.allowedUploadMimeTypes = [\"image/jpeg\",\"image/png\",\"image/jpg\",\"image/gif\",\"image/svg+xml\",\"image/bmp\",\"image/tiff\"]\nwindow.linkifyHeaderStyle = 'keep-case'\nwindow.userToken = '{token}'\n"
            );
            (200, vec![("content-type", "application/javascript".into())], script.into_bytes())
        }
        ("POST", ["login"] | ["auth", "ldap"]) => {
            let form = parse_form(&req.body);
            let login = form.get("email").or_else(|| form.get("username")).cloned().unwrap_or_default();
            let password = form.get("password").cloned().unwrap_or_default();
            state.counter += 1;
            let sid = format!("login{}", state.counter);
            if let Some((expected, account)) = state.accounts.get(&login).cloned() {
                if expected == password {
                    state.sessions.insert(sid.clone(), account);
                }
            }
            // HedgeDoc redirects and sets a cookie whether or not it worked.
            (
                302,
                vec![("location", "/".into()), ("set-cookie", format!("connect.sid={sid}; Path=/; HttpOnly"))],
                Vec::new(),
            )
        }
        ("GET", ["logout"]) => {
            if let Some(sid) = session_id(req.headers.get("cookie").map(String::as_str)) {
                state.sessions.remove(sid);
            }
            redirect("/".into())
        }
        ("GET", ["status"]) => json_answer(json!({
            "onlineNotes": state.conns.values().map(|c| c.note).collect::<std::collections::HashSet<_>>().len(),
            "onlineUsers": state.conns.len(),
            "notesCount": state.notes.iter().filter(|n| !n.deleted).count(),
            "registeredUsers": state.accounts.len(),
        })),
        ("GET", ["uploads", name]) => {
            let found =
                state.uploads.iter().enumerate().find(|(i, (stored, _, _))| format!("{}-{stored}", i + 1) == *name);
            match found {
                Some((_, (_, content_type, data))) => (200, vec![("content-type", content_type.clone())], data.clone()),
                None => text(404, "Not Found"),
            }
        }
        ("POST", ["uploadimage"]) => match parse_upload(req) {
            Some((name, content_type, data)) => {
                state.uploads.push((name.clone(), content_type, data));
                let host = req.headers.get("host").cloned().unwrap_or_default();
                let segment =
                    hedgesync_core::note_ref::encode_uri_component(&format!("{}-{name}", state.uploads.len()));
                json_answer(json!({ "link": format!("http://{host}/uploads/{segment}") }))
            }
            None => text(400, "Bad Request"),
        },
        ("DELETE", ["history", rest @ ..]) if rest.len() <= 1 => {
            let sid = session_id(req.headers.get("cookie").map(String::as_str));
            let token_ok = sid.is_some_and(|s| parse_form(req.query.as_bytes()).get("token") == Some(&user_token(s)));
            match user {
                Some(u) if token_ok => {
                    let items = state.history.entry(u).or_default();
                    match rest {
                        [id] => items.retain(|h| h.id != *id),
                        _ => items.clear(),
                    }
                    text(200, "OK")
                }
                _ => text(403, "Forbidden"),
            }
        }
        ("GET", ["me"]) => json_answer(match &user {
            Some(u) => json!({ "status": "ok", "id": u, "name": u }),
            None => json!({ "status": "forbidden" }),
        }),
        ("GET", ["me", "export"]) => match user {
            Some(_) => (200, vec![("content-type", "application/zip".into())], b"PK\x03\x04 stand-in export".to_vec()),
            None => text(403, "Forbidden"),
        },
        ("GET", ["history"]) => match user {
            Some(u) => {
                let items: Vec<Value> = state
                    .history
                    .get(&u)
                    .map(|h| {
                        h.iter()
                            .map(|h| json!({ "id": h.id, "text": h.title, "time": h.time, "tags": h.tags, "pinned": h.pinned }))
                            .collect()
                    })
                    .unwrap_or_default();
                json_answer(json!({ "history": items }))
            }
            None => text(403, "Forbidden"),
        },
        ("POST", ["history", id]) => match user {
            Some(u) => {
                let pinned = String::from_utf8_lossy(&req.body).contains("pinned=true");
                match state.history.get_mut(&u).and_then(|h| h.iter_mut().find(|h| h.id == *id)) {
                    Some(entry) => {
                        entry.pinned = pinned;
                        text(200, "")
                    }
                    None => text(404, "Not Found"),
                }
            }
            None => text(403, "Forbidden"),
        },
        ("GET" | "POST", ["new"]) | ("POST", ["new", _]) => {
            let alias = segs.get(1).copied();
            if user.is_none() && !state.config.allow_anonymous {
                return text(403, "Forbidden");
            }
            if alias.is_some() && !state.config.free_url {
                return text(403, "Forbidden");
            }
            if alias.is_some_and(|a| state.find(a).is_some()) {
                return text(409, "Conflict");
            }
            let body = String::from_utf8_lossy(&req.body).into_owned();
            let i = state.create(alias, &body, "freely", user.as_deref());
            redirect(format!("/{}", state.notes[i].ids().name()))
        }
        ("GET", ["s" | "p", name]) => match state.find(name) {
            Some(i) if state.notes[i].may_view(user.as_deref()) => text(200, "<html>published</html>"),
            Some(_) => text(403, "Forbidden"),
            None => text(404, "Not Found"),
        },
        // The editor page: the one place HedgeDoc creates a missing note.
        ("GET", [name]) => match state.find(name) {
            Some(i) if state.notes[i].may_view(user.as_deref()) => text(200, "<html>editor</html>"),
            Some(_) => text(403, "Forbidden"),
            None if state.config.free_url && (user.is_some() || state.config.allow_anonymous) => {
                state.create(Some(name), "", "freely", user.as_deref());
                text(200, "<html>editor</html>")
            }
            None => text(404, "Not Found"),
        },
        ("GET", [name, action, rest @ ..]) => {
            let Some(i) = state.find(name) else { return text(404, "Not Found") };
            let note = &state.notes[i];
            if !note.may_view(user.as_deref()) {
                return text(403, "Forbidden");
            }
            let published = note.alias.clone().unwrap_or_else(|| note.short_id.clone());
            match (*action, rest) {
                ("publish", []) => {
                    redirect(format!("/s/{}", hedgesync_core::note_ref::encode_uri_component(&published)))
                }
                ("slide", []) => redirect(format!("/p/{}", hedgesync_core::note_ref::encode_uri_component(&published))),
                ("download", []) => {
                    // A weak ETag over the text, and 304 for a match, as
                    // Express (HedgeDoc 1) answers.
                    let etag = etag(&note.text);
                    if req.headers.get("if-none-match").is_some_and(|v| *v == etag) {
                        (304, vec![("etag", etag)], Vec::new())
                    } else {
                        (
                            200,
                            vec![("content-type", "text/markdown; charset=UTF-8".into()), ("etag", etag)],
                            note.text.clone().into_bytes(),
                        )
                    }
                }
                ("info", []) => json_answer(json!({
                    "title": note.title(), "description": null, "viewcount": note.view_count,
                    "createtime": note.created, "updatetime": note.updated,
                })),
                ("revision", []) => json_answer(json!({
                    "revision": note.revisions.iter().map(|(t, c)| json!({ "time": t, "length": c.encode_utf16().count() })).collect::<Vec<_>>()
                })),
                ("revision", [time]) => match note.revisions.iter().find(|(t, _)| t.to_string() == *time) {
                    Some((_, c)) => json_answer(json!({ "content": c, "patch": [], "authorship": [] })),
                    None => text(404, "Not Found"),
                },
                _ => redirect(format!("/{name}")),
            }
        }
        _ => text(404, "Not Found"),
    }
}

fn etag(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    format!("W/\"{:x}-{:016x}\"", text.len(), h.finish())
}

// ---- Realtime ----

fn realtime(mut stream: TcpStream, req: Request, shared: &Shared) -> std::io::Result<()> {
    let query: HashMap<String, String> =
        req.query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_owned(), decode(v))).collect();
    let upgrade = req.headers.get("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !upgrade || query.get("EIO").map(String::as_str) != Some("4") {
        return respond(&mut stream, 400, &[], b"{\"code\":5,\"message\":\"Unsupported protocol version\"}");
    }
    let key = req.headers.get("sec-websocket-key").cloned().unwrap_or_default();
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    respond(
        &mut stream,
        101,
        &[("upgrade", "websocket"), ("connection", "Upgrade"), ("sec-websocket-accept", &accept)],
        b"",
    )?;
    stream.set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut ws = WebSocket::from_raw_socket(stream, Role::Server, None);

    let (sid, user, note_name) = {
        let mut state = shared.state.lock().unwrap();
        state.counter += 1;
        let sid = format!("sid{}", state.counter);
        let user = state.user(req.headers.get("cookie").map(String::as_str));
        (sid, user, query.get("noteId").cloned().unwrap_or_default())
    };
    let open =
        json!({ "sid": sid, "upgrades": [], "pingInterval": 25000, "pingTimeout": 20000, "maxPayload": 1_000_000 });
    ws.send(Message::text(format!("0{open}"))).ok();

    let (tx, rx) = channel();
    let result = socket_loop(&mut ws, shared, &sid, user, &note_name, tx, rx);
    shared.state.lock().unwrap().leave(&sid);
    let _ = ws.close(None);
    let _ = ws.flush();
    result
}

#[allow(clippy::too_many_arguments)]
fn socket_loop(
    ws: &mut WebSocket<TcpStream>,
    shared: &Shared,
    sid: &str,
    user: Option<String>,
    note_name: &str,
    tx: Sender<Out>,
    rx: Receiver<Out>,
) -> std::io::Result<()> {
    let mut last_ping = Instant::now();
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        while let Ok(out) = rx.try_recv() {
            match out {
                Out::Frame(f) => {
                    if ws.send(Message::text(f)).is_err() {
                        return Ok(());
                    }
                }
                Out::Close => return Ok(()),
            }
        }
        if last_ping.elapsed() > Duration::from_secs(25) {
            last_ping = Instant::now();
            let _ = ws.send(Message::text("2"));
        }
        let frame = match ws.read() {
            Ok(Message::Text(t)) => t.as_str().to_owned(),
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
            {
                continue
            }
            Err(_) => return Ok(()),
        };
        let packet = match socketio::decode(&frame) {
            Ok(p) => p,
            Err(_) => return Ok(()),
        };
        let mut state = shared.state.lock().unwrap();
        match packet {
            Packet::Ping => {
                let _ = tx.send(Out::Frame("3".into()));
            }
            Packet::Close | Packet::Disconnect => return Ok(()),
            Packet::Event(name, args) => {
                if !on_event(&mut state, sid, user.as_deref(), &name, &args) {
                    return Ok(());
                }
            }
            Packet::Connected(_) => {
                let _ = tx.send(Out::Frame(format!("40{}", json!({ "sid": sid }))));
                // Find the note without creating it, as HedgeDoc's realtime does.
                let Some(i) = state.find(note_name) else {
                    let _ = tx.send(Out::Frame(socketio::event("info", &[json!({ "code": 404 })])));
                    let _ = tx.send(Out::Close);
                    continue;
                };
                if !state.notes[i].may_view(user.as_deref()) {
                    let _ = tx.send(Out::Frame(socketio::event("info", &[json!({ "code": 403 })])));
                    let _ = tx.send(Out::Close);
                    continue;
                }
                let color = format!("#{:06x}", (state.counter * 0x2f_6b_3d) & 0xff_ff_ff);
                state.conns.insert(
                    sid.to_owned(),
                    Conn { note: i, tx: tx.clone(), user: user.clone(), color, cursor: Value::Null },
                );
                state.visit(user.as_deref(), i);
                let note = &state.notes[i];
                let doc = json!({ "str": note.text, "revision": note.operations.len(), "clients": {}, "force": false });
                let _ = tx.send(Out::Frame(socketio::event("doc", &[doc])));
                state.broadcast(i, None, &state.online_users(i));
            }
            _ => {}
        }
    }
}

/// One event from a connected session; false to drop the connection.
fn on_event(state: &mut State, sid: &str, user: Option<&str>, name: &str, args: &[Value]) -> bool {
    let Some(conn) = state.conns.get(sid) else { return true };
    let (i, tx) = (conn.note, conn.tx.clone());
    match name {
        "refresh" => {
            let _ = tx.send(Out::Frame(socketio::event("refresh", &[state.info(i)])));
        }
        "operation" => {
            let note = &mut state.notes[i];
            let fault = note.fault.take();
            if fault == Some(Fault::DisconnectBeforeApply) {
                return false;
            }
            if fault.is_none() && (note.drop_operations || !note.may_edit(user)) {
                return true; // dropped silently, like HedgeDoc
            }
            let applied = (|| {
                let revision = args.first()?.as_u64()? as usize;
                let mut op = TextOperation::from_json(args.get(1)?).ok()?;
                for other in note.operations.get(revision..)? {
                    op = TextOperation::transform(&op, other).ok()?.0;
                }
                let text = op.apply(&note.text).ok()?;
                Some((op, text))
            })();
            let Some((op, text)) = applied else { return false };
            note.text = text;
            note.operations.push(op.clone());
            let revision = note.operations.len();
            let frame =
                socketio::event("operation", &[Value::from(sid), Value::from(revision), op.to_json(), Value::Null]);
            state.broadcast(i, Some(sid), &frame);
            if fault == Some(Fault::DisconnectAfterApply) {
                return false;
            }
            let _ = tx.send(Out::Frame(socketio::event("ack", &[Value::from(revision)])));
        }
        "online users" => {
            let _ = tx.send(Out::Frame(state.online_users(i)));
        }
        "cursor focus" | "cursor activity" => {
            let conn = state.conns.get_mut(sid).expect("connected");
            conn.cursor = args.first().cloned().unwrap_or(Value::Null);
            let frame = socketio::event(name, &[conn.out(sid)]);
            state.broadcast(i, Some(sid), &frame);
        }
        "cursor blur" => {
            state.conns.get_mut(sid).expect("connected").cursor = Value::Null;
            state.broadcast(i, Some(sid), &socketio::event("cursor blur", &[json!({ "id": sid })]));
        }
        "get_operations" => {
            let base = args.first().and_then(Value::as_u64).unwrap_or(0) as usize;
            let head = args.get(1).and_then(Value::as_u64).unwrap_or(0) as usize;
            let ops: Vec<Value> = state.notes[i]
                .operations
                .get(base..head)
                .unwrap_or_default()
                .iter()
                .map(TextOperation::to_json)
                .collect();
            let _ = tx.send(Out::Frame(socketio::event("operations", &[Value::from(head), Value::Array(ops)])));
        }
        "permission" => {
            let p = args.first().and_then(Value::as_str).unwrap_or_default();
            let note = &mut state.notes[i];
            if user.is_some() && user == note.owner.as_deref() && hedgesync_core::session::PERMISSIONS.contains(&p) {
                note.permission = p.to_owned();
                state.broadcast(i, None, &socketio::event("permission", &[json!({ "permission": p })]));
            }
        }
        "delete" if user.is_some() && user == state.notes[i].owner.as_deref() => delete_note(state, i),
        _ => {}
    }
    true
}

// ---- base64url (no padding), for long note IDs ----

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..=chunk.len() {
            out.push(B64[((n >> (18 - 6 * k)) & 63) as usize] as char);
        }
    }
    out
}

fn unbase64url(s: &str) -> Option<[u8; 16]> {
    if s.len() != 22 {
        return None;
    }
    let mut bits: u32 = 0;
    let mut nbits = 0;
    let mut out = Vec::with_capacity(16);
    for c in s.bytes() {
        let v = B64.iter().position(|&b| b == c)? as u32;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
            bits &= (1 << nbits) - 1;
        }
    }
    out.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_roundtrip() {
        let uuid: [u8; 16] = *b"0123456789abcdef";
        let s = base64url(&uuid);
        assert_eq!(s.len(), 22);
        assert_eq!(unbase64url(&s), Some(uuid));
    }
}
