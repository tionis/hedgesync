//! An async client on tokio: HTTP on reqwest, the realtime session on
//! tokio-tungstenite. Many sessions can share one runtime.
//!
//! Edits ([`AsyncSession::submit`] and friends) are synchronous: frames go
//! to a writer task through a channel. [`AsyncSession::next_event`] awaits
//! only the socket, timers and reconnects, so it is cancel-safe and fits in
//! `tokio::select!` next to other inputs:
//!
//! ```no_run
//! # async fn demo(mut live: hedgesync_core::tokio_client::AsyncSession,
//! #               mut input: tokio::sync::mpsc::Receiver<String>) -> hedgesync_core::Result<()> {
//! loop {
//!     tokio::select! {
//!         event = live.next_event() => println!("{:?}", event?),
//!         Some(text) = input.recv() => live.set_text(&text)?,
//!     }
//! }
//! # }
//! ```

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::api::{Api, Call, CreateNote, HistoryEntry, HttpResponse, NoteMetadata, Profile, PublicView, RevisionInfo};
use crate::error::{Error, ErrorKind, Result};
use crate::merge::Merge;
use crate::note_ref::NoteRef;
use crate::presence::{Cursor, User};
use crate::session::{Action, Event, NoteInfo, Session, SessionConfig, Timestamp};
use crate::transport::ClientConfig;
use crate::TextOperation;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
pub struct AsyncClient {
    http: reqwest::Client,
    api: Api,
    config: ClientConfig,
}

impl AsyncClient {
    pub fn new(config: ClientConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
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

    /// The calls this client makes, for running them with [`AsyncClient::run`].
    pub fn api(&self) -> &Api {
        &self.api
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Send a call's request and parse the answer.
    pub async fn run<T>(&self, mut call: Call<T>) -> Result<T> {
        if let Some(err) = call.take_pre_error() {
            return Err(err);
        }
        let max_bytes = call.max_response_bytes();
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
        let mut resp = builder.send().await.map_err(crate::transport::http_error)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = match max_bytes {
            Some(max) => {
                if status < 400 && resp.content_length().is_some_and(|len| len > max as u64) {
                    return Err(Error::new(ErrorKind::TooLarge, "the response is larger than allowed"));
                }
                let mut buf = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(crate::transport::http_error)? {
                    if status < 400 && buf.len().saturating_add(chunk.len()) > max {
                        return Err(Error::new(ErrorKind::TooLarge, "the response is larger than allowed"));
                    }
                    buf.extend_from_slice(&chunk);
                    if buf.len() > max {
                        break;
                    }
                }
                buf
            }
            None => resp.bytes().await.map_err(crate::transport::http_error)?.to_vec(),
        };
        call.finish(&HttpResponse { status, headers, body })
    }

    pub async fn download(&self, note_id: &str) -> Result<String> {
        self.run(self.api.download(note_id)).await
    }

    /// A note's text, unless it is still the version with this ETag; see
    /// [`Api::download_if_changed`](crate::api::Api::download_if_changed).
    pub async fn download_if_changed(&self, note_id: &str, etag: Option<&str>) -> Result<crate::api::Download> {
        self.run(self.api.download_if_changed(note_id, etag)).await
    }

    /// Create a note (its permission, if given, is set over a realtime
    /// session afterwards).
    pub async fn create(&self, note: &CreateNote<'_>) -> Result<NoteRef> {
        let created = self.run(self.api.create(note)).await?;
        if let Some(permission) = note.permission {
            let mut live = self.open(&created.note_id).await?;
            live.set_permission(permission, self.config.ack_timeout).await?;
        }
        Ok(created)
    }

    pub async fn public_url(&self, note_id: &str, view: PublicView) -> Result<String> {
        self.run(self.api.public_url(note_id, view)).await
    }

    pub async fn info(&self, note_id: &str) -> Result<NoteMetadata> {
        self.run(self.api.info(note_id)).await
    }

    pub async fn profile(&self) -> Result<Profile> {
        self.run(self.api.profile()).await
    }

    pub async fn history(&self) -> Result<Vec<HistoryEntry>> {
        self.run(self.api.history()).await
    }

    pub async fn revisions(&self, note_id: &str) -> Result<Vec<RevisionInfo>> {
        self.run(self.api.revisions(note_id)).await
    }

    pub async fn revision(&self, note_id: &str, time: i64) -> Result<String> {
        self.run(self.api.revision(note_id, time)).await
    }

    /// Open a realtime session and wait until the document has loaded.
    pub async fn open(&self, note_id: &str) -> Result<AsyncSession> {
        let cookie = match &self.config.cookie {
            Some(c) => c.clone(),
            None => self.run(self.api.anonymous_session()).await?,
        };
        let mut config = SessionConfig::new(self.api.server_url(), note_id);
        config.signed_in = self.config.cookie.is_some();
        config.connect_timeout = self.config.connect_timeout;
        config.ack_timeout = self.config.ack_timeout;
        config.reconnect = self.config.reconnect.clone();
        config.max_note_len = self.config.max_note_len;
        let mut live = AsyncSession {
            session: Session::new(config, Timestamp::from_millis(0)),
            writer: None,
            reader: None,
            cookie,
            headers: self.config.headers.clone(),
            origin: Instant::now(),
            connect_timeout: self.config.connect_timeout,
            connect_pending: false,
            server_url: self.api.server_url().to_owned(),
            note_id: note_id.to_owned(),
        };
        loop {
            match live.next_event().await? {
                Event::Ready { .. } => return Ok(live),
                Event::Stopped(e) => return Err(e),
                _ => {}
            }
        }
    }
}

/// A live session on a note, driven by [`AsyncSession::next_event`].
pub struct AsyncSession {
    session: Session,
    /// Frames to the writer task, which owns the socket's sending half.
    writer: Option<mpsc::UnboundedSender<Message>>,
    reader: Option<futures_util::stream::SplitStream<Ws>>,
    cookie: String,
    headers: Vec<(String, String)>,
    origin: Instant,
    connect_timeout: Duration,
    /// The session asked to connect and the attempt hasn't finished (it
    /// resumes when `next_event` is called again after a cancellation).
    connect_pending: bool,
    server_url: String,
    note_id: String,
}

impl AsyncSession {
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn note_id(&self) -> &str {
        &self.note_id
    }

    pub fn text(&self) -> &str {
        self.session.text()
    }

    pub fn revision(&self) -> u64 {
        self.session.revision()
    }

    pub fn note_info(&self) -> &NoteInfo {
        self.session.note_info()
    }

    /// No local edits waiting for the server's acknowledgement.
    pub fn is_synchronized(&self) -> bool {
        self.session.is_synchronized()
    }

    pub fn can_edit(&self) -> bool {
        self.session.can_edit()
    }

    pub fn users(&self) -> impl Iterator<Item = &User> {
        self.session.users()
    }

    pub fn others(&self) -> impl Iterator<Item = &User> {
        self.session.others()
    }

    pub fn own_user(&self) -> Option<&User> {
        self.session.own_user()
    }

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

    /// Change the permission and wait for the server's confirmation (only
    /// the owner's is confirmed; anything else is `Forbidden` at `timeout`).
    pub async fn set_permission(&mut self, permission: &str, timeout: Duration) -> Result<()> {
        if self.session.note_info().permission == permission {
            return Ok(());
        }
        self.session.set_permission(permission)?;
        self.perform_actions()?;
        let deadline = tokio::time::Instant::now() + timeout;
        while self.session.note_info().permission != permission {
            match tokio::time::timeout_at(deadline, self.next_event()).await {
                Err(_) => {
                    return Err(Error::new(
                        ErrorKind::Forbidden,
                        "the server did not confirm the permission change; only the note's owner can change it",
                    ))
                }
                Ok(Err(e)) | Ok(Ok(Event::Stopped(e))) => return Err(e),
                Ok(Ok(_)) => {}
            }
        }
        Ok(())
    }

    /// Delete the note and wait for the server's confirmation.
    pub async fn delete(&mut self, timeout: Duration) -> Result<()> {
        self.session.delete_note()?;
        self.perform_actions()?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.next_event()).await {
                Ok(Ok(Event::Deleted)) => return Ok(()),
                Err(_) => {
                    return Err(Error::new(
                        ErrorKind::Forbidden,
                        "the server did not confirm the deletion; only the note's owner can delete it",
                    ))
                }
                Ok(Err(e)) | Ok(Ok(Event::Stopped(e))) => return Err(e),
                Ok(Ok(_)) => {}
            }
        }
    }

    /// Wait until the server acknowledged every local edit; events that
    /// arrive meanwhile are applied (and dropped: read the state after).
    pub async fn flush(&mut self, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.session.is_synchronized() {
            match tokio::time::timeout_at(deadline, self.next_event()).await {
                Err(_) => return Err(Error::new(ErrorKind::Timeout, "edits not acknowledged in time")),
                Ok(Err(e)) | Ok(Ok(Event::Stopped(e))) => return Err(e),
                Ok(Ok(_)) => {}
            }
        }
        Ok(())
    }

    /// Stop the session: the next event is `Stopped` with `Cancelled`.
    pub fn stop(&mut self) {
        self.session.stop_by_caller();
        let _ = self.perform_actions();
    }

    /// The next event. Cancel-safe. After [`Event::Stopped`] has been
    /// returned, further calls return the error that stopped the session.
    pub async fn next_event(&mut self) -> Result<Event> {
        loop {
            self.perform_actions()?;
            if let Some(event) = self.session.poll_event() {
                return Ok(event);
            }
            if let Some(e) = self.session.stop_error() {
                return Err(e.clone());
            }
            if self.connect_pending {
                // Not cancel-safe inside, but repeated from the start if dropped.
                let result = self.connect().await;
                self.connect_pending = false;
                let now = self.now();
                match result {
                    Ok(()) => self.session.handle_open(now),
                    Err(e) => self.session.handle_close(e, now),
                }
                continue;
            }
            let sleep = match self.session.next_deadline() {
                Some(d) => {
                    let wait = self.now().until(d);
                    tokio::time::Instant::now() + wait
                }
                None => tokio::time::Instant::now() + Duration::from_secs(3600),
            };
            let frame = async {
                match self.reader.as_mut() {
                    Some(r) => r.next().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                msg = frame => self.on_message(msg),
                _ = tokio::time::sleep_until(sleep) => {
                    let now = self.now();
                    if self.session.next_deadline().is_some_and(|d| d <= now) {
                        self.session.handle_timeout(now);
                    }
                }
            }
        }
    }

    fn on_message(&mut self, msg: Option<std::result::Result<Message, tungstenite::Error>>) {
        match msg {
            Some(Ok(Message::Text(text))) => {
                let now = self.now();
                self.session.handle_frame(text.as_str(), now);
            }
            Some(Ok(Message::Close(_))) | None => {
                self.lost(Error::new(ErrorKind::Transport, "the server closed the connection"))
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => self.lost(Error::new(ErrorKind::Transport, format!("connection lost: {e}"))),
        }
    }

    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.origin.elapsed().as_millis() as u64)
    }

    fn lost(&mut self, error: Error) {
        self.drop_socket();
        let now = self.now();
        self.session.handle_close(error, now);
    }

    fn drop_socket(&mut self) {
        if let Some(writer) = self.writer.take() {
            // The writer task sends a close frame and ends.
            let _ = writer.send(Message::Close(None));
        }
        self.reader = None;
    }

    fn perform_actions(&mut self) -> Result<()> {
        while let Some(action) = self.session.poll_action() {
            match action {
                Action::Connect => {
                    self.drop_socket();
                    self.connect_pending = true;
                }
                Action::Send(frame) => {
                    let sent = self.writer.as_ref().map(|w| w.send(Message::text(frame)));
                    if let Some(Err(_)) = sent {
                        self.lost(Error::new(ErrorKind::Transport, "send failed: the connection is gone"));
                    }
                }
                Action::Close => self.drop_socket(),
            }
        }
        Ok(())
    }

    async fn connect(&mut self) -> Result<()> {
        self.drop_socket();
        let url = self.session.socket_url();
        let request = crate::transport::ws_request(&url, &self.cookie, &self.headers)?;
        let connector = tokio_tungstenite::Connector::Rustls(crate::transport::rustls_config()?);
        let uri = request.uri().clone();
        let host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_owned();
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
        let proxy = crate::proxy::from_env(uri.scheme_str() == Some("wss"), &host);
        let handshake = async move {
            let Some(proxy) = proxy else {
                return tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
                    .await
                    .map_err(Ok);
            };
            let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await.map_err(|e| {
                Err(Error::new(
                    ErrorKind::Transport,
                    format!("could not connect to {}:{} (the proxy): {e}", proxy.host, proxy.port),
                ))
            })?;
            crate::proxy::tunnel_async(&mut stream, &proxy, &host, port).await.map_err(Err)?;
            tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector)).await.map_err(Ok)
        };
        let ws = match tokio::time::timeout(self.connect_timeout, handshake).await {
            Ok(Err(Err(e))) => return Err(e),
            Err(_) => return Err(Error::new(ErrorKind::Timeout, "websocket handshake timed out")),
            Ok(Ok((ws, _))) => ws,
            Ok(Err(Ok(tungstenite::Error::Http(resp)))) => {
                return Err(crate::transport::handshake_status_error(resp.status().as_u16()))
            }
            Ok(Err(Ok(e))) => return Err(Error::new(ErrorKind::Transport, format!("websocket handshake failed: {e}"))),
        };
        let (mut sink, stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let close = matches!(msg, Message::Close(_));
                if sink.send(msg).await.is_err() || close {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        self.writer = Some(tx);
        self.reader = Some(stream);
        Ok(())
    }
}

impl Drop for AsyncSession {
    fn drop(&mut self) {
        self.drop_socket();
    }
}
