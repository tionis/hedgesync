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

/// Whether `text` mentions `@name` (not inside a word or another mention).
fn mentions(text: &str, name: &str) -> bool {
    let lower = text.to_lowercase();
    let needle = format!("@{}", name.to_lowercase());
    lower.match_indices(&needle).any(|(i, m)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + m.len()..].chars().next();
        before.is_none_or(|c| !is_word(c) && c != '@') && after.is_none_or(|c| !is_word(c) && c != '-')
    })
}

fn is_reply(text: &str, name: &str) -> bool {
    let Some(rest) = text.strip_prefix('>') else { return false };
    let rest = rest.trim_start().to_lowercase();
    rest.starts_with(&format!("**{}:**", name.to_lowercase()))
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

/// Who answers: an agent run for each request, or someone outside (the MCP
/// channel hands requests to the agent session it serves).
pub enum Responder {
    Agent(Agent),
    External { asks: mpsc::UnboundedSender<Ask>, timeout: Duration },
}

/// A request handed to an external responder. Send the reply into
/// `chunks` (each chunk replaces the last: interim text, then the answer),
/// then the outcome into `done`.
pub struct Ask {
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
    /// Who may ask (lower-case display names); None: everyone who can edit.
    pub allow: Option<Vec<String>>,
    /// Also answer requests already in the note at start.
    pub answer_existing: bool,
    /// How often the reply is updated while the answer streams.
    pub update: Duration,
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
    /// Someone deleted the reply while it was written.
    Cancelled,
    AgentError(String),
}

/// A recent insertion by someone else, in UTF-16 units of the current text.
struct Span {
    start: usize,
    end: usize,
    user: Option<String>,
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
    spans: Vec<Span>,
    due: Option<Instant>,
    seq: u64,
}

const FLUSH: Duration = Duration::from_secs(10);

impl Assistant {
    pub fn new(options: Options) -> Self {
        Assistant { options, ignored: HashSet::new(), spans: Vec::new(), due: None, seq: 0 }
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

    /// Replaces the text, keeping the author spans in place.
    fn replace(&mut self, live: &mut AsyncSession, text: &str) -> hedgesync_core::Result<()> {
        let op = hedgesync_core::diff::diff(live.text(), text);
        self.transform_spans(&op);
        live.submit(op)
    }

    fn transform_spans(&mut self, op: &TextOperation) {
        for s in &mut self.spans {
            s.start = op.transform_position(s.start, false);
            s.end = op.transform_position(s.end, false);
        }
    }

    fn on_remote(&mut self, user: Option<String>, op: &TextOperation) {
        self.transform_spans(op);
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
        if self.spans.len() > 500 {
            self.spans.drain(..self.spans.len() - 500);
        }
    }

    /// Who last typed in [start, end) (UTF-16 units).
    fn author_of(&self, start: usize, end: usize) -> Option<String> {
        self.spans.iter().rev().find(|s| s.end > start && s.start < end).and_then(|s| s.user.clone())
    }

    /// Writes the reply; false when it is gone (someone deleted it).
    fn write(&mut self, live: &mut AsyncSession, marker: &str, text: &str, done: bool) -> bool {
        let current = live.text().to_owned();
        let Some((start, end)) = reply_range(&current, marker) else { return false };
        let reply = format_reply(&self.options.name, text, if done { "" } else { marker });
        let next = format!("{}{reply}{}", &current[..start], &current[end..]);
        if self.replace(live, &next).is_err() {
            return false;
        }
        let _ = live.set_cursor(Some(Cursor::from_offset(live.text(), start + reply.len())));
        true
    }

    /// Takes the next request, if any: claims it and starts the agent.
    async fn check(
        &mut self,
        live: &mut AsyncSession,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<Option<Answering>> {
        if !live.can_edit() {
            return Ok(None);
        }
        let doc = live.text().to_owned();
        let Some(request) =
            find_requests(&doc, &self.trigger()).into_iter().find(|r| !r.answered && !self.ignored.contains(&r.text))
        else {
            return Ok(None);
        };
        let user = self.author_of(utf16_len(&doc[..request.start]), utf16_len(&doc[..request.end]));
        if let Some(allow) = &self.options.allow {
            if !user.as_ref().is_some_and(|u| allow.contains(&u.to_lowercase())) {
                self.ignored.insert(request.text.clone());
                report(Report::Refused { request: request.text, user });
                self.schedule();
                return Ok(None);
            }
        }
        self.seq += 1;
        let marker = format!("<!-- hedgesync:{}:{} --> ", std::process::id(), self.seq);
        let placeholder = format_reply(&self.options.name, "_…_", &marker);
        self.replace(live, &with_placeholder(&doc, request.end, &placeholder))?;
        live.flush(FLUSH).await?;
        report(Report::Asked { request: request.text.clone(), user: user.clone() });

        let mut req = AgentRequest {
            note: live.text().to_owned(),
            url: self.options.url.clone(),
            request: request.text.clone(),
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
            Responder::External { asks, timeout } => {
                let (done, outcome) = tokio::sync::oneshot::channel();
                let ask = Ask { request: req.request, user: req.user, chunks: tx, done };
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
        Ok(Some(Answering {
            marker,
            request: request.text,
            user,
            text: String::new(),
            last_write: Instant::now(),
            replace: matches!(self.options.responder, Responder::External { .. }),
            chunks,
            task,
            cancel,
        }))
    }

    /// Runs until `stop` fires or the note goes away.
    pub async fn run(
        &mut self,
        live: &mut AsyncSession,
        stop: CancellationToken,
        report: &mut (dyn FnMut(Report) + Send),
    ) -> hedgesync_core::Result<Ended> {
        if self.options.answer_existing {
            self.schedule();
        } else {
            for r in find_requests(live.text(), &self.trigger()) {
                if !r.answered {
                    self.ignored.insert(r.text);
                }
            }
        }
        let mut answering: Option<Answering> = None;
        let ended = loop {
            let due = self.due;
            tokio::select! {
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => {
                        let user = client_id
                            .as_ref()
                            .and_then(|id| live.users().find(|u| &u.id == id))
                            .and_then(|u| u.name.clone());
                        self.on_remote(user, &operation);
                        if answering.is_none() {
                            self.schedule();
                        }
                    }
                    Event::Resynced(_) => {
                        self.spans.clear();
                        self.schedule();
                    }
                    Event::Deleted => break Ended::Deleted,
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() && answering.is_none() => {
                    self.due = None;
                    answering = self.check(live, report).await?;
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
                _ = stop.cancelled() => break Ended::Stopped,
            }
        };
        // Don't leave a placeholder behind.
        if let Some(a) = answering.take() {
            a.cancel.cancel();
            let text = format!("{}{}_(stopped)_", a.text, if a.text.trim().is_empty() { "" } else { "\n\n" });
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
        let doc = "# Plan\n\n@claude summarise\nthis\n\n> **claude:** done\n\nmail@claude.com\n\n```\n@claude in code\n\n```\n\nAsk @Claude-bot or @CLAUDE again";
        let r = find_requests(doc, &Trigger::mention("claude"));
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].text, "@claude summarise\nthis");
        assert!(r[0].answered);
        assert_eq!(&doc[r[0].start..r[0].end], r[0].text);
        assert_eq!(r[1].text, "Ask @Claude-bot or @CLAUDE again");
        assert!(!r[1].answered);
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
}
