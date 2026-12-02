//! A blocking client: HTTP on reqwest, the realtime session on tungstenite.
//! No async runtime. A [`LiveSession`] runs on the caller's thread; a
//! [`CancelHandle`] stops it promptly from another.

use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{HandshakeError, Message, WebSocket};

use crate::api::{Api, Call, HttpResponse};
use crate::error::{Error, ErrorKind, Result};
use crate::merge::Merge;
use crate::note_ref::NoteRef;
use crate::presence::{Cursor, User};
use crate::session::{Action, Backoff, Event, NoteInfo, Session, SessionConfig, Timestamp};
use crate::TextOperation;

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

pub use crate::api::{CreateNote, HistoryEntry, NoteIdentity, NoteMetadata, Profile, PublicView, RevisionInfo};

pub struct Client {
    http: reqwest::blocking::Client,
    api: Api,
    config: ClientConfig,
}

impl Client {
    pub fn new(config: ClientConfig) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(config.http_timeout)
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::new(ErrorKind::Transport, format!("could not set up HTTP: {e}")))?;
        let mut api = Api::new(&config.server_url, config.cookie.clone());
        api.max_note_len = config.max_note_len;
        api.headers = config.headers.clone();
        Ok(Self { http, api, config })
    }

    /// The calls this client makes, for running them elsewhere.
    pub fn api(&self) -> &Api {
        &self.api
    }

    /// Run an API call over HTTP.
    pub fn run<T>(&self, call: Call<T>) -> Result<T> {
        let req = call.request();
        let method = reqwest::Method::from_bytes(req.method.as_bytes())
            .map_err(|_| Error::new(ErrorKind::Protocol, format!("bad HTTP method {}", req.method)))?;
        let mut builder = self.http.request(method, &req.url);
        for (name, value) in &req.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = &req.body {
            builder = builder.body(body.clone());
        }
        let resp = builder.send().map_err(http_error)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = resp.bytes().map_err(http_error)?.to_vec();
        call.finish(&HttpResponse { status, headers, body })
    }

    /// A note's current text, over HTTP.
    pub fn download(&self, note_id: &str) -> Result<String> {
        self.run(self.api.download(note_id))
    }

    /// Create a note. Without an alias HedgeDoc picks the ID; with one
    /// (FreeURL, if the server allows it) the note gets that name. A
    /// permission is set afterwards over the realtime connection, which
    /// needs a signed-in session (the creator owns the note).
    pub fn create(&self, note: &CreateNote<'_>) -> Result<NoteRef> {
        let created = self.run(self.api.create(note))?;
        if let Some(permission) = note.permission {
            self.set_permission(&created.note_id, permission)?;
        }
        Ok(created)
    }

    /// The note's identity on this server, for noticing when a name
    /// starts pointing at a different note.
    ///
    /// HedgeDoc 1 publishes a note under its alias if it has one, else its
    /// short ID (`/{id}/publish` redirects to `/s/{that}`); neither changes
    /// over the note's life, but a deleted alias can be taken again by a new
    /// note, so the identity also carries the note's creation time.
    /// Two requests (`/publish`, `/info`), neither of which creates a note.
    /// `NotFound` when no note has this name, `Forbidden` when it exists but
    /// this session may not see it.
    pub fn resolve(&self, note_id: &str) -> Result<NoteIdentity> {
        let public_id = self.run(self.api.published_name(note_id))?;
        let info = self.info(note_id)?;
        crate::api::identity(&self.api, public_id, &info)
    }

    /// Where the note is read publicly (published page or slides).
    pub fn public_url(&self, note_id: &str, view: PublicView) -> Result<String> {
        self.run(self.api.public_url(note_id, view))
    }

    /// The note's metadata from HTTP (`/info`). Permission and owner are
    /// only known over the realtime connection ([`LiveSession::note_info`]).
    pub fn info(&self, note_id: &str) -> Result<NoteMetadata> {
        self.run(self.api.info(note_id))
    }

    /// The signed-in account; `Unauthorized` for an anonymous session.
    pub fn profile(&self) -> Result<Profile> {
        self.run(self.api.profile())
    }

    /// The signed-in account's history: notes visited, with tags and pins.
    pub fn history(&self) -> Result<Vec<HistoryEntry>> {
        self.run(self.api.history())
    }

    /// Pin or unpin a note in the signed-in account's history.
    pub fn set_history_pinned(&self, note_id: &str, pinned: bool) -> Result<()> {
        self.run(self.api.set_history_pinned(note_id, pinned))
    }

    /// Saved revisions of a note, as the server lists them.
    pub fn revisions(&self, note_id: &str) -> Result<Vec<RevisionInfo>> {
        self.run(self.api.revisions(note_id))
    }

    /// The note's text at a saved revision (`time` from [`Client::revisions`]).
    pub fn revision(&self, note_id: &str, time: i64) -> Result<String> {
        self.run(self.api.revision(note_id, time))
    }

    /// Change a note's permission (owner only), over a short realtime connection.
    pub fn set_permission(&self, note_id: &str, permission: &str) -> Result<()> {
        let mut live = self.open(note_id)?;
        live.set_permission(permission, self.config.ack_timeout)
    }

    /// Delete a note (owner only), over a short realtime connection.
    pub fn delete(&self, note_id: &str) -> Result<()> {
        let mut live = self.open(note_id)?;
        live.delete(self.config.ack_timeout)
    }

    /// The signed-in account's export: a zip of all its notes.
    pub fn export(&self) -> Result<Vec<u8>> {
        self.run(self.api.export())
    }

    /// Open a realtime session and wait until the document has loaded.
    pub fn open(&self, note_id: &str) -> Result<LiveSession> {
        self.open_with(note_id, CancelHandle::new())
    }

    /// [`Client::open`], cancellable through `cancel` while it connects.
    /// The session keeps using the same handle.
    pub fn open_with(&self, note_id: &str, cancel: CancelHandle) -> Result<LiveSession> {
        let cookie = match &self.config.cookie {
            Some(c) => c.clone(),
            None => self.run(self.api.anonymous_session())?,
        };
        if cancel.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled, "cancelled"));
        }
        let mut config = SessionConfig::new(self.api.server_url(), note_id);
        config.signed_in = self.config.cookie.is_some();
        config.connect_timeout = self.config.connect_timeout;
        config.ack_timeout = self.config.ack_timeout;
        config.reconnect = self.config.reconnect.clone();
        config.max_note_len = self.config.max_note_len;
        let origin = Instant::now();
        let session = Session::new(config, Timestamp::from_millis(0));
        let mut live = LiveSession {
            session,
            ws: None,
            cookie,
            headers: self.config.headers.clone(),
            origin,
            connect_timeout: self.config.connect_timeout,
            cancel,
        };
        loop {
            match live.next_event(None)? {
                Some(Event::Ready { .. }) => return Ok(live),
                Some(Event::Stopped(e)) => return Err(e),
                _ => {}
            }
        }
    }
}

/// Stops a [`LiveSession`] from another thread.
///
/// How soon the session notices, at worst:
/// - connected or handshaking: at once (the socket is shut down under the
///   blocked read);
/// - waiting to reconnect: 100 ms;
/// - inside a TCP connect: until it finishes or `connect_timeout` passes
///   (std's connect can't be interrupted), then at once;
/// - resolving the host name: until the system resolver returns;
/// - fetching an anonymous session cookie (no cookie configured): until
///   the request finishes or `http_timeout` passes.
///
/// [`LiveSession::next_event`] then returns [`Event::Stopped`] with
/// [`ErrorKind::Cancelled`]; [`Client::open_with`] returns that error.
#[derive(Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<TcpStream>>>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(s) = self.socket.lock().unwrap().as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

pub struct LiveSession {
    session: Session,
    ws: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    cookie: String,
    headers: Vec<(String, String)>,
    origin: Instant,
    connect_timeout: Duration,
    cancel: CancelHandle,
}

/// Upper bound on one blocking wait, so cancellation is noticed even
/// without a socket to shut down (see [`CancelHandle`]).
const TICK: Duration = Duration::from_millis(100);

impl LiveSession {
    pub fn text(&self) -> &str {
        self.session.text()
    }

    pub fn revision(&self) -> u64 {
        self.session.revision()
    }

    pub fn note_info(&self) -> &NoteInfo {
        self.session.note_info()
    }

    pub fn is_synchronized(&self) -> bool {
        self.session.is_synchronized()
    }

    /// Whether the note's permission lets this session edit.
    pub fn can_edit(&self) -> bool {
        self.session.can_edit()
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.origin.elapsed().as_millis() as u64)
    }

    /// Everyone connected to the note, this session included.
    pub fn users(&self) -> impl Iterator<Item = &User> {
        self.session.users()
    }

    /// Everyone else connected to the note.
    pub fn others(&self) -> impl Iterator<Item = &User> {
        self.session.others()
    }

    /// This session's own entry among the users, once the server listed it.
    pub fn own_user(&self) -> Option<&User> {
        self.session.own_user()
    }

    /// Show others where this session's cursor is (`None`: hide it). Changes
    /// arrive as [`Event::Presence`].
    pub fn set_cursor(&mut self, cursor: Option<Cursor>) -> Result<()> {
        self.session.set_cursor(cursor);
        self.perform_actions()
    }

    pub fn submit(&mut self, operation: TextOperation) -> Result<()> {
        let now = self.now();
        self.session.submit(operation, now)?;
        self.perform_actions()
    }

    pub fn set_text(&mut self, text: &str) -> Result<()> {
        let now = self.now();
        self.session.set_text(text, now)?;
        self.perform_actions()
    }

    pub fn merge(&mut self, base: &str, local: &str) -> Result<Merge> {
        let now = self.now();
        let m = self.session.merge(base, local, now)?;
        self.perform_actions()?;
        Ok(m)
    }

    pub fn replace_if_unchanged(&mut self, base: &str, local: &str) -> Result<bool> {
        let now = self.now();
        let written = self.session.replace_if_unchanged(base, local, now)?;
        self.perform_actions()?;
        Ok(written)
    }

    /// Change the note's permission and wait for the server to confirm.
    /// HedgeDoc ignores the request silently unless this session's account
    /// owns the note; no confirmation within `timeout` is `Forbidden`.
    pub fn set_permission(&mut self, permission: &str, timeout: Duration) -> Result<()> {
        if self.session.note_info().permission == permission {
            return Ok(());
        }
        self.session.set_permission(permission)?;
        self.perform_actions()?;
        let deadline = Instant::now() + timeout;
        while self.session.note_info().permission != permission {
            match self.next_event(Some(deadline))? {
                None => {
                    return Err(Error::new(
                        ErrorKind::Forbidden,
                        "the server did not confirm the permission change; only the note's owner can change it",
                    ))
                }
                Some(Event::Stopped(e)) => return Err(e),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// Delete the note and wait for the server to confirm. No confirmation
    /// within `timeout` is `Forbidden` (only the owner can delete).
    pub fn delete(&mut self, timeout: Duration) -> Result<()> {
        self.session.delete_note()?;
        self.perform_actions()?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.next_event(Some(deadline))? {
                Some(Event::Deleted) => return Ok(()),
                None => {
                    return Err(Error::new(
                        ErrorKind::Forbidden,
                        "the server did not confirm the deletion; only the note's owner can delete it",
                    ))
                }
                Some(Event::Stopped(e)) => return Err(e),
                Some(_) => {}
            }
        }
    }

    /// Wait until the server acknowledged every local edit. Events that
    /// arrive meanwhile are applied to the session (read the text after).
    pub fn flush(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while !self.session.is_synchronized() {
            match self.next_event(Some(deadline))? {
                None => {
                    return Err(Error::new(ErrorKind::Timeout, "edits not acknowledged in time"));
                }
                Some(Event::Stopped(e)) => return Err(e),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The next event, or `None` when `deadline` passes first. Once the
    /// session has stopped and its events are drained, returns the error that
    /// stopped it (`Cancelled` only after [`CancelHandle::cancel`]).
    pub fn next_event(&mut self, deadline: Option<Instant>) -> Result<Option<Event>> {
        loop {
            if self.cancel.is_cancelled() && !self.session.is_stopped() {
                self.session.stop_by_caller();
            }
            self.perform_actions()?;
            if let Some(event) = self.session.poll_event() {
                return Ok(Some(event));
            }
            if let Some(e) = self.session.stop_error() {
                return Err(e.clone());
            }
            let now_instant = Instant::now();
            if deadline.is_some_and(|d| d <= now_instant) {
                return Ok(None);
            }
            let mut wait = TICK;
            if let Some(d) = self.session.next_deadline() {
                wait = wait.min(self.now().until(d));
            }
            if let Some(d) = deadline {
                wait = wait.min(d - now_instant);
            }
            let wait = wait.max(Duration::from_millis(1));
            self.wait_for_frame(wait);
            let now = self.now();
            if self.session.next_deadline().is_some_and(|d| d <= now) {
                self.session.handle_timeout(now);
            }
        }
    }

    fn wait_for_frame(&mut self, wait: Duration) {
        let Some(ws) = self.ws.as_mut() else {
            std::thread::sleep(wait);
            return;
        };
        if let Some(s) = self.cancel.socket.lock().unwrap().as_ref() {
            let _ = s.set_read_timeout(Some(wait));
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                let now = self.now();
                self.session.handle_frame(text.as_str(), now);
            }
            Ok(Message::Close(_)) => self.lost(Error::new(ErrorKind::Transport, "the server closed the connection")),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => {
                let kind = if self.cancel.is_cancelled() { ErrorKind::Cancelled } else { ErrorKind::Transport };
                self.lost(Error::new(kind, format!("connection lost: {e}")));
            }
        }
    }

    fn lost(&mut self, error: Error) {
        self.drop_socket();
        let now = self.now();
        self.session.handle_close(error, now);
    }

    fn drop_socket(&mut self) {
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.close(None);
            let _ = ws.flush();
        }
        *self.cancel.socket.lock().unwrap() = None;
    }

    fn perform_actions(&mut self) -> Result<()> {
        while let Some(action) = self.session.poll_action() {
            match action {
                Action::Connect => match self.connect() {
                    Ok(()) => {
                        let now = self.now();
                        self.session.handle_open(now);
                    }
                    Err(e) => {
                        let now = self.now();
                        self.session.handle_close(e, now);
                    }
                },
                Action::Send(frame) => {
                    let sent = match self.ws.as_mut() {
                        Some(ws) => ws.send(Message::text(frame)),
                        None => continue,
                    };
                    if let Err(e) = sent {
                        self.lost(Error::new(ErrorKind::Transport, format!("send failed: {e}")));
                    }
                }
                Action::Close => self.drop_socket(),
            }
        }
        Ok(())
    }

    fn connect(&mut self) -> Result<()> {
        self.drop_socket();
        let url = self.session.socket_url();
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| Error::new(ErrorKind::Transport, format!("bad socket URL: {e}")))?;
        let cookie = self
            .cookie
            .parse()
            .map_err(|_| Error::new(ErrorKind::Unauthorized, "the session cookie is not a valid header value"))?;
        for (name, value) in &self.headers {
            let name = tungstenite::http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Error::new(ErrorKind::Protocol, format!("invalid header name: {name}")))?;
            let value = value
                .parse()
                .map_err(|_| Error::new(ErrorKind::Protocol, format!("invalid value for header {name}")))?;
            request.headers_mut().insert(name, value);
        }
        request.headers_mut().insert("cookie", cookie);
        let uri = request.uri().clone();
        let host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
        let addrs = (host, port)
            .to_socket_addrs()
            .map_err(|e| Error::new(ErrorKind::Transport, format!("could not resolve {host}: {e}")))?;
        let mut last = None;
        let mut stream = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.connect_timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let stream = stream.ok_or_else(|| {
            Error::new(
                ErrorKind::Transport,
                format!("could not connect to {host}:{port}: {}", last.map(|e| e.to_string()).unwrap_or_default()),
            )
        })?;
        stream.set_read_timeout(Some(self.connect_timeout)).ok();
        stream.set_write_timeout(Some(self.connect_timeout)).ok();
        let control = stream.try_clone().map_err(|e| Error::new(ErrorKind::Transport, e.to_string()))?;
        *self.cancel.socket.lock().unwrap() = Some(control);
        if self.cancel.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled, "cancelled"));
        }
        match tungstenite::client_tls_with_config(request, stream, None, Some(tls_connector()?)) {
            Ok((ws, _)) => {
                self.ws = Some(ws);
                Ok(())
            }
            Err(HandshakeError::Failure(tungstenite::Error::Http(resp))) => {
                let status = resp.status().as_u16();
                Err(match status {
                    400 => Error::new(
                        ErrorKind::IncompatibleServer,
                        "the server refused the Socket.IO 4 handshake; HedgeDoc 1.10.4 or newer is required",
                    ),
                    _ => crate::api::status_error(status, "open the realtime connection"),
                })
            }
            Err(HandshakeError::Failure(_)) if self.cancel.is_cancelled() => {
                Err(Error::new(ErrorKind::Cancelled, "cancelled"))
            }
            Err(HandshakeError::Failure(e)) => {
                Err(Error::new(ErrorKind::Transport, format!("websocket handshake failed: {e}")))
            }
            Err(HandshakeError::Interrupted(_)) => Err(Error::new(ErrorKind::Timeout, "websocket handshake timed out")),
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.drop_socket();
    }
}

/// TLS for the websocket: rustls on ring with the Mozilla roots from
/// webpki-roots, the same stack reqwest's `rustls-tls` uses for HTTP.
fn tls_connector() -> Result<tungstenite::Connector> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(tungstenite::Connector::Rustls(config.clone()));
    }
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::new(ErrorKind::Transport, format!("could not set up TLS: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tungstenite::Connector::Rustls(CONFIG.get_or_init(|| Arc::new(config)).clone()))
}

fn http_error(e: reqwest::Error) -> Error {
    let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::Transport };
    // reqwest errors carry the URL, never headers, so no cookie leaks here.
    Error::new(kind, e.to_string())
}
