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

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::Value;

use crate::diff::diff;
use crate::error::{Error, ErrorKind, Result};
use crate::merge::{self, Merge};
use crate::operation::{OtError, TextOperation};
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
}

/// How local edits pending at a reconnect were reconciled with the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resync {
    /// Nothing was pending; took the server's text.
    Reset,
    /// The server had applied our pending edit before the connection dropped.
    Acked,
    /// The server hadn't seen it; sent it again.
    Resent,
    /// Others edited meanwhile; our pending edit was rebased onto their text.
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
    // Document state.
    text: String,
    server_text: String,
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
            text: String::new(),
            server_text: String::new(),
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
        [conn, self.ping_deadline, self.refresh_deadline, self.ack_deadline].into_iter().flatten().min()
    }

    /// The document as this client sees it, local edits included.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn note_info(&self) -> &NoteInfo {
        &self.info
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

    /// Whether the note's permission lets this session edit (best guess:
    /// owner-only notes count as editable when signed in).
    pub fn can_edit(&self) -> bool {
        match self.info.permission.as_str() {
            "freely" | "" => true,
            "editable" | "limited" | "locked" | "protected" | "private" => self.config.signed_in,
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
            Packet::Connected | Packet::Pong | Packet::Other => {}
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
        if self.info.owner.is_none() {
            return Err(Error::new(
                ErrorKind::Forbidden,
                format!("the note has no owner (it was created anonymously), so nobody can {what}"),
            ));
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
        let text = operation.apply(&self.text)?;
        self.check_size(&text)?;
        self.text = text;
        self.apply_client(operation)?;
        Ok(())
    }

    /// Replace the document with `text`, as a minimal edit.
    pub fn set_text(&mut self, text: &str, now: Timestamp) -> Result<()> {
        let op = diff(&self.text, text);
        self.submit(op, now)
    }

    /// Conditional write, merge form: apply base → local on top of whatever
    /// the note holds now, keeping others' edits since `base`.
    pub fn merge(&mut self, base: &str, local: &str, now: Timestamp) -> Result<Merge> {
        let m = merge::merge(base, local, &self.text)?;
        self.submit(m.operation.clone(), now)?;
        Ok(m)
    }

    /// Conditional write, strict form: write `local` only if the note still
    /// holds `base`. `Ok(false)` is a conflict; nothing was sent.
    pub fn replace_if_unchanged(&mut self, base: &str, local: &str, now: Timestamp) -> Result<bool> {
        match merge::replace_if_unchanged(base, local, &self.text) {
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

    fn check_size(&self, text: &str) -> Result<()> {
        match self.config.max_note_len {
            Some(max) if utf16_len(text) > max => {
                Err(Error::new(ErrorKind::TooLarge, format!("the note is longer than the limit of {max} characters")))
            }
            _ => Ok(()),
        }
    }

    fn handle_event(&mut self, name: &str, args: Vec<Value>) -> Result<(), OtError> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        match name {
            "doc" => {
                let data = arg(0);
                let text = data["str"].as_str().unwrap_or_default().to_owned();
                let revision = data["revision"].as_u64().unwrap_or(0);
                let force = data["force"].as_bool().unwrap_or(false);
                if let Err(e) = self.check_size(&text) {
                    self.stop(e);
                    return Ok(());
                }
                self.conn = Conn::Live;
                self.attempts = 0;
                self.actions.push_back(Action::Send(socketio::event("refresh", &[])));
                if !self.ever_loaded {
                    self.ever_loaded = true;
                    self.text = text.clone();
                    self.server_text = text;
                    self.revision = revision;
                    self.refresh_deadline = Some(self.now.after(self.config.refresh_wait));
                } else {
                    let outcome = self.reconnected(revision, text, force)?;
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
                };
                self.events.push_back(Event::NoteInfo(self.info.clone()));
                if self.refresh_deadline.take().is_some() {
                    self.emit_ready();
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
        if self.conn != Conn::Live {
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
        let server_text = op.apply(&self.server_text)?;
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
        let text = local.apply(&self.text)?;
        self.revision = revision;
        self.server_text = server_text;
        self.ot = ot;
        self.set_remote_text(text, local, client_id);
        Ok(())
    }

    fn set_remote_text(&mut self, text: String, operation: TextOperation, client_id: Option<String>) {
        if let Err(e) = self.check_size(&text) {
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
        let outstanding = match &self.ot {
            Ot::Synced => return Err(OtError("ack without a pending edit".into())),
            Ot::Awaiting(o) | Ot::Buffered(o, _) => o.clone(),
        };
        self.server_text = outstanding.apply(&self.server_text)?;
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
    fn reconnected(&mut self, revision: u64, doc: String, force: bool) -> Result<Resync, OtError> {
        self.ack_deadline = None;
        let (outstanding, pending) = match &self.ot {
            Ot::Synced => (None, None),
            Ot::Awaiting(o) => (Some(o.clone()), Some(o.clone())),
            Ot::Buffered(o, b) => (Some(o.clone()), Some(o.compose(b)?)),
        };
        let Some(pending) = pending.filter(|p| !p.is_noop()) else {
            self.reset(revision, doc);
            return Ok(Resync::Reset);
        };
        if force {
            self.reset(revision, doc);
            return Ok(Resync::Discarded);
        }
        if let Some(o) = &outstanding {
            if revision == self.revision + 1 && o.apply(&self.server_text).ok().as_deref() == Some(doc.as_str()) {
                self.server_ack(revision)?;
                return Ok(Resync::Acked);
            }
            if revision == self.revision && doc == self.server_text {
                let o = o.clone();
                self.send_operation(&o);
                return Ok(Resync::Resent);
            }
        }
        // Others edited while we were away: rebase pending edits onto their text.
        let theirs = diff(&self.server_text, &doc);
        let (pending2, local) = TextOperation::transform(&pending, &theirs)?;
        let text = local.apply(&self.text)?;
        self.revision = revision;
        self.server_text = doc;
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
        Ok(Resync::Rebased)
    }

    fn reset(&mut self, revision: u64, doc: String) {
        let op = diff(&self.text, &doc);
        self.revision = revision;
        self.server_text = doc.clone();
        self.ot = Ot::Synced;
        if !op.is_noop() {
            self.set_remote_text(doc, op, None);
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
        self.stop_error = Some(error.clone());
        self.events.push_back(Event::Stopped(error));
    }
}
