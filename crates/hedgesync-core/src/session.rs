//! A HedgeDoc 1 realtime session as a sans-IO state machine.
//!
//! The session never touches the network or a clock. The caller (an IO
//! layer: [`crate::blocking`], the WASM binding, a test) drives it:
//!
//! - perform each [`Action`] from [`Session::poll_action`]: open the
//!   websocket ([`Action::Connect`], URL from [`Session::socket_url`]), send
//!   a text frame, or close the socket;
//! - report what happened: [`Session::handle_open`], [`Session::handle_frame`],
//!   [`Session::handle_close`];
//! - wake up at [`Session::next_deadline`] and call [`Session::handle_timeout`];
//! - read [`Event`]s from [`Session::poll_event`].
//!
//! Time is a caller-supplied [`Timestamp`] on any monotonic clock.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use serde_json::Value;

use crate::diff::diff;
use crate::doc::Doc;
use crate::error::{Error, ErrorKind, Result};
use crate::merge::{self, Merge};
use crate::operation::{OtError, TextOperation};
use crate::presence::{Cursor, User};
use crate::socketio::{self, Packet};
use crate::text::utf16_len;

/// HedgeDoc 1's note permissions.
pub const PERMISSIONS: [&str; 6] = ["freely", "editable", "limited", "locked", "protected", "private"];

/// Milliseconds on the caller's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    pub const fn from_millis(ms: u64) -> Self {
        Self(ms)
    }

    pub const fn as_millis(self) -> u64 {
        self.0
    }

    pub fn after(self, d: Duration) -> Self {
        Self(self.0.saturating_add(d.as_millis() as u64))
    }

    /// Time from `self` until `later`, zero if `later` is not later.
    pub fn until(self, later: Timestamp) -> Duration {
        Duration::from_millis(later.0.saturating_sub(self.0))
    }
}

/// Reconnect backoff: `initial`, doubling up to `max`, for at most
/// `max_attempts` consecutive failures (`None`: forever).
#[derive(Debug, Clone)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    pub max_attempts: Option<u32>,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { initial: Duration::from_millis(500), max: Duration::from_secs(30), max_attempts: Some(10) }
    }
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub server_url: String,
    pub note_id: String,
    /// Whether the connection carries a signed-in session (decides what the
    /// note's permission lets us do).
    pub signed_in: bool,
    /// From [`Action::Connect`] until the document arrives.
    pub connect_timeout: Duration,
    /// From sending an edit until the server acknowledges it. HedgeDoc drops
    /// edits it doesn't allow without telling; this is how we notice.
    pub ack_timeout: Duration,
    /// After the document arrives, how long to wait for the note's metadata
    /// before reporting ready without it.
    pub refresh_wait: Duration,
    /// `None`: a dropped connection stops the session.
    pub reconnect: Option<Backoff>,
    /// Largest note (UTF-16 code units) the session accepts.
    pub max_note_len: Option<usize>,
}

impl SessionConfig {
    pub fn new(server_url: impl Into<String>, note_id: impl Into<String>) -> Self {
        Self {
            server_url: server_url.into(),
            note_id: note_id.into(),
            signed_in: false,
            connect_timeout: Duration::from_secs(15),
            ack_timeout: Duration::from_secs(10),
            refresh_wait: Duration::from_secs(3),
            reconnect: Some(Backoff::default()),
            max_note_len: None,
        }
    }
}

/// What the IO layer must do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Open a websocket to [`Session::socket_url`] (with the session cookie),
    /// then call [`Session::handle_open`], or [`Session::handle_close`] on failure.
    Connect,
    /// Send this text frame.
    Send(String),
    /// Close the websocket. Don't report it with `handle_close`.
    Close,
}

/// The note's metadata from HedgeDoc's `refresh` message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoteInfo {
    pub title: String,
    pub permission: String,
    pub owner: Option<String>,
    pub last_change_user: Option<String>,
    pub update_time: Option<i64>,
    /// Accounts that wrote parts of the note.
    pub authors: Vec<Author>,
    /// Who wrote which part, as the server saw it when it sent this
    /// (HedgeDoc sends it again only on reconnects; edits since then are
    /// not reflected).
    pub authorship: Vec<AuthorshipSpan>,
}

/// An account that wrote part of a note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Author {
    pub user_id: String,
    pub name: String,
    pub color: Option<String>,
    pub photo: Option<String>,
}

/// A range of the note written by one account (`None`: anonymous), in
/// UTF-16 code units; times in milliseconds since the epoch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorshipSpan {
    pub user_id: Option<String>,
    pub start: usize,
    pub end: usize,
    pub created: Option<i64>,
    pub updated: Option<i64>,
}

fn parse_authors(d: &Value) -> Vec<Author> {
    let mut authors: Vec<Author> = d["authors"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, p)| {
            let s = |k: &str| p[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            Author { user_id: id.clone(), name: s("name").unwrap_or_default(), color: s("color"), photo: s("photo") }
        })
        .collect();
    authors.sort_by(|a, b| a.user_id.cmp(&b.user_id));
    authors
}

fn parse_authorship(d: &Value) -> Vec<AuthorshipSpan> {
    d["authorship"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|span| {
            let span = span.as_array()?;
            let n = |i: usize| span.get(i).and_then(Value::as_u64).map(|v| v as usize);
            let t = |i: usize| span.get(i).and_then(Value::as_i64);
            Some(AuthorshipSpan {
                user_id: span.first().and_then(Value::as_str).map(str::to_owned),
                start: n(1)?,
                end: n(2)?,
                created: t(3),
                updated: t(4),
            })
        })
        .collect()
}

/// How local edits pending at a reconnect were reconciled with the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resync {
    /// Nothing was pending; took the server's text.
    Reset,
    /// The server had applied our pending edit before the connection dropped.
    /// Edits others made meanwhile arrive as [`Event::Remote`] first.
    Acked,
    /// The server hadn't seen our pending edit; it was sent again, transformed
    /// against the edits others made meanwhile (which arrive as
    /// [`Event::Remote`] first).
    Resent,
    /// The server no longer had the edits made meanwhile (HedgeDoc 1 keeps
    /// them only while someone has the note open), so our pending edit was
    /// rebased onto a diff of the old and new text. A diff can misplace
    /// edits in repeated text, and can't tell whether the server applied our
    /// edit before restarting the note's history.
    Rebased,
    /// The server asked to discard pending edits.
    Discarded,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The document loaded; the session takes edits. [`Session::text`] is current.
    Ready {
        revision: u64,
    },
    /// Someone else edited; `operation` applies to the text before it.
    /// [`Session::text`] is the text after.
    Remote {
        client_id: Option<String>,
        operation: TextOperation,
    },
    /// Reconnected and caught up.
    Resynced(Resync),
    /// Every local edit has been acknowledged.
    Synchronized,
    NoteInfo(NoteInfo),
    /// Who has the note open, or where their cursors are, changed; read
    /// [`Session::users`]. Also sent when the connection drops (the list
    /// empties until the reconnect).
    Presence,
    /// The connection dropped; a reconnect is scheduled.
    Disconnected {
        error: Error,
        retry_at: Timestamp,
    },
    /// The note was deleted (by this session or another). A
    /// [`Event::Stopped`] with [`ErrorKind::NotFound`] follows.
    Deleted,
    /// The session ended. No more actions except a final [`Action::Close`].
    Stopped(Error),
}

#[derive(Debug, Clone)]
enum Ot {
    Synced,
    Awaiting(TextOperation),
    Buffered(TextOperation, TextOperation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conn {
    /// Waiting for the IO layer to open the socket, or for the document.
    Opening {
        deadline: Timestamp,
    },
    /// Document loaded.
    Live,
    /// Disconnected; reconnect at `until`.
    Waiting {
        until: Timestamp,
    },
    Stopped,
}

/// Waiting for the edits made while we were disconnected (`get_operations`).
#[derive(Debug, Clone)]
struct CatchUp {
    /// The reconnect's document and revision.
    revision: u64,
    doc: String,
    deadline: Timestamp,
    /// Operations and acks that arrived meanwhile, handled after catching up.
    queued: Vec<(String, Vec<Value>)>,
}

pub struct Session {
    config: SessionConfig,
    now: Timestamp,
    conn: Conn,
    ever_loaded: bool,
    ready_emitted: bool,
    attempts: u32,
    ping_window: Duration,
    ping_deadline: Option<Timestamp>,
    refresh_deadline: Option<Timestamp>,
    ack_deadline: Option<Timestamp>,
    catch_up: Option<CatchUp>,
    // Presence.
    socket_id: Option<String>,
    users: BTreeMap<String, User>,
    local_cursor: Option<Cursor>,
    cursor_shared: bool,
    // Document state.
    text: Doc,
    server_text: Doc,
    revision: u64,
    ot: Ot,
    info: NoteInfo,
    stop_error: Option<Error>,
    actions: VecDeque<Action>,
    events: VecDeque<Event>,
}

impl Session {
    /// A session that starts by asking to connect.
    pub fn new(config: SessionConfig, now: Timestamp) -> Self {
        let mut s = Self {
            conn: Conn::Opening { deadline: now.after(config.connect_timeout) },
            config,
            now,
            ever_loaded: false,
            ready_emitted: false,
            attempts: 0,
            ping_window: Duration::from_secs(45),
            ping_deadline: None,
            refresh_deadline: None,
            ack_deadline: None,
            catch_up: None,
            socket_id: None,
            users: BTreeMap::new(),
            local_cursor: None,
            cursor_shared: false,
            text: Doc::default(),
            server_text: Doc::default(),
            revision: 0,
            ot: Ot::Synced,
            info: NoteInfo::default(),
            stop_error: None,
            actions: VecDeque::new(),
            events: VecDeque::new(),
        };
        s.actions.push_back(Action::Connect);
        s
    }

    pub fn socket_url(&self) -> String {
        socketio::socket_url(&self.config.server_url, &self.config.note_id)
    }

    pub fn poll_action(&mut self) -> Option<Action> {
        self.actions.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// When to call [`Session::handle_timeout`] next.
    pub fn next_deadline(&self) -> Option<Timestamp> {
        let conn = match self.conn {
            Conn::Opening { deadline } => Some(deadline),
            Conn::Waiting { until } => Some(until),
            Conn::Live | Conn::Stopped => None,
        };
        if self.conn == Conn::Stopped {
            return None;
        }
        let catch_up = self.catch_up.as_ref().map(|c| c.deadline);
        [conn, self.ping_deadline, self.refresh_deadline, self.ack_deadline, catch_up].into_iter().flatten().min()
    }

    /// The document as this client sees it, local edits included.
    pub fn text(&self) -> &str {
        self.text.as_str()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn note_info(&self) -> &NoteInfo {
        &self.info
    }

    /// Everyone connected to the note, this session included, by connection ID.
    pub fn users(&self) -> impl Iterator<Item = &User> {
        self.users.values()
    }

    /// This session's own entry in [`Session::users`], once the server has
    /// listed it.
    pub fn own_user(&self) -> Option<&User> {
        self.socket_id.as_ref().and_then(|id| self.users.get(id))
    }

    /// Everyone else connected to the note.
    pub fn others(&self) -> impl Iterator<Item = &User> {
        let own = self.socket_id.clone();
        self.users.values().filter(move |u| Some(&u.id) != own.as_ref())
    }

    /// Show others where this session's cursor is (`None`: the editor lost
    /// focus). Kept across reconnects; sent once the document is loaded.
    pub fn set_cursor(&mut self, cursor: Option<Cursor>) {
        if cursor == self.local_cursor && (cursor.is_some() == self.cursor_shared || self.conn != Conn::Live) {
            return;
        }
        self.local_cursor = cursor;
        self.send_cursor();
    }

    fn send_cursor(&mut self) {
        if self.conn != Conn::Live {
            return;
        }
        let frame = match self.local_cursor {
            None if !self.cursor_shared => return,
            None => socketio::event("cursor blur", &[]),
            Some(c) => {
                let name = if self.cursor_shared { "cursor activity" } else { "cursor focus" };
                socketio::event(name, &[c.to_json()])
            }
        };
        self.cursor_shared = self.local_cursor.is_some();
        self.actions.push_back(Action::Send(frame));
    }

    pub fn is_ready(&self) -> bool {
        self.ready_emitted && self.conn != Conn::Stopped
    }

    pub fn is_stopped(&self) -> bool {
        self.conn == Conn::Stopped
    }

    /// The error that stopped the session (kind `Cancelled` only when the
    /// caller stopped it).
    pub fn stop_error(&self) -> Option<&Error> {
        self.stop_error.as_ref()
    }

    /// Every local edit acknowledged by the server.
    pub fn is_synchronized(&self) -> bool {
        matches!(self.ot, Ot::Synced)
    }

    /// Whether the note's permission lets this session edit. Owner-only
    /// notes (locked, protected, private) count as editable for a signed-in
    /// session until the user list shows its account isn't the owner's.
    pub fn can_edit(&self) -> bool {
        match self.info.permission.as_str() {
            "freely" | "" => true,
            "editable" | "limited" => self.config.signed_in,
            "locked" | "protected" | "private" => {
                let own = self.own_user().and_then(|u| u.user_id.as_deref());
                self.config.signed_in
                    && (own.is_none() || self.info.owner.is_none() || own == self.info.owner.as_deref())
            }
            _ => false,
        }
    }

    // ---- IO callbacks ----

    /// The websocket is open.
    pub fn handle_open(&mut self, now: Timestamp) {
        self.now = now;
        self.ping_deadline = Some(now.after(self.ping_window));
    }

    /// The websocket closed or could not be opened.
    pub fn handle_close(&mut self, error: Error, now: Timestamp) {
        self.now = now;
        if self.conn != Conn::Stopped {
            self.connection_lost(error, false);
        }
    }

    pub fn handle_frame(&mut self, frame: &str, now: Timestamp) {
        self.now = now;
        if self.conn == Conn::Stopped {
            return;
        }
        let packet = match socketio::decode(frame) {
            Ok(p) => p,
            Err(e) => return self.connection_lost(Error::new(ErrorKind::Protocol, e), true),
        };
        match packet {
            Packet::Open { ping_interval, ping_timeout } => {
                self.ping_window = Duration::from_millis(ping_interval + ping_timeout);
                self.ping_deadline = Some(now.after(self.ping_window));
                self.actions.push_back(Action::Send(socketio::CONNECT.into()));
            }
            Packet::Ping => {
                self.ping_deadline = Some(now.after(self.ping_window));
                self.actions.push_back(Action::Send(socketio::PONG.into()));
            }
            Packet::Close | Packet::Disconnect => {
                self.connection_lost(Error::new(ErrorKind::Transport, "the server closed the connection"), true)
            }
            Packet::ConnectError(message) => {
                let kind = if message.contains("AUTH") { ErrorKind::Unauthorized } else { ErrorKind::Forbidden };
                self.stop(Error::new(kind, format!("the server refused the connection: {message}")));
            }
            Packet::Event(name, args) => {
                if let Err(e) = self.handle_event(&name, args) {
                    self.desync(e);
                }
            }
            Packet::Connected(sid) => self.socket_id = sid,
            Packet::Pong | Packet::Other => {}
        }
    }

    pub fn handle_timeout(&mut self, now: Timestamp) {
        self.now = now;
        match self.conn {
            Conn::Stopped => return,
            Conn::Waiting { until } if until <= now => {
                self.conn = Conn::Opening { deadline: now.after(self.config.connect_timeout) };
                self.ping_deadline = None;
                self.actions.push_back(Action::Connect);
            }
            Conn::Opening { deadline } if deadline <= now => {
                return self
                    .connection_lost(Error::new(ErrorKind::Timeout, "timed out waiting for the document"), true);
            }
            _ => {}
        }
        if self.catch_up.as_ref().is_some_and(|c| c.deadline <= now) {
            tracing::debug!("no answer to get_operations; rebasing by diff");
            if let Err(e) = self.finish_catch_up(None) {
                return self.desync(e);
            }
        }
        if self.ack_deadline.is_some_and(|d| d <= now) {
            let permission = &self.info.permission;
            return self.stop(Error::new(
                ErrorKind::Forbidden,
                format!(
                    "the server did not acknowledge edits within {}s; this session is probably not \
                     allowed to edit the note (permission: {})",
                    self.config.ack_timeout.as_secs(),
                    if permission.is_empty() { "unknown" } else { permission }
                ),
            ));
        }
        if self.refresh_deadline.is_some_and(|d| d <= now) {
            self.refresh_deadline = None;
            self.emit_ready();
        }
        if self.conn == Conn::Live && self.ping_deadline.is_some_and(|d| d <= now) {
            self.connection_lost(Error::new(ErrorKind::Transport, "the server stopped answering"), true);
        }
    }

    /// Ask the server to change the note's permission. Only the owner may;
    /// HedgeDoc ignores anyone else without a reply, so a caller waits for
    /// an [`Event::NoteInfo`] carrying the new permission, with a timeout.
    pub fn set_permission(&mut self, permission: &str) -> Result<()> {
        if !PERMISSIONS.contains(&permission) {
            return Err(Error::new(
                ErrorKind::Protocol,
                format!("unknown permission '{permission}' (one of: {})", PERMISSIONS.join(", ")),
            ));
        }
        self.check_owner("change the note's permission")?;
        self.actions.push_back(Action::Send(socketio::event("permission", &[Value::from(permission)])));
        Ok(())
    }

    /// Ask the server to delete the note. Only the owner may; on success the
    /// server answers with [`Event::Deleted`], otherwise with nothing.
    pub fn delete_note(&mut self) -> Result<()> {
        self.check_owner("delete the note")?;
        self.actions.push_back(Action::Send(socketio::event("delete", &[])));
        Ok(())
    }

    fn check_owner(&self, what: &str) -> Result<()> {
        if let Some(e) = &self.stop_error {
            return Err(e.clone());
        }
        if self.conn != Conn::Live {
            return Err(Error::new(ErrorKind::Transport, format!("not connected; cannot {what}")));
        }
        if !self.config.signed_in {
            return Err(Error::new(
                ErrorKind::Unauthorized,
                format!("only the note's owner can {what}; sign in first"),
            ));
        }
        let Some(owner) = &self.info.owner else {
            return Err(Error::new(
                ErrorKind::Forbidden,
                format!("the note has no owner (it was created anonymously), so nobody can {what}"),
            ));
        };
        if let Some(me) = self.own_user().and_then(|u| u.user_id.as_ref()) {
            if me != owner {
                return Err(Error::new(
                    ErrorKind::Forbidden,
                    format!("only the note's owner can {what}, and this session belongs to another account"),
                ));
            }
        }
        Ok(())
    }

    /// End the session at the caller's request.
    pub fn stop_by_caller(&mut self) {
        if self.conn != Conn::Stopped {
            self.stop(Error::new(ErrorKind::Cancelled, "stopped"));
        }
    }

    // ---- Local edits ----

    /// Apply a local edit (against [`Session::text`]) and send it.
    pub fn submit(&mut self, operation: TextOperation, now: Timestamp) -> Result<()> {
        self.now = now;
        self.check_editable()?;
        if operation.is_noop() {
            return Ok(());
        }
        let text = self.text.applied(&operation)?;
        self.check_size(text.len_utf16())?;
        self.text = text;
        self.apply_client(operation)?;
        Ok(())
    }

    /// Replace the document with `text`, as a minimal edit.
    pub fn set_text(&mut self, text: &str, now: Timestamp) -> Result<()> {
        let op = diff(self.text.as_str(), text);
        self.submit(op, now)
    }

    /// Conditional write, merge form: apply base → local on top of whatever
    /// the note holds now, keeping others' edits since `base`.
    pub fn merge(&mut self, base: &str, local: &str, now: Timestamp) -> Result<Merge> {
        let m = merge::merge(base, local, self.text.as_str())?;
        self.submit(m.operation.clone(), now)?;
        Ok(m)
    }

    /// Conditional write, strict form: write `local` only if the note still
    /// holds `base`. `Ok(false)` is a conflict; nothing was sent.
    pub fn replace_if_unchanged(&mut self, base: &str, local: &str, now: Timestamp) -> Result<bool> {
        match merge::replace_if_unchanged(base, local, self.text.as_str()) {
            Some(op) => self.submit(op, now).map(|()| true),
            None => Ok(false),
        }
    }

    // ---- Internals ----

    fn check_editable(&self) -> Result<()> {
        if let Some(e) = &self.stop_error {
            return Err(e.clone());
        }
        if !self.ever_loaded {
            return Err(Error::new(ErrorKind::Protocol, "the document has not loaded yet"));
        }
        if !self.can_edit() {
            return Err(Error::new(
                ErrorKind::Forbidden,
                format!("this session may not edit the note (permission: {})", self.info.permission),
            ));
        }
        Ok(())
    }

    /// `len`: the text's length in UTF-16 units.
    fn check_size(&self, len: usize) -> Result<()> {
        match self.config.max_note_len {
            Some(max) if len > max => {
                Err(Error::new(ErrorKind::TooLarge, format!("the note is longer than the limit of {max} characters")))
            }
            _ => Ok(()),
        }
    }

    fn handle_event(&mut self, name: &str, args: Vec<Value>) -> Result<(), OtError> {
        if let Some(c) = &mut self.catch_up {
            if matches!(name, "operation" | "ack") {
                c.queued.push((name.to_owned(), args));
                return Ok(());
            }
        }
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        match name {
            "doc" => {
                let data = arg(0);
                let text = data["str"].as_str().unwrap_or_default().to_owned();
                let revision = data["revision"].as_u64().unwrap_or(0);
                let force = data["force"].as_bool().unwrap_or(false);
                if let Err(e) = self.check_size(utf16_len(&text)) {
                    self.stop(e);
                    return Ok(());
                }
                self.conn = Conn::Live;
                self.attempts = 0;
                self.cursor_shared = false;
                self.actions.push_back(Action::Send(socketio::event("refresh", &[])));
                self.send_cursor();
                if !self.ever_loaded {
                    self.ever_loaded = true;
                    self.text = Doc::from(text);
                    self.server_text = self.text.clone();
                    self.revision = revision;
                    self.refresh_deadline = Some(self.now.after(self.config.refresh_wait));
                } else if let Some(outcome) = self.reconnected(revision, text, force)? {
                    self.events.push_back(Event::Resynced(outcome));
                }
            }
            "refresh" => {
                let d = arg(0);
                let s = |k: &str| d[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                self.info = NoteInfo {
                    title: s("title").unwrap_or_default(),
                    permission: s("permission").unwrap_or_default(),
                    owner: s("owner"),
                    last_change_user: s("lastchangeuser"),
                    update_time: d["updatetime"].as_i64(),
                    authors: parse_authors(&d),
                    authorship: parse_authorship(&d),
                };
                self.events.push_back(Event::NoteInfo(self.info.clone()));
                if self.refresh_deadline.take().is_some() {
                    self.emit_ready();
                }
            }
            "online users" => {
                self.users = arg(0)["users"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(User::from_json)
                    .map(|u| (u.id.clone(), u))
                    .collect();
                self.events.push_back(Event::Presence);
            }
            "user status" | "cursor focus" | "cursor activity" => {
                if let Some(user) = User::from_json(&arg(0)) {
                    self.users.insert(user.id.clone(), user);
                    self.events.push_back(Event::Presence);
                }
            }
            "cursor blur" => {
                if let Some(user) = arg(0)["id"].as_str().and_then(|id| self.users.get_mut(id)) {
                    user.cursor = None;
                    self.events.push_back(Event::Presence);
                }
            }
            "client_left" => {
                if arg(0).as_str().and_then(|id| self.users.remove(id)).is_some() {
                    self.events.push_back(Event::Presence);
                }
            }
            "permission" => {
                if let Some(p) = arg(0)["permission"].as_str() {
                    self.info.permission = p.to_owned();
                    self.events.push_back(Event::NoteInfo(self.info.clone()));
                }
            }
            "info" => match arg(0)["code"].as_u64() {
                Some(403) => self.stop(Error::new(ErrorKind::Forbidden, "access to the note is forbidden")),
                Some(404) => self.stop(Error::new(ErrorKind::NotFound, "the note does not exist")),
                _ => {}
            },
            "delete" => {
                self.events.push_back(Event::Deleted);
                self.stop(Error::new(ErrorKind::NotFound, "the note was deleted"));
            }
            "ack" if self.ever_loaded => {
                let revision = arg(0).as_u64().ok_or_else(|| OtError("ack without a revision".into()))?;
                self.server_ack(revision)?;
            }
            "operations" if self.catch_up.is_some() => {
                let head = arg(0).as_u64();
                let operations = arg(1);
                let operations = match operations.as_array() {
                    Some(ops) if head == self.catch_up.as_ref().map(|c| c.revision) => Some(ops.clone()),
                    _ => None,
                };
                self.finish_catch_up(operations)?;
            }
            "operation" if self.ever_loaded => {
                let client_id = arg(0).as_str().map(str::to_owned);
                let revision = arg(1).as_u64().ok_or_else(|| OtError("operation without a revision".into()))?;
                let op = TextOperation::from_json(&arg(2))?;
                self.apply_server(revision, op, client_id)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_ready(&mut self) {
        if !self.ready_emitted {
            self.ready_emitted = true;
            self.events.push_back(Event::Ready { revision: self.revision });
        }
    }

    fn send_operation(&mut self, operation: &TextOperation) {
        if self.conn != Conn::Live || self.catch_up.is_some() {
            return; // Sent again (or rebased) after the reconnect.
        }
        let frame = socketio::event("operation", &[Value::from(self.revision), operation.to_json(), Value::Null]);
        self.actions.push_back(Action::Send(frame));
        self.ack_deadline = Some(self.now.after(self.config.ack_timeout));
    }

    fn apply_client(&mut self, op: TextOperation) -> Result<(), OtError> {
        self.ot = match std::mem::replace(&mut self.ot, Ot::Synced) {
            Ot::Synced => {
                self.send_operation(&op);
                Ot::Awaiting(op)
            }
            Ot::Awaiting(o) => Ot::Buffered(o, op),
            Ot::Buffered(o, b) => {
                let b2 = b.compose(&op);
                match b2 {
                    Ok(b2) => Ot::Buffered(o, b2),
                    Err(e) => {
                        self.ot = Ot::Buffered(o, b);
                        return Err(e);
                    }
                }
            }
        };
        Ok(())
    }

    fn apply_server(&mut self, revision: u64, op: TextOperation, client_id: Option<String>) -> Result<(), OtError> {
        if revision != self.revision + 1 {
            return Err(OtError(format!("expected revision {}, got {revision}", self.revision + 1)));
        }
        let server_text = self.server_text.applied(&op)?;
        let (ot, local) = match &self.ot {
            Ot::Synced => (Ot::Synced, op.clone()),
            Ot::Awaiting(o) => {
                let (o2, op2) = TextOperation::transform(o, &op)?;
                (Ot::Awaiting(o2), op2)
            }
            Ot::Buffered(o, b) => {
                let (o2, op1) = TextOperation::transform(o, &op)?;
                let (b2, op2) = TextOperation::transform(b, &op1)?;
                (Ot::Buffered(o2, b2), op2)
            }
        };
        let text = self.text.applied(&local)?;
        self.revision = revision;
        self.server_text = server_text;
        self.ot = ot;
        self.set_remote_text(text, local, client_id);
        Ok(())
    }

    fn set_remote_text(&mut self, text: Doc, operation: TextOperation, client_id: Option<String>) {
        if let Err(e) = self.check_size(text.len_utf16()) {
            self.stop(e);
            return;
        }
        self.text = text;
        self.events.push_back(Event::Remote { client_id, operation });
    }

    fn server_ack(&mut self, revision: u64) -> Result<(), OtError> {
        if revision != self.revision + 1 {
            return Err(OtError(format!("ack for revision {revision}, expected {}", self.revision + 1)));
        }
        self.ack_outstanding(revision)
    }

    /// The server applied our outstanding edit as `revision`.
    fn ack_outstanding(&mut self, revision: u64) -> Result<(), OtError> {
        let outstanding = match &self.ot {
            Ot::Synced => return Err(OtError("ack without a pending edit".into())),
            Ot::Awaiting(o) | Ot::Buffered(o, _) => o.clone(),
        };
        self.server_text = self.server_text.applied(&outstanding)?;
        self.revision = revision;
        self.ack_deadline = None;
        match std::mem::replace(&mut self.ot, Ot::Synced) {
            Ot::Buffered(_, b) => {
                self.send_operation(&b);
                self.ot = Ot::Awaiting(b);
            }
            _ => self.events.push_back(Event::Synchronized),
        }
        Ok(())
    }

    /// A fresh `doc` after a reconnect: reconcile pending local edits.
    /// `None` while the edits made meanwhile are being fetched.
    fn reconnected(&mut self, revision: u64, doc: String, force: bool) -> Result<Option<Resync>, OtError> {
        self.ack_deadline = None;
        self.catch_up = None;
        if self.pending()?.is_none() {
            self.reset(revision, doc);
            return Ok(Some(Resync::Reset));
        }
        if force {
            self.reset(revision, doc);
            return Ok(Some(Resync::Discarded));
        }
        let outstanding = match &self.ot {
            Ot::Awaiting(o) | Ot::Buffered(o, _) => o.clone(),
            Ot::Synced => unreachable!("pending edits without an outstanding one"),
        };
        // Nothing else changed: the server either has our edit or not.
        if self.server_text.applied(&outstanding).is_ok_and(|t| t == *doc.as_str()) {
            self.ack_outstanding(revision)?;
            return Ok(Some(Resync::Acked));
        }
        if self.server_text == *doc.as_str() {
            self.revision = revision;
            self.send_operation(&outstanding);
            return Ok(Some(Resync::Resent));
        }
        // Others edited: fetch what they did, if the server still has it.
        if revision > self.revision {
            let base = self.revision;
            self.actions.push_back(Action::Send(socketio::event(
                "get_operations",
                &[Value::from(base), Value::from(revision)],
            )));
            self.catch_up =
                Some(CatchUp { revision, doc, deadline: self.now.after(self.config.ack_timeout), queued: Vec::new() });
            return Ok(None);
        }
        self.rebase(revision, doc)?;
        Ok(Some(Resync::Rebased))
    }

    /// Outstanding and buffered local edits composed; `None` if there are none.
    fn pending(&self) -> Result<Option<TextOperation>, OtError> {
        let pending = match &self.ot {
            Ot::Synced => None,
            Ot::Awaiting(o) => Some(o.clone()),
            Ot::Buffered(o, b) => Some(o.compose(b)?),
        };
        Ok(pending.filter(|p| !p.is_noop()))
    }

    /// The server's answer to `get_operations` (`None`: no usable answer).
    /// Replays the missed edits as if they had arrived live, recognizing our
    /// own outstanding edit among them; falls back to a diff rebase when the
    /// history doesn't lead to the reconnect's document, which happens when
    /// the server restarted the note's history.
    fn finish_catch_up(&mut self, operations: Option<Vec<Value>>) -> Result<(), OtError> {
        let Some(catch_up) = self.catch_up.as_mut() else { return Ok(()) };
        let queued = std::mem::take(&mut catch_up.queued);
        let (revision, doc) = (catch_up.revision, catch_up.doc.clone());
        let saved = (self.text.clone(), self.server_text.clone(), self.revision, self.ot.clone(), self.events.len());
        let replayed = operations.ok_or_else(|| OtError("no history".into())).and_then(|ops| self.replay(&ops));
        self.catch_up = None;
        if self.is_stopped() {
            return Ok(());
        }
        let outcome = match replayed {
            Ok(acked) if self.server_text == *doc.as_str() && self.revision == revision => {
                match &self.ot {
                    Ot::Awaiting(o) | Ot::Buffered(o, _) => {
                        let o = o.clone();
                        self.send_operation(&o);
                    }
                    Ot::Synced => {}
                }
                if acked {
                    Resync::Acked
                } else {
                    Resync::Resent
                }
            }
            _ => {
                (self.text, self.server_text, self.revision, self.ot) = (saved.0, saved.1, saved.2, saved.3);
                self.events.truncate(saved.4);
                self.rebase(revision, doc)?;
                Resync::Rebased
            }
        };
        self.events.push_back(Event::Resynced(outcome));
        for (name, args) in queued {
            self.handle_event(&name, args)?;
        }
        Ok(())
    }

    /// Apply missed server operations, starting at `self.revision`; true if
    /// one of them was our outstanding edit.
    fn replay(&mut self, operations: &[Value]) -> Result<bool, OtError> {
        let mut acked = false;
        for raw in operations {
            let op = TextOperation::from_json(raw)?;
            let revision = self.revision + 1;
            let ours = matches!(&self.ot, Ot::Awaiting(o) | Ot::Buffered(o, _) if *o == op);
            if ours && !acked {
                acked = true;
                self.ack_outstanding(revision)?;
            } else {
                self.apply_server(revision, op, None)?;
            }
            if self.is_stopped() {
                break;
            }
        }
        Ok(acked)
    }

    /// Rebase pending edits onto `doc` by diffing it with the last server
    /// text we knew.
    fn rebase(&mut self, revision: u64, doc: String) -> Result<(), OtError> {
        let pending = self.pending()?.unwrap_or_default();
        let theirs = diff(self.server_text.as_str(), &doc);
        let (pending2, local) = TextOperation::transform(&pending, &theirs)?;
        let text = self.text.applied(&local)?;
        self.revision = revision;
        self.server_text = Doc::from(doc);
        self.ot = Ot::Synced;
        if !local.is_noop() {
            self.set_remote_text(text, local, None);
        }
        if !pending2.is_noop() {
            self.send_operation(&pending2);
            self.ot = Ot::Awaiting(pending2);
        } else {
            self.events.push_back(Event::Synchronized);
        }
        Ok(())
    }

    fn reset(&mut self, revision: u64, doc: String) {
        let op = diff(self.text.as_str(), &doc);
        self.revision = revision;
        self.server_text = Doc::from(doc);
        self.ot = Ot::Synced;
        if !op.is_noop() {
            self.set_remote_text(self.server_text.clone(), op, None);
        }
    }

    /// Client and server disagree: drop the connection and rebuild from a
    /// fresh `doc`, rebasing pending edits.
    fn desync(&mut self, e: OtError) {
        tracing::warn!(error = %e, "OT desync; reconnecting");
        self.connection_lost(Error::new(ErrorKind::Protocol, format!("out of sync with the server: {e}")), true);
    }

    fn connection_lost(&mut self, error: Error, close: bool) {
        if close {
            self.actions.push_back(Action::Close);
        }
        self.ping_deadline = None;
        self.refresh_deadline = None;
        self.ack_deadline = None;
        self.catch_up = None;
        self.cursor_shared = false;
        self.socket_id = None;
        if !self.users.is_empty() {
            self.users.clear();
            self.events.push_back(Event::Presence);
        }
        let backoff = match &self.config.reconnect {
            Some(b) if self.ever_loaded && b.max_attempts.is_none_or(|max| self.attempts < max) => b.clone(),
            _ => return self.stop_without_close(error),
        };
        let delay = backoff.initial.saturating_mul(1 << self.attempts.min(16)).min(backoff.max);
        self.attempts += 1;
        let until = self.now.after(delay);
        self.conn = Conn::Waiting { until };
        self.events.push_back(Event::Disconnected { error, retry_at: until });
    }

    fn stop(&mut self, error: Error) {
        self.actions.push_back(Action::Close);
        self.stop_without_close(error);
    }

    fn stop_without_close(&mut self, error: Error) {
        self.conn = Conn::Stopped;
        self.ping_deadline = None;
        self.refresh_deadline = None;
        self.ack_deadline = None;
        self.catch_up = None;
        self.stop_error = Some(error.clone());
        self.events.push_back(Event::Stopped(error));
    }
}
