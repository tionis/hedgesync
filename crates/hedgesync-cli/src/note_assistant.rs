//! The note assistant: answers `@name ...` requests written into a note.
//!
//! Someone writes a paragraph mentioning `@claude` (or whatever the name
//! is); once typing pauses, the assistant claims the request by inserting a
//! reply quote below it, asks the agent, and streams the answer into that
//! quote, with its cursor following along:
//!
//! ```text
//! @claude what changed in the plan since Monday?
//!
//! > **claude:** The deadline moved to Friday, and ...
//! ```
//!
//! A request counts as answered when the next paragraph is such a quote, so
//! the note itself is the state: restarting the assistant, or deleting a
//! reply to have it asked again, just works.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use hedgesync_core::presence::Cursor;
use hedgesync_core::session::{AuthorshipSpan, NoteInfo};
use hedgesync_core::text::utf16_len;
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{Event, TextOperation};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::agents::{system_prompt, user_prompt, Agent, AgentRequest};

/// A paragraph of a note (code fences kept whole), by byte offsets.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

fn fence_start(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = t.len() - t.trim_start_matches(c).len();
    (run >= 3).then(|| &t[..run])
}

/// The paragraphs of a note, code fences kept whole.
pub fn blocks(doc: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut fence: Option<String> = None;
    let mut start: Option<usize> = None;
    let mut at = 0;
    let lines: Vec<&str> = doc.split('\n').collect();
    for (i, line) in lines.iter().enumerate() {
        let line_end = at + line.len();
        let f = fence_start(line);
        if let Some(f) = f {
            fence = match fence {
                Some(open) => {
                    let t = line.trim();
                    let closes = t.starts_with(open.as_str()) && t.chars().all(|c| c == '`' || c == '~');
                    if closes {
                        None
                    } else {
                        Some(open)
                    }
                }
                None => Some(f.to_owned()),
            };
        }
        let blank = fence.is_none() && f.is_none() && line.trim().is_empty();
        if !blank && start.is_none() {
            start = Some(at);
        }
        if let (true, Some(s)) = (blank || i == lines.len() - 1, start) {
            let end = if blank { at.saturating_sub(1) } else { line_end }.max(s);
            out.push(Block { text: doc[s..end].to_owned(), start: s, end });
            start = None;
        }
        at = line_end + 1;
    }
    out
}

/// A request in the note.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub answered: bool,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `text` mentions `@name` (not inside a word or another mention,
/// nor as inline code: `` `@name` `` names it without asking).
fn mentions(text: &str, name: &str) -> bool {
    let lower = text.to_lowercase();
    let needle = format!("@{}", name.to_lowercase());
    lower.match_indices(&needle).any(|(i, m)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + m.len()..].chars().next();
        before.is_none_or(|c| !is_word(c) && c != '@' && c != '`') && after.is_none_or(|c| !is_word(c) && c != '-')
    })
}

fn is_reply(text: &str, name: &str) -> bool {
    let Some(rest) = text.strip_prefix('>') else { return false };
    let Some(rest) = rest.trim_start().strip_prefix("**") else { return false };
    rest.find(":**").is_some_and(|end| label_is(&rest[..end], name))
}

/// A reply quote's label: the name, and with `via` who answers from where
/// (`claude (main session)`).
pub fn label(name: &str, via: Option<&str>) -> String {
    match via {
        Some(v) => format!("{name} ({v})"),
        None => name.to_owned(),
    }
}

/// Whether a reply quote's label is `name`'s, with or without a `via`.
pub fn label_is(label: &str, name: &str) -> bool {
    let base = match label.strip_suffix(')').and_then(|l| l.split_once(" (")) {
        Some((base, _)) => base,
        None => label,
    };
    base.eq_ignore_ascii_case(name)
}

/// Whether `via` can go in a label: one short line, no Markdown that ends
/// the label.
pub fn valid_via(via: &str) -> bool {
    !via.trim().is_empty()
        && via.chars().count() <= 40
        && !via.chars().any(|c| c.is_control() || matches!(c, '*' | ':' | '(' | ')' | '<' | '>' | '_' | '`'))
}

/// Checks a --via value: the message for a bad one.
pub fn check_via(via: Option<&str>) -> Result<(), String> {
    match via {
        Some(v) if !valid_via(v) => Err(format!("Invalid --via \"{v}\": up to 40 characters, without * : ( ) < > _ `")),
        _ => Ok(()),
    }
}

/// What a placeholder says while hedgesync knows more than whoever answers.
/// The answer replaces it.
pub const WORKING: &str = "_working…_";
pub const EDITED: &str = "_edited: answering the new text…_";
pub const PAUSED: &str = "_not being read right now (the listener stopped): picked up when it runs again_";
pub const STOPPED: &str = "⚠ Stopped before answering: delete this reply to ask again";

/// Whether a placeholder's text is one of hedgesync's (not the agent's).
pub fn is_status(text: &str) -> bool {
    matches!(text.trim(), "" | "…" | "_…_" | WORKING | EDITED | PAUSED)
}

/// The note with the placeholders of `name` whose text `from` accepts
/// saying `to` instead (markers kept); None when none changed.
pub fn restate(doc: &str, name: &str, from: impl Fn(&str) -> bool, to: &str) -> Option<String> {
    let mut doc = doc.to_owned();
    let mut changed = false;
    for r in open_requests(&doc.clone()) {
        if !label_is(&r.name, name) {
            continue;
        }
        let Some(range) = reply_range(&doc, &r.marker) else { continue };
        let now = quote_text(&doc, range, &r.name, &r.marker);
        if now.trim() == to || !from(&now) {
            continue;
        }
        let reply = format_reply(&r.name, to, &r.marker);
        doc = format!("{}{reply}{}", &doc[..range.0], &doc[range.1..]);
        changed = true;
    }
    changed.then_some(doc)
}

/// Paragraphs a pattern never takes: headings, quotes (replies among
/// them), front matter and rules, HTML comments, code.
fn plain_paragraph(text: &str) -> bool {
    let t = text.trim_start();
    !(t.starts_with('#') || t.starts_with('>') || t.starts_with("---") || t.starts_with("<!--"))
        && fence_start(text).is_none()
}

/// What makes a paragraph a request: mentioning `@name`, or, with a
/// pattern, matching it (e.g. ending in a question mark).
#[derive(Debug, Clone)]
pub struct Trigger {
    pub name: String,
    pub pattern: Option<regex::Regex>,
}

impl Trigger {
    pub fn mention(name: &str) -> Self {
        Trigger { name: name.to_owned(), pattern: None }
    }

    fn takes(&self, text: &str) -> bool {
        if fence_start(text).is_some() || is_reply(text, &self.name) {
            return false;
        }
        mentions(text, &self.name) || self.pattern.as_ref().is_some_and(|p| plain_paragraph(text) && p.is_match(text))
    }
}

/// The pattern of --questions: a paragraph ending in a question mark.
pub const QUESTIONS: &str = r"[?？]\s*$";

/// The requests in a note, and whether each is answered.
pub fn find_requests(doc: &str, trigger: &Trigger) -> Vec<Request> {
    let name = trigger.name.as_str();
    let all = blocks(doc);
    let mut out = Vec::new();
    for (i, b) in all.iter().enumerate() {
        if !trigger.takes(&b.text) {
            continue;
        }
        let answered = all.get(i + 1).is_some_and(|n| is_reply(&n.text, name));
        out.push(Request { text: b.text.clone(), start: b.start, end: b.end, answered });
    }
    out
}

/// A reply as a quote: `> **name:** first line`, then `> ` lines.
pub fn format_reply(name: &str, text: &str, marker: &str) -> String {
    let trimmed = text.trim_end();
    let body = if trimmed.is_empty() { "…" } else { trimmed };
    let mut lines = body.split('\n');
    let mut out = format!("> **{name}:** {marker}{}", lines.next().unwrap_or(""));
    for l in lines {
        out.push('\n');
        if l.is_empty() {
            out.push('>');
        } else {
            out.push_str("> ");
            out.push_str(l);
        }
    }
    out
}

/// Where the quote containing `marker` is: from its first line to its last
/// `>` line (byte offsets).
pub fn reply_range(doc: &str, marker: &str) -> Option<(usize, usize)> {
    let at = doc.find(marker)?;
    let start = doc[..at].rfind('\n').map_or(0, |i| i + 1);
    let Some(mut end) = doc[at..].find('\n').map(|i| at + i) else { return Some((start, doc.len())) };
    while end < doc.len() {
        let next = doc[end + 1..].find('\n').map(|i| end + 1 + i);
        let line = &doc[end + 1..next.unwrap_or(doc.len())];
        if !line.starts_with('>') {
            break;
        }
        end = next.unwrap_or(doc.len());
    }
    Some((start, end))
}

/// The note with a placeholder reply claimed right below a request: a blank
/// line before it, and one after unless the note ends there.
pub fn with_placeholder(doc: &str, request_end: usize, placeholder: &str) -> String {
    let next = &doc[request_end..];
    let rest = if next.trim().is_empty() {
        "\n".to_owned()
    } else {
        let sep = if next.starts_with("\n\n") {
            ""
        } else if next.starts_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        format!("{sep}{next}")
    };
    format!("{}\n\n{placeholder}{rest}", &doc[..request_end])
}

/// The marker of a request claimed for someone else to answer, in its
/// placeholder: `<!-- hedgesync:req:<id>:<unix seconds>:<fingerprint> --> `.
/// The time is when it was claimed, or last given interim text; the
/// fingerprint is of the request's text as last announced.
pub fn request_marker(id: &str, since: i64, fp: &str) -> String {
    format!("<!-- hedgesync:req:{id}:{since}:{fp} --> ")
}

/// The short fingerprint of a request's text in its marker.
pub fn text_fp(text: &str) -> String {
    fingerprint(text.trim())[..8].to_owned()
}

/// Whether a paragraph looks finished: it ends like a sentence (or a
/// closing bracket, quote, emphasis or code).
pub fn looks_finished(text: &str) -> bool {
    text.trim_end().chars().next_back().is_some_and(|c| {
        matches!(
            c,
            '.' | '?'
                | '!'
                | '？'
                | '！'
                | '。'
                | '…'
                | ':'
                | ')'
                | ']'
                | '"'
                | '”'
                | '\''
                | '’'
                | '»'
                | '*'
                | '_'
                | '`'
        )
    })
}

/// The request paragraph right above the reply quote with `marker`: its
/// text and byte range. None when the quote is gone or nothing is above it.
pub fn request_above(doc: &str, marker: &str) -> Option<Block> {
    let (quote, _) = reply_range(doc, marker)?;
    let b = blocks(doc).into_iter().rev().find(|b| b.start < quote)?;
    let end = b.end.min(quote);
    let text = doc[b.start..end].trim_end();
    if text.is_empty() || !doc[b.start + text.len()..quote].trim().is_empty() {
        return None;
    }
    Some(Block { text: text.to_owned(), start: b.start, end: b.start + text.len() })
}

/// The note without the reply quote with `marker` (and the blank line
/// that set it apart).
pub fn without_reply(doc: &str, marker: &str) -> Option<String> {
    let (s, e) = reply_range(doc, marker)?;
    let before = doc[..s].trim_end_matches('\n');
    let after = doc[e..].trim_start_matches('\n');
    Some(match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_owned(),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}"),
    })
}

const REQUEST_MARK: &str = "<!-- hedgesync:req:";

/// A claimed request whose placeholder waits for its answer.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenRequest {
    pub id: String,
    pub since: i64,
    /// Of the request text as last announced (None: placeholders from
    /// before 3.3).
    pub fp: Option<String>,
    /// The reply quote's label.
    pub name: String,
    pub marker: String,
}

/// Whether `id` could be a request id (what `new_id` makes, loosely).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A new request id: 6 random lower-case letters and digits.
pub fn new_id() -> String {
    let mut bytes = [0u8; 6];
    let _ = getrandom::fill(&mut bytes);
    let alphabet = b"abcdefghijkmnpqrstuvwxyz23456789";
    bytes.iter().map(|b| alphabet[*b as usize % alphabet.len()] as char).collect()
}

/// The claimed requests in the note still waiting for their answer.
pub fn open_requests(doc: &str) -> Vec<OpenRequest> {
    let mut out = Vec::new();
    for (at, _) in doc.match_indices(REQUEST_MARK) {
        let rest = &doc[at + REQUEST_MARK.len()..];
        let Some(close) = rest.find(" --> ") else { continue };
        let mut parts = rest[..close].split(':');
        let (Some(id), Some(since), fp) = (parts.next(), parts.next(), parts.next()) else { continue };
        let Ok(since) = since.parse::<i64>() else { continue };
        if !valid_id(id) {
            continue;
        }
        // Only in a reply quote's first line: `> **name:** <marker>`.
        let line_start = doc[..at].rfind('\n').map_or(0, |i| i + 1);
        let head = &doc[line_start..at];
        let Some(name) = head.strip_prefix("> **").and_then(|h| h.strip_suffix(":** ")) else { continue };
        let marker = doc[at..at + REQUEST_MARK.len() + close + " --> ".len()].to_owned();
        let fp = fp.filter(|f| f.chars().all(|c| c.is_ascii_hexdigit())).map(str::to_owned);
        out.push(OpenRequest { id: id.to_owned(), since, fp, name: name.to_owned(), marker });
    }
    out
}

/// What the placeholder of an open request says now.
pub fn quote_text_of(doc: &str, r: &OpenRequest) -> Option<String> {
    Some(quote_text(doc, reply_range(doc, &r.marker)?, &r.name, &r.marker))
}

/// The text of the reply quote at `range`, without its label and marker.
fn quote_text(doc: &str, (start, end): (usize, usize), name: &str, marker: &str) -> String {
    let quote = &doc[start..end];
    let mut lines = quote.split('\n');
    let first = lines.next().unwrap_or("");
    let first = first.strip_prefix(&format!("> **{name}:** ")).unwrap_or(first);
    let first = first.strip_prefix(marker).unwrap_or(first);
    let mut text = first.to_owned();
    for l in lines {
        text.push('\n');
        text.push_str(l.strip_prefix("> ").or_else(|| l.strip_prefix('>')).unwrap_or(l));
    }
    text
}

/// The note with the answer to the claimed request `id` in its placeholder:
/// interim text (`last` false; the request stays open, and its time
/// becomes `now`) or the answer. An answer is refused (unless `force`)
/// when the request's text changed since it was last announced: whoever
/// answers has not seen what it asks now.
pub fn fill_request(doc: &str, id: &str, text: &str, last: bool, now: i64, force: bool) -> Result<String, String> {
    let open = open_requests(doc);
    let Some(r) = open.iter().find(|r| r.id == id) else {
        let ids: Vec<&str> = open.iter().map(|r| r.id.as_str()).collect();
        return Err(if ids.is_empty() {
            format!("No request \"{id}\" is waiting for a reply in this note (answered, timed out, or its placeholder was deleted); none are waiting.")
        } else {
            format!("No request \"{id}\" is waiting for a reply in this note. Waiting: {}.", ids.join(", "))
        });
    };
    let range = reply_range(doc, &r.marker).ok_or("The placeholder disappeared")?;
    let above = request_above(doc, &r.marker);
    if let (true, false, Some(fp)) = (last, force, &r.fp) {
        let current = above.as_ref().map(|b| b.text.as_str()).unwrap_or("");
        if &text_fp(current) != fp {
            return Err(format!(
                "Request \"{id}\" was edited after it was announced; it now reads: {}\nAnswer what it asks now (an `update` line follows once typing pauses), or pass --force to reply anyway.",
                crate::event_line::quote(current)
            ));
        }
    }
    let fp = r.fp.clone().unwrap_or_else(|| text_fp(above.as_ref().map(|b| b.text.as_str()).unwrap_or("")));
    let marker = if last { String::new() } else { request_marker(id, now, &fp) };
    let reply = format_reply(&r.name, text, &marker);
    Ok(format!("{}{reply}{}", &doc[..range.0], &doc[range.1..]))
}

/// The note with a timeout notice in the placeholders of `name` claimed
/// before `cutoff`, and their ids; None when there are none.
pub fn expire_requests(doc: &str, name: &str, cutoff: i64, minutes: u64) -> Option<(String, Vec<String>)> {
    let mut doc = doc.to_owned();
    let mut ids = Vec::new();
    for r in open_requests(&doc.clone()) {
        if r.since >= cutoff || !label_is(&r.name, name) {
            continue;
        }
        let Some(range) = reply_range(&doc, &r.marker) else { continue };
        let text = quote_text(&doc, range, &r.name, &r.marker);
        let text = if is_status(&text) { String::new() } else { format!("{}\n\n", text.trim_end()) };
        let notice = format!("{text}⚠ No reply within {minutes} minutes: delete this reply to ask again");
        let reply = format_reply(&r.name, &notice, "");
        doc = format!("{}{reply}{}", &doc[..range.0], &doc[range.1..]);
        ids.push(r.id);
    }
    (!ids.is_empty()).then_some((doc, ids))
}

/// A short, stable fingerprint of a request's text (FNV-1a), so the
/// memory file holds no note text.
fn fingerprint(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Who answers: an agent run for each request, or someone outside (the MCP
/// channel hands requests to the agent session it serves).
pub enum Responder {
    Agent(Agent),
    External {
        asks: mpsc::UnboundedSender<Ask>,
        timeout: Duration,
    },
    /// Claim and report each request (`Report::Claimed`); someone else
    /// fills the placeholder later, by its id (`hedgesync reply`), even
    /// after this process is gone. Placeholders older than `timeout` (by
    /// the time in their marker) get a timeout notice.
    Detached {
        timeout: Duration,
    },
}

/// A request handed to an external responder. Send the reply into
/// `chunks` (each chunk replaces the last: interim text, then the answer),
/// then the outcome into `done`.
pub struct Ask {
    /// Names the request in `Report::Updated` and `Report::Withdrawn`.
    pub key: String,
    pub request: String,
    pub user: Option<String>,
    pub chunks: mpsc::UnboundedSender<String>,
    pub done: tokio::sync::oneshot::Sender<Result<(), String>>,
}

pub struct Options {
    pub name: String,
    /// Also take paragraphs matching this (besides `@name` mentions).
    pub pattern: Option<regex::Regex>,
    /// Added to the agent's system prompt; read for every request.
    pub instructions: Option<PathBuf>,
    /// Files put before the note in the prompt; read for every request.
    pub context: Vec<PathBuf>,
    pub responder: Responder,
    pub url: String,
    /// Typing must pause this long before a request is taken.
    pub settle: Duration,
    /// ... and this long while it may not be finished: its author's cursor
    /// is still in it, or (without cursor) it does not end like a sentence.
    pub hold: Duration,
    /// Who may ask (lower-case display names); None: everyone who can edit.
    pub allow: Option<Vec<String>>,
    /// Also answer requests already in the note at start.
    pub answer_existing: bool,
    /// How often the reply is updated while the answer streams.
    pub update: Duration,
    /// Remembers which requests were already in the note, so a restart
    /// takes those written while it was not running (and only those).
    pub memory: Option<PathBuf>,
    /// Log on stderr why each request waits or is taken.
    pub debug: bool,
    /// Who answers from where, after the name in reply quotes
    /// (`claude (main session)`).
    pub via: Option<String>,
}

/// What happened, for the log.
pub enum Report {
    Asked {
        request: String,
        user: Option<String>,
    },
    Answered {
        chars: usize,
    },
    Refused {
        request: String,
        user: Option<String>,
    },
    /// Claimed for someone else to answer (`Responder::Detached`).
    Claimed {
        id: String,
        request: String,
        user: Option<String>,
    },
    /// A claimed request got no reply in time.
    Expired {
        id: String,
    },
    /// A claimed request's text changed (and settled again). `key`: the id
    /// (`Claimed`) or `Ask::key`.
    Updated {
        key: String,
        request: String,
        user: Option<String>,
    },
    /// A claimed request was deleted, or no longer is one: its
    /// placeholder was removed.
    Withdrawn {
        key: String,
    },
    /// Someone deleted the reply while it was written.
    Cancelled,
    AgentError(String),
}

/// Who wrote something: the display name, and what tells them apart more
/// surely than it: the account (signed-in users), or else the connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Writer {
    pub name: Option<String>,
    pub account: Option<String>,
    pub connection: Option<String>,
}

impl Writer {
    /// Whoever is behind a connection.
    pub fn of(user: &hedgesync_core::presence::User) -> Writer {
        Writer { name: user.name.clone(), account: user.user_id.clone(), connection: Some(user.id.clone()) }
    }

    /// Whether connection `user` is this writer: by account if known, else
    /// by connection, else by display name.
    pub fn is(&self, user: &hedgesync_core::presence::User) -> bool {
        if let Some(account) = &self.account {
            return user.user_id.as_ref() == Some(account);
        }
        if let Some(connection) = &self.connection {
            return &user.id == connection;
        }
        match (&self.name, &user.name) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
    }
}

/// An insertion, in UTF-16 units of the current text.
struct Span {
    start: usize,
    end: usize,
    user: Option<Writer>,
}

/// Who wrote which part of the note: the server's authorship at connect
/// (logged-in accounts), then every insertion since, the newest winning.
#[derive(Default)]
pub struct Authorship {
    spans: Vec<Span>,
}

const MAX_SPANS: usize = 5000;

impl Authorship {
    /// From the authorship HedgeDoc sends on (re)connect, for its text then.
    pub fn from_info(info: &NoteInfo) -> Self {
        let mut known: Vec<&AuthorshipSpan> = info.authorship.iter().filter(|s| s.user_id.is_some()).collect();
        known.sort_by_key(|s| s.updated.or(s.created).unwrap_or(0));
        let name = |id: &str| info.authors.iter().find(|a| a.user_id == id).map(|a| a.name.clone());
        let spans = known
            .into_iter()
            .filter_map(|s| {
                let id = s.user_id.clone()?;
                let user = name(&id).filter(|n| !n.is_empty())?;
                let writer = Writer { name: Some(user), account: Some(id), connection: None };
                Some(Span { start: s.start, end: s.end, user: Some(writer) })
            })
            .collect();
        Authorship { spans }
    }

    /// Moves the spans along with a change that adds no authorship (ours).
    pub fn transform(&mut self, op: &TextOperation) {
        for s in &mut self.spans {
            s.start = op.transform_position(s.start, false);
            s.end = op.transform_position(s.end, false);
        }
    }

    /// Someone's change: what it inserts is theirs.
    pub fn record(&mut self, user: Option<Writer>, op: &TextOperation) {
        self.transform(op);
        let mut index = 0;
        for o in op.ops() {
            match o {
                hedgesync_core::operation::Op::Retain(n) => index += n,
                hedgesync_core::operation::Op::Insert(s) => {
                    let len = utf16_len(s);
                    self.spans.push(Span { start: index, end: index + len, user: user.clone() });
                    index += len;
                }
                hedgesync_core::operation::Op::Delete(_) => {}
            }
        }
        if self.spans.len() > MAX_SPANS {
            self.spans.drain(..self.spans.len() - MAX_SPANS);
        }
    }

    /// Who last wrote in [start, end) (UTF-16 units).
    pub fn writer_of(&self, start: usize, end: usize) -> Option<Writer> {
        self.spans.iter().rev().find(|s| s.end > start && s.start < end).and_then(|s| s.user.clone())
    }

    /// Who last wrote in the byte range [start, end) of `doc`.
    pub fn writer_in(&self, doc: &str, start: usize, end: usize) -> Option<Writer> {
        self.writer_of(utf16_len(&doc[..start]), utf16_len(&doc[..end]))
    }

    /// The name of who last wrote in the byte range [start, end) of `doc`.
    pub fn author_in(&self, doc: &str, start: usize, end: usize) -> Option<String> {
        self.writer_in(doc, start, end).and_then(|w| w.name)
    }
}

struct Answering {
    marker: String,
    request: String,
    user: Option<String>,
    text: String,
    last_write: Instant,
    /// Each chunk replaces the text (an external responder's interim
    /// replies) instead of extending it (an agent's stream).
    replace: bool,
    chunks: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<Result<(), String>>,
    cancel: CancellationToken,
}

/// Why the assistant stopped.
pub enum Ended {
    Stopped,
    Deleted,
}

pub struct Assistant {
    options: Options,
    ignored: HashSet<String>,
    authors: Authorship,
    due: Option<Instant>,
    /// When someone last changed the note.
    changed: Instant,
    /// A request waits for its author to finish: cursor moves matter.
    holding: bool,
    /// The last `--debug` decision, so a repeat is not logged again.
    last_trace: Option<String>,
    seq: u64,
}

const FLUSH: Duration = Duration::from_secs(10);

/// Where the author's cursor is, relative to a paragraph.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CursorAt {
    Inside,
    Elsewhere,
    Unknown,
}

impl Assistant {
    pub fn new(options: Options) -> Self {
        Assistant {
            options,
            ignored: HashSet::new(),
            authors: Authorship::default(),
            due: None,
            changed: Instant::now(),
            holding: false,
            last_trace: None,
            seq: 0,
        }
    }

    fn label(&self) -> String {
        label(&self.options.name, self.options.via.as_deref())
    }

    fn trigger(&self) -> Trigger {
        Trigger { pattern: self.options.pattern.clone(), ..Trigger::mention(&self.options.name) }
    }

    /// The system prompt and prompt with --instructions and --context, read
    /// now so edits to the files apply.
    fn prompts(&self, req: &AgentRequest) -> Result<(Option<String>, Option<String>), String> {
        let read = |p: &PathBuf| std::fs::read_to_string(p).map_err(|e| format!("Could not read {}: {e}", p.display()));
        let system = match &self.options.instructions {
            Some(p) => Some(format!("{}\n\n{}", system_prompt(&self.options.name), read(p)?.trim_end())),
            None => None,
        };
        let prompt = if self.options.context.is_empty() {
            None
        } else {
            let mut files = String::new();
            for p in &self.options.context {
                files.push_str(&format!("<file path=\"{}\">\n{}\n</file>\n\n", p.display(), read(p)?.trim_end()));
            }
            Some(format!("Context you were given (files):\n\n{files}{}", user_prompt(req)))
        };
        Ok((system, prompt))
    }

    fn schedule(&mut self) {
        self.due = Some(Instant::now() + self.options.settle);
    }

    /// Checks again at `at`, unless an earlier check is due.
    fn check_at(&mut self, at: Instant) {
        self.due = Some(self.due.map_or(at, |d| d.min(at)));
    }

    /// Where the author of `block` has their cursor, and what was seen (for
    /// `--debug`). Their cursor counts only where they are connected and
    /// their editor has focus (HedgeDoc drops the cursor on blur): else
    /// Unknown, as when the names do not match.
    fn cursor_at(&self, live: &AsyncSession, doc: &str, block: &Block, author: Option<&Writer>) -> (CursorAt, String) {
        let first = doc[..block.start].matches('\n').count() as u32;
        let last = first + block.text.matches('\n').count() as u32;
        let lines =
            if first == last { format!("line {}", first + 1) } else { format!("lines {}-{}", first + 1, last + 1) };
        let own = live.own_user().map(|u| u.id.clone());
        let others: Vec<_> = live.users().filter(|u| Some(&u.id) != own.as_ref()).collect();
        let seen = |u: &&hedgesync_core::presence::User| {
            let name = crate::event_line::quote(u.name.as_deref().unwrap_or("?"));
            let short: String = u.id.chars().take(6).collect();
            match u.cursor {
                Some(c) => format!("{name} [{short}] at line {}", c.line + 1),
                None => format!("{name} [{short}] no cursor"),
            }
        };
        let Some(author) = author else {
            return (CursorAt::Unknown, format!("author unknown; request at {lines}"));
        };
        let theirs: Vec<_> = others.iter().filter(|u| author.is(u)).collect();
        if theirs.is_empty() {
            let list = others.iter().map(seen).collect::<Vec<_>>().join(", ");
            let list = if list.is_empty() { "nobody".into() } else { list };
            let by = if author.account.is_some() {
                "with that account"
            } else if author.connection.is_some() {
                "on that connection"
            } else {
                "by that name"
            };
            return (CursorAt::Unknown, format!("author not connected {by}; connected: {list}"));
        }
        let detail =
            format!("request at {lines}; author: {}", theirs.iter().map(|u| seen(u)).collect::<Vec<_>>().join(", "));
        // The empty line right below counts: a single Enter continues it.
        let below_empty = doc[block.end..].strip_prefix('\n').is_some_and(|r| r.starts_with('\n') || r.is_empty());
        let cursors: Vec<_> = theirs.iter().filter_map(|u| u.cursor).collect();
        if cursors.is_empty() {
            (CursorAt::Unknown, detail)
        } else if cursors.iter().any(|c| (first..=last).contains(&c.line) || (c.line == last + 1 && below_empty)) {
            (CursorAt::Inside, detail)
        } else {
            (CursorAt::Elsewhere, detail)
        }
    }

    /// How long typing must have paused before `block` counts as written,
    /// and why.
    fn pause_needed(
        &self,
        live: &AsyncSession,
        doc: &str,
        block: &Block,
        author: Option<&Writer>,
    ) -> (Duration, String) {
        let hold = self.options.hold.max(self.options.settle);
        let (at, detail) = self.cursor_at(live, doc, block, author);
        let finished = looks_finished(&block.text);
        let (pause, why) = match at {
            CursorAt::Inside => (hold, "cursor inside"),
            CursorAt::Elsewhere => (self.options.settle, "cursor elsewhere"),
            CursorAt::Unknown if finished => (self.options.settle, "no cursor, ends like a sentence"),
            CursorAt::Unknown => (hold, "no cursor, does not end like a sentence"),
        };
        (pause, format!("{why} ({detail})"))
    }

    /// Whether `block` is written: else when to look again.
    fn ready(&mut self, live: &AsyncSession, doc: &str, block: &Block, author: Option<&Writer>) -> bool {
        let (needed, why) = self.pause_needed(live, doc, block, author);
        let paused = Instant::now().duration_since(self.changed);
        let ready = paused >= needed;
        if self.options.debug {
            let state = format!(
                "{} {} by {}: {why}; needs a {:.1}s pause",
                if ready { "taken" } else { "waiting" },
                crate::event_line::quote(&crate::event_line::cut(&block.text, 60).0),
                crate::event_line::quote(author.and_then(|w| w.name.as_deref()).unwrap_or("?")),
                needed.as_secs_f64(),
            );
            if self.last_trace.as_deref() != Some(state.as_str()) {
                let expired = if ready && needed > self.options.settle { " (hold expired)" } else { "" };
                eprintln!("debug: {state}, paused {:.1}s{expired}", paused.as_secs_f64());
                self.last_trace = Some(state);
            }
        }
        if ready {
            return true;
        }
        self.holding = true;
        self.check_at(self.changed + needed);
        false
    }

    /// Whether a request that lost its text (or mention) counts as
    /// withdrawn: only after a --hold pause, since replacing a request's
    /// whole text deletes it first. Else when to look again.
    fn withdrawal_due(&mut self) -> bool {
        let at = self.changed + self.options.hold.max(self.options.settle);
        if Instant::now() >= at {
            return true;
        }
        self.check_at(at);
        false
    }

    /// The fingerprints of the unanswered requests the last run left alone;
    /// None without a memory (or on the first run).
    fn recall(&self) -> Option<HashSet<String>> {
        let text = std::fs::read_to_string(self.options.memory.as_ref()?).ok()?;
        let list: Vec<String> = serde_json::from_str(&text).ok()?;
        Some(list.into_iter().collect())
    }

    /// Saves which unanswered requests in `doc` are left alone.
    fn remember(&self, doc: &str) {
        let Some(path) = &self.options.memory else { return };
        let mut list: Vec<String> = find_requests(doc, &self.trigger())
            .into_iter()
            .filter(|r| !r.answered && self.ignored.contains(&r.text))
            .map(|r| fingerprint(&r.text))
            .collect();
        list.sort();
        list.dedup();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string(&list).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Replaces the text, keeping the author spans in place.
    fn replace(&mut self, live: &mut AsyncSession, text: &str) -> hedgesync_core::Result<()> {
        let op = hedgesync_core::diff::diff(live.text(), text);
        self.authors.transform(&op);
        live.submit(op)
    }

    /// Writes the reply; false when it is gone (someone deleted it).
    fn write(&mut self, live: &mut AsyncSession, marker: &str, text: &str, done: bool) -> bool {
        let current = live.text().to_owned();
        let Some((start, end)) = reply_range(&current, marker) else { return false };
        let reply = format_reply(&self.label(), text, if done { "" } else { marker });
        let next = format!("{}{reply}{}", &current[..start], &current[end..]);
        if self.replace(live, &next).is_err() {
            return false;
        }
        let _ = live.set_cursor(Some(Cursor::from_offset(live.text(), start + reply.len())));
        true
    }

    /// Requests claimed for someone else (`Responder::Detached`) whose text
    /// changed get announced again; those deleted lose their placeholder.
    async fn follow_claims(
        &mut self,
        live: &mut AsyncSession,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<()> {
        let trigger = self.trigger();
        for r in open_requests(live.text()) {
            if !label_is(&r.name, &self.options.name) {
                continue;
            }
            let doc = live.text().to_owned();
            match request_above(&doc, &r.marker).filter(|b| trigger.takes(&b.text)) {
                None => {
                    if !self.withdrawal_due() {
                        continue;
                    }
                    if let Some(next) = without_reply(&doc, &r.marker) {
                        self.replace(live, &next)?;
                        live.flush(FLUSH).await?;
                        report(Report::Withdrawn { key: r.id });
                    }
                }
                Some(b) if r.fp.as_deref().is_some_and(|fp| fp != text_fp(&b.text)) => {
                    let who = self.authors.writer_in(&doc, b.start, b.end);
                    let user = who.as_ref().and_then(|w| w.name.clone());
                    if !self.ready(live, &doc, &b, who.as_ref()) {
                        continue;
                    }
                    let marker = request_marker(&r.id, r.since, &text_fp(&b.text));
                    let Some(range) = reply_range(&doc, &r.marker) else { continue };
                    let reply = format_reply(&r.name, EDITED, &marker);
                    self.replace(live, &format!("{}{reply}{}", &doc[..range.0], &doc[range.1..]))?;
                    live.flush(FLUSH).await?;
                    report(Report::Updated { key: r.id, request: b.text, user });
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// Starts the agent (or asks outside) for a claimed request.
    fn start(&mut self, live: &AsyncSession, marker: String, request: String, user: Option<String>) -> Answering {
        let mut req = AgentRequest {
            note: live.text().to_owned(),
            url: self.options.url.clone(),
            request: request.clone(),
            user: user.clone(),
            name: self.options.name.clone(),
            system: None,
            prompt: None,
        };
        let (tx, chunks) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let task = match &self.options.responder {
            Responder::Agent(agent) => {
                let prompts = self.prompts(&req);
                let agent = agent.clone();
                tokio::spawn(async move {
                    (req.system, req.prompt) = prompts?;
                    agent.answer(&req, token, tx).await
                })
            }
            Responder::Detached { .. } => unreachable!("claimed without an answer"),
            Responder::External { asks, timeout } => {
                let (done, outcome) = tokio::sync::oneshot::channel();
                let ask = Ask { key: marker.clone(), request: req.request, user: req.user, chunks: tx, done };
                let sent = asks.send(ask).is_ok();
                let timeout = *timeout;
                tokio::spawn(async move {
                    if !sent {
                        return Err("Nobody is listening for requests".into());
                    }
                    tokio::select! {
                        r = outcome => r.unwrap_or_else(|_| Err("The request was dropped".into())),
                        _ = token.cancelled() => Ok(()),
                        _ = tokio::time::sleep(timeout) => Err(format!(
                            "No reply within {} minutes: delete this reply to ask again",
                            timeout.as_secs() / 60
                        )),
                    }
                })
            }
        };
        Answering {
            marker,
            request,
            user,
            text: String::new(),
            last_write: Instant::now(),
            replace: matches!(self.options.responder, Responder::External { .. }),
            chunks,
            task,
            cancel,
        }
    }

    /// The request being answered changed: an agent starts over with the
    /// new text, someone outside is told; deleted, it is dropped.
    async fn follow_answering(
        &mut self,
        live: &mut AsyncSession,
        a: &mut Option<Answering>,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<()> {
        let Some(current) = a.as_ref() else { return Ok(()) };
        let doc = live.text().to_owned();
        let marker = current.marker.clone();
        if reply_range(&doc, &marker).is_none() {
            return Ok(()); // the reply was deleted: the next write notices
        }
        match request_above(&doc, &marker).filter(|b| self.trigger().takes(&b.text)) {
            None => {
                if !self.withdrawal_due() {
                    return Ok(());
                }
                let gone = a.take().unwrap();
                gone.cancel.cancel();
                if let Some(next) = without_reply(&doc, &marker) {
                    self.replace(live, &next)?;
                    live.flush(FLUSH).await?;
                }
                report(Report::Withdrawn { key: marker });
                self.schedule();
            }
            Some(b) if b.text != current.request => {
                let who = self.authors.writer_in(&doc, b.start, b.end);
                let user = who.as_ref().and_then(|w| w.name.clone());
                if !self.ready(live, &doc, &b, who.as_ref()) {
                    return Ok(());
                }
                if let Responder::Agent(_) = self.options.responder {
                    let old = a.take().unwrap();
                    old.cancel.cancel();
                    self.write(live, &marker, EDITED, false);
                    live.flush(FLUSH).await?;
                    report(Report::Updated { key: marker.clone(), request: b.text.clone(), user: user.clone() });
                    *a = Some(self.start(live, marker, b.text, user));
                } else {
                    a.as_mut().unwrap().request = b.text.clone();
                    self.write(live, &marker, EDITED, false);
                    live.flush(FLUSH).await?;
                    report(Report::Updated { key: marker, request: b.text, user });
                }
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Takes the next written request, if any: claims it and starts the
    /// agent.
    async fn check(
        &mut self,
        live: &mut AsyncSession,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<Option<Answering>> {
        if !live.can_edit() {
            return Ok(None);
        }
        let detached = matches!(self.options.responder, Responder::Detached { .. });
        if detached {
            self.follow_claims(live, report).await?;
        }
        let doc = live.text().to_owned();
        let candidates: Vec<Request> = find_requests(&doc, &self.trigger())
            .into_iter()
            .filter(|r| !r.answered && !self.ignored.contains(&r.text))
            .collect();
        for request in candidates {
            let who = self.authors.writer_in(&doc, request.start, request.end);
            let user = who.as_ref().and_then(|w| w.name.clone());
            let block = Block { text: request.text.clone(), start: request.start, end: request.end };
            if !self.ready(live, &doc, &block, who.as_ref()) {
                continue;
            }
            if let Some(allow) = &self.options.allow {
                if !user.as_ref().is_some_and(|u| allow.contains(&u.to_lowercase())) {
                    self.ignored.insert(request.text.clone());
                    report(Report::Refused { request: request.text, user });
                    continue;
                }
            }
            if detached {
                let id = new_id();
                let marker = request_marker(&id, unix_now(), &text_fp(&request.text));
                let placeholder = format_reply(&self.label(), WORKING, &marker);
                self.replace(live, &with_placeholder(&doc, request.end, &placeholder))?;
                live.flush(FLUSH).await?;
                report(Report::Claimed { id, request: request.text, user });
                self.due = Some(Instant::now()); // the next one, if any
                return Ok(None);
            }
            self.seq += 1;
            let marker = format!("<!-- hedgesync:{}:{} --> ", std::process::id(), self.seq);
            let placeholder = format_reply(&self.label(), WORKING, &marker);
            self.replace(live, &with_placeholder(&doc, request.end, &placeholder))?;
            live.flush(FLUSH).await?;
            report(Report::Asked { request: request.text.clone(), user: user.clone() });
            return Ok(Some(self.start(live, marker, request.text, user)));
        }
        Ok(None)
    }

    /// Runs until `stop` fires or the note goes away.
    pub async fn run(
        &mut self,
        live: &mut AsyncSession,
        stop: CancellationToken,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<Ended> {
        self.authors = Authorship::from_info(live.note_info());
        self.changed = Instant::now();
        let known = self.recall();
        if self.options.answer_existing {
            self.schedule();
        } else {
            for r in find_requests(live.text(), &self.trigger()) {
                if r.answered {
                    continue;
                }
                match &known {
                    // Written while not running: take it.
                    Some(k) if !k.contains(&fingerprint(&r.text)) => self.schedule(),
                    _ => {
                        self.ignored.insert(r.text);
                    }
                }
            }
        }
        self.remember(live.text());
        let expiry = match self.options.responder {
            Responder::Detached { timeout } => {
                self.schedule(); // claimed requests edited while not running
                if live.can_edit() {
                    if let Some(next) = restate(live.text(), &self.options.name, |t| t.trim() == PAUSED, WORKING) {
                        self.replace(live, &next)?;
                        live.flush(FLUSH).await?;
                    }
                }
                Some(timeout)
            }
            _ => None,
        };
        let mut sweep = tokio::time::interval(Duration::from_secs(30));
        let mut answering: Option<Answering> = None;
        let ended = loop {
            let due = self.due;
            tokio::select! {
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => {
                        let user = client_id.as_ref().and_then(|id| live.users().find(|u| &u.id == id)).map(Writer::of);
                        self.authors.record(user, &operation);
                        self.changed = Instant::now();
                        self.schedule();
                    }
                    Event::Resynced(_) => {
                        self.authors = Authorship::from_info(live.note_info());
                        self.changed = Instant::now();
                        self.schedule();
                    }
                    // A cursor leaving a request may make it ready.
                    Event::Presence if self.holding => self.check_at(Instant::now()),
                    Event::Deleted => break Ended::Deleted,
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                    self.due = None;
                    self.holding = false;
                    if answering.is_some() {
                        self.follow_answering(live, &mut answering, report).await?;
                    } else {
                        answering = self.check(live, report).await?;
                        self.remember(live.text());
                    }
                }
                chunk = async { answering.as_mut().unwrap().chunks.recv().await }, if answering.is_some() => {
                    let a = answering.as_mut().unwrap();
                    match chunk {
                        Some(c) => {
                            if a.replace {
                                a.text = c;
                            } else {
                                a.text.push_str(&c);
                            }
                            if a.replace || a.last_write.elapsed() >= self.options.update {
                                a.last_write = Instant::now();
                                let (marker, text) = (a.marker.clone(), a.text.clone());
                                if !self.write(live, &marker, &text, false) {
                                    a.cancel.cancel();
                                    answering = None;
                                    report(Report::Cancelled);
                                    self.schedule();
                                }
                            }
                        }
                        None => {
                            let a = answering.take().unwrap();
                            let mut text = a.text;
                            match a.task.await.unwrap_or_else(|e| Err(e.to_string())) {
                                Ok(()) if text.trim().is_empty() => text = "_(no answer)_".into(),
                                Ok(()) => {}
                                Err(e) => {
                                    text = format!("{text}{}⚠ {e}", if text.is_empty() { "" } else { "\n\n" });
                                    report(Report::AgentError(e));
                                }
                            }
                            if self.write(live, &a.marker, &text, true) {
                                live.flush(FLUSH).await?;
                                report(Report::Answered { chars: text.chars().count() });
                            } else {
                                report(Report::Cancelled);
                            }
                            let _ = (a.request, a.user);
                            self.schedule(); // another request may be waiting
                        }
                    }
                }
                _ = sweep.tick(), if expiry.is_some() && live.can_edit() => {
                    let timeout = expiry.unwrap();
                    let cutoff = unix_now() - timeout.as_secs() as i64;
                    let doc = live.text().to_owned();
                    if let Some((next, ids)) = expire_requests(&doc, &self.options.name, cutoff, timeout.as_secs() / 60) {
                        self.replace(live, &next)?;
                        live.flush(FLUSH).await?;
                        for id in ids {
                            report(Report::Expired { id });
                        }
                    }
                }
                _ = stop.cancelled() => break Ended::Stopped,
            }
        };
        // Say that claimed requests are not being read until it runs again.
        if matches!(ended, Ended::Stopped) && expiry.is_some() && live.can_edit() {
            if let Some(next) = restate(live.text(), &self.options.name, is_status, PAUSED) {
                if self.replace(live, &next).is_ok() {
                    let _ = live.flush(FLUSH).await;
                }
            }
        }
        // Don't leave a placeholder behind.
        if let Some(a) = answering.take() {
            a.cancel.cancel();
            let text = if a.text.trim().is_empty() { STOPPED.to_owned() } else { format!("{}\n\n{STOPPED}", a.text) };
            if self.write(live, &a.marker, &text, true) {
                let _ = live.flush(FLUSH).await;
            }
        }
        Ok(ended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_requests() {
        let doc = "# Plan\n\n@claude summarise\nthis\n\n> **claude:** done\n\nmail@claude.com\n\nRun `@claude` to ask it\n\n```\n@claude in code\n\n```\n\nAsk @Claude-bot or @CLAUDE again";
        let r = find_requests(doc, &Trigger::mention("claude"));
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].text, "@claude summarise\nthis");
        assert!(r[0].answered);
        assert_eq!(&doc[r[0].start..r[0].end], r[0].text);
        assert_eq!(r[1].text, "Ask @Claude-bot or @CLAUDE again");
        assert!(!r[1].answered);
    }

    #[test]
    fn writers_are_matched_by_account_then_connection_then_name() {
        let user = |id: &str, account: Option<&str>, name: &str| hedgesync_core::presence::User {
            id: id.into(),
            user_id: account.map(Into::into),
            login: account.is_some(),
            name: Some(name.into()),
            color: None,
            photo: None,
            cursor: None,
            idle: false,
        };
        let eric_a = user("c1", Some("acc-1"), "Eric");
        let eric_a_tab = user("c2", Some("acc-1"), "Eric");
        let other_eric = user("c3", Some("acc-2"), "Eric");
        let guest = user("c4", None, "Guest c4");
        let w = Writer { name: Some("Eric".into()), account: Some("acc-1".into()), connection: None };
        assert!(w.is(&eric_a) && w.is(&eric_a_tab) && !w.is(&other_eric));
        let w = Writer::of(&guest);
        assert!(w.is(&guest) && !w.is(&user("c5", None, "Guest c4")));
        let w = Writer { name: Some("eric".into()), account: None, connection: None };
        assert!(w.is(&other_eric));

        // Authorship from the server keeps the account.
        let mut a = Authorship::default();
        a.record(Some(Writer::of(&other_eric)), &hedgesync_core::diff::diff("", "hi"));
        assert_eq!(a.writer_in("hi", 0, 2).unwrap().account.as_deref(), Some("acc-2"));
        assert_eq!(a.author_in("hi", 0, 2).as_deref(), Some("Eric"));
    }

    #[test]
    fn labels_and_states() {
        assert_eq!(label("claude", Some("main session")), "claude (main session)");
        assert!(label_is("claude (main session)", "Claude") && label_is("claude", "claude"));
        assert!(!label_is("claudette", "claude") && !label_is("bot (claude)", "claude"));
        assert!(valid_via("main session") && valid_via("Eric's laptop"));
        assert!(!valid_via("a:b") && !valid_via("x)") && !valid_via("**") && !valid_via(" ") && !valid_via("a\nb"));
        let doc = "@claude q?\n\n> **claude (helper):** answered\n\n@claude r?";
        let r = find_requests(doc, &Trigger::mention("claude"));
        assert!(r[0].answered && !r[1].answered, "{r:?}");

        let m1 = request_marker("aaa111", 5, "00000000");
        let m2 = request_marker("bbb222", 5, "00000000");
        let doc = format!("@ai a\n\n> **ai (x):** {m1}{WORKING}\n\n@ai b\n\n> **ai:** {m2}Half way\n");
        let paused = restate(&doc, "ai", is_status, PAUSED).unwrap();
        assert!(paused.contains(&format!("> **ai (x):** {m1}{PAUSED}\n")), "{paused}");
        assert!(paused.contains(&format!("{m2}Half way")), "interim text stays: {paused}");
        assert!(restate(&paused, "ai", is_status, PAUSED).is_none());
        let back = restate(&paused, "ai", |t| t.trim() == PAUSED, WORKING).unwrap();
        assert_eq!(back, doc);
    }

    #[test]
    fn finds_questions() {
        let trigger = Trigger { name: "ai".into(), pattern: Some(regex::Regex::new(QUESTIONS).unwrap()) };
        let doc = "# Why?\n\nWhat changed?\n\n> **ai:** This.\n\nA statement.\n\nIs this new? \n\n> a quote?\n\n```\ncode?\n```\n\nNot a question? No.\n\n@ai summarise";
        let r = find_requests(doc, &trigger);
        let texts: Vec<_> = r.iter().map(|r| (r.text.as_str(), r.answered)).collect();
        assert_eq!(texts, [("What changed?", true), ("Is this new? ", false), ("@ai summarise", false)]);
    }

    #[test]
    fn replies() {
        assert_eq!(format_reply("ai", "a\n\nb\n", ""), "> **ai:** a\n>\n> b");
        assert_eq!(format_reply("ai", "  ", "M "), "> **ai:** M …");
        let doc = "x\n\n> **ai:** M one\n> two\n\nafter";
        let (s, e) = reply_range(doc, "M ").unwrap();
        assert_eq!(&doc[s..e], "> **ai:** M one\n> two");
        assert_eq!(with_placeholder("q\nafter", 1, "P"), "q\n\nP\n\nafter");
        assert_eq!(with_placeholder("q", 1, "P"), "q\n\nP\n");
        assert_eq!(with_placeholder("q\n\nafter", 1, "P"), "q\n\nP\n\nafter");
    }

    #[test]
    fn detached_requests() {
        let m = request_marker("abc123", 100, &text_fp("@ai q"));
        let doc = format!("@ai q\n\n> **ai:** {m}_…_\n\nx <!-- hedgesync:req:zz:5 --> not a quote\n\n@ai r\n\n> **ai:** <!-- hedgesync:req:def456:200 --> Half\n> way");
        let open = open_requests(&doc);
        let ids: Vec<_> = open.iter().map(|r| (r.id.as_str(), r.since, r.name.as_str(), r.fp.is_some())).collect();
        // A placeholder without fingerprint (before 3.3) still counts.
        assert_eq!(ids, [("abc123", 100, "ai", true), ("def456", 200, "ai", false)]);
        assert_eq!(open[1].marker, "<!-- hedgesync:req:def456:200 --> ");

        let interim = fill_request(&doc, "abc123", "Looking", false, 150, false).unwrap();
        let m150 = request_marker("abc123", 150, &text_fp("@ai q"));
        assert!(interim.starts_with(&format!("@ai q\n\n> **ai:** {m150}Looking\n\nx")));
        let done = fill_request(&interim, "abc123", "A\nB", true, 160, false).unwrap();
        assert!(done.starts_with("@ai q\n\n> **ai:** A\n> B\n\nx"));
        assert!(fill_request(&done, "abc123", "again", true, 0, false).unwrap_err().contains("Waiting: def456."));

        // Edited since it was announced: the answer is refused.
        let edited = interim.replacen("@ai q", "@ai q, and more?", 1);
        let err = fill_request(&edited, "abc123", "A", true, 0, false).unwrap_err();
        assert!(err.contains("was edited after it was announced; it now reads: \"@ai q, and more?\""), "{err}");
        assert!(fill_request(&edited, "abc123", "Wait", false, 0, false).is_ok());
        assert!(fill_request(&edited, "abc123", "A", true, 0, true).is_ok());

        let (expired, ids) = expire_requests(&doc, "AI", 150, 60).unwrap();
        assert_eq!(ids, ["abc123"]);
        assert!(
            expired.starts_with("@ai q\n\n> **ai:** ⚠ No reply within 60 minutes: delete this reply to ask again\n\nx")
        );
        let (expired, _) = expire_requests(&expired, "ai", 300, 60).unwrap();
        assert!(
            expired
                .ends_with("> **ai:** Half\n> way\n>\n> ⚠ No reply within 60 minutes: delete this reply to ask again"),
            "{expired}"
        );
        assert!(expire_requests(&expired, "ai", 300, 60).is_none());
        assert!(find_requests(&expired, &Trigger::mention("ai")).iter().all(|r| r.answered));
    }

    #[test]
    fn requests_above_their_reply() {
        assert!(looks_finished("Run ls and report."));
        assert!(looks_finished("What now? "));
        assert!(looks_finished("see `code`"));
        assert!(!looks_finished("@claude Please r"));
        assert!(!looks_finished("first, then"));

        let doc = "# T\n\n@ai one\ntwo\n\n> **ai:** M _…_\n\nafter";
        let b = request_above(doc, "M ").unwrap();
        assert_eq!((b.text.as_str(), &doc[b.start..b.end]), ("@ai one\ntwo", "@ai one\ntwo"));
        // The blank line deleted: the quote joined the paragraph.
        let joined = "@ai one\n> **ai:** M _…_";
        assert_eq!(request_above(joined, "M ").unwrap().text, "@ai one");
        assert!(request_above("> **ai:** M _…_", "M ").is_none());
        assert!(request_above(doc, "nope").is_none());

        assert_eq!(without_reply(doc, "M ").unwrap(), "# T\n\n@ai one\ntwo\n\nafter");
        assert_eq!(without_reply("q\n\n> **ai:** M x\n", "M ").unwrap(), "q\n");
        assert_eq!(without_reply("> **ai:** M x\n\nrest", "M ").unwrap(), "rest");
    }
}
