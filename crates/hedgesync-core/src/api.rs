//! HedgeDoc 1's HTTP API without I/O: each call is an [`HttpRequest`] to
//! send and a parser for the [`HttpResponse`], so any transport can run it
//! (the blocking client's reqwest, a host's `fetch` or Node `http`).
//!
//! Requests never follow redirects: HedgeDoc reports a new note's ID, and a
//! note's published name, only in a redirect. A transport must hand back
//! 3xx answers as they are, with their `Location` and `Set-Cookie` headers.

use serde_json::{Map, Value};

use crate::error::{Error, ErrorKind, Result};
use crate::note_ref::{decode_uri_component, encode_uri_component, NoteRef};

/// A request to send as is (no redirect following).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    /// Header names in lower case. Includes the session cookie, so don't log them.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// The server's answer, unprocessed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Each header line, names in any case; repeated headers (`Set-Cookie`)
    /// appear once per value.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn text(&self) -> Result<String> {
        String::from_utf8(self.body.clone())
            .map_err(|_| Error::new(ErrorKind::Protocol, "the server's answer is not UTF-8 text"))
    }
}

type Parser<T> = Box<dyn FnOnce(&HttpResponse) -> Result<T> + Send>;

/// One API call: send [`Call::request`], then hand the answer to [`Call::finish`].
pub struct Call<T> {
    request: HttpRequest,
    max_response_bytes: Option<usize>,
    pre_error: Option<Error>,
    parse: Parser<T>,
}

impl<T> Call<T> {
    fn new(request: HttpRequest, parse: impl FnOnce(&HttpResponse) -> Result<T> + Send + 'static) -> Self {
        Self { request, max_response_bytes: None, pre_error: None, parse: Box::new(parse) }
    }

    fn with_max_response_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    fn reject(request: HttpRequest, error: Error) -> Self {
        Self {
            request,
            max_response_bytes: None,
            pre_error: Some(error),
            parse: Box::new(|_| unreachable!("pre_error is checked first")),
        }
    }

    pub fn request(&self) -> &HttpRequest {
        &self.request
    }

    /// Maximum response body size in bytes, when this call bounds it.
    pub fn max_response_bytes(&self) -> Option<usize> {
        self.max_response_bytes
    }

    #[cfg(any(feature = "blocking", feature = "tokio"))]
    pub(crate) fn take_pre_error(&mut self) -> Option<Error> {
        self.pre_error.take()
    }

    pub fn finish(self, response: &HttpResponse) -> Result<T> {
        if let Some(err) = self.pre_error {
            return Err(err);
        }
        (self.parse)(response)
    }
}

/// A server and a session: builds [`Call`]s.
#[derive(Debug, Clone)]
pub struct Api {
    server_url: String,
    cookie: Option<String>,
    /// Refuse notes longer than this many UTF-16 code units.
    pub max_note_len: Option<usize>,
    /// Extra headers sent with every request (e.g. for a proxy in front of
    /// the server). Names in any case.
    pub headers: Vec<(String, String)>,
}

/// A note to create with [`Api::create`].
#[derive(Debug, Clone, Default)]
pub struct CreateNote<'a> {
    pub text: &'a str,
    /// A name of the caller's choosing (HedgeDoc's FreeURL).
    pub alias: Option<&'a str>,
    /// One of [`crate::session::PERMISSIONS`]; set over the realtime
    /// connection after creating (see `blocking::Client::create`).
    pub permission: Option<&'a str>,
}

/// A note's identity on a server (see [`identity`]). Equal identities are
/// the same note.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NoteIdentity {
    pub server_url: String,
    /// The name the note is published under: its alias, or its short ID
    /// when it has none. HedgeDoc 1 exposes no other ID for aliased notes.
    pub public_id: String,
    /// When the note was created, as the server reports it. Tells a note
    /// from a later one that took over a deleted alias.
    pub created: String,
}

/// A note's metadata as `/info` reports it. Times are the server's strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMetadata {
    pub title: String,
    pub description: Option<String>,
    pub view_count: u64,
    pub create_time: Option<String>,
    pub update_time: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// The note's ID as it was visited (alias or long ID).
    pub id: String,
    pub title: String,
    /// Last visit, milliseconds since the Unix epoch.
    pub time: i64,
    pub tags: Vec<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevisionInfo {
    /// Pass to [`Api::revision`]. Milliseconds since the Unix epoch.
    pub time: i64,
    /// Length of the text at that revision.
    pub length: u64,
}

/// The signed-in account, as `/me` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub photo: Option<String>,
}

/// Which login form [`Api::login`] posts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Email,
    Ldap,
}

/// The `window.name = value;` assignments of HedgeDoc's `/config` script.
pub fn parse_config_script(script: &str) -> Map<String, Value> {
    let mut config = Map::new();
    for line in script.lines() {
        let Some(rest) = line.trim().strip_prefix("window.") else { continue };
        let Some((name, raw)) = rest.split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let raw = raw.trim().trim_end_matches(';').trim();
        let value = if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
            Value::from(&raw[1..raw.len() - 1])
        } else {
            serde_json::from_str(raw).unwrap_or_else(|_| Value::from(raw))
        };
        config.insert(name.to_owned(), value);
    }
    config
}

/// Where a note can be read: published page (`/s/...`) and slide view (`/p/...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicView {
    Published,
    Slides,
}

impl Api {
    pub fn new(server_url: &str, cookie: Option<String>) -> Self {
        Self {
            server_url: server_url.trim().trim_end_matches('/').to_owned(),
            cookie,
            max_note_len: None,
            headers: Vec::new(),
        }
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn cookie(&self) -> Option<&str> {
        self.cookie.as_deref()
    }

    fn request(&self, method: &'static str, path: &str) -> HttpRequest {
        let mut headers: Vec<(String, String)> =
            self.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect();
        if let Some(cookie) = &self.cookie {
            headers.push(("cookie".to_owned(), cookie.clone()));
        }
        HttpRequest { method, url: format!("{}{path}", self.server_url), headers, body: None }
    }

    fn note_path(note_id: &str, action: &str) -> String {
        format!("/{}{action}", encode_uri_component(note_id))
    }

    /// An anonymous session: the cookie HedgeDoc hands out with `/config`.
    /// The realtime connection needs a session even for anonymous use.
    pub fn anonymous_session(&self) -> Call<String> {
        let mut request = self.request("GET", "/config");
        request.headers.retain(|(k, _)| k != "cookie");
        Call::new(request, |resp| {
            let cookies: Vec<&str> = resp
                .header_values("set-cookie")
                .filter_map(|v| v.split(';').next())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect();
            if cookies.is_empty() {
                return Err(Error::new(ErrorKind::Protocol, "the server did not hand out a session"));
            }
            Ok(cookies.join("; "))
        })
    }

    /// A note's current text.
    pub fn download(&self, note_id: &str) -> Call<String> {
        let max = self.max_note_len;
        Call::new(self.request("GET", &Self::note_path(note_id, "/download")), move |resp| {
            check_status(resp.status, "download the note")?;
            downloaded_text(resp, max)
        })
    }

    /// A note's text, unless it is still the version with this `etag` (from
    /// an earlier [`Download::Changed`]). HedgeDoc answers an unchanged note
    /// with an empty 304, so checking a cached copy costs a request but
    /// almost no transfer. Servers that send no ETag always return the text.
    pub fn download_if_changed(&self, note_id: &str, etag: Option<&str>) -> Call<Download> {
        let max = self.max_note_len;
        let mut request = self.request("GET", &Self::note_path(note_id, "/download"));
        if let Some(etag) = etag {
            request.headers.push(("if-none-match".to_owned(), etag.to_owned()));
        }
        let sent = etag.is_some();
        Call::new(request, move |resp| {
            if resp.status == 304 && sent {
                return Ok(Download::Unchanged);
            }
            check_status(resp.status, "download the note")?;
            let etag = resp.header("etag").map(str::to_owned);
            Ok(Download::Changed { text: downloaded_text(resp, max)?, etag })
        })
    }

    /// Create a note (its permission, if any, is set separately). Without an
    /// alias HedgeDoc picks the ID; with one (FreeURL) the note gets that
    /// name, `NotFound`/`Forbidden` if the server doesn't allow it.
    pub fn create(&self, note: &CreateNote<'_>) -> Call<NoteRef> {
        let path = match note.alias {
            Some(alias) => format!("/new/{}", encode_uri_component(alias)),
            None => "/new".to_owned(),
        };
        let mut request = self.request("POST", &path);
        request.headers.push(("content-type".to_owned(), "text/markdown".to_owned()));
        request.body = Some(note.text.as_bytes().to_vec());
        let server = self.server_url.clone();
        Call::new(request, move |resp| {
            if resp.status == 409 {
                return Err(Error::new(ErrorKind::Forbidden, "could not create the note: the name is taken"));
            }
            let path = redirect_target(&server, resp, "create the note")?;
            let note_id = path
                .strip_prefix(&format!("{}/", base_path(&server)))
                .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or_default())
                .filter(|id| !id.is_empty())
                .and_then(decode_uri_component)
                .ok_or_else(|| {
                    Error::new(ErrorKind::Protocol, format!("could not create the note: unexpected redirect to {path}"))
                })?;
            Ok(NoteRef { server_url: server, note_id })
        })
    }

    /// The URL a note is read at publicly, from the `/publish` or `/slide`
    /// redirect. Doesn't create a note. `NotFound` for a missing note.
    pub fn public_url(&self, note_id: &str, view: PublicView) -> Call<String> {
        let (action, prefix) = match view {
            PublicView::Published => ("/publish", "s"),
            PublicView::Slides => ("/slide", "p"),
        };
        let server = self.server_url.clone();
        Call::new(self.request("GET", &Self::note_path(note_id, action)), move |resp| {
            let path = redirect_target(&server, resp, "look up the note")?;
            public_name(&server, &path, prefix)?;
            Ok(format!("{}{path}", origin(&server).map(|o| o.serialize()).unwrap_or_default()))
        })
    }

    /// The name a note is published under (`/{id}/publish` redirects to
    /// `/s/{alias or short ID}`): half of a [`NoteIdentity`], see [`identity`].
    pub fn published_name(&self, note_id: &str) -> Call<String> {
        let server = self.server_url.clone();
        Call::new(self.request("GET", &Self::note_path(note_id, "/publish")), move |resp| {
            let path = redirect_target(&server, resp, "look up the note")?;
            public_name(&server, &path, "s")
        })
    }

    /// The note's metadata (`/info`). Permission and owner are only known
    /// over the realtime connection.
    pub fn info(&self, note_id: &str) -> Call<NoteMetadata> {
        Call::new(self.request("GET", &Self::note_path(note_id, "/info")), |resp| {
            let v = json(resp, "read the note's metadata")?;
            let s = |k: &str| v[k].as_str().map(str::to_owned);
            Ok(NoteMetadata {
                title: s("title").unwrap_or_default(),
                description: s("description"),
                view_count: v["viewcount"].as_u64().unwrap_or(0),
                create_time: s("createtime"),
                update_time: s("updatetime"),
            })
        })
    }

    /// The signed-in account (`/me`); `Unauthorized` without a session.
    pub fn profile(&self) -> Call<Profile> {
        Call::new(self.request("GET", "/me"), |resp| {
            let v = json(resp, "read the account")?;
            if v["status"] != "ok" {
                return Err(Error::new(ErrorKind::Unauthorized, "this session is not signed in"));
            }
            let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            Ok(Profile { id: s("id").unwrap_or_default(), name: s("name").unwrap_or_default(), photo: s("photo") })
        })
    }

    /// The signed-in account's history: notes visited, with tags and pins.
    pub fn history(&self) -> Call<Vec<HistoryEntry>> {
        Call::new(self.request("GET", "/history"), |resp| {
            if resp.status == 403 {
                return Err(Error::new(ErrorKind::Unauthorized, "reading the history needs a signed-in session"));
            }
            let v = json(resp, "read the history")?;
            if v["status"] == "forbidden" {
                return Err(Error::new(ErrorKind::Unauthorized, "reading the history needs a signed-in session"));
            }
            let entries = v["history"].as_array().cloned().unwrap_or_default();
            Ok(entries
                .iter()
                .map(|e| HistoryEntry {
                    id: e["id"].as_str().unwrap_or_default().to_owned(),
                    title: e["text"].as_str().unwrap_or_default().to_owned(),
                    time: e["time"].as_i64().or_else(|| e["time"].as_str().and_then(|t| t.parse().ok())).unwrap_or(0),
                    tags: e["tags"]
                        .as_array()
                        .map(|t| t.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect())
                        .unwrap_or_default(),
                    pinned: e["pinned"].as_bool().unwrap_or(false),
                })
                .collect())
        })
    }

    /// Pin or unpin a note in the signed-in account's history.
    pub fn set_history_pinned(&self, note_id: &str, pinned: bool) -> Call<()> {
        let mut request = self.request("POST", &format!("/history/{}", encode_uri_component(note_id)));
        request.headers.push(("content-type".to_owned(), "application/x-www-form-urlencoded".to_owned()));
        request.body = Some(format!("pinned={pinned}").into_bytes());
        Call::new(request, |resp| match resp.status {
            401 | 403 => Err(Error::new(ErrorKind::Unauthorized, "pinning needs a signed-in session")),
            s => check_status(s, "pin the note"),
        })
    }

    /// Saved revisions of a note, as the server lists them.
    pub fn revisions(&self, note_id: &str) -> Call<Vec<RevisionInfo>> {
        Call::new(self.request("GET", &Self::note_path(note_id, "/revision")), |resp| {
            let v = json(resp, "list revisions")?;
            Ok(v["revision"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|r| RevisionInfo {
                            time: r["time"].as_i64().unwrap_or(0),
                            length: r["length"].as_u64().unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    /// The note's text at a saved revision (`time` from [`Api::revisions`]).
    pub fn revision(&self, note_id: &str, time: i64) -> Call<String> {
        Call::new(self.request("GET", &Self::note_path(note_id, &format!("/revision/{time}"))), |resp| {
            json(resp, "read the revision")?["content"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::new(ErrorKind::Protocol, "the revision has no content"))
        })
    }

    /// The front-end configuration `/config` sets (`window.x = ...;` lines),
    /// for this session: `userToken` authorizes history deletes, `version`
    /// is the server's.
    pub fn server_config(&self) -> Call<Map<String, Value>> {
        Call::new(self.request("GET", "/config"), |resp| {
            check_status(resp.status, "read the server's configuration")?;
            Ok(parse_config_script(&resp.text()?))
        })
    }

    /// The version of a HedgeDoc 2 server (`/api/private/config`); `None`
    /// for anything else, HedgeDoc 1 included.
    pub fn hedgedoc2_version(&self) -> Call<Option<String>> {
        Call::new(self.request("GET", "/api/private/config"), |resp| {
            if resp.status != 200 {
                return Ok(None);
            }
            let Ok(v) = serde_json::from_slice::<Value>(&resp.body) else { return Ok(None) };
            let v = &v["version"];
            if let Some(major) = v["major"].as_u64() {
                let n = |k: &str| v[k].as_u64().unwrap_or(0);
                let pre =
                    v["preRelease"].as_str().filter(|p| !p.is_empty()).map(|p| format!("-{p}")).unwrap_or_default();
                return Ok(Some(format!("{major}.{}.{}{pre}", n("minor"), n("patch"))));
            }
            Ok(v.as_str().filter(|s| s.starts_with("2.")).map(str::to_owned))
        })
    }

    /// Remove a note from the signed-in account's history; `token` is the
    /// session's `userToken` from [`Api::server_config`].
    pub fn delete_history_entry(&self, note_id: &str, token: &str) -> Call<()> {
        let path = format!("/history/{}?token={}", encode_uri_component(note_id), encode_uri_component(token));
        Call::new(self.request("DELETE", &path), |resp| match resp.status {
            401 | 403 => Err(Error::new(ErrorKind::Unauthorized, "changing the history needs a signed-in session")),
            s => check_status(s, "remove the note from the history"),
        })
    }

    /// Clear the signed-in account's history (see [`Api::delete_history_entry`]).
    pub fn clear_history(&self, token: &str) -> Call<()> {
        let path = format!("/history?token={}", encode_uri_component(token));
        Call::new(self.request("DELETE", &path), |resp| match resp.status {
            401 | 403 => Err(Error::new(ErrorKind::Unauthorized, "changing the history needs a signed-in session")),
            s => check_status(s, "clear the history"),
        })
    }

    /// The server's `/status`: online notes and users, note and user counts.
    pub fn status(&self) -> Call<Value> {
        Call::new(self.request("GET", "/status"), |resp| json(resp, "read the server status"))
    }

    /// Upload an image as the editor does when one is pasted; returns its link.
    pub fn upload_image(&self, data: &[u8], filename: &str, content_type: &str) -> Call<String> {
        let mut boundary = "----hedgesync7d1f0c9e2a4b".to_owned();
        while data.windows(boundary.len()).any(|w| w == boundary.as_bytes()) {
            boundary.push('x');
        }
        let name: String =
            filename.chars().map(|c| if matches!(c, '"' | '\r' | '\n' | '\\') { '_' } else { c }).collect();
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{name}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let mut request = self.request("POST", "/uploadimage");
        request.headers.push(("content-type".to_owned(), format!("multipart/form-data; boundary={boundary}")));
        request.body = Some(body);
        Call::new(request, |resp| {
            let v = json(resp, "upload the image")?;
            v["link"].as_str().filter(|l| !l.is_empty()).map(str::to_owned).ok_or_else(|| {
                Error::new(ErrorKind::Protocol, "could not upload the image: the server returned no link")
            })
        })
    }

    /// An uploaded file of this server by its name under `/uploads/` (see
    /// [`upload_name`](crate::markdown::upload_name)), refused when it is
    /// larger than `max_bytes`.
    pub fn download_upload(&self, name: &str, max_bytes: Option<usize>) -> Call<Upload> {
        if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\']) {
            return Call::reject(
                self.request("GET", "/uploads/"),
                Error::new(ErrorKind::Protocol, format!("invalid upload name: {name:?}")),
            );
        }
        let path = format!("/uploads/{}", encode_uri_component(name));
        Call::new(self.request("GET", &path), move |resp| {
            check_status(resp.status, "download the upload")?;
            if max_bytes.is_some_and(|max| resp.body.len() > max) {
                return Err(Error::new(ErrorKind::TooLarge, "the upload is larger than allowed"));
            }
            Ok(Upload {
                data: resp.body.clone(),
                content_type: resp
                    .header("content-type")
                    .map(|value| value.split(';').next().unwrap_or_default().trim().to_owned())
                    .filter(|ct| !ct.is_empty()),
            })
        })
        .with_max_response_bytes(max_bytes)
    }

    /// Post credentials to the email (`/login`) or LDAP (`/auth/ldap`)
    /// form. Returns the session cookie the server set, which is signed in
    /// only if the credentials were right: HedgeDoc answers both outcomes
    /// with the same redirect, so check it with [`Api::profile`].
    pub fn login(&self, method: LoginMethod, user: &str, password: &str) -> Call<String> {
        let (path, field) = match method {
            LoginMethod::Email => ("/login", "email"),
            LoginMethod::Ldap => ("/auth/ldap", "username"),
        };
        let mut request = self.request("POST", path);
        request.headers.retain(|(k, _)| k != "cookie");
        request.headers.push(("content-type".to_owned(), "application/x-www-form-urlencoded".to_owned()));
        request.body = Some(
            format!("{field}={}&password={}", encode_uri_component(user), encode_uri_component(password)).into_bytes(),
        );
        Call::new(request, move |resp| {
            match resp.status {
                404 => {
                    return Err(Error::new(
                        ErrorKind::NotFound,
                        format!("POST {path} returned 404: this login method is probably not enabled on the server"),
                    ))
                }
                429 => return Err(Error::new(ErrorKind::RateLimited, "too many login attempts; try again later")),
                400 => {
                    return Err(Error::new(ErrorKind::Protocol, "the server rejected the login request as malformed"))
                }
                300..=399 => {}
                s => return Err(status_error(s, "log in")),
            }
            // One per name: the first wins.
            let mut cookies: Vec<&str> = Vec::new();
            for c in resp.header_values("set-cookie").filter_map(|v| v.split(';').next()).map(str::trim) {
                let name = c.split('=').next().unwrap_or_default();
                if !c.is_empty() && !cookies.iter().any(|k| k.split('=').next() == Some(name)) {
                    cookies.push(c);
                }
            }
            if cookies.is_empty() {
                return Err(Error::new(
                    ErrorKind::Protocol,
                    "the server set no session cookie (a proxy may be stripping Set-Cookie)",
                ));
            }
            Ok(cookies.join("; "))
        })
    }

    /// End the session on the server (`/logout`).
    pub fn logout(&self) -> Call<()> {
        Call::new(self.request("GET", "/logout"), |resp| match resp.status {
            200..=399 => Ok(()),
            s => Err(status_error(s, "log out")),
        })
    }

    /// The signed-in account's export: a zip of all its notes.
    pub fn export(&self) -> Call<Vec<u8>> {
        Call::new(self.request("GET", "/me/export"), |resp| match resp.status {
            401 | 403 => Err(Error::new(ErrorKind::Unauthorized, "exporting needs a signed-in session")),
            s => check_status(s, "export the notes").map(|()| resp.body.clone()),
        })
    }
}

/// A [`NoteIdentity`] from [`Api::published_name`] and [`Api::info`].
pub fn identity(api: &Api, public_id: String, info: &NoteMetadata) -> Result<NoteIdentity> {
    let created = info.create_time.clone().ok_or_else(|| {
        Error::new(ErrorKind::Protocol, "could not look up the note: the server did not say when it was created")
    })?;
    Ok(NoteIdentity { server_url: api.server_url.clone(), public_id, created })
}

/// The name in a `/{prefix}/{name}` path on the server.
fn public_name(server: &str, path: &str, prefix: &str) -> Result<String> {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    path.strip_prefix(&format!("{}/{prefix}/", base_path(server)))
        .filter(|s| !s.is_empty() && !s.contains('/'))
        .and_then(decode_uri_component)
        .ok_or_else(|| {
            // A missing note's /publish redirects back to the editor page.
            Error::new(ErrorKind::Protocol, format!("could not look up the note: unexpected redirect to {path}"))
        })
}

/// The scheme, host and port of an absolute `http(s)` URL, compared
/// case-insensitively with default ports filled in. Hosts are compared as
/// written: no IDNA, which would cost the WASM build Unicode tables.
#[derive(Debug, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    fn serialize(&self) -> String {
        let default = if self.scheme == "https" { 443 } else { 80 };
        if self.port == default {
            format!("{}://{}", self.scheme, self.host)
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }
}

/// The origin of an absolute URL and the rest (path, query, fragment).
fn split_url(url: &str) -> Option<(Origin, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let authority = authority.rsplit('@').next().unwrap_or_default();
    let (host, port) = match authority.rfind(':') {
        Some(i) if !authority[i..].contains(']') => (&authority[..i], authority[i + 1..].parse().ok()?),
        _ => (authority, default),
    };
    if host.is_empty() {
        return None;
    }
    Some((Origin { scheme, host: host.to_ascii_lowercase(), port }, path))
}

fn origin(server: &str) -> Option<Origin> {
    split_url(server).map(|(o, _)| o)
}

/// The server's path prefix, without a trailing slash (`""` at the root).
fn base_path(server: &str) -> &str {
    split_url(server).map(|(_, p)| p.split(['?', '#']).next().unwrap_or_default()).unwrap_or("").trim_end_matches('/')
}

/// The path (with query) a redirect answer points to on the server; an
/// error unless it stays on the server's origin.
fn redirect_target(server: &str, resp: &HttpResponse, what: &str) -> Result<String> {
    if !(300..400).contains(&resp.status) {
        check_status(resp.status, what)?;
        return Err(Error::new(
            ErrorKind::Protocol,
            format!("could not {what}: expected a redirect, got HTTP {}", resp.status),
        ));
    }
    let location = resp
        .header("location")
        .map(str::trim)
        .ok_or_else(|| Error::new(ErrorKind::Protocol, format!("could not {what}: redirect without a location")))?;
    let server_origin =
        origin(server).ok_or_else(|| Error::new(ErrorKind::Protocol, format!("bad server URL: {server}")))?;
    let absolute;
    let location = match location.strip_prefix("//") {
        Some(rest) => {
            absolute = format!("{}://{rest}", server_origin.scheme);
            absolute.as_str()
        }
        None => location,
    };
    if location.starts_with('/') {
        return Ok(location.to_owned());
    }
    match split_url(location) {
        Some((o, path)) if o == server_origin => {
            Ok(if path.starts_with('/') { path.to_owned() } else { format!("/{path}") })
        }
        Some((o, _)) => Err(Error::new(
            ErrorKind::Protocol,
            format!("could not {what}: the server redirected to another site ({})", o.serialize()),
        )),
        None if location.contains("://") => Err(Error::new(
            ErrorKind::Protocol,
            format!("could not {what}: the server redirected to an unsupported URL"),
        )),
        // Relative to the server's base path.
        None => Ok(format!("{}/{location}", base_path(server))),
    }
}

fn json(resp: &HttpResponse, what: &str) -> Result<Value> {
    check_status(resp.status, what)?;
    serde_json::from_slice(&resp.body)
        .map_err(|e| Error::new(ErrorKind::Protocol, format!("could not {what}: the answer is not JSON ({e})")))
}

pub(crate) fn check_status(status: u16, what: &str) -> Result<()> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(status_error(status, what))
    }
}

/// A file from [`Api::download_upload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub data: Vec<u8>,
    /// The type the server gave, without parameters.
    pub content_type: Option<String>,
}

/// The answer to [`Api::download_if_changed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Download {
    /// Still the version with the ETag that was sent.
    Unchanged,
    /// The text, and its ETag if the server sent one.
    Changed { text: String, etag: Option<String> },
}

fn downloaded_text(resp: &HttpResponse, max: Option<usize>) -> Result<String> {
    let text = resp.text()?;
    if let Some(max) = max {
        if crate::text::utf16_len(&text) > max {
            return Err(Error::new(
                ErrorKind::TooLarge,
                format!("the note is longer than the limit of {max} characters"),
            ));
        }
    }
    Ok(text)
}

pub(crate) fn status_error(status: u16, what: &str) -> Error {
    let kind = match status {
        401 => ErrorKind::Unauthorized,
        403 => ErrorKind::Forbidden,
        404 => ErrorKind::NotFound,
        429 => ErrorKind::RateLimited,
        500..=599 => ErrorKind::Unavailable,
        _ => ErrorKind::Protocol,
    };
    Error::new(kind, format!("could not {what}: HTTP {status}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redirect(to: &str) -> HttpResponse {
        HttpResponse { status: 302, headers: vec![("Location".into(), to.into())], body: Vec::new() }
    }

    #[test]
    fn requests_carry_the_session_and_encode_names() {
        let api = Api::new("https://md.example/pad/", Some("connect.sid=x".into()));
        let call = api.download("my note");
        assert_eq!(call.request().url, "https://md.example/pad/my%20note/download");
        assert_eq!(call.request().headers, [("cookie".to_owned(), "connect.sid=x".to_owned())]);
        assert!(api.anonymous_session().request().headers.is_empty(), "no cookie when asking for one");
    }

    #[test]
    fn create_reads_the_redirect() {
        let api = Api::new("https://md.example/pad", None);
        let note = api.create(&CreateNote { text: "x", alias: None, permission: None });
        assert_eq!(note.finish(&redirect("/pad/abcDEF")).unwrap().note_id, "abcDEF");
        let elsewhere = api.create(&CreateNote::default()).finish(&redirect("https://evil.example/x")).unwrap_err();
        assert_eq!(elsewhere.kind(), ErrorKind::Protocol);
        let taken = api.create(&CreateNote::default()).finish(&HttpResponse { status: 409, ..Default::default() });
        assert_eq!(taken.unwrap_err().kind(), ErrorKind::Forbidden);
    }

    #[test]
    fn published_names_and_links() {
        let api = Api::new("https://md.example/pad", None);
        assert_eq!(api.published_name("n").finish(&redirect("/pad/s/my%20alias")).unwrap(), "my alias");
        assert_eq!(
            api.public_url("n", PublicView::Slides).finish(&redirect("/pad/p/abc")).unwrap(),
            "https://md.example/pad/p/abc"
        );
        let missing = api.published_name("n").finish(&redirect("/pad/n")).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::Protocol);
        assert_eq!(
            api.info("n").finish(&HttpResponse { status: 404, ..Default::default() }).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn redirects_must_stay_on_the_server() {
        let api = Api::new("https://MD.example:443/pad", None);
        let id = |to: &str| api.create(&CreateNote::default()).finish(&redirect(to)).map(|n| n.note_id);
        assert_eq!(id("https://md.example/pad/abc").unwrap(), "abc");
        assert_eq!(id("HTTPS://md.EXAMPLE:443/pad/abc?both").unwrap(), "abc");
        assert_eq!(id("//md.example/pad/abc").unwrap(), "abc");
        assert_eq!(id("abc").unwrap(), "abc", "relative to the base path");
        for elsewhere in ["https://md.example:8443/pad/abc", "http://md.example/pad/abc", "https://other/pad/abc"] {
            assert_eq!(id(elsewhere).unwrap_err().kind(), ErrorKind::Protocol, "{elsewhere}");
        }
        assert_eq!(id("/other/abc").unwrap_err().kind(), ErrorKind::Protocol, "outside the base path");
        let v6 = Api::new("http://[::1]:3000", None);
        assert_eq!(
            v6.public_url("n", PublicView::Published).finish(&redirect("http://[::1]:3000/s/x")).unwrap(),
            "http://[::1]:3000/s/x"
        );
    }

    #[test]
    fn hedgedoc2_versions() {
        let api = Api::new("http://h", None);
        let answer = |status, body: &str| HttpResponse { status, headers: Vec::new(), body: body.as_bytes().to_vec() };
        let v = |status, body| api.hedgedoc2_version().finish(&answer(status, body)).unwrap();
        assert_eq!(
            v(200, r#"{"version":{"major":2,"minor":0,"patch":1,"preRelease":"alpha.3"}}"#).as_deref(),
            Some("2.0.1-alpha.3")
        );
        assert_eq!(v(200, r#"{"version":"2.1.0"}"#).as_deref(), Some("2.1.0"));
        assert_eq!(v(404, "Not Found"), None);
        assert_eq!(v(200, "<html>"), None);
    }

    #[test]
    fn config_script() {
        let c = parse_config_script("window.domain = 'md.example';\nwindow.debug = false;\n  window.userToken = \"abc\";\nvar x = 1;\nwindow.version = '1.10.8'");
        assert_eq!(c["domain"], "md.example");
        assert_eq!(c["debug"], false);
        assert_eq!(c["userToken"], "abc");
        assert_eq!(c["version"], "1.10.8");
        assert_eq!(c.len(), 4);
    }

    #[test]
    fn login_returns_the_cookie_and_reports_failures() {
        let api = Api::new("http://h", None);
        let call = api.login(LoginMethod::Ldap, "a b", "p&w");
        assert_eq!(call.request().body.as_deref(), Some(&b"username=a%20b&password=p%26w"[..]));
        let ok = HttpResponse {
            status: 302,
            headers: vec![("set-cookie".into(), "connect.sid=s1; Path=/".into())],
            body: Vec::new(),
        };
        assert_eq!(call.finish(&ok).unwrap(), "connect.sid=s1");
        let missing = HttpResponse { status: 404, headers: Vec::new(), body: Vec::new() };
        let err = api.login(LoginMethod::Email, "a", "b").finish(&missing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn upload_body_is_multipart() {
        let api = Api::new("http://h", None);
        let call = api.upload_image(b"PNG", "a\"b.png", "image/png");
        let body = String::from_utf8(call.request().body.clone().unwrap()).unwrap();
        assert!(body.contains("filename=\"a_b.png\"\r\nContent-Type: image/png\r\n\r\nPNG\r\n--"), "{body}");
        let ok =
            HttpResponse { status: 200, headers: Vec::new(), body: br#"{"link":"http://h/uploads/x.png"}"#.to_vec() };
        assert_eq!(call.finish(&ok).unwrap(), "http://h/uploads/x.png");
    }

    #[test]
    fn uploads_download_by_name_within_a_limit() {
        let api = Api::new("http://h", None);
        let call = api.download_upload("1-a b.png", Some(3));
        assert_eq!(call.request().url, "http://h/uploads/1-a%20b.png");
        let ok = HttpResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "image/png; charset=binary".into())],
            body: b"PNG".to_vec(),
        };
        let upload = call.finish(&ok).unwrap();
        assert_eq!(upload.data, b"PNG");
        assert_eq!(upload.content_type.as_deref(), Some("image/png"));
        let big = HttpResponse { status: 200, headers: Vec::new(), body: b"PNGX".to_vec() };
        let error = api.download_upload("x", Some(3)).finish(&big).unwrap_err();
        assert_eq!(error.kind, ErrorKind::TooLarge);
        let missing = HttpResponse { status: 404, headers: Vec::new(), body: Vec::new() };
        assert_eq!(api.download_upload("x", None).finish(&missing).unwrap_err().kind, ErrorKind::NotFound);
    }

    #[test]
    fn extra_headers_go_with_every_request() {
        let mut api = Api::new("http://h", Some("connect.sid=x".into()));
        api.headers = vec![("X-Proxy-Auth".into(), "token".into())];
        let names = |r: &HttpRequest| r.headers.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>();
        assert_eq!(names(api.download("n").request()), ["x-proxy-auth=token", "cookie=connect.sid=x"]);
        // The anonymous session drops the cookie, not the extra headers.
        assert_eq!(names(api.anonymous_session().request()), ["x-proxy-auth=token"]);
    }

    #[test]
    fn anonymous_session_joins_cookies() {
        let resp = HttpResponse {
            status: 200,
            headers: vec![
                ("Set-Cookie".into(), "connect.sid=a; Path=/; HttpOnly".into()),
                ("set-cookie".into(), "other=b".into()),
            ],
            body: Vec::new(),
        };
        assert_eq!(Api::new("http://h", None).anonymous_session().finish(&resp).unwrap(), "connect.sid=a; other=b");
    }

    #[test]
    fn profile_needs_a_session() {
        let api = Api::new("http://h", None);
        let ok = HttpResponse {
            status: 200,
            body: br#"{"status":"ok","id":"u1","name":"E"}"#.to_vec(),
            ..Default::default()
        };
        assert_eq!(api.profile().finish(&ok).unwrap().id, "u1");
        let no = HttpResponse { status: 200, body: br#"{"status":"forbidden"}"#.to_vec(), ..Default::default() };
        assert_eq!(api.profile().finish(&no).unwrap_err().kind(), ErrorKind::Unauthorized);
    }
}
