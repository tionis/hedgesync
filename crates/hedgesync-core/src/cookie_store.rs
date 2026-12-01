//! The session cookie store `hedgesync login --save` writes, in the format
//! the TypeScript CLI has always used, so one login serves the CLI, Vulcan
//! and anything else on the device. Described in `docs/cookie-store.md`.
//!
//! A JSON file, mode 0600 in a 0700 directory:
//!
//! ```json
//! { "version": 1, "servers": { "https://md.example.org": {
//!     "cookie": "connect.sid=…", "user": { "id": "…", "name": "…" },
//!     "savedAt": "2026-12-01T12:00:00.000Z", "checkedAt": "…", "status": "ok" } } }
//! ```
//!
//! Keys are server URLs normalized by [`server_key`]. Fields this version
//! doesn't know are kept when the file is rewritten. Nothing here reads the
//! store implicitly: callers pass a path, or ask for [`default_path`].
//! Cookies are secrets: [`StoredSession`]'s `Debug` leaves them out, and the
//! store never belongs in a vault or a repository.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, ErrorKind, Result};

/// One server's saved session.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSession {
    /// The `Cookie` header value.
    pub cookie: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<StoredUser>,
    /// When the cookie was saved (ISO 8601).
    pub saved_at: String,
    /// When the session was last checked against the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    /// That check's result: `ok`, `expired` or `unreachable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Fields this version doesn't know (`source`, ...), kept as they are.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSession")
            .field("cookie", &"<redacted>")
            .field("user", &self.user)
            .field("saved_at", &self.saved_at)
            .field("checked_at", &self.checked_at)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredUser {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, StoredSession>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Where the CLI keeps the store: `$HEDGESYNC_COOKIE_FILE`, else
/// `$XDG_CONFIG_HOME/hedgesync/cookies.json`, else (Windows) `%APPDATA%\hedgesync\cookies.json`,
/// else `~/.config/hedgesync/cookies.json`. `None` without a home directory.
pub fn default_path() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if let Some(file) = env("HEDGESYNC_COOKIE_FILE") {
        return Some(PathBuf::from(file));
    }
    let base = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| if cfg!(windows) { env("APPDATA").map(PathBuf::from) } else { None })
        .or_else(|| env("HOME").or_else(|| env("USERPROFILE")).map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("hedgesync").join("cookies.json"))
}

/// The store's key for a server: scheme, lower-case host (default port
/// dropped) and path, without a trailing slash.
pub fn server_key(server_url: &str) -> String {
    match url::Url::parse(server_url.trim()) {
        Ok(u) => {
            let host = u.host_str().unwrap_or_default();
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{}://{host}{port}{}", u.scheme(), u.path().trim_end_matches('/'))
        }
        Err(_) => server_url.trim().trim_end_matches('/').to_owned(),
    }
}

/// The cookie store in one file.
#[derive(Debug, Clone)]
pub struct CookieStore {
    path: PathBuf,
}

impl CookieStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<StoreFile> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StoreFile { version: 1, ..Default::default() })
            }
            Err(e) => return Err(io_error("read", &self.path, e)),
        };
        let file: StoreFile = serde_json::from_str(&text).map_err(|e| {
            Error::new(ErrorKind::Protocol, format!("the cookie store {} is not valid: {e}", self.path.display()))
        })?;
        if file.version != 1 {
            return Err(Error::new(
                ErrorKind::Protocol,
                format!(
                    "the cookie store {} has format version {}, but this program reads version 1; update it, or log in again with a matching hedgesync",
                    self.path.display(),
                    file.version
                ),
            ));
        }
        Ok(file)
    }

    /// The saved session for a server, if any. A missing file is an empty store.
    pub fn get(&self, server_url: &str) -> Result<Option<StoredSession>> {
        Ok(self.load()?.servers.remove(&server_key(server_url)))
    }

    /// Every saved session, by server key.
    pub fn list(&self) -> Result<Vec<(String, StoredSession)>> {
        Ok(self.load()?.servers.into_iter().collect())
    }

    /// Save (or replace) a server's session.
    pub fn put(&self, server_url: &str, session: StoredSession) -> Result<()> {
        let mut file = self.load()?;
        file.servers.insert(server_key(server_url), session);
        self.save(&file)
    }

    /// Change a saved session in place; `false` if there was none. Re-reads
    /// the file first, so another server's session saved meanwhile survives.
    pub fn update(&self, server_url: &str, change: impl FnOnce(&mut StoredSession)) -> Result<bool> {
        let mut file = self.load()?;
        let Some(session) = file.servers.get_mut(&server_key(server_url)) else { return Ok(false) };
        change(session);
        self.save(&file)?;
        Ok(true)
    }

    /// Forget a server's session; `false` if there was none.
    pub fn remove(&self, server_url: &str) -> Result<bool> {
        let mut file = self.load()?;
        if file.servers.remove(&server_key(server_url)).is_none() {
            return Ok(false);
        }
        self.save(&file)?;
        Ok(true)
    }

    /// Write atomically (temporary file, then rename), readable by the user only.
    fn save(&self, file: &StoreFile) -> Result<()> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir).map_err(|e| io_error("create", dir, e))?;
        let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&tmp).map_err(|e| io_error("write", &tmp, e))?;
        let mut text = serde_json::to_string_pretty(file).expect("the store serializes");
        text.push('\n');
        out.write_all(text.as_bytes()).and_then(|()| out.sync_all()).map_err(|e| io_error("write", &tmp, e))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| io_error("replace", &self.path, e))
    }
}

fn io_error(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::new(ErrorKind::Transport, format!("could not {what} {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file as the TypeScript CLI writes it.
    const TS_FILE: &str = r#"{
  "version": 1,
  "servers": {
    "https://md.example.org": {
      "cookie": "connect.sid=s%3Asecret",
      "user": { "id": "u1", "name": "Eric" },
      "source": { "method": "browser", "browser": "firefox", "profile": "default" },
      "savedAt": "2026-11-01T10:00:00.000Z",
      "checkedAt": "2026-11-02T10:00:00.000Z",
      "status": "ok"
    }
  }
}
"#;

    fn temp_store(name: &str) -> CookieStore {
        let dir = std::env::temp_dir().join(format!("hedgesync-cookie-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        CookieStore::new(dir.join("hedgesync").join("cookies.json"))
    }

    #[test]
    fn reads_what_the_typescript_cli_writes() {
        let store = temp_store("ts");
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), TS_FILE).unwrap();
        // Any spelling of the server finds it.
        let s = store.get("HTTPS://MD.example.org:443/").unwrap().unwrap();
        assert_eq!(s.cookie, "connect.sid=s%3Asecret");
        assert_eq!(s.user.as_ref().unwrap().id, "u1");
        assert_eq!(s.status.as_deref(), Some("ok"));
        assert!(!format!("{s:?}").contains("secret"));
        assert!(store.get("https://other.example").unwrap().is_none());

        // Rewriting keeps fields this version doesn't model.
        store.update("https://md.example.org", |s| s.status = Some("expired".into())).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(v["servers"]["https://md.example.org"]["source"]["browser"], "firefox");
        assert_eq!(v["servers"]["https://md.example.org"]["status"], "expired");
    }

    #[test]
    fn writes_privately_and_round_trips() {
        let store = temp_store("rw");
        assert!(store.get("https://md.example.org").unwrap().is_none(), "a missing file is empty");
        let session = StoredSession {
            cookie: "connect.sid=abc".into(),
            user: None,
            saved_at: "2026-12-01T00:00:00.000Z".into(),
            checked_at: None,
            status: None,
            error: None,
            extra: Map::new(),
        };
        store.put("https://md.example.org/pad/", session.clone()).unwrap();
        assert_eq!(store.get("https://md.example.org/pad").unwrap(), Some(session));
        assert_eq!(store.list().unwrap()[0].0, "https://md.example.org/pad");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(store.remove("https://md.example.org/pad").unwrap());
        assert!(!store.remove("https://md.example.org/pad").unwrap());
    }

    #[test]
    fn unknown_versions_are_refused_without_blaming_the_server() {
        let store = temp_store("version");
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), r#"{ "version": 2, "servers": {} }"#).unwrap();
        let err = store.get("https://md.example.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Protocol);
        assert!(err.to_string().contains("version 2"));
        assert!(err.to_string().contains("cookies.json"));
    }

    #[test]
    fn keys_match_the_cli() {
        assert_eq!(server_key("https://MD.Example.org/"), "https://md.example.org");
        assert_eq!(server_key("http://localhost:3000/pad//"), "http://localhost:3000/pad");
        assert_eq!(server_key("https://md.example.org:443"), "https://md.example.org");
    }
}
