//! Commands on a live session: watch, exec.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use clap::Args;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::operation::Op;
use hedgesync_core::presence::User;
use hedgesync_core::{Event, TextOperation};
use serde_json::{json, Value};

use crate::commands::settings::{clock_time, describe, now_ms, user_json};
use crate::context::{iso_time, note_arg, Context};
use crate::error::{CliError, Result};

/// Follow a note: print its text when it changes, or every event
#[derive(Args)]
#[command(after_help = "By default prints the whole text, and again whenever someone changes it (once
typing pauses for a moment). With --events, one line per event instead: changes (who,
what was inserted and deleted where), people joining and leaving, permission
changes, disconnects. With --json, one JSON object per line in either mode.

Runs until Ctrl+C, or until the note is deleted.

MATCHES (--match): one line per line of the note (or paragraph, with
--paragraphs) that matches the regular expression and is new: added, or
changed, since the last time typing paused (--settle, here 2 seconds by
default). What was in the note at start counts as seen (--existing prints it
too), and an unchanged match is never printed twice. For programs and agents
reading a line stream, e.g. Claude Code's Monitor tool:

  ready note=https://md.example.com/abc123
  match note=https://md.example.com/abc123 line=12 from=\"Alice\" text=\"- [x] Book the room\"

Text from the note and user names are a quoted JSON string, last on the line
(with --context, a \"context\" field after it): note text cannot end the line or
forge a field. `from` is who last wrote there (\"unknown\" when HedgeDoc did not
say); --allow keeps only matches by these users. To answer requests written
into a note, use `hedgesync requests`, which also claims them.

EXAMPLES:
  hedgesync watch https://md.example.com/abc123
  hedgesync watch https://md.example.com/abc123 --events
  hedgesync watch https://md.example.com/abc123 --events --json | jq .
  hedgesync watch https://md.example.com/abc123 --match '^\\s*[-*] \\[x\\]'       # ticked boxes
  hedgesync watch https://md.example.com/abc123 --match '^#{1,3} '                # new headings
  hedgesync watch https://md.example.com/abc123 --match 'TODO|FIXME' --context 2 --allow alice
  hedgesync watch https://md.example.com/abc123 --match '\\?\\s*$' --paragraphs  # questions")]
pub struct Watch {
    /// The note's URL
    url: String,
    /// One line per event instead of the text
    #[arg(short, long, conflicts_with = "match")]
    events: bool,
    /// Wait this long after the last change before printing (default 300;
    /// 2000 with --match)
    #[arg(long, value_name = "MS")]
    settle: Option<u64>,
    /// Print one line per new line of the note matching this regular
    /// expression (instead of the text)
    #[arg(long, value_name = "REGEX")]
    r#match: Option<String>,
    /// With --match: match paragraphs instead of lines
    #[arg(long, requires = "match")]
    paragraphs: bool,
    /// With --match: also give this many lines around the match
    #[arg(long, value_name = "N", requires = "match")]
    context: Option<usize>,
    /// With --match: only matches last written by this user (repeatable;
    /// HedgeDoc display names)
    #[arg(long, value_name = "USER", requires = "match")]
    allow: Vec<String>,
    /// With --match: also print the matches already in the note at start
    #[arg(long, requires = "match")]
    existing: bool,
    /// With --match: cut text longer than this many characters
    #[arg(long, value_name = "N", default_value_t = 2000, requires = "match")]
    max_chars: usize,
}

/// A line or paragraph of the note, by byte offsets, with its line number.
struct Unit {
    text: String,
    start: usize,
    end: usize,
    line: usize,
}

fn units(doc: &str, paragraphs: bool) -> Vec<Unit> {
    if paragraphs {
        return crate::note_assistant::blocks(doc)
            .into_iter()
            .map(|b| Unit { line: doc[..b.start].matches('\n').count() + 1, text: b.text, start: b.start, end: b.end })
            .collect();
    }
    let mut out = Vec::new();
    let mut at = 0;
    for (i, l) in doc.split('\n').enumerate() {
        out.push(Unit { text: l.to_owned(), start: at, end: at + l.len(), line: i + 1 });
        at += l.len() + 1;
    }
    out
}

/// Lines `n` around the line of `u` (its paragraph's first line).
fn around(doc: &str, u: &Unit, n: usize) -> String {
    let lines: Vec<&str> = doc.split('\n').collect();
    let first = u.line - 1;
    let last = first + u.text.matches('\n').count();
    lines[first.saturating_sub(n)..(last + n + 1).min(lines.len())].join("\n")
}

impl Watch {
    /// --match: a line per new match.
    fn run_matches(&self, ctx: &Context, pattern: &str) -> Result<()> {
        use crate::event_line::{cut, line, Field};
        use crate::note_assistant::Authorship;
        use std::collections::HashMap;

        let regex = regex::Regex::new(pattern).map_err(|e| CliError::new(format!("Invalid --match: {e}")))?;
        let note = note_arg(&self.url)?;
        let url = note.url();
        let allow: Vec<String> = self.allow.iter().map(|a| a.to_lowercase()).collect();
        let settle = Duration::from_millis(self.settle.unwrap_or(2000));
        let emit = |kind: &str, plain: Vec<(&str, String)>, quoted: Vec<(&str, &str)>| {
            if ctx.json {
                let mut m = serde_json::Map::new();
                m.insert("event".into(), json!(kind));
                for (k, v) in &plain {
                    m.insert((*k).into(), v.parse::<u64>().map(Value::from).unwrap_or_else(|_| json!(v)));
                }
                for (k, v) in &quoted {
                    m.insert((*k).into(), json!(v));
                }
                println!("{}", crate::event_line::json(&Value::Object(m)));
            } else {
                let mut fields: Vec<Field> = plain.into_iter().map(|(k, v)| Field::Plain(k, v)).collect();
                fields.extend(quoted.into_iter().map(|(k, v)| Field::Quoted(k, v)));
                println!("{}", line(kind, &fields));
            }
        };
        let mut live = ctx.open(&note)?;
        let mut authors = Authorship::from_info(live.note_info());
        let matching = |doc: &str| -> Vec<Unit> {
            units(doc, self.paragraphs)
                .into_iter()
                .filter(|u| !u.text.trim().is_empty() && regex.is_match(&u.text))
                .collect()
        };
        let mut seen: HashMap<String, usize> = HashMap::new();
        if !self.existing {
            for u in matching(live.text()) {
                *seen.entry(u.text).or_default() += 1;
            }
        }
        emit("ready", vec![("note", url.clone())], vec![]);
        let mut due: Option<Instant> = self.existing.then(Instant::now);
        loop {
            let event = match live.next_event(due) {
                Ok(e) => e,
                Err(e) => {
                    let reason = if e.kind() == hedgesync_core::ErrorKind::NotFound {
                        "the note was deleted".to_owned()
                    } else {
                        format!("the connection failed: {e}")
                    };
                    emit("stopped", vec![("note", url.clone())], vec![("reason", &reason)]);
                    return Err(CliError::new(format!("Stopped watching {url}: {reason}")));
                }
            };
            let Some(event) = event else {
                due = None;
                let doc = live.text().to_owned();
                let mut left = std::mem::take(&mut seen);
                for u in matching(&doc) {
                    *seen.entry(u.text.clone()).or_default() += 1;
                    match left.get_mut(&u.text) {
                        Some(n) if *n > 0 => {
                            *n -= 1;
                            continue;
                        }
                        _ => {}
                    }
                    let from = authors.author_in(&doc, u.start, u.end.max(u.start + 1).min(doc.len()));
                    if !allow.is_empty() && !from.as_ref().is_some_and(|f| allow.contains(&f.to_lowercase())) {
                        continue;
                    }
                    let (text, truncated) = cut(&u.text, self.max_chars.max(1));
                    let from = from.unwrap_or_else(|| "unknown".into());
                    let mut plain = vec![("note", url.clone()), ("line", u.line.to_string())];
                    if truncated {
                        plain.push(("truncated", "true".into()));
                    }
                    let context = self.context.map(|n| around(&doc, &u, n));
                    let mut quoted = vec![("from", from.as_str()), ("text", text.as_str())];
                    if let Some(c) = &context {
                        quoted.push(("context", c));
                    }
                    emit("match", plain, quoted);
                }
                continue;
            };
            match event {
                Event::Remote { client_id, operation } => {
                    let user = client_id.as_ref().and_then(|id| live.users().find(|u| &u.id == id));
                    authors.record(user.map(crate::note_assistant::Writer::of), &operation);
                    due = Some(Instant::now() + settle);
                }
                Event::Resynced(_) => {
                    authors = Authorship::from_info(live.note_info());
                    due = Some(Instant::now() + settle);
                }
                Event::Deleted => {
                    emit("stopped", vec![("note", url.clone())], vec![("reason", "the note was deleted")]);
                    return Err(CliError::new(format!("Stopped watching {url}: the note was deleted")));
                }
                Event::Stopped(e) => {
                    let reason = format!("the connection failed: {e}");
                    emit("stopped", vec![("note", url.clone())], vec![("reason", &reason)]);
                    return Err(CliError::from(e));
                }
                _ => {}
            }
        }
    }
}

/// Where an operation inserts and deletes, in UTF-16 positions of the text
/// before it.
pub fn edits(op: &TextOperation) -> (Vec<Value>, Vec<Value>) {
    let (mut inserts, mut deletes) = (Vec::new(), Vec::new());
    let mut pos = 0;
    for o in op.ops() {
        match o {
            Op::Retain(n) => pos += n,
            Op::Insert(s) => inserts.push(json!({ "position": pos, "text": s })),
            Op::Delete(n) => {
                deletes.push(json!({ "position": pos, "length": n }));
                pos += n;
            }
        }
    }
    (inserts, deletes)
}

fn others(live: &LiveSession) -> BTreeMap<String, User> {
    live.others().map(|u| (u.id.clone(), u.clone())).collect()
}

impl Watch {
    pub fn run(self, ctx: &Context) -> Result<()> {
        if let Some(pattern) = &self.r#match {
            return self.run_matches(ctx, pattern);
        }
        let note = note_arg(&self.url)?;
        let mut live = ctx.open(&note)?;
        if !ctx.json {
            let what = if self.events { "events" } else { "changes" };
            ctx.info(&ctx.paint("36", &format!("Watching {} for {what}... (Ctrl+C to stop)", note.url())));
        }
        let emit = |kind: &str, data: Value, human: String| {
            if ctx.json {
                let mut line = json!({ "event": kind, "time": iso_time(now_ms()) });
                if let Value::Object(m) = data {
                    line.as_object_mut().unwrap().extend(m);
                }
                println!("{line}");
            } else {
                println!("{} {} {human}", ctx.paint_stdout("2", &clock_time(now_ms())), ctx.paint_stdout("36", kind));
            }
        };
        let mut known = others(&live);
        let mut printed = live.text().to_owned();
        if self.events {
            emit("ready", json!({ "revision": live.revision(), "length": printed.len() }), String::new());
        } else if ctx.json {
            emit("text", json!({ "by": [], "content": printed }), String::new());
        } else {
            println!("{}", ctx.paint_stdout("2", &format!("--- {} ---", clock_time(now_ms()))));
            println!("{printed}");
        }
        let mut changed_at: Option<Instant> = None;
        let mut authors: Vec<String> = Vec::new();
        let settle = Duration::from_millis(self.settle.unwrap_or(300));
        loop {
            let deadline = changed_at.map(|t| t + settle);
            let event = match live.next_event(deadline) {
                Ok(e) => e,
                Err(e) if e.kind() == hedgesync_core::ErrorKind::NotFound => {
                    ctx.info(&ctx.paint("33", "The note was deleted"));
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            let Some(event) = event else {
                // Typing paused: print the text.
                changed_at = None;
                if live.text() != printed {
                    printed = live.text().to_owned();
                    let by = std::mem::take(&mut authors);
                    if ctx.json {
                        emit("text", json!({ "by": by, "content": printed }), String::new());
                    } else {
                        let by = if by.is_empty() { String::new() } else { format!(" by {}", by.join(", ")) };
                        println!("{}", ctx.paint_stdout("2", &format!("--- {}{by} ---", clock_time(now_ms()))));
                        println!("{printed}");
                    }
                }
                continue;
            };
            match event {
                Event::Remote { client_id, operation } => {
                    let user = client_id.as_ref().and_then(|id| live.users().find(|u| &u.id == id));
                    let name = user.and_then(|u| u.name.clone()).unwrap_or_else(|| "someone".into());
                    if self.events {
                        let (inserts, deletes) = edits(&operation);
                        let human = inserts
                            .iter()
                            .map(|i| format!("+{}@{}", serde_json::to_string(&i["text"]).unwrap(), i["position"]))
                            .chain(deletes.iter().map(|d| format!("-{}@{}", d["length"], d["position"])))
                            .collect::<Vec<_>>()
                            .join(" ");
                        emit(
                            "change",
                            json!({ "clientId": client_id, "user": user.map(user_json), "inserts": inserts, "deletes": deletes, "length": live.text().len() }),
                            format!("{name}: {human}"),
                        );
                    } else {
                        if !authors.contains(&name) {
                            authors.push(name);
                        }
                        changed_at = Some(Instant::now());
                    }
                }
                Event::Resynced(_) => {
                    if self.events {
                        emit("reconnected", json!({ "revision": live.revision() }), String::new());
                    } else {
                        changed_at = Some(Instant::now());
                    }
                }
                Event::Presence => {
                    let now = others(&live);
                    for (id, u) in &now {
                        if !known.contains_key(id) {
                            emit("join", json!({ "user": user_json(u) }), describe(ctx, u));
                        }
                    }
                    for (id, u) in &known {
                        if !now.contains_key(id) {
                            emit("leave", json!({ "user": user_json(u) }), describe(ctx, u));
                        }
                    }
                    if self.events {
                        for (id, u) in &now {
                            let before = known.get(id).and_then(|k| k.cursor);
                            if let (Some(c), true) = (u.cursor, before != u.cursor) {
                                emit(
                                    "cursor",
                                    json!({ "user": user_json(u), "line": c.line, "ch": c.ch }),
                                    format!("{} at {}:{}", describe(ctx, u), c.line + 1, c.ch + 1),
                                );
                            }
                        }
                    }
                    known = now;
                }
                Event::NoteInfo(info) => {
                    if self.events {
                        emit(
                            "info",
                            json!({ "permission": info.permission, "title": info.title }),
                            format!("permission {}", info.permission),
                        );
                    }
                }
                Event::Disconnected { error, .. } => {
                    if self.events || !ctx.quiet {
                        emit("disconnected", json!({ "reason": error.to_string() }), error.to_string());
                    }
                }
                Event::Deleted => {
                    emit("deleted", json!({}), String::new());
                    return Ok(());
                }
                Event::Stopped(e) => return Err(CliError::from(e)),
                Event::Ready { .. } | Event::Synchronized => {}
            }
        }
    }
}

/// Pipe a note's text through a command; its output becomes the note
#[derive(Args)]
#[command(after_help = "The command gets the note's text on stdin; what it prints becomes the note's
text. The change is merged three-way, so edits others make while the command
runs are kept. Nothing is written when the command fails (or prints nothing,
unless --allow-empty). One argument is run by the shell; more are run as a
program with arguments. The command sees HEDGESYNC_NOTE_URL.

EXAMPLES:
  hedgesync exec https://md.example.com/abc -- sort -u
  hedgesync exec https://md.example.com/abc 'sed s/colour/color/g' --dry-run
  hedgesync exec https://md.example.com/abc -- pandoc -f markdown -t gfm")]
pub struct Exec {
    /// The note's URL
    url: String,
    /// The command (one argument: a shell command line)
    #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
    /// Show the change as a diff instead of making it
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Kill the command after this many seconds
    #[arg(long, value_name = "SECONDS", default_value_t = 300)]
    timeout: u64,
    /// Accept empty output (which empties the note)
    #[arg(long)]
    allow_empty: bool,
}

impl Exec {
    pub fn run(self, ctx: &Context) -> Result<()> {
        use crate::line_diff::{diff_lines, hunks, prefix, stat, Kind};
        let note = note_arg(&self.url)?;
        let mut live = if self.dry_run { ctx.open(&note)? } else { ctx.open_for_edit(&note)? };
        let base = live.text().to_owned();
        let mut cmd = match self.command.as_slice() {
            [line] => crate::shell::command(line),
            [program, args @ ..] => {
                let mut c = std::process::Command::new(program);
                c.args(args);
                c
            }
            [] => unreachable!("clap requires a command"),
        };
        cmd.env("HEDGESYNC_NOTE_URL", note.url());
        let out = crate::shell::run(cmd, base.as_bytes(), Duration::from_secs(self.timeout))
            .map_err(|e| CliError::new(format!("The command {e}; the note is unchanged")))?;
        let new = String::from_utf8(out)
            .map_err(|_| CliError::new("The command printed something that is not UTF-8; the note is unchanged"))?;
        if new.is_empty() && !base.is_empty() && !self.allow_empty {
            return Err(CliError::new("The command printed nothing; the note is unchanged")
                .hint("Pass --allow-empty to empty the note."));
        }
        let d = diff_lines(&base, &new);
        let (added, removed) = stat(&d);
        if self.dry_run {
            let hs = hunks(&d, 3);
            let data = json!({ "action": "exec", "dryRun": true, "added": added, "removed": removed,
                "hunks": hs.iter().map(|h| h.to_json()).collect::<Vec<_>>() });
            ctx.result(data, || {
                if hs.is_empty() {
                    ctx.info("No change");
                }
                for h in &hs {
                    println!("{}", ctx.paint_stdout("36", &h.header()));
                    for l in &h.lines {
                        let line = format!("{}{}", prefix(l.kind), l.text);
                        match l.kind {
                            Kind::Added => println!("{}", ctx.paint_stdout("32", &line)),
                            Kind::Removed => println!("{}", ctx.paint_stdout("31", &line)),
                            Kind::Same => println!("{line}"),
                        }
                    }
                }
            });
            return Ok(());
        }
        let merged = live.merge(&base, &new)?;
        live.flush(crate::context::ACK_TIMEOUT)?;
        let data =
            json!({ "action": "exec", "added": added, "removed": removed, "mergedOthers": merged.merged_others });
        ctx.result(data, || {
            if added + removed == 0 {
                ctx.info("No change");
            } else {
                let others = if merged.merged_others { ", merged with edits made meanwhile" } else { "" };
                ctx.info(&ctx.paint("32", &format!("✓ Note updated: +{added} -{removed} lines{others}")));
            }
        });
        Ok(())
    }
}
