//! The macro engine: pattern-based replacements in a live note.
//!
//! - **Dirty ranges.** In watch mode only text touched by a remote edit (from
//!   an allowed user, when filters are set) can trigger a macro. The
//!   engine's own edits never mark text dirty, so macro output cannot
//!   trigger macros, and a trigger planted by a filtered-out user stays inert.
//! - **Anchors.** Every match is tracked as a range through all later edits.
//!   When a command returns, its output is applied only if the original text
//!   is still at the anchor; nothing is relocated by searching for it.
//! - **In flight.** Matches being handled are skipped by later scans, and
//!   streaming macros with state tracking skip triggers already marked
//!   running or done, so a command never runs twice for the same trigger.
//!
//! One task owns the session; commands run in spawned tasks and report back
//! through a channel, so edits keep flowing while they run. Positions that
//! are tracked through edits are UTF-16 units, as operations count them.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::time::Duration;

use hedgesync_core::operation::Op;
use hedgesync_core::text::{byte_index, utf16_len};
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{Event, TextOperation};
use regex::Regex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::context::Context;

const DEBOUNCE: Duration = Duration::from_millis(100);
const FLUSH: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub enum Builtin {
    Date,
    Time,
    DateTime,
    Ts,
}

impl Builtin {
    pub const ALL: [(&'static str, Builtin); 4] =
        [("date", Builtin::Date), ("time", Builtin::Time), ("datetime", Builtin::DateTime), ("ts", Builtin::Ts)];

    fn value(self) -> String {
        let now = jiff::Timestamp::now();
        match self {
            Builtin::Date => now.strftime("%Y-%m-%d").to_string(),
            Builtin::Time => jiff::Zoned::now().strftime("%H:%M:%S").to_string(),
            Builtin::DateTime => now.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
            Builtin::Ts => now.as_millisecond().to_string(),
        }
    }
}

/// What a literal trigger becomes.
pub enum Replacement {
    Literal(String),
    /// A shell command's output (it receives no note content).
    Command(String),
    Builtin(Builtin),
}

pub enum Action {
    Text(Replacement),
    /// A JavaScript-style replacement template ($&, $1, $`, $', $$).
    Regex(String),
    /// A command getting MATCH and GROUP<n> in its environment (the
    /// legacy config format).
    RegexCommand(String),
    /// A command template with {0}, {1}.., {DOC}, {BEFORE}, {AFTER}.
    Exec {
        template: String,
        streaming: bool,
        track_state: bool,
        line_buffered: bool,
    },
    /// `::BEGIN:name::` ... `::END:name::`: the content on stdin, also
    /// {CONTENT}, {DOC}, {BEFORE}, {AFTER}.
    Block {
        template: String,
    },
}

pub struct Macro {
    pub name: String,
    pub pattern: Regex,
    pub action: Action,
}

impl Macro {
    pub fn text(trigger: &str, replacement: Replacement) -> Macro {
        Macro {
            name: trigger.to_owned(),
            pattern: Regex::new(&regex::escape(trigger)).unwrap(),
            action: Action::Text(replacement),
        }
    }

    pub fn block(name: &str, template: &str) -> Macro {
        let n = regex::escape(name);
        Macro {
            name: format!("block:{name}"),
            pattern: Regex::new(&format!(r"(?s)::BEGIN:{n}::\n(.*?)\n::END:{n}::")).unwrap(),
            action: Action::Block { template: template.to_owned() },
        }
    }
}

pub enum SectionFilter {
    /// Under headings whose line matches, until the next heading of the
    /// same or a higher level.
    Heading(Regex),
    /// Lines `start..=end` (1-based; None: to the end).
    Lines { start: usize, end: Option<usize> },
    /// Between matches of `start` and `end`.
    Between { start: Regex, end: Regex },
}

pub struct Options {
    pub macros: Vec<Macro>,
    pub section: Option<SectionFilter>,
    /// Only edits by these account ids trigger macros.
    pub allow_ids: Option<Vec<String>>,
    /// Only edits by users whose display name matches (a convenience).
    pub user_filter: Option<Regex>,
    /// Kill commands after this long.
    pub timeout: Option<Duration>,
}

// ---- pure helpers ------------------------------------------------------------

/// A JavaScript replacement template (as String.prototype.replace takes it)
/// for one match. `$<name>` stays as written.
pub fn expand_replacement(template: &str, matched: &str, groups: &[&str], offset: usize, input: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let mut take = |s: &str, n: usize| {
            out.push_str(s);
            rest = &after[n..];
        };
        match after.chars().next() {
            Some('$') => take("$", 1),
            Some('&') => take(matched, 1),
            Some('`') => take(&input[..offset], 1),
            Some('\'') => take(&input[offset + matched.len()..], 1),
            Some(d) if d.is_ascii_digit() => {
                let digits: String = after.chars().take_while(char::is_ascii_digit).take(2).collect();
                let n: usize = digits.parse().unwrap();
                if digits.len() == 2 && (n < 1 || n > groups.len()) {
                    let single = (d as u8 - b'0') as usize;
                    if single >= 1 && single <= groups.len() {
                        out.push_str(groups[single - 1]);
                        out.push_str(&digits[1..]);
                    } else {
                        out.push('$');
                        out.push_str(&digits);
                    }
                    rest = &after[2..];
                } else if n < 1 || n > groups.len() {
                    out.push('$');
                    out.push_str(&digits);
                    rest = &after[digits.len()..];
                } else {
                    out.push_str(groups[n - 1]);
                    rest = &after[digits.len()..];
                }
            }
            _ => take("$", 0),
        }
    }
    out.push_str(rest);
    out
}

/// Where macros may apply, as byte ranges.
pub fn sections(doc: &str, filter: Option<&SectionFilter>) -> Vec<(usize, usize)> {
    match filter {
        None => vec![(0, doc.len())],
        Some(SectionFilter::Heading(pattern)) => {
            let heading = Regex::new(r"^(#{1,6})\s").unwrap();
            let mut headings = Vec::new(); // (line start, line, level)
            let mut offset = 0;
            for line in doc.split('\n') {
                if let Some(m) = heading.captures(line) {
                    headings.push((offset, line, m[1].len()));
                }
                offset += line.len() + 1;
            }
            let mut out = Vec::new();
            for (i, (at, line, level)) in headings.iter().enumerate() {
                if !pattern.is_match(line) {
                    continue;
                }
                let start = (at + line.len() + 1).min(doc.len());
                let end = headings[i + 1..].iter().find(|h| h.2 <= *level).map_or(doc.len(), |h| h.0);
                if start < end {
                    out.push((start, end));
                }
            }
            out
        }
        Some(SectionFilter::Lines { start, end }) => {
            let lines: Vec<&str> = doc.split('\n').collect();
            let first = start.saturating_sub(1);
            let last = end.map_or(lines.len() - 1, |e| e.saturating_sub(1).min(lines.len() - 1));
            if first > last || first >= lines.len() {
                return Vec::new();
            }
            let from: usize = lines[..first].iter().map(|l| l.len() + 1).sum();
            let to = from
                + lines[first..=last]
                    .iter()
                    .enumerate()
                    .map(|(k, l)| l.len() + usize::from(first + k < lines.len() - 1))
                    .sum::<usize>();
            vec![(from, to)]
        }
        Some(SectionFilter::Between { start, end }) => {
            let mut out = Vec::new();
            let mut pos = 0;
            while pos <= doc.len() {
                let Some(s) = start.find_at(doc, pos) else { break };
                let Some(e) = end.find_at(doc, s.end()) else {
                    out.push((s.end(), doc.len()));
                    break;
                };
                if s.end() < e.start() {
                    out.push((s.end(), e.start()));
                }
                let mut next = e.end().max(s.end() + usize::from(s.is_empty()));
                while next < doc.len() && !doc.is_char_boundary(next) {
                    next += 1;
                }
                if next <= pos {
                    break;
                }
                pos = next;
            }
            out
        }
    }
}

/// Ranges changed by `op`, after it (UTF-16); deletions give empty ranges.
fn changed_ranges(op: &TextOperation) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut index = 0;
    for o in op.ops() {
        match o {
            Op::Retain(n) => index += n,
            Op::Insert(s) => {
                let len = utf16_len(s);
                out.push((index, index + len));
                index += len;
            }
            Op::Delete(_) => out.push((index, index)),
        }
    }
    out
}

// ---- range tracking ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A match: inserts at its edges fall outside.
    Match,
    /// Where streamed output goes: text inserted there lands before it.
    Point,
    /// Text touched by someone: grows to include adjacent inserts.
    Dirty,
}

#[derive(Clone, Copy)]
struct Range {
    start: usize,
    end: usize,
    kind: Kind,
}

impl Range {
    fn transform(&mut self, op: &TextOperation) {
        match self.kind {
            Kind::Point => {
                self.start = op.transform_position(self.start, true);
                self.end = self.start;
            }
            Kind::Match => {
                self.start = op.transform_position(self.start, true);
                self.end = self.start.max(op.transform_position(self.end, false));
            }
            Kind::Dirty => {
                self.start = op.transform_position(self.start, false);
                self.end = self.start.max(op.transform_position(self.end, true));
            }
        }
    }
}

// ---- commands ------------------------------------------------------------------

struct Cmd {
    line: String,
    env: Vec<(String, String)>,
    stdin: String,
}

fn spawn(cmd: &Cmd) -> std::io::Result<tokio::process::Child> {
    let mut c = tokio::process::Command::from(crate::shell::command(&cmd.line));
    c.envs(cmd.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    c.spawn()
}

async fn sleep_or_forever(timeout: Option<Duration>) {
    match timeout {
        Some(t) => tokio::time::sleep(t).await,
        None => std::future::pending().await,
    }
}

/// Runs a command to the end: its stdout, or why it failed.
async fn run_command(cmd: Cmd, timeout: Option<Duration>) -> Result<String, String> {
    let mut child = spawn(&cmd).map_err(|e| format!("could not start: {e}"))?;
    let mut group = crate::shell::ProcessGroup(child.id());
    let mut stdin = child.stdin.take().unwrap();
    let input = cmd.stdin;
    tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    });
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let read = async {
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let _ = tokio::join!(out.read_to_end(&mut o), err.read_to_end(&mut e));
        let status = child.wait().await;
        (o, e, status)
    };
    let (stdout, stderr, status) = tokio::select! {
        r = read => r,
        _ = sleep_or_forever(timeout) => return Err(format!("timed out after {}s", timeout.unwrap().as_secs_f32())),
    };
    group.0 = None;
    let status = status.map_err(|e| e.to_string())?;
    if !status.success() {
        let code = status.code().map_or("a signal".to_owned(), |c| c.to_string());
        let stderr = String::from_utf8_lossy(&stderr);
        let detail = if stderr.trim().is_empty() { String::new() } else { format!(": {}", stderr.trim()) };
        return Err(format!("failed (exit {code}){detail}"));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

enum Msg {
    /// A command's result for the match at `anchor`.
    Done {
        anchor: u64,
        name: String,
        matched: String,
        result: Result<String, String>,
        trim: bool,
    },
    /// Streamed output.
    Data {
        stream: u64,
        text: String,
    },
    End {
        stream: u64,
        code: Option<i32>,
        stderr: String,
    },
}

/// Runs a streaming command, sending its output (whole lines when
/// `line_buffered`).
async fn stream_command(
    cmd: Cmd,
    id: u64,
    line_buffered: bool,
    timeout: Option<Duration>,
    tx: mpsc::UnboundedSender<Msg>,
) {
    let mut child = match spawn(&cmd) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::End { stream: id, code: None, stderr: format!("could not start: {e}") });
            return;
        }
    };
    let mut group = crate::shell::ProcessGroup(child.id());
    let mut stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        let _ = stdin.write_all(cmd.stdin.as_bytes()).await;
    });
    let mut err = child.stderr.take().unwrap();
    let errors = tokio::spawn(async move {
        let mut e = Vec::new();
        let _ = err.read_to_end(&mut e).await;
        String::from_utf8_lossy(&e).into_owned()
    });
    let mut out = child.stdout.take().unwrap();
    let pump = async {
        let mut buf = [0u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let n = out.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&buf[..n]);
            let cut = if line_buffered {
                pending.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
            } else {
                match std::str::from_utf8(&pending) {
                    Ok(_) => pending.len(),
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    Err(_) => pending.len(),
                }
            };
            if cut > 0 {
                let text: Vec<u8> = pending.drain(..cut).collect();
                let _ = tx.send(Msg::Data { stream: id, text: String::from_utf8_lossy(&text).into_owned() });
            }
        }
        if !pending.is_empty() {
            let _ = tx.send(Msg::Data { stream: id, text: String::from_utf8_lossy(&pending).into_owned() });
        }
        child.wait().await.ok().and_then(|s| s.code())
    };
    let code = tokio::select! {
        c = pump => c,
        _ = sleep_or_forever(timeout) => None,
    };
    if code.is_some() {
        group.0 = None;
    } else {
        group.kill(); // timed out (or killed)
    }
    let stderr = errors.await.unwrap_or_default();
    let _ = tx.send(Msg::End { stream: id, code, stderr });
}

// ---- the engine ------------------------------------------------------------------

struct Stream {
    name: String,
    cursor: u64,
    /// The running marker, with state tracking.
    marker: Option<u64>,
    unsent: String,
}

pub struct Engine {
    options: Options,
    ctx: Context,
    ranges: HashMap<u64, Range>,
    dirty: Vec<u64>,
    in_flight: HashSet<u64>,
    streams: HashMap<u64, Stream>,
    next_id: u64,
    /// Commands and streams still running.
    pending: usize,
    tasks: JoinSet<()>,
    tx: mpsc::UnboundedSender<Msg>,
    rx: mpsc::UnboundedReceiver<Msg>,
    /// Expansions by macro, in the order first seen.
    results: Vec<(String, Vec<Value>)>,
    due: Option<Instant>,
}

const RUNNING: &str = "→";
const DONE: &str = "✓";
const FAILED: &str = "✗";

impl Engine {
    pub fn new(options: Options, ctx: Context) -> Engine {
        let (tx, rx) = mpsc::unbounded_channel();
        Engine {
            options,
            ctx,
            ranges: HashMap::new(),
            dirty: Vec::new(),
            in_flight: HashSet::new(),
            streams: HashMap::new(),
            next_id: 0,
            pending: 0,
            tasks: JoinSet::new(),
            tx,
            rx,
            results: Vec::new(),
            due: None,
        }
    }

    fn note(&self, message: &str) {
        self.ctx.info(&self.ctx.paint("2", &format!("  {message}")));
    }

    fn error(&self, message: &str) {
        eprintln!("{}", self.ctx.paint("31", &format!("  {message}")));
    }

    fn track(&mut self, start: usize, end: usize, kind: Kind) -> u64 {
        self.next_id += 1;
        self.ranges.insert(self.next_id, Range { start, end, kind });
        self.next_id
    }

    fn record(&mut self, name: &str, entry: Value) {
        match self.results.iter_mut().find(|(n, _)| n == name) {
            Some((_, list)) => list.push(entry),
            None => self.results.push((name.to_owned(), vec![entry])),
        }
    }

    /// Replaces `len` UTF-16 units at `at` with `text`.
    fn edit(&mut self, live: &mut AsyncSession, at: usize, len: usize, text: &str) -> hedgesync_core::Result<()> {
        let total = utf16_len(live.text());
        let mut op = TextOperation::new();
        op.retain(at).delete(len).insert(text).retain(total - at - len);
        live.submit(op.clone())?;
        for r in self.ranges.values_mut() {
            r.transform(&op);
        }
        Ok(())
    }

    /// The text of a tracked range now.
    fn text_at(live: &AsyncSession, r: &Range) -> String {
        let t = live.text();
        let s = byte_index(t, r.start).unwrap_or(t.len());
        let e = byte_index(t, r.end).unwrap_or(t.len());
        t[s..e.max(s)].to_owned()
    }

    fn on_remote(&mut self, live: &AsyncSession, watch: bool, client_id: Option<&str>, op: &TextOperation) {
        for r in self.ranges.values_mut() {
            r.transform(op);
        }
        if !watch {
            return;
        }
        let user = client_id.and_then(|id| live.users().find(|u| u.id == id));
        if let Some(ids) = &self.options.allow_ids {
            if !user.and_then(|u| u.user_id.as_ref()).is_some_and(|id| ids.contains(id)) {
                return;
            }
        }
        if let Some(f) = &self.options.user_filter {
            if !f.is_match(user.and_then(|u| u.name.as_deref()).unwrap_or("")) {
                return;
            }
        }
        for (s, e) in changed_ranges(op) {
            let id = self.track(s, e, Kind::Dirty);
            self.dirty.push(id);
        }
        self.due = Some(Instant::now() + DEBOUNCE);
    }

    /// Finds the matches to handle and starts handling them. `all`: every
    /// match (run once), else only those touching dirty ranges.
    fn scan(&mut self, live: &mut AsyncSession, all: bool) -> hedgesync_core::Result<()> {
        let doc = live.text().to_owned();
        let to_byte = |u: usize| byte_index(&doc, u).unwrap_or(doc.len());
        let dirty: Option<Vec<(usize, usize)>> = if all {
            None
        } else {
            let ids = std::mem::take(&mut self.dirty);
            let d: Vec<_> = ids
                .iter()
                .filter_map(|id| self.ranges.remove(id))
                .map(|r| (to_byte(r.start), to_byte(r.end)))
                .collect();
            if d.is_empty() {
                return Ok(());
            }
            Some(d)
        };
        let allowed = sections(&doc, self.options.section.as_ref());
        let busy: Vec<(usize, usize)> = self
            .in_flight
            .iter()
            .filter_map(|id| self.ranges.get(id))
            .map(|r| (to_byte(r.start), to_byte(r.end)))
            .collect();
        // (start, end, macro index, groups)
        let mut candidates: Vec<(usize, usize, usize, Vec<String>)> = Vec::new();
        for (mi, m) in self.options.macros.iter().enumerate() {
            for caps in m.pattern.captures_iter(&doc) {
                let whole = caps.get(0).unwrap();
                let (start, end) = (whole.start(), whole.end());
                if start == end
                    || !allowed.iter().any(|(s, e)| start >= *s && end <= *e)
                    || dirty.as_ref().is_some_and(|d| !d.iter().any(|(s, e)| *s <= end && *e >= start))
                    || busy.iter().any(|(s, e)| *s < end && *e > start)
                {
                    continue;
                }
                if let Action::Exec { streaming: true, track_state: true, .. } = m.action {
                    let rest = &doc[end..];
                    if [RUNNING, DONE, FAILED].iter().any(|mark| rest.starts_with(mark)) {
                        continue; // already handled
                    }
                }
                let groups = caps.iter().skip(1).map(|g| g.map_or("", |g| g.as_str()).to_owned()).collect();
                candidates.push((start, end, mi, groups));
            }
        }
        // Document order; of overlapping matches the earliest (then the first
        // registered) wins.
        candidates.sort_by_key(|c| c.0);
        let mut last_end = 0;
        let mut accepted = Vec::new();
        for c in candidates {
            if c.0 >= last_end {
                last_end = c.1;
                accepted.push(c);
            }
        }
        // Reserve every match before editing: later ones then follow the edits.
        let anchors: Vec<u64> = accepted
            .iter()
            .map(|(start, end, ..)| {
                let anchor = self.track(utf16_len(&doc[..*start]), utf16_len(&doc[..*end]), Kind::Match);
                self.in_flight.insert(anchor);
                anchor
            })
            .collect();
        for ((start, end, mi, groups), anchor) in accepted.into_iter().zip(anchors) {
            // Results list macros in document order, however long commands take.
            let name = &self.options.macros[mi].name;
            if !self.results.iter().any(|(n, _)| n == name) {
                self.results.push((name.clone(), Vec::new()));
            }
            self.dispatch(live, &doc, start, end, mi, groups, anchor)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &mut self,
        live: &mut AsyncSession,
        doc: &str,
        start: usize,
        end: usize,
        mi: usize,
        groups: Vec<String>,
        anchor: u64,
    ) -> hedgesync_core::Result<()> {
        let matched = doc[start..end].to_owned();
        let m = &self.options.macros[mi];
        let name = m.name.clone();
        let timeout = self.options.timeout;
        let refs: Vec<&str> = groups.iter().map(String::as_str).collect();
        let command = |line: &str, env: Vec<(String, String)>, stdin: String| Cmd { line: line.to_owned(), env, stdin };
        let job: Cmd;
        let mut trim = true;
        match &m.action {
            Action::Text(Replacement::Literal(s)) => {
                let s = s.clone();
                return self.apply(live, anchor, &name, &matched, Some(s));
            }
            Action::Text(Replacement::Builtin(b)) => {
                let s = b.value();
                return self.apply(live, anchor, &name, &matched, Some(s));
            }
            Action::Regex(template) => {
                let s = expand_replacement(template, &matched, &refs, start, doc);
                return self.apply(live, anchor, &name, &matched, Some(s));
            }
            Action::Text(Replacement::Command(line)) => {
                self.note(&format!("Text {name}: {line}"));
                job = command(line, Vec::new(), String::new());
            }
            Action::RegexCommand(line) => {
                let mut env = vec![("MATCH".to_owned(), matched.clone())];
                env.extend(groups.iter().enumerate().map(|(i, g)| (format!("GROUP{}", i + 1), g.clone())));
                self.note(&format!("Regex {name}: {line}"));
                job = command(line, env, String::new());
            }
            Action::Block { template } => {
                let content = groups.first().cloned().unwrap_or_default();
                let (line, env) = crate::shell::render_template(
                    template,
                    &[("CONTENT", &content), ("DOC", doc), ("BEFORE", &doc[..start]), ("AFTER", &doc[end..])],
                );
                self.note(&format!("Block {name}: {line}"));
                job = command(&line, env, content);
                trim = false;
            }
            Action::Exec { template, streaming, track_state, line_buffered } => {
                let mut values: Vec<(String, &str)> = vec![
                    ("0".into(), &matched),
                    ("DOC".into(), doc),
                    ("BEFORE".into(), &doc[..start]),
                    ("AFTER".into(), &doc[end..]),
                ];
                values.extend(refs.iter().enumerate().map(|(i, g)| ((i + 1).to_string(), *g)));
                let pairs: Vec<(&str, &str)> = values.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                let (line, env) = crate::shell::render_template(template, &pairs);
                if !*streaming {
                    self.note(&format!("Executing: {line}"));
                    job = command(&line, env, String::new());
                } else {
                    let (track_state, line_buffered) = (*track_state, *line_buffered);
                    self.note(&format!("Streaming: {line}"));
                    return self.start_stream(
                        live,
                        anchor,
                        &name,
                        &matched,
                        command(&line, env, String::new()),
                        track_state,
                        line_buffered,
                    );
                }
            }
        }
        self.pending += 1;
        let tx = self.tx.clone();
        self.tasks.spawn(async move {
            let result = run_command(job, timeout).await;
            let _ = tx.send(Msg::Done { anchor, name, matched, result, trim });
        });
        Ok(())
    }

    /// Puts a result in place of its match, if the match is still there.
    fn apply(
        &mut self,
        live: &mut AsyncSession,
        anchor: u64,
        name: &str,
        matched: &str,
        replacement: Option<String>,
    ) -> hedgesync_core::Result<()> {
        self.in_flight.remove(&anchor);
        let Some(range) = self.ranges.remove(&anchor) else { return Ok(()) };
        let Some(replacement) = replacement.filter(|r| r != matched) else { return Ok(()) };
        if Self::text_at(live, &range) != matched {
            return Ok(()); // edited or removed meanwhile
        }
        self.edit(live, range.start, utf16_len(matched), &replacement)?;
        self.record(name, json!({ "match": matched, "index": range.start, "replacement": replacement }));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_stream(
        &mut self,
        live: &mut AsyncSession,
        anchor: u64,
        name: &str,
        matched: &str,
        cmd: Cmd,
        track_state: bool,
        line_buffered: bool,
    ) -> hedgesync_core::Result<()> {
        self.in_flight.remove(&anchor);
        let Some(range) = self.ranges.remove(&anchor) else { return Ok(()) };
        if Self::text_at(live, &range) != matched {
            return Ok(());
        }
        // Claim the trigger: mark it running, or remove it.
        let (cursor, marker) = if track_state {
            let at = range.end;
            self.edit(live, at, 0, &format!("{RUNNING}\n"))?;
            let len = utf16_len(RUNNING);
            let marker = self.track(at, at + len, Kind::Match);
            (self.track(at + len + 1, at + len + 1, Kind::Point), Some(marker))
        } else {
            self.edit(live, range.start, utf16_len(matched), "")?;
            (self.track(range.start, range.start, Kind::Point), None)
        };
        self.record(name, json!({ "match": matched, "index": range.start, "streaming": true }));
        self.next_id += 1;
        let id = self.next_id;
        self.streams.insert(id, Stream { name: name.to_owned(), cursor, marker, unsent: String::new() });
        self.pending += 1;
        let (tx, timeout) = (self.tx.clone(), self.options.timeout);
        self.tasks.spawn(stream_command(cmd, id, line_buffered, timeout, tx));
        Ok(())
    }

    fn handle(&mut self, live: &mut AsyncSession, msg: Msg) -> hedgesync_core::Result<()> {
        match msg {
            Msg::Done { anchor, name, matched, result, trim } => {
                self.pending -= 1;
                let replacement = match result {
                    Ok(out) => Some(if trim { out.trim().to_owned() } else { out }),
                    Err(e) => {
                        // The trigger stays.
                        self.error(&format!("{name} {e}"));
                        None
                    }
                };
                self.apply(live, anchor, &name, &matched, replacement)
            }
            Msg::Data { stream, text } => {
                let Some(s) = self.streams.get_mut(&stream) else { return Ok(()) };
                s.unsent.push_str(&text);
                let (cursor, unsent) = (s.cursor, s.unsent.clone());
                let Some(at) = self.ranges.get(&cursor).map(|r| r.start) else { return Ok(()) };
                // Not connected right now: keep it for the next chunk.
                if self.edit(live, at, 0, &unsent).is_ok() {
                    self.streams.get_mut(&stream).unwrap().unsent.clear();
                }
                Ok(())
            }
            Msg::End { stream, code, stderr } => {
                self.pending -= 1;
                let Some(s) = self.streams.remove(&stream) else { return Ok(()) };
                if !s.unsent.is_empty() {
                    self.error(&format!(
                        "Streaming macro {}: {} characters of output could not be inserted (disconnected)",
                        s.name,
                        s.unsent.chars().count()
                    ));
                }
                let ok = code == Some(0);
                if !ok && !stderr.trim().is_empty() {
                    let exit = code.map_or("killed".to_owned(), |c| format!("exited with {c}"));
                    self.error(&format!("Streaming macro {} {exit}: {}", s.name, stderr.trim()));
                }
                if let Some(marker) = s.marker.and_then(|m| self.ranges.remove(&m)) {
                    if Self::text_at(live, &marker) == RUNNING {
                        self.edit(live, marker.start, utf16_len(RUNNING), if ok { DONE } else { FAILED })?;
                    }
                }
                self.ranges.remove(&s.cursor);
                self.note(&format!("Stream ended (exit: {})", code.map_or("killed".to_owned(), |c| c.to_string())));
                Ok(())
            }
        }
    }

    /// Expands every match once and waits for the commands; the
    /// expansions.
    pub async fn expand(&mut self, live: &mut AsyncSession, stop: CancellationToken) -> hedgesync_core::Result<Value> {
        self.scan(live, true)?;
        if self.streams.is_empty() && self.pending > 0 {
            self.note("Waiting for commands...");
        } else if !self.streams.is_empty() {
            self.ctx.info(&self.ctx.paint("36", "Waiting for streaming macros to complete..."));
        }
        while self.pending > 0 {
            tokio::select! {
                Some(msg) = self.rx.recv() => self.handle(live, msg)?,
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => self.on_remote(live, false, client_id.as_deref(), &operation),
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                _ = stop.cancelled() => break,
            }
        }
        self.tasks.abort_all();
        live.flush(FLUSH).await?;
        Ok(Value::Array(
            self.results
                .iter()
                .filter(|(_, matches)| !matches.is_empty())
                .map(|(name, matches)| json!({ "macro": name, "matches": matches }))
                .collect(),
        ))
    }

    /// Expands triggers as people type them, until `stop` fires.
    pub async fn watch(&mut self, live: &mut AsyncSession, stop: CancellationToken) -> hedgesync_core::Result<()> {
        loop {
            let due = self.due;
            tokio::select! {
                Some(msg) = self.rx.recv() => self.handle(live, msg)?,
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => self.on_remote(live, true, client_id.as_deref(), &operation),
                    Event::Resynced(_) => {
                        // Edits made while away are not attributed: leave them.
                        for id in std::mem::take(&mut self.dirty) {
                            self.ranges.remove(&id);
                        }
                    }
                    Event::Deleted => break,
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                    self.due = None;
                    self.scan(live, false)?;
                }
                _ = stop.cancelled() => break,
            }
        }
        self.tasks.abort_all();
        let _ = live.flush(FLUSH).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_templates() {
        let input = "say hello world";
        assert_eq!(
            expand_replacement("[$&|$1|$2|$$|$`|$']", "hello world", &["hello", "world"], 4, input),
            "[hello world|hello|world|$|say |]"
        );
        assert_eq!(expand_replacement("$10 $3 $<n> $", "x", &["a"], 0, "x"), "a0 $3 $<n> $");
    }

    #[test]
    fn section_ranges() {
        let doc = "# A\na1\n## Scripts\ns1\ns2\n### Sub\nsub\n## Other\no1";
        let s = sections(doc, Some(&SectionFilter::Heading(Regex::new("Scripts").unwrap())));
        assert_eq!(s.len(), 1);
        assert_eq!(&doc[s[0].0..s[0].1], "s1\ns2\n### Sub\nsub\n");
        let s = sections(doc, Some(&SectionFilter::Lines { start: 2, end: Some(3) }));
        assert_eq!(&doc[s[0].0..s[0].1], "a1\n## Scripts\n");
        let s = sections(doc, Some(&SectionFilter::Lines { start: 9, end: None }));
        assert_eq!(&doc[s[0].0..s[0].1], "o1");
        let doc = "x <!-- M -->in<!-- /M --> y <!-- M -->rest";
        let f = SectionFilter::Between {
            start: Regex::new("<!-- M -->").unwrap(),
            end: Regex::new("<!-- /M -->").unwrap(),
        };
        let s: Vec<&str> = sections(doc, Some(&f)).iter().map(|(a, b)| &doc[*a..*b]).collect();
        assert_eq!(s, ["in", "rest"]);
    }

    #[test]
    fn ranges_follow_edits() {
        let mut op = TextOperation::new();
        op.retain(2).insert("XY").retain(3);
        let mut m = Range { start: 2, end: 5, kind: Kind::Match };
        m.transform(&op);
        assert_eq!((m.start, m.end), (4, 7));
        let mut d = Range { start: 2, end: 2, kind: Kind::Dirty };
        d.transform(&op);
        assert_eq!((d.start, d.end), (2, 4));
        let mut p = Range { start: 2, end: 2, kind: Kind::Point };
        p.transform(&op);
        assert_eq!(p.start, 4);
    }
}
