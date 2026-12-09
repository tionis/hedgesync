//! What every command shares: global options, sessions, connections and
//! output.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use hedgesync_core::blocking::{Client, ClientConfig, LiveSession};
use hedgesync_core::cookie_store::{self, CookieStore};
use hedgesync_core::note_ref::{normalize_server_url, parse_note_url, NoteRef};
use hedgesync_core::tokio_client::{AsyncClient, AsyncSession};
use serde_json::{Map, Value};

use crate::error::{CliError, Result};

/// How long to wait for the server to acknowledge edits before giving up.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Args)]
#[command(next_help_heading = "Global options")]
pub struct Global {
    /// Machine-readable output: one JSON object on stdout, errors included
    #[arg(long, global = true)]
    pub json: bool,
    /// No progress messages
    #[arg(short, long, global = true)]
    pub quiet: bool,
    /// Session cookie (default: a cookie saved with hedgesync login --save)
    #[arg(short, long, global = true, env = "HEDGEDOC_COOKIE", hide_env_values = true)]
    pub cookie: Option<String>,
    /// Extra HTTP header, "Name: value" (repeatable; also HEDGEDOC_HEADERS,
    /// as JSON or "Name: value; Name2: value")
    #[arg(short = 'H', long = "header", global = true, value_name = "HEADER")]
    pub headers: Vec<String>,
    /// No colours (also NO_COLOR=1)
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Do not reconnect dropped realtime sessions
    #[arg(long, global = true)]
    pub no_reconnect: bool,
}

#[derive(Clone)]
pub struct Context {
    pub json: bool,
    pub quiet: bool,
    cookie: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    color: bool,
    pub color_stdout: bool,
    reconnect: bool,
}

impl Context {
    pub fn new(g: &Global) -> Context {
        let env_headers = std::env::var("HEDGEDOC_HEADERS").unwrap_or_default();
        Context {
            json: g.json,
            quiet: g.quiet,
            cookie: g.cookie.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(full_cookie),
            headers: parse_headers(&env_headers, &g.headers),
            color: !g.no_color && std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal(),
            color_stdout: !g.no_color && std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal(),
            reconnect: !g.no_reconnect,
        }
    }

    /// A styled string for stderr (ANSI SGR code), plain without colours.
    pub fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    /// Like [`Context::paint`], for text on stdout.
    pub fn paint_stdout(&self, code: &str, text: &str) -> String {
        if self.color_stdout {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    /// A progress message on stderr (not with --quiet or --json).
    pub fn info(&self, message: &str) {
        if !self.quiet && !self.json {
            eprintln!("{message}");
        }
    }

    /// A warning: shown unless --quiet (on stderr, also under --json).
    pub fn warn(&self, message: &str) {
        if !self.quiet {
            eprintln!("{} {message}", self.paint("33", "Warning:"));
        }
    }

    /// A command's result: `data` as JSON under --json, else what `human` prints.
    pub fn result(&self, data: Value, human: impl FnOnce()) {
        if self.json {
            let mut out = Map::new();
            out.insert("success".into(), Value::Bool(true));
            if let Value::Object(fields) = data {
                out.extend(fields);
            }
            println!("{}", Value::Object(out));
        } else {
            human();
        }
    }

    pub fn report_error(&self, e: &CliError) {
        if e.is_silent() {
            return;
        }
        if self.json {
            println!("{}", e.json());
            return;
        }
        eprintln!("{} {}", self.paint("31;1", "Error:"), e.message);
        if let Some(hint) = &e.hint {
            eprintln!("{}", self.paint("2", hint));
        }
    }

    /// The session cookie for a server: --cookie / HEDGEDOC_COOKIE, else
    /// one saved with `hedgesync login --save`.
    pub fn cookie_for(&self, server_url: &str) -> Result<Option<String>> {
        if let Some(c) = &self.cookie {
            return Ok(Some(c.clone()));
        }
        let Some(store) = store() else { return Ok(None) };
        Ok(store.get(server_url)?.map(|s| s.cookie))
    }

    pub fn require_cookie(&self, server_url: &str) -> Result<String> {
        self.cookie_for(server_url)?.ok_or_else(|| {
            CliError::new("This command needs a session cookie")
                .hint(format!("Run hedgesync login {server_url} --save, set HEDGEDOC_COOKIE, or pass --cookie."))
        })
    }

    pub fn client(&self, server_url: &str, require_auth: bool) -> Result<Client> {
        let cookie = if require_auth { Some(self.require_cookie(server_url)?) } else { self.cookie_for(server_url)? };
        self.client_with_cookie(server_url, cookie)
    }

    /// A client without any session cookie.
    pub fn anonymous_client(&self, server_url: &str) -> Result<Client> {
        self.client_with_cookie(server_url, None)
    }

    /// The cookie from --cookie or HEDGEDOC_COOKIE, not from the store.
    pub fn explicit_cookie(&self) -> Option<String> {
        self.cookie.clone()
    }

    pub fn client_config(&self, server_url: &str, cookie: Option<String>) -> ClientConfig {
        let mut config = ClientConfig::new(server_url);
        config.cookie = cookie;
        config.headers = self.headers.clone();
        if !self.reconnect {
            config.reconnect = None;
        }
        config
    }

    pub fn client_with_cookie(&self, server_url: &str, cookie: Option<String>) -> Result<Client> {
        Ok(Client::new(self.client_config(server_url, cookie))?)
    }

    /// A tokio client; `cookie` overrides the one --cookie or the store gives.
    pub fn async_client(&self, server_url: &str, cookie: Option<String>) -> Result<AsyncClient> {
        let cookie = match cookie {
            Some(c) => Some(c),
            None => self.cookie_for(server_url)?,
        };
        Ok(AsyncClient::new(self.client_config(server_url, cookie))?)
    }

    /// Open a realtime session on the tokio client.
    pub async fn open_async(&self, note: &NoteRef, cookie: Option<String>) -> Result<AsyncSession> {
        self.info(&self.paint("2", &format!("Connecting to {}...", note.url())));
        Ok(self.async_client(&note.server_url, cookie)?.open(&note.note_id).await?)
    }

    /// Open a realtime session on the tokio client that will edit the note:
    /// fails early without permission.
    pub async fn open_async_for_edit(&self, note: &NoteRef) -> Result<AsyncSession> {
        let live = self.open_async(note, None).await?;
        if !live.can_edit() {
            return Err(no_edit_permission(&live.note_info().permission, &note.server_url));
        }
        Ok(live)
    }

    /// Open a realtime session to a note.
    pub fn open(&self, note: &NoteRef) -> Result<LiveSession> {
        self.info(&self.paint("2", &format!("Connecting to {}...", note.url())));
        let client = self.client(&note.server_url, false)?;
        client.open(&note.note_id).map_err(|e| {
            use crate::commands::http::{detect_server, ServerKind};
            use hedgesync_core::ErrorKind;
            if !matches!(e.kind(), ErrorKind::Timeout | ErrorKind::IncompatibleServer | ErrorKind::Protocol) {
                return CliError::from(e);
            }
            // A HedgeDoc 2 server never answers the Socket.IO handshake; say so.
            match self.anonymous_client(&note.server_url).map(|c| detect_server(&c)) {
                Ok(ServerKind::HedgeDoc2(v)) => CliError::new(format!(
                    "{} runs HedgeDoc {v}, which hedgesync does not support yet",
                    note.server_url
                ))
                .hint("Only HedgeDoc 1.x realtime editing is implemented so far."),
                Ok(ServerKind::Unknown) => {
                    CliError::from(e).hint(format!("{} does not look like a HedgeDoc server.", note.server_url))
                }
                _ => CliError::from(e),
            }
        })
    }

    /// Open a session that will edit the note: fails early without permission.
    pub fn open_for_edit(&self, note: &NoteRef) -> Result<LiveSession> {
        let live = self.open(note)?;
        if !live.can_edit() {
            return Err(no_edit_permission(&live.note_info().permission, &note.server_url));
        }
        Ok(live)
    }
}

fn no_edit_permission(permission: &str, server_url: &str) -> CliError {
    let mut e = CliError::new(format!("No edit permission for this note (permission: {permission})"));
    e.hint = read_only_reason(permission, server_url);
    e.data = serde_json::json!({ "kind": "forbidden", "permission": permission });
    e
}

/// The cookie store, if there is a place for it.
pub fn store() -> Option<CookieStore> {
    cookie_store::default_path().map(CookieStore::new)
}

pub fn note_arg(url: &str) -> Result<NoteRef> {
    let hint = "Expected a note URL such as https://md.example.com/abc123";
    let note = parse_note_url(url).map_err(|e| CliError::new(e.to_string()).hint(hint))?;
    normalize_server_url(&note.server_url).map_err(|e| CliError::new(e.to_string()).hint(hint))?;
    Ok(note)
}

pub fn server_arg(url: &str) -> Result<String> {
    normalize_server_url(url)
        .map_err(|e| CliError::new(e.to_string()).hint("Expected a server URL such as https://md.example.com"))
}

/// Why a session can't edit a note with this permission, and what to do.
pub fn read_only_reason(permission: &str, server_url: &str) -> Option<String> {
    match permission {
        "editable" | "limited" => {
            Some(format!("This note needs a login: run hedgesync login {server_url} --save (or pass --cookie)"))
        }
        "locked" | "private" | "protected" => {
            Some(format!("Only the owner can edit this note (permission: {permission})"))
        }
        _ => None,
    }
}

/// Text for a command: `--file`, else the arguments joined by spaces, else stdin.
pub fn input(file: Option<&PathBuf>, args: &[String]) -> Result<String> {
    if let Some(path) = file {
        return read_file(path);
    }
    if !args.is_empty() {
        return Ok(args.join(" "));
    }
    read_stdin("Pass the text as an argument, with --file, or on stdin")
}

pub fn read_file(path: &PathBuf) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| CliError::new(format!("Cannot read {}: {e}", path.display())))
}

/// All of stdin; refuses to wait on a terminal, where it would hang silently.
pub fn read_stdin(hint: &str) -> Result<String> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(CliError::new("No input given (stdin is a terminal)").hint(hint));
    }
    let mut text = String::new();
    stdin.read_to_string(&mut text).map_err(|e| CliError::new(format!("Cannot read stdin: {e}")))?;
    Ok(text)
}

/// Write `content` to `path` if given (and say so), else print it as is.
pub fn output(ctx: &Context, path: Option<&PathBuf>, content: &[u8]) -> Result<()> {
    match path {
        Some(path) => {
            std::fs::write(path, content)
                .map_err(|e| CliError::new(format!("Cannot write {}: {e}", path.display())))?;
            ctx.info(&ctx.paint("32", &format!("✓ Written to {}", path.display())));
        }
        None => std::io::stdout().write_all(content)?,
    }
    Ok(())
}

/// A time in milliseconds since the epoch as ISO 8601 (UTC, to the second).
pub fn iso_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Headers from HEDGEDOC_HEADERS (a JSON object, or "K: v; K2: v2") and -H
/// arguments ("K: v" or "K=v"); arguments win.
pub fn parse_headers(env: &str, args: &[String]) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut add = |key: &str, value: &str| {
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
        headers.push((key.to_owned(), value.trim().to_owned()));
    };
    let mut pair = |p: &str| {
        let sep = match (p.find(':'), p.find('=')) {
            (Some(c), _) if c > 0 => c,
            (_, Some(e)) if e > 0 => e,
            _ => return,
        };
        add(&p[..sep], &p[sep + 1..]);
    };
    match serde_json::from_str::<Value>(env) {
        Ok(Value::Object(map)) => {
            for (k, v) in map {
                let v = v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string());
                pair(&format!("{k}:{v}"));
            }
        }
        _ => env.split(';').for_each(&mut pair),
    }
    args.iter().for_each(|a| pair(a));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_times() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_time(1_767_225_600_000), "2026-01-01T00:00:00Z");
        assert_eq!(iso_time(951_782_400_000 + 3_661_000), "2000-02-29T01:01:01Z");
    }

    #[test]
    fn headers_from_env_and_arguments() {
        let h = parse_headers("X-A: 1; X-B=2", &["x-a: 3".into(), "bad".into()]);
        assert_eq!(h, [("X-B".to_owned(), "2".to_owned()), ("x-a".to_owned(), "3".to_owned())]);
        let h = parse_headers(r#"{"X-Json": "a:b", "N": 5}"#, &[]);
        assert_eq!(h, [("N".to_owned(), "5".to_owned()), ("X-Json".to_owned(), "a:b".to_owned())]);
    }
}

/// A bare session value (as 2.x accepted it) is HedgeDoc's `connect.sid`.
fn full_cookie(c: &str) -> String {
    if c.contains('=') {
        c.to_owned()
    } else {
        format!("connect.sid={c}")
    }
}

#[cfg(test)]
mod cookie_tests {
    #[test]
    fn bare_values_are_the_session_cookie() {
        assert_eq!(super::full_cookie("s%3Aabc"), "connect.sid=s%3Aabc");
        assert_eq!(super::full_cookie("connect.sid=x; other=y"), "connect.sid=x; other=y");
    }
}
