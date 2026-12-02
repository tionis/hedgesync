//! A note's metadata, settings and people: info, users, authors, meta,
//! permission, delete.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::time::{Duration, Instant};

use clap::Args;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::text::utf16_len;
use hedgesync_core::{Event, User};
use serde_json::{json, Map, Value};

use crate::context::{iso_time, note_arg, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};
use crate::frontmatter::{self, MetaValue};

pub const PERMISSIONS: [(&str, &str); 6] = [
    ("freely", "anyone can view and edit"),
    ("editable", "anyone can view, signed-in users can edit"),
    ("limited", "signed-in users can view and edit"),
    ("locked", "anyone can view, only the owner can edit"),
    ("protected", "signed-in users can view, only the owner can edit"),
    ("private", "only the owner can view and edit"),
];

fn meaning(permission: &str) -> &'static str {
    PERMISSIONS.iter().find(|(p, _)| *p == permission).map(|(_, m)| *m).unwrap_or("")
}

pub fn check_permission(value: &str) -> Result<String> {
    let value = value.to_lowercase();
    if PERMISSIONS.iter().any(|(p, _)| *p == value) {
        Ok(value)
    } else {
        let all: Vec<&str> = PERMISSIONS.iter().map(|(p, _)| *p).collect();
        Err(CliError::new(format!("Invalid permission '{value}'")).hint(format!("One of: {}", all.join(", "))))
    }
}

/// Wait (up to 2 s) for the server's list of who is in the note.
fn wait_for_users(live: &mut LiveSession) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while live.own_user().is_none() && Instant::now() < deadline {
        if let Some(Event::Stopped(e)) = live.next_event(Some(deadline))? {
            return Err(e.into());
        }
    }
    Ok(())
}

pub fn user_json(u: &User) -> Value {
    json!({ "id": u.id, "name": u.name, "userId": u.user_id, "signedIn": signed_in(u), "color": u.color })
}

fn signed_in(u: &User) -> bool {
    u.user_id.is_some() || u.login
}

pub fn describe(ctx: &Context, u: &User) -> String {
    let guest = if signed_in(u) { String::new() } else { ctx.paint_stdout("2", " (guest)") };
    format!("{}{guest}", u.name.as_deref().unwrap_or("Guest"))
}

/// Show a note's title, permission, owner, size and who is in it
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync info https://md.example.com/abc123
  hedgesync info https://md.example.com/abc123 --json")]
pub struct Info {
    /// The note's URL
    url: String,
}

impl Info {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let mut live = ctx.open(&note)?;
        wait_for_users(&mut live)?;
        // The view count, description and links come over HTTP; left out if that fails.
        let client = ctx.client(&note.server_url, false).ok();
        let details = client.as_ref().and_then(|c| c.info(&note.note_id).ok());
        let published =
            client.as_ref().and_then(|c| c.public_url(&note.note_id, hedgesync_core::api::PublicView::Published).ok());
        let info = live.note_info();
        let text = live.text();
        let lines = text.split('\n').count();
        let length = utf16_len(text);
        let others: Vec<Value> = live.others().map(user_json).collect();
        let data = json!({
            "url": note.url(),
            "title": info.title,
            "permission": info.permission,
            "owner": info.owner,
            "lastChangeUser": info.last_change_user,
            "updateTime": info.update_time.map(iso_time),
            "createTime": details.as_ref().and_then(|d| d.create_time.clone()),
            "revision": live.revision(),
            "length": length,
            "lines": lines,
            "canEdit": live.can_edit(),
            "online": others,
            "viewCount": details.as_ref().map(|d| d.view_count),
            "description": details.as_ref().and_then(|d| d.description.clone()),
            "published": published,
        });
        ctx.result(data, || {
            let b = |s: &str| ctx.paint_stdout("1", s);
            println!("{} {}", b("Title:"), if info.title.is_empty() { "(untitled)" } else { &info.title });
            let ro = if live.can_edit() { String::new() } else { ctx.paint_stdout("2", " (read-only for you)") };
            println!("{} {}{ro}", b("Permission:"), info.permission);
            println!("{} {}", b("Owner:"), info.owner.as_deref().unwrap_or("(none)"));
            if let Some(created) = details.as_ref().and_then(|d| d.create_time.as_deref()) {
                println!("{} {created}", b("Created:"));
            }
            if let Some(t) = info.update_time {
                println!("{} {}", b("Updated:"), iso_time(t));
            }
            println!("{} {length} characters, {lines} lines (revision {})", b("Size:"), live.revision());
            if let Some(d) = &details {
                println!("{} {}", b("Views:"), d.view_count);
                if let Some(desc) = &d.description {
                    println!("{} {desc}", b("Description:"));
                }
            }
            if let Some(url) = &published {
                println!("{} {url}", b("Published:"));
            }
            let others: Vec<&User> = live.others().collect();
            if others.is_empty() {
                println!("{} {}", b("Online:"), ctx.paint_stdout("2", "(nobody else)"));
            } else {
                println!("{} {}", b("Online:"), others.len());
                for u in others {
                    println!("  ● {}", describe(ctx, u));
                }
            }
        });
        Ok(())
    }
}

/// List who else is in a note (or --watch them come and go)
#[derive(Args)]
#[command(after_help = "Lists the other connections to the note (this command's own connection is
left out). Guests are anonymous visitors. The same account can appear more
than once, once per open tab.

EXAMPLES:
  hedgesync users https://md.example.com/abc123
  hedgesync users https://md.example.com/abc123 --watch --json")]
pub struct Users {
    /// The note's URL
    url: String,
    /// Keep running and report people joining and leaving (Ctrl+C to stop);
    /// with --json, one JSON object per line
    #[arg(short, long)]
    watch: bool,
}

impl Users {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let mut live = ctx.open(&note)?;
        wait_for_users(&mut live)?;
        let snapshot = |live: &LiveSession| -> BTreeMap<String, User> {
            live.others().map(|u| (u.id.clone(), u.clone())).collect()
        };
        let mut known = snapshot(&live);
        if !self.watch {
            let list: Vec<Value> = known.values().map(user_json).collect();
            ctx.result(json!({ "action": "users", "count": list.len(), "users": list }), || {
                if known.is_empty() {
                    println!("{}", ctx.paint_stdout("2", "Nobody else is in this note"));
                }
                for u in known.values() {
                    println!("  ● {}", describe(ctx, u));
                }
            });
            return Ok(());
        }
        let line = |kind: &str, u: &User| {
            if ctx.json {
                println!("{}", json!({ "type": kind, "time": iso_time(now_ms()), "user": user_json(u) }));
            } else {
                let what = match kind {
                    "join" => ctx.paint_stdout("32", "→ joined"),
                    _ => ctx.paint_stdout("31", "← left  "),
                };
                println!("{} {what} {}", ctx.paint_stdout("2", &clock_time(now_ms())), describe(ctx, u));
            }
        };
        if ctx.json {
            for u in known.values() {
                println!("{}", json!({ "type": "present", "time": iso_time(now_ms()), "user": user_json(u) }));
            }
        } else {
            if known.is_empty() {
                println!("{}", ctx.paint_stdout("2", "Nobody else is in the note yet"));
            } else {
                println!("{}", ctx.paint_stdout("1", &format!("In the note now ({}):", known.len())));
            }
            for u in known.values() {
                println!("  ● {}", describe(ctx, u));
            }
            ctx.info(&ctx.paint("2", "Watching for people joining and leaving (Ctrl+C to stop)..."));
        }
        loop {
            match live.next_event(None)? {
                Some(Event::Presence) => {
                    let now = snapshot(&live);
                    for (id, u) in &now {
                        if !known.contains_key(id) {
                            line("join", u);
                        }
                    }
                    for (id, u) in &known {
                        if !now.contains_key(id) {
                            line("leave", u);
                        }
                    }
                    known = now;
                }
                Some(Event::Deleted) => {
                    ctx.info("The note was deleted");
                    return Ok(());
                }
                Some(Event::Stopped(e)) => return Err(e.into()),
                _ => {}
            }
        }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// HH:MM:SS (UTC) of a time in milliseconds.
/// The time of day in the local time zone (HH:MM:SS).
pub fn clock_time(ms: i64) -> String {
    local_time(ms, "%H:%M:%S")
}

/// A time in the local time zone, formatted with strftime directives.
pub fn local_time(ms: i64, format: &str) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(t) => t.to_zoned(jiff::tz::TimeZone::system()).strftime(format).to_string(),
        Err(_) => iso_time(ms),
    }
}

/// List a note's authors and how much each wrote
#[derive(Args)]
#[command(after_help = "Counts come from the authorship HedgeDoc sends when the note is opened.

EXAMPLES:
  hedgesync authors https://md.example.com/abc123
  hedgesync authors https://md.example.com/abc123 -v")]
pub struct Authors {
    /// The note's URL
    url: String,
    /// Also show first and last edits and user IDs
    #[arg(short, long)]
    verbose: bool,
}

struct AuthorStat {
    id: Option<String>,
    name: String,
    color: Option<String>,
    photo: Option<String>,
    chars: usize,
    spans: usize,
    first: Option<i64>,
    last: Option<i64>,
}

impl Authors {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let live = ctx.open(&note)?;
        let info = live.note_info();
        let total = utf16_len(live.text());
        let mut stats: Vec<AuthorStat> = Vec::new();
        for span in &info.authorship {
            let i = match stats.iter().position(|s| s.id == span.user_id) {
                Some(i) => i,
                None => {
                    let author = span.user_id.as_ref().and_then(|id| info.authors.iter().find(|a| &a.user_id == id));
                    stats.push(AuthorStat {
                        id: span.user_id.clone(),
                        name: author.map(|a| a.name.clone()).unwrap_or_else(|| "Anonymous".into()),
                        color: author.and_then(|a| a.color.clone()),
                        photo: author.and_then(|a| a.photo.clone()),
                        chars: 0,
                        spans: 0,
                        first: None,
                        last: None,
                    });
                    stats.len() - 1
                }
            };
            let s = &mut stats[i];
            s.chars += span.end.saturating_sub(span.start);
            s.spans += 1;
            s.first = match (s.first, span.created) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            s.last = match (s.last, span.updated) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        }
        stats.sort_by_key(|s| std::cmp::Reverse(s.chars));
        let pct = |n: usize| if total == 0 { 0.0 } else { n as f64 * 100.0 / total as f64 };
        let list: Vec<Value> = stats
            .iter()
            .map(|s| {
                json!({
                    "id": s.id, "name": s.name, "color": s.color, "photo": s.photo,
                    "characters": s.chars, "spans": s.spans,
                    "percentage": (pct(s.chars) * 10.0).round() / 10.0,
                    "firstEdit": s.first.map(iso_time), "lastEdit": s.last.map(iso_time),
                })
            })
            .collect();
        ctx.result(json!({ "action": "authors", "totalCharacters": total, "authors": list }), || {
            println!("{}", ctx.paint_stdout("1", &format!("Authors ({}):", stats.len())));
            for s in &stats {
                let p = pct(s.chars);
                println!();
                println!("  {}", ctx.paint_stdout("36", &s.name));
                let bar = "█".repeat((p / 5.0).round() as usize);
                println!("    {} {p:.1}% ({} characters, {} regions)", ctx.paint_stdout("2", &bar), s.chars, s.spans);
                if self.verbose {
                    if let Some(t) = s.first {
                        println!("    First edit: {}", iso_time(t));
                    }
                    if let Some(t) = s.last {
                        println!("    Last edit: {}", iso_time(t));
                    }
                    if let Some(id) = &s.id {
                        println!("    User ID: {id}");
                    }
                }
            }
        });
        Ok(())
    }
}

/// Show or change note settings (front matter: title, tags, type, ...)
#[derive(Args)]
#[command(after_help = "USAGE:
  hedgesync meta <url>                    Show all settings
  hedgesync meta <url> <key>              Print one setting
  hedgesync meta <url> <key> <value>...   Set it (several values make a list)
  hedgesync meta <url> --unset <key>      Remove it
  hedgesync meta <url> --add-tag <tag> --remove-tag <tag>

HedgeDoc 1 keeps per-note settings in the YAML front matter at the top of
the note (between --- lines). Changes are sent as a minimal edit, so
collaborators' cursors and other lines are untouched. The permission is a
server setting instead: see hedgesync permission.

COMMON KEYS:
  title          Title (instead of the first heading)
  description    Description for the published page and link previews
  tags           Tags (shown in history; hedgesync list -t filters on them)
  type           slide to make the published page a slide deck
  slideOptions   reveal.js options (nested; edit in the note itself)
  lang, dir      Language (e.g. en-us) and text direction (ltr, rtl)
  breaks         false to disable line breaks on single newlines
  robots         e.g. noindex, nofollow for the published page
  GA, disqus     Google Analytics id, Disqus shortname

EXAMPLES:
  hedgesync meta https://md.example.com/abc tags work planning
  hedgesync meta https://md.example.com/abc --add-tag done --remove-tag todo
  hedgesync meta https://md.example.com/abc type slide")]
pub struct Meta {
    /// The note's URL
    url: String,
    /// The setting to print or change
    key: Option<String>,
    /// Its new value (several make a list; tags are always a list)
    values: Vec<String>,
    /// Remove a setting (repeatable)
    #[arg(long, value_name = "KEY")]
    unset: Vec<String>,
    /// Add a tag (repeatable)
    #[arg(long, value_name = "TAG")]
    add_tag: Vec<String>,
    /// Remove a tag (repeatable)
    #[arg(long, value_name = "TAG")]
    remove_tag: Vec<String>,
}

fn settings_json(doc: &str) -> Value {
    Value::Object(frontmatter::read(doc).into_iter().map(|e| (e.key, e.value.to_json())).collect())
}

impl Meta {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let tag_edits = !self.add_tag.is_empty() || !self.remove_tag.is_empty();
        let editing = !self.values.is_empty() || !self.unset.is_empty() || tag_edits;
        if !editing {
            let live = ctx.open(&note)?;
            let doc = live.text();
            if let Some(key) = &self.key {
                let entry = frontmatter::get(doc, key).ok_or_else(|| {
                    let keys: Vec<String> = frontmatter::read(doc).into_iter().map(|e| e.key).collect();
                    let hint = if keys.is_empty() {
                        "The note has no front matter settings.".to_owned()
                    } else {
                        format!("Its settings: {}", keys.join(", "))
                    };
                    CliError::new(format!("No setting '{key}' in this note")).hint(hint)
                })?;
                let data =
                    json!({ "action": "get-meta", "key": key, "value": entry.value.to_json(), "nested": entry.nested });
                ctx.result(data, || match &entry.value {
                    MetaValue::List(l) => l.iter().for_each(|v| println!("{v}")),
                    MetaValue::Text(t) => println!("{t}"),
                });
                return Ok(());
            }
            let entries = frontmatter::read(doc);
            ctx.result(json!({ "action": "meta", "settings": settings_json(doc) }), || {
                if entries.is_empty() {
                    println!("{}", ctx.paint_stdout("2", "(no front matter settings)"));
                }
                let width = entries.iter().map(|e| e.key.len()).max().unwrap_or(0) + 1;
                for e in &entries {
                    let key = ctx.paint_stdout("36", &format!("{:width$}", format!("{}:", e.key)));
                    if e.nested {
                        println!("{key}");
                        println!("{}", ctx.paint_stdout("2", &e.value.display()));
                    } else {
                        println!("{key} {}", e.value.display());
                    }
                }
            });
            return Ok(());
        }
        if self.key.is_some() && self.values.is_empty() && self.unset.is_empty() && !tag_edits {
            return Err(CliError::new("Missing value").hint("Usage: hedgesync meta <url> <key> <value>..."));
        }
        if let Some(key) = &self.key {
            if self.values.is_empty() {
                return Err(CliError::new(format!("Missing value for '{key}'"))
                    .hint("To change tags or remove settings, leave out the key: hedgesync meta <url> --unset <key>"));
            }
        }
        let mut live = ctx.open_for_edit(&note)?;
        let mut doc = live.text().to_owned();
        let mut changes = Map::new();
        let set = |doc: &mut String, key: &str, value: Option<MetaValue>| -> Result<Value> {
            *doc = frontmatter::set(doc, key, value.as_ref()).map_err(CliError::new)?;
            Ok(value.map(|v| v.to_json()).unwrap_or(Value::Null))
        };
        if let Some(key) = &self.key {
            let value = if key == "tags" {
                // Tags are always a list; "a, b" splits as HedgeDoc does.
                MetaValue::List(
                    self.values
                        .iter()
                        .flat_map(|v| v.split(','))
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                        .collect(),
                )
            } else if self.values.len() > 1 {
                MetaValue::List(self.values.clone())
            } else {
                MetaValue::Text(self.values[0].clone())
            };
            changes.insert(key.clone(), set(&mut doc, key, Some(value))?);
        }
        for key in &self.unset {
            changes.insert(key.clone(), set(&mut doc, key, None)?);
        }
        if tag_edits {
            let mut tags = frontmatter::tags(&doc);
            for t in &self.add_tag {
                if !tags.contains(t) {
                    tags.push(t.clone());
                }
            }
            tags.retain(|t| !self.remove_tag.contains(t));
            let value = if tags.is_empty() { None } else { Some(MetaValue::List(tags)) };
            changes.insert("tags".into(), set(&mut doc, "tags", value)?);
        }
        let changed = live.text() != doc;
        live.set_text(&doc)?;
        live.flush(ACK_TIMEOUT)?;
        let data =
            json!({ "action": "set-meta", "changed": changed, "changes": changes, "settings": settings_json(&doc) });
        ctx.result(data, || {
            if !changed {
                ctx.info("Nothing to change");
                return;
            }
            for (k, v) in &changes {
                let line = match v {
                    Value::Null => format!("✓ Removed {k}"),
                    Value::Array(a) => {
                        format!("✓ {k}: {}", a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                    }
                    v => format!("✓ {k}: {}", v.as_str().unwrap_or_default()),
                };
                ctx.info(&ctx.paint("32", &line));
            }
        });
        Ok(())
    }
}

/// Show or change who can view and edit a note
#[derive(Args)]
#[command(after_help = "VALUES:
  freely     anyone can view and edit
  editable   anyone can view, signed-in users can edit
  limited    signed-in users can view and edit
  locked     anyone can view, only the owner can edit
  protected  signed-in users can view, only the owner can edit
  private    only the owner can view and edit

Only the note's owner can change the permission, and notes created
anonymously have no owner. The server may refuse freely if it does not
allow anonymous editing.

EXAMPLES:
  hedgesync permission https://md.example.com/abc123
  hedgesync permission https://md.example.com/abc123 locked")]
pub struct Permission {
    /// The note's URL
    url: String,
    /// The new permission (owner only); leave out to show the current one
    value: Option<String>,
}

impl Permission {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let value = self.value.as_deref().map(check_permission).transpose()?;
        if value.is_some() {
            ctx.require_cookie(&note.server_url)?;
        }
        let mut live = ctx.open(&note)?;
        let before = live.note_info().permission.clone();
        if let Some(value) = &value {
            if let Err(e) = live.set_permission(value, ACK_TIMEOUT) {
                let mut e = CliError::from(e);
                if live.note_info().owner.is_none() {
                    e.hint =
                        Some("This note has no owner (it was created anonymously), so nobody can change it.".into());
                } else {
                    e.hint = Some("Only the note's owner can change the permission: check that you are logged in as the owner (hedgesync me <server>).".into());
                }
                return Err(e);
            }
        }
        let info = live.note_info();
        let changed = value.is_some() && before != info.permission;
        let action = if value.is_some() { "set-permission" } else { "get-permission" };
        let data = json!({
            "action": action, "url": note.url(), "before": before, "permission": info.permission,
            "owner": info.owner, "changed": changed,
        });
        ctx.result(data, || {
            if value.is_some() {
                let msg = if changed {
                    format!("✓ Permission changed from {before} to {}", info.permission)
                } else {
                    format!("✓ Permission already {}", info.permission)
                };
                ctx.info(&ctx.paint("32", &msg));
            } else {
                println!(
                    "{}  {}",
                    ctx.paint_stdout("36", &info.permission),
                    ctx.paint_stdout("2", meaning(&info.permission))
                );
                if info.owner.is_none() {
                    println!("{}", ctx.paint_stdout("2", "This note has no owner (created anonymously)."));
                }
            }
        });
        Ok(())
    }
}

/// Delete a note permanently (owner only)
#[derive(Args)]
#[command(after_help = "Asks you to type the note's ID to confirm, unless --yes is given (required
when not on a terminal). The note is also removed from your history unless
--keep-history is given. This cannot be undone.")]
pub struct Delete {
    /// The note's URL
    url: String,
    /// Do not ask for confirmation
    #[arg(short, long)]
    yes: bool,
    /// Leave the note in your history
    #[arg(long)]
    keep_history: bool,
}

impl Delete {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        ctx.require_cookie(&note.server_url)?;
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        if !self.yes && !interactive {
            return Err(CliError::new("Refusing to delete without confirmation")
                .hint("Pass --yes when not running on a terminal."));
        }
        let mut live = ctx.open(&note)?;
        let title = match live.note_info().title.as_str() {
            "" => "(untitled)".to_owned(),
            t => t.to_owned(),
        };
        if !self.yes {
            eprint!(
                "Delete \"{title}\" ({} characters) at {}?\nType the note ID ({}) to confirm: ",
                utf16_len(live.text()),
                note.url(),
                note.note_id
            );
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().lock().read_line(&mut answer)?;
            if answer.trim() != note.note_id {
                return Err(CliError::new("Not confirmed; nothing was deleted"));
            }
        }
        live.delete(ACK_TIMEOUT).map_err(|e| {
            CliError::from(e).hint("Only the note's owner can delete it: check the account with hedgesync me <server>.")
        })?;
        drop(live);
        let mut removed = false;
        if !self.keep_history {
            let client = ctx.client(&note.server_url, true)?;
            let token =
                client.run(client.api().server_config()).ok().and_then(|c| c["userToken"].as_str().map(str::to_owned));
            if let Some(token) = token {
                removed = client.run(client.api().delete_history_entry(&note.note_id, &token)).is_ok();
            }
        }
        let data = json!({ "action": "delete", "url": note.url(), "noteId": note.note_id, "title": title, "removedFromHistory": removed });
        ctx.result(data, || ctx.info(&ctx.paint("32", &format!("✓ Deleted \"{title}\""))));
        Ok(())
    }
}
