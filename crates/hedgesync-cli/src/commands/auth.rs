//! login, logout, sessions: get, save, refresh and discard session cookies.
//!
//! HedgeDoc 1 sessions are rolling: any request with the session cookie
//! extends it by the session life (14 days by default), so a daily GET /me
//! keeps a session alive.

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use hedgesync_core::api::{LoginMethod, Profile};
use hedgesync_core::cookie_store::{StoredSession, StoredUser};
use hedgesync_core::ErrorKind;
use serde_json::{json, Value};

use crate::browser_cookies::{self, BROWSERS};
use crate::context::{read_stdin, server_arg, store, Context};
use crate::error::{CliError, Result};

const BROWSER_ONLY: [&str; 9] =
    ["oidc", "oauth", "oauth2", "oauth2-password", "device-code-oidc", "browser", "github", "gitlab", "saml"];

/// Log in and print or save a session cookie
#[derive(Args)]
#[command(after_help = "METHODS:
  --from-browser     Reuse the session of a browser you are signed in with. Works with
                     every provider (OIDC, OAuth2, GitHub, SAML, ...)
  email              HedgeDoc email/password account (default)
  ldap               LDAP username/password

Browsers: firefox, librewolf, zen, chrome, chromium, brave, vivaldi, edge. Sign
in to the server in that browser first. hedgesync reads a copy of the browser's
cookie database (so the browser may stay open) and keeps the first cookies that
/me accepts. Chromium-based browsers on Linux need the desktop keyring
(secret-tool or kwallet-query); on macOS the Keychain asks for permission.

The password comes from HEDGEDOC_PASSWORD, from stdin with --password-stdin,
or a prompt on the terminal; never from an argument, where other users could
read it in the process list.

Every login is checked against /me, so a wrong password or a logged-out browser
is an error. Without --save only the cookie goes to stdout. Saved cookies live
in the cookie store (mode 0600; HEDGESYNC_COOKIE_FILE overrides where); --cookie
and HEDGEDOC_COOKIE take precedence over them. HedgeDoc sessions expire after
two weeks without use: hedgesync sessions install-timer keeps them alive.

EXAMPLES:
  hedgesync login https://md.example.com --from-browser firefox --save
  hedgesync login https://md.example.com -b chromium --profile Work --save
  hedgesync login https://md.example.com -u me@example.com --save
  hedgesync login ldap https://md.example.com -u myuser --save
  pass show hedgedoc | hedgesync login https://md.example.com -u me@example.com --password-stdin --save")]
pub struct Login {
    /// [email|ldap] then the server's URL
    #[arg(value_name = "[METHOD] SERVER", num_args = 1..=2, required = true)]
    args: Vec<String>,
    /// email or ldap (instead of naming it first)
    #[arg(short, long)]
    method: Option<String>,
    /// Email address or LDAP username
    #[arg(short, long, visible_alias = "email", alias = "user")]
    username: Option<String>,
    /// Read the password from stdin (its first line)
    #[arg(long)]
    password_stdin: bool,
    /// Not accepted: passwords in arguments are visible to other users
    #[arg(short, long, hide = true)]
    password: Option<String>,
    /// Take the session from this browser
    #[arg(short = 'b', long, value_name = "BROWSER")]
    from_browser: Option<String>,
    /// With --from-browser: only this profile (name or directory; default: every
    /// profile, freshest session first)
    #[arg(long)]
    profile: Option<String>,
    /// Save the cookie for this server instead of printing it
    #[arg(long)]
    save: bool,
}

struct Outcome {
    server: String,
    method: String,
    cookie: String,
    user: Profile,
    browser: Option<String>,
    profile: Option<String>,
}

impl Login {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let outcome = match &self.from_browser {
            Some(browser) => self.browser_login(ctx, browser)?,
            None => self.with_password(ctx)?,
        };
        let refreshed = if self.save {
            save(&outcome)?;
            crate::commands::agent::refresh_installed_skills()
        } else {
            Vec::new()
        };
        let path = store().map(|s| s.path().display().to_string()).unwrap_or_default();
        let data = json!({
            "method": outcome.method, "serverUrl": outcome.server, "cookie": outcome.cookie,
            "user": { "id": outcome.user.id, "name": outcome.user.name, "photo": outcome.user.photo },
            "browser": outcome.browser, "profile": outcome.profile, "saved": self.save,
        });
        ctx.result(data, || {
            let from = match (&outcome.browser, &outcome.profile) {
                (Some(b), Some(p)) => format!(" (from {b}, profile {p})"),
                _ => String::new(),
            };
            let who = if outcome.user.name.is_empty() { &outcome.user.id } else { &outcome.user.name };
            ctx.info(&ctx.paint("32", &format!("✓ Logged in as {who}{from}")));
            if self.save {
                ctx.info(&ctx.paint("2", &format!("Cookie saved to {path}")));
                for dir in &refreshed {
                    ctx.info(&ctx.paint("2", &format!("Updated hedgesync skill in {}", dir.display())));
                }
            } else {
                println!("{}", outcome.cookie);
            }
        });
        Ok(())
    }

    fn browser_login(&self, ctx: &Context, browser: &str) -> Result<Outcome> {
        let browser = browser.to_lowercase();
        if !BROWSERS.contains(&browser.as_str()) {
            return Err(CliError::new(format!("Unsupported browser '{browser}'"))
                .hint(format!("Supported: {}", BROWSERS.join(", "))));
        }
        if self.username.is_some() || self.password_stdin || self.method.is_some() || self.args.len() > 1 {
            return Err(CliError::new("--from-browser cannot be combined with a login method, -u or --password-stdin"));
        }
        let server = server_arg(&self.args[0])?;
        let profile = self.profile.as_deref();
        let in_profile = profile.map(|p| format!(" (profile {p})")).unwrap_or_default();
        ctx.info(&ctx.paint("2", &format!("Looking for a {server} session in {browser}{in_profile}...")));
        let (cookie, user, profile) = session_from_browser(ctx, &browser, &server, profile)?;
        Ok(Outcome { server, method: "browser".into(), cookie, user, browser: Some(browser), profile: Some(profile) })
    }

    fn with_password(&self, ctx: &Context) -> Result<Outcome> {
        if self.profile.is_some() {
            return Err(CliError::new("--profile only applies to --from-browser"));
        }
        let (mut method, server) = match self.args.as_slice() {
            [method, server] => (method.to_lowercase(), server),
            [server] => (self.method.clone().unwrap_or_else(|| "email".into()).to_lowercase(), server),
            _ => unreachable!("clap allows one or two"),
        };
        if self.args.len() == 1 && BROWSER_ONLY.contains(&server.to_lowercase().as_str()) {
            method = server.to_lowercase();
        }
        if BROWSER_ONLY.contains(&method.as_str()) {
            return Err(CliError::new(format!(
                "'{method}' login is a browser redirect flow and cannot be done from the CLI"
            ))
            .hint("Sign in with a browser, then import its session: hedgesync login <server> --from-browser firefox --save"));
        }
        let kind = match method.as_str() {
            "email" => LoginMethod::Email,
            "ldap" => LoginMethod::Ldap,
            _ => {
                return Err(CliError::new(format!("Unknown login method '{method}'"))
                    .hint("Supported: email, ldap, or --from-browser <browser>"))
            }
        };
        let server = server_arg(server)?;
        if self.password.is_some() {
            return Err(CliError::new("Passwords are not accepted as arguments")
                .hint("Use HEDGEDOC_PASSWORD, --password-stdin, or enter it at the prompt."));
        }
        let Some(user) = &self.username else {
            let what = if kind == LoginMethod::Email { "Email address" } else { "Username" };
            let mut e = CliError::new(format!("{what} required (-u)"));
            if kind == LoginMethod::Email {
                e = e.hint("For OIDC/OAuth/SAML servers use --from-browser <browser> instead.");
            }
            return Err(e);
        };
        let password = if self.password_stdin {
            read_stdin("Pipe the password into --password-stdin")?.lines().next().unwrap_or_default().to_owned()
        } else if let Some(p) = std::env::var("HEDGEDOC_PASSWORD").ok().filter(|p| !p.is_empty()) {
            p
        } else if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            rpassword::prompt_password(format!("Password for {user}: "))?
        } else {
            return Err(CliError::new("No password given")
                .hint("Use HEDGEDOC_PASSWORD or --password-stdin when not running on a terminal."));
        };
        if password.is_empty() {
            return Err(CliError::new("Empty password"));
        }
        ctx.info(&ctx.paint("2", &format!("Logging in to {server} as {user} ({method})...")));
        let client = ctx.anonymous_client(&server)?;
        let cookie = client.run(client.api().login(kind, user, &password))?;
        let profile = check_session(ctx, &server, &cookie)?.ok_or_else(|| {
            let what = if kind == LoginMethod::Email { "email or password" } else { "username or password" };
            CliError::new(format!("Invalid {what}"))
        })?;
        Ok(Outcome { server, method, cookie, user: profile, browser: None, profile: None })
    }
}

/// Who a cookie is signed in as (`None`: not signed in).
fn check_session(ctx: &Context, server: &str, cookie: &str) -> Result<Option<Profile>> {
    let client = ctx.client_with_cookie(server, Some(cookie.to_owned()))?;
    match client.profile() {
        Ok(p) => Ok(Some(p)),
        Err(e) if e.kind() == ErrorKind::Unauthorized => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The first browser cookies (freshest first) that are signed in.
fn session_from_browser(
    ctx: &Context,
    browser: &str,
    server: &str,
    profile: Option<&str>,
) -> Result<(String, Profile, String)> {
    let env = browser_cookies::Env::current().ok_or_else(|| CliError::new("No home directory (HOME is not set)"))?;
    let candidates = browser_cookies::read(browser, server, profile, &env).map_err(|e| CliError {
        message: e.message,
        hint: e.hint,
        data: json!({}),
        code: 1,
    })?;
    if candidates.is_empty() {
        let pick = if profile.is_some() { "" } else { " (or pick a profile with --profile)" };
        return Err(CliError::new(format!("{browser} has no cookies for {server}"))
            .hint(format!("Sign in to {server} in {browser} first{pick}.")));
    }
    for c in &candidates {
        if let Some(user) = check_session(ctx, server, &c.header)? {
            return Ok((c.header.clone(), user, c.profile.clone()));
        }
    }
    let checked: Vec<&str> = candidates.iter().map(|c| c.profile.as_str()).collect();
    Err(CliError::new(format!(
        "The {browser} cookies for {server} are not logged in (checked: {})",
        checked.join(", ")
    ))
    .hint(format!("Sign in to {server} in {browser} and try again.")))
}

fn now_iso() -> String {
    crate::context::iso_time(crate::commands::settings::now_ms())
}

fn save(o: &Outcome) -> Result<()> {
    let store = store().ok_or_else(|| CliError::new("No place for the cookie store (HOME is not set)"))?;
    let mut extra = serde_json::Map::new();
    let mut source = json!({ "method": o.method });
    if let Some(b) = &o.browser {
        source["browser"] = b.clone().into();
    }
    if let Some(p) = &o.profile {
        source["profile"] = p.clone().into();
    }
    extra.insert("source".into(), source);
    let now = now_iso();
    store.put(
        &o.server,
        StoredSession {
            cookie: o.cookie.clone(),
            user: Some(StoredUser { id: o.user.id.clone(), name: o.user.name.clone() }),
            saved_at: now.clone(),
            checked_at: Some(now),
            status: Some("ok".into()),
            error: None,
            extra,
        },
    )?;
    Ok(())
}

fn source(s: &StoredSession) -> &Value {
    s.extra.get("source").unwrap_or(&Value::Null)
}

/// End and forget a saved session
#[derive(Args)]
#[command(after_help = "Ends the session on the server (GET /logout) and removes the cookie saved by
hedgesync login --save. With --cookie or HEDGEDOC_COOKIE, ends that session
instead (nothing is removed from disk).

A session imported with --from-browser is the browser's own session, so ending
it would log the browser out too. For those, logout only forgets the cookie,
unless --end-session is given.")]
pub struct Logout {
    /// The server's URL
    server: String,
    /// Also end a browser-imported session on the server
    #[arg(long)]
    end_session: bool,
}

impl Logout {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let explicit = ctx.explicit_cookie();
        let stored = match explicit {
            Some(_) => None,
            None => store().map(|s| s.get(&server)).transpose()?.flatten(),
        };
        let Some(cookie) = explicit.or_else(|| stored.as_ref().map(|s| s.cookie.clone())) else {
            return Err(CliError::new(format!("No saved session for {server}"))
                .hint("hedgesync sessions lists the saved sessions."));
        };
        let browser =
            stored.as_ref().filter(|s| source(s)["method"] == "browser").map(|s| source(s)["browser"].clone());
        let end = browser.is_none() || self.end_session;
        let ended = end && {
            let client = ctx.client_with_cookie(&server, Some(cookie))?;
            client.run(client.api().logout()).is_ok()
        };
        let removed = stored.is_some() && store().map(|s| s.remove(&server)).transpose()?.unwrap_or(false);
        let refreshed = if removed { crate::commands::agent::refresh_installed_skills() } else { Vec::new() };
        ctx.result(json!({ "action": "logout", "serverUrl": server, "endedOnServer": ended, "removed": removed }), || {
            if end && !ended {
                ctx.info(&ctx.paint("33", "Could not reach the server to end the session"));
            }
            if let Some(browser) = &browser {
                if !end {
                    ctx.info(&ctx.paint("32", "✓ Forgot the saved cookie"));
                    let b = browser.as_str().unwrap_or("the browser");
                    ctx.info(&ctx.paint(
                        "2",
                        &format!("The session belongs to {b}, which stays logged in. Use --end-session to log out there too."),
                    ));
                    for dir in &refreshed {
                        ctx.info(&ctx.paint("2", &format!("Updated hedgesync skill in {}", dir.display())));
                    }
                    return;
                }
            }
            let msg = if removed { "✓ Logged out and removed the saved cookie" } else { "✓ Logged out" };
            ctx.info(&ctx.paint("32", msg));
            for dir in &refreshed {
                ctx.info(&ctx.paint("2", &format!("Updated hedgesync skill in {}", dir.display())));
            }
        });
        Ok(())
    }
}

const UNIT: &str = "hedgesync-refresh";

/// List saved sessions and keep them alive
#[derive(Args)]
#[command(after_help = "HedgeDoc sessions expire after two weeks without use (by default), and every
request renews them. refresh asks each server who you are (GET /me), which
renews a live session. An expired session is re-imported from the browser it
came from (login --from-browser), as long as that browser is still logged in as
the same account; password logins have to be repeated by hand. refresh exits
with status 1 if a session needs attention.

install-timer writes ~/.config/systemd/user/hedgesync-refresh.{service,timer}
(daily, catching up after suspend or downtime) and enables it. It runs the
hedgesync it was installed with, so reinstall it after moving the binary. Logs:
journalctl --user -u hedgesync-refresh")]
pub struct Sessions {
    #[command(subcommand)]
    action: Option<SessionAction>,
}

#[derive(Subcommand)]
enum SessionAction {
    /// List saved sessions (the default)
    #[command(visible_alias = "ls")]
    List,
    /// Check every (or one) saved session, renewing live ones
    Refresh {
        /// Only this server
        server: Option<String>,
        /// Do not re-import expired browser sessions
        #[arg(long)]
        no_reimport: bool,
    },
    /// Refresh daily with a systemd user timer
    InstallTimer {
        /// The hedgesync binary to run (default: this one)
        #[arg(long, value_name = "PATH")]
        exec: Option<PathBuf>,
        /// Only write the unit files
        #[arg(long)]
        no_enable: bool,
    },
    /// Remove the timer
    UninstallTimer,
}

impl Sessions {
    pub fn run(self, ctx: &Context) -> Result<()> {
        match self.action.unwrap_or(SessionAction::List) {
            SessionAction::List => list(ctx),
            SessionAction::Refresh { server, no_reimport } => refresh(ctx, server, !no_reimport),
            SessionAction::InstallTimer { exec, no_enable } => install_timer(ctx, exec, !no_enable),
            SessionAction::UninstallTimer => uninstall_timer(ctx),
        }
    }
}

fn relative(iso: Option<&str>) -> String {
    let Some(iso) = iso else { return "never".into() };
    let Some(then) = parse_iso(iso) else { return iso.to_owned() };
    let s = (crate::commands::settings::now_ms() - then) / 1000;
    for (size, name) in [(86_400, "day"), (3600, "hour"), (60, "minute")] {
        if s >= size {
            let n = s / size;
            return format!("{n} {name}{} ago", if n == 1 { "" } else { "s" });
        }
    }
    "just now".into()
}

/// Milliseconds since the epoch of an ISO 8601 UTC time (YYYY-MM-DDTHH:MM:SS...).
fn parse_iso(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13).unwrap_or(0), n(14..16).unwrap_or(0), n(17..19).unwrap_or(0));
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + hh * 3600 + mm * 60 + ss) * 1000)
}

fn describe_source(s: &StoredSession) -> String {
    let src = source(s);
    match src["method"].as_str() {
        Some("browser") => {
            let b = src["browser"].as_str().unwrap_or("browser");
            match src["profile"].as_str() {
                Some(p) => format!("{b}, profile {p}"),
                None => b.to_owned(),
            }
        }
        Some(m) => format!("{m} login"),
        None => "unknown".into(),
    }
}

fn unit_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    Some(env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?.join("systemd/user"))
}

fn systemctl(args: &[&str]) -> (bool, String) {
    let bin = std::env::var("HEDGESYNC_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into());
    match std::process::Command::new(bin).arg("--user").args(args).output() {
        Ok(o) => (
            o.status.success(),
            format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)).trim().to_owned(),
        ),
        Err(e) => (false, e.to_string()),
    }
}

fn timer_state() -> Option<String> {
    let dir = unit_dir()?;
    if !dir.join(format!("{UNIT}.timer")).exists() {
        return None;
    }
    let (ok, out) = systemctl(&["is-enabled", &format!("{UNIT}.timer")]);
    Some(if ok {
        "enabled".into()
    } else {
        format!("installed, {}", if out.is_empty() { "not enabled" } else { &out })
    })
}

fn list(ctx: &Context) -> Result<()> {
    let store = store();
    let sessions = store.as_ref().map(|s| s.list()).transpose()?.unwrap_or_default();
    let timer = timer_state();
    let items: Vec<Value> = sessions
        .iter()
        .map(|(server, s)| {
            json!({
                "server": server, "user": s.user.as_ref().map(|u| json!({ "id": u.id, "name": u.name })),
                "source": source(s), "savedAt": s.saved_at, "checkedAt": s.checked_at, "status": s.status, "error": s.error,
            })
        })
        .collect();
    let file = store.as_ref().map(|s| s.path().display().to_string());
    ctx.result(json!({ "action": "sessions", "file": file, "timer": timer, "sessions": items }), || {
        if sessions.is_empty() {
            println!(
                "{}",
                ctx.paint_stdout(
                    "2",
                    "No saved sessions. Save one with: hedgesync login <server> --from-browser <browser> --save"
                )
            );
        }
        for (server, s) in &sessions {
            let state = match s.status.as_deref() {
                Some("ok") => ctx.paint_stdout("32", "ok"),
                Some("expired") => ctx.paint_stdout("31", "expired"),
                Some("unreachable") => ctx.paint_stdout("33", "unreachable"),
                _ => ctx.paint_stdout("2", "unchecked"),
            };
            println!("{}  {state}", ctx.paint_stdout("1", server));
            let who = s.user.as_ref().map(|u| if u.name.is_empty() { u.id.clone() } else { u.name.clone() });
            println!("  {} {}", ctx.paint_stdout("36", "account:"), who.unwrap_or_else(|| "unknown".into()));
            println!("  {}  {}", ctx.paint_stdout("36", "source:"), describe_source(s));
            let err = s.error.as_ref().map(|e| ctx.paint_stdout("2", &format!(" ({e})"))).unwrap_or_default();
            println!("  {} {}{err}", ctx.paint_stdout("36", "checked:"), relative(s.checked_at.as_deref()));
        }
        println!();
        let timer = timer.clone().unwrap_or_else(|| "off (hedgesync sessions install-timer)".into());
        println!("{}", ctx.paint_stdout("2", &format!("Auto-refresh: {timer}")));
    });
    Ok(())
}

fn refresh(ctx: &Context, only: Option<String>, reimport: bool) -> Result<()> {
    let only = only.map(|s| server_arg(&s)).transpose()?;
    let store = store().ok_or_else(|| CliError::new("No cookie store (HOME is not set)"))?;
    let mut results: Vec<Value> = Vec::new();
    let mut attention = false;
    for (server, session) in store.list()? {
        if only.as_ref().is_some_and(|o| hedgesync_core::cookie_store::server_key(o) != server) {
            continue;
        }
        let now = now_iso();
        let name = session.user.as_ref().map(|u| if u.name.is_empty() { u.id.clone() } else { u.name.clone() });
        let (result, user, detail) = match check_session(ctx, &server, &session.cookie) {
            Err(e) => {
                let detail = e.message.clone();
                store.update(&server, |s| {
                    s.checked_at = Some(now.clone());
                    s.status = Some("unreachable".into());
                    s.error = Some(detail.clone());
                })?;
                ("unreachable", name, Some(detail))
            }
            Ok(Some(user)) => {
                store.update(&server, |s| {
                    s.checked_at = Some(now.clone());
                    s.status = Some("ok".into());
                    s.error = None;
                    s.user = Some(StoredUser { id: user.id.clone(), name: user.name.clone() });
                })?;
                ("alive", Some(user.name.clone()), None)
            }
            Ok(None) if reimport && source(&session)["method"] == "browser" => {
                match reimport_session(ctx, &server, &session) {
                    Ok((cookie, user, profile)) => {
                        let browser = source(&session)["browser"].as_str().unwrap_or_default().to_owned();
                        store.update(&server, |s| {
                            s.cookie = cookie.clone();
                            s.user = Some(StoredUser { id: user.id.clone(), name: user.name.clone() });
                            s.checked_at = Some(now.clone());
                            s.status = Some("ok".into());
                            s.error = None;
                            s.extra.insert(
                                "source".into(),
                                json!({ "method": "browser", "browser": browser, "profile": profile }),
                            );
                        })?;
                        ("reimported", Some(user.name), Some(format!("from {browser}")))
                    }
                    Err(why) => {
                        let detail = format!("re-import failed: {why}");
                        store.update(&server, |s| {
                            s.checked_at = Some(now.clone());
                            s.status = Some("expired".into());
                            s.error = Some(detail.clone());
                        })?;
                        ("expired", name, Some(detail))
                    }
                }
            }
            Ok(None) => {
                store.update(&server, |s| {
                    s.checked_at = Some(now.clone());
                    s.status = Some("expired".into());
                })?;
                let detail = (source(&session)["method"] != "browser").then(|| "log in again".to_owned());
                ("expired", name, detail)
            }
        };
        attention |= result == "expired";
        results.push(json!({ "server": server, "user": user, "result": result, "detail": detail }));
    }
    if let Some(o) = &only {
        if results.is_empty() {
            return Err(CliError::new(format!("No saved session for {o}")));
        }
    }
    ctx.result(json!({ "action": "refresh", "results": results }), || {
        if results.is_empty() {
            ctx.info(&ctx.paint("2", "No saved sessions"));
        }
        for r in &results {
            let who = r["user"].as_str().map(|u| format!(" ({u})")).unwrap_or_default();
            let server = r["server"].as_str().unwrap_or_default();
            let detail = r["detail"].as_str();
            match r["result"].as_str() {
                Some("alive") => ctx.info(&ctx.paint("32", &format!("✓ {server}{who}: alive, renewed"))),
                Some("reimported") => {
                    ctx.info(&ctx.paint(
                        "32",
                        &format!("✓ {server}{who}: had expired, re-imported {}", detail.unwrap_or_default()),
                    ))
                }
                // Under the timer (-q) only problems are worth a log line.
                Some("expired") => {
                    let d = detail.map(|d| format!(" ({d})")).unwrap_or_default();
                    eprintln!("{}", ctx.paint("31", &format!("✗ {server}{who}: expired{d}")));
                }
                _ => eprintln!(
                    "{}",
                    ctx.paint("33", &format!("! {server}{who}: could not check ({})", detail.unwrap_or_default()))
                ),
            }
        }
    });
    if attention {
        return Err(CliError::silent());
    }
    Ok(())
}

/// Re-import a dead browser session, insisting on the same account.
fn reimport_session(
    ctx: &Context,
    server: &str,
    session: &StoredSession,
) -> std::result::Result<(String, Profile, String), String> {
    let src = source(session);
    let browser = src["browser"].as_str().filter(|b| BROWSERS.contains(b)).ok_or("unknown browser")?;
    let found = match session_from_browser(ctx, browser, server, src["profile"].as_str()) {
        Ok(found) => found,
        // The stored profile label may not select a profile any more; try them all.
        Err(_) if src["profile"].is_string() => {
            session_from_browser(ctx, browser, server, None).map_err(|e| e.message)?
        }
        Err(e) => return Err(e.message),
    };
    if let Some(before) = &session.user {
        if found.1.id != before.id {
            let now = if found.1.name.is_empty() { &found.1.id } else { &found.1.name };
            let was = if before.name.is_empty() { &before.id } else { &before.name };
            return Err(format!("{browser} is logged in as {now}, not {was}"));
        }
    }
    Ok(found)
}

/// Quote one ExecStart word for systemd (and escape its specifiers).
fn systemd_word(word: &str) -> String {
    let escaped = word.replace('%', "%%");
    if !escaped.is_empty() && escaped.chars().all(|c| c.is_ascii_alphanumeric() || "_/.@:+-".contains(c)) {
        escaped
    } else {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

pub fn timer_units(exec: &str, cookie_file: &str) -> (String, String) {
    let service = format!(
        "[Unit]
Description=Keep hedgesync's saved HedgeDoc sessions alive
Documentation=https://github.com/tionis/hedgesync

[Service]
Type=oneshot
ExecStart={} sessions refresh -q
Environment=NO_COLOR=1
Environment={}
",
        systemd_word(exec),
        systemd_word(&format!("HEDGESYNC_COOKIE_FILE={cookie_file}"))
    );
    let timer = "[Unit]
Description=Refresh hedgesync's HedgeDoc sessions daily

[Timer]
OnCalendar=daily
Persistent=true
RandomizedDelaySec=1h

[Install]
WantedBy=timers.target
"
    .to_owned();
    (service, timer)
}

fn install_timer(ctx: &Context, exec: Option<PathBuf>, enable: bool) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(CliError::new("install-timer uses systemd and only works on Linux")
            .hint("Elsewhere, run \"hedgesync sessions refresh -q\" daily from cron or launchd."));
    }
    let exec = match exec {
        Some(p) => std::path::absolute(p)?,
        None => std::env::current_exe()?,
    };
    let store = store().ok_or_else(|| CliError::new("No cookie store (HOME is not set)"))?;
    let (service, timer) = timer_units(&exec.display().to_string(), &store.path().display().to_string());
    let dir = unit_dir().ok_or_else(|| CliError::new("No home directory (HOME is not set)"))?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{UNIT}.service")), service)?;
    std::fs::write(dir.join(format!("{UNIT}.timer")), timer)?;
    if enable {
        let (ok, out) = systemctl(&["daemon-reload"]);
        let (ok, out) = if ok { systemctl(&["enable", "--now", &format!("{UNIT}.timer")]) } else { (ok, out) };
        if !ok {
            return Err(CliError::new(format!("Wrote the units to {}, but systemctl failed: {out}", dir.display()))
                .hint(format!(
                "Enable them yourself: systemctl --user daemon-reload && systemctl --user enable --now {UNIT}.timer"
            )));
        }
    }
    let data = json!({ "action": "install-timer", "dir": dir, "exec": exec, "enabled": enable });
    ctx.result(data, || {
        ctx.info(&ctx.paint("32", &format!("✓ Wrote {UNIT}.service and {UNIT}.timer to {}", dir.display())));
        if enable {
            ctx.info(&ctx.paint(
                "32",
                &format!("✓ Enabled: saved sessions are refreshed daily (logs: journalctl --user -u {UNIT})"),
            ));
        } else {
            ctx.info(&ctx.paint(
                "2",
                &format!("Enable with: systemctl --user daemon-reload && systemctl --user enable --now {UNIT}.timer"),
            ));
        }
    });
    Ok(())
}

fn uninstall_timer(ctx: &Context) -> Result<()> {
    let dir = unit_dir().ok_or_else(|| CliError::new("No home directory (HOME is not set)"))?;
    let files = [dir.join(format!("{UNIT}.timer")), dir.join(format!("{UNIT}.service"))];
    if !files.iter().any(|f| f.exists()) {
        return Err(CliError::new("The timer is not installed"));
    }
    systemctl(&["disable", "--now", &format!("{UNIT}.timer")]);
    for f in &files {
        let _ = std::fs::remove_file(f);
    }
    systemctl(&["daemon-reload"]);
    ctx.result(json!({ "action": "uninstall-timer", "dir": dir }), || ctx.info(&ctx.paint("32", "✓ Timer removed")));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_roundtrip() {
        for ms in [0, 951_786_061_000, 1_767_225_600_000] {
            assert_eq!(parse_iso(&crate::context::iso_time(ms)), Some(ms));
        }
        assert_eq!(parse_iso("2026-01-01T00:00:00.123Z"), Some(1_767_225_600_000));
    }

    #[test]
    fn units_quote_their_words() {
        let (service, _) = timer_units("/opt/my apps/hedgesync", "/home/x/100%/cookies.json");
        assert!(service.contains("ExecStart=\"/opt/my apps/hedgesync\" sessions refresh -q"), "{service}");
        assert!(service.contains("Environment=\"HEDGESYNC_COOKIE_FILE=/home/x/100%%/cookies.json\""), "{service}");
    }
}
