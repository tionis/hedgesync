//! A shared shell session inside a note.
//!
//! The note holds a fenced code block whose info string is the block name
//! (default `terminal`). Its last line starting with `$` is the prompt:
//!
//! ```text
//! ```terminal
//! $ ls
//! README.md
//! $ █
//! ```
//! ```
//!
//! A collaborator types a command after the prompt and presses Enter (which
//! leaves an empty line before the closing fence). It runs in one
//! long-lived POSIX shell, so `cd`, variables and functions persist; the
//! output streams into the note below the command, then a fresh prompt
//! follows. Multi-line input runs once it ends in an empty line.
//!
//! Anyone whose edits are accepted can run commands as the host user:
//! `allowed` limits this to HedgeDoc account ids, and input touched by
//! anyone else is refused, not run.
//!
//! Tracked positions are UTF-16 units, as operations count them. The
//! terminal's own edits set them explicitly; others' edits move them.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use hedgesync_core::operation::Op;
use hedgesync_core::text::{byte_index, utf16_len};
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{Event, TextOperation};
use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "$ ";
const CLOSED_MARK: &str = "[terminal closed]";
const FLUSH_EVERY: Duration = Duration::from_millis(300);
const DEBOUNCE: Duration = Duration::from_millis(150);
const ACK: Duration = Duration::from_secs(10);

/// A fenced block, by byte offsets.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// Start of the first content line.
    pub content_start: usize,
    /// Start of the closing fence line (the text's length if unclosed).
    pub close_start: usize,
    pub closed: bool,
    pub fence_char: char,
    pub fence_len: usize,
}

/// `line` as a fence: (char, length, rest), up to three spaces in.
fn fence_of(line: &str) -> Option<(char, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.len() - t.trim_start_matches(c).len();
    (n >= 3).then(|| (c, n, &t[n..]))
}

/// The first fenced code block whose info string is `name`.
pub fn find_block(doc: &str, name: &str) -> Option<Block> {
    let mut offset = 0;
    let mut open: Option<(char, usize, usize)> = None; // char, len, content start
    let mut skip: Option<(char, usize)> = None;
    while offset <= doc.len() {
        let end = doc[offset..].find('\n').map_or(doc.len(), |i| offset + i);
        let line = &doc[offset..end];
        let next = end + 1;
        if let Some((c, n)) = open.map(|(c, n, _)| (c, n)).or(skip) {
            let closes = fence_of(line)
                .is_some_and(|(fc, fl, rest)| fc == c && fl >= n && rest.chars().all(|ch| ch == ' ' || ch == '\t'));
            if closes {
                if let Some((c, n, content_start)) = open {
                    return Some(Block {
                        content_start,
                        close_start: offset,
                        closed: true,
                        fence_char: c,
                        fence_len: n,
                    });
                }
                skip = None;
            }
        } else if let Some((c, n, rest)) = fence_of(line) {
            if !(c == '`' && rest.contains('`')) {
                if rest.split_whitespace().next() == Some(name) {
                    open = Some((c, n, next.min(doc.len())));
                } else {
                    skip = Some((c, n));
                }
            }
        }
        offset = next;
    }
    open.map(|(c, n, content_start)| Block {
        content_start,
        close_start: doc.len(),
        closed: false,
        fence_char: c,
        fence_len: n,
    })
}

/// Raw output made safe for the block: no ANSI escapes or control
/// characters, carriage returns applied (a progress bar keeps its last
/// state), and lines that would close the fence defused.
pub fn sanitize(raw: &str, fence_char: char, fence_len: usize) -> String {
    let osc = Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap();
    let csi = Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap();
    let esc = Regex::new(r"\x1b[@-_]").unwrap();
    let text = osc.replace_all(raw, "");
    let text = csi.replace_all(&text, "");
    let text = esc.replace_all(&text, "").replace("\r\n", "\n");
    text.split('\n')
        .map(|line| {
            let line = if line.contains('\r') { line.split('\r').rfind(|p| !p.is_empty()).unwrap_or("") } else { line };
            let line: String = line.chars().filter(|c| !matches!(*c as u32, 0..=8 | 0x0b..=0x1f | 0x7f)).collect();
            if fence_of(&line).is_some_and(|(c, n, _)| c == fence_char && n >= fence_len) {
                format!("\u{200b}{line}")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn default_shell() -> String {
    let bash = ["/bin/bash", "/usr/bin/bash"].iter().any(|p| std::path::Path::new(p).exists());
    if bash { "bash" } else { "sh" }.to_owned()
}

/// Single-quoted for a POSIX shell.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Edited ranges of an operation, before it (UTF-16).
fn touched(op: &TextOperation) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut index = 0;
    for o in op.ops() {
        match o {
            Op::Retain(n) => index += n,
            Op::Insert(_) => out.push((index, index)),
            Op::Delete(n) => {
                out.push((index, index + n));
                index += n;
            }
        }
    }
    out
}

fn u2b(doc: &str, u: usize) -> usize {
    byte_index(doc, u).unwrap_or(doc.len())
}

fn b2u(doc: &str, b: usize) -> usize {
    utf16_len(&doc[..b.min(doc.len())])
}

/// Whether input after a prompt is empty: "$", "$ " and newlines.
fn empty_prompt(input: &str) -> bool {
    let rest = input.strip_prefix('$').map(|r| r.strip_prefix(' ').unwrap_or(r));
    rest.is_some_and(|r| r.chars().all(|c| c == '\n'))
}

#[derive(Clone, Debug)]
pub struct Who {
    pub id: String,
    pub user_id: Option<String>,
    pub name: Option<String>,
}

impl Who {
    pub fn shown(&self) -> &str {
        self.name.as_deref().unwrap_or("anonymous")
    }
}

pub enum Report {
    Command { command: String, user: Option<Who> },
    Done { command: String, code: Option<i32>, duration: Duration, timed_out: bool },
    Refused { command: String, users: Vec<Who> },
    Warning(String),
}

pub struct Options {
    pub block: String,
    pub shell: String,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Account ids that may run commands; None: everyone who can edit.
    pub allowed: Option<Vec<String>>,
    pub timeout: Option<Duration>,
    pub max_output: usize,
}

enum Msg {
    Out(u64, String),
    Err(u64, String),
    Exited(u64),
}

struct Shell {
    generation: u64,
    stdin: ChildStdin,
    group: crate::shell::ProcessGroup,
}

struct Running {
    command: String,
    started: Instant,
    out_start: usize,
    out_end: usize,
    /// What is in the output region now.
    written: String,
    /// Output so far (capped).
    raw: String,
    truncated: bool,
    /// A tail of stdout that may be the start of the end marker.
    pending: String,
    timed_out: bool,
    deadline: Option<Instant>,
}

pub struct Terminal {
    options: Options,
    marker: String,
    shell: Option<Shell>,
    generation: u64,
    tx: mpsc::UnboundedSender<Msg>,
    rx: mpsc::UnboundedReceiver<Msg>,
    running: Option<Running>,
    started: bool,
    /// The active prompt line and closing fence, while idle.
    prompt: Option<usize>,
    fence: Option<usize>,
    /// People not allowed to run commands who edited the current input.
    intruders: Vec<Who>,
    /// The last allowed person who edited the current input.
    author: Option<Who>,
    warned_unclosed: bool,
    due: Option<Instant>,
}

/// Reads a pipe as text, whole characters at a time.
async fn read_text(mut r: impl AsyncRead + Unpin, mut send: impl FnMut(String)) {
    let mut buf = [0u8; 4096];
    let mut pending = Vec::new();
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&buf[..n]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        let text: Vec<u8> = pending.drain(..valid).collect();
        if !text.is_empty() {
            send(String::from_utf8_lossy(&text).into_owned());
        }
    }
    if !pending.is_empty() {
        send(String::from_utf8_lossy(&pending).into_owned());
    }
}

impl Terminal {
    pub fn new(options: Options) -> Result<Terminal, String> {
        if options.block.is_empty() || !options.block.chars().all(|c| c.is_alphanumeric() || "_.+-".contains(c)) {
            return Err(format!("Invalid block name: {}", options.block));
        }
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let marker = format!("__hedgesync_{}__", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let (tx, rx) = mpsc::unbounded_channel();
        Ok(Terminal {
            options,
            marker,
            shell: None,
            generation: 0,
            tx,
            rx,
            running: None,
            started: false,
            prompt: None,
            fence: None,
            intruders: Vec::new(),
            author: None,
            warned_unclosed: false,
            due: None,
        })
    }

    fn block(&self, live: &AsyncSession) -> Option<Block> {
        find_block(live.text(), &self.options.block)
    }

    /// Replaces `len` UTF-16 units at `at` (the terminal's own edit).
    fn edit(live: &mut AsyncSession, at: usize, len: usize, text: &str) {
        let total = utf16_len(live.text());
        if at + len > total {
            return;
        }
        let mut op = TextOperation::new();
        op.retain(at).delete(len).insert(text).retain(total - at - len);
        let _ = live.submit(op);
    }

    fn set_idle(&mut self, prompt: usize, fence: usize) {
        self.prompt = Some(prompt);
        self.fence = Some(fence);
        self.intruders.clear();
        self.author = None;
    }

    /// The last line starting with `$` in the block (byte offset).
    fn last_prompt_line(doc: &str, block: &Block) -> Option<usize> {
        let mut pos = None;
        let mut offset = block.content_start;
        while offset < block.close_start {
            if doc[offset..].starts_with('$') {
                pos = Some(offset);
            }
            match doc[offset..].find('\n') {
                Some(i) => offset += i + 1,
                None => break,
            }
        }
        pos
    }

    /// Creates the block if needed and makes sure it ends in a prompt.
    fn setup_prompt(&mut self, live: &mut AsyncSession, fresh: bool, report: &mut dyn FnMut(Report)) {
        let doc = live.text().to_owned();
        let Some(block) = self.block(live) else {
            let before = if doc.is_empty() || doc.ends_with("\n\n") {
                ""
            } else if doc.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            let text = format!("{before}```{}\n{PROMPT}\n```\n", self.options.block);
            Self::edit(live, utf16_len(&doc), 0, &text);
            if let Some(b) = self.block(live) {
                let t = live.text();
                self.set_idle(b2u(t, b.content_start), b2u(t, b.close_start));
            }
            return;
        };
        if !block.closed {
            if !self.warned_unclosed {
                report(Report::Warning(format!(
                    "The {} block has no closing fence; waiting for it to be fixed",
                    self.options.block
                )));
            }
            self.warned_unclosed = true;
            self.prompt = None;
            self.fence = None;
            return;
        }
        self.warned_unclosed = false;
        let last = Self::last_prompt_line(&doc, &block);
        // On start, input already there is of unknown origin: leave it, start afresh.
        if let Some(l) = last.filter(|l| !fresh || empty_prompt(&doc[*l..block.close_start])) {
            self.set_idle(b2u(&doc, l), b2u(&doc, block.close_start));
            return;
        }
        let at = block.close_start;
        let newline = at > block.content_start && !doc[..at].ends_with('\n');
        let at16 = b2u(&doc, at);
        Self::edit(live, at16, 0, &format!("{}{PROMPT}\n", if newline { "\n" } else { "" }));
        let p = at16 + usize::from(newline);
        self.set_idle(p, p + utf16_len(PROMPT) + 1);
    }

    fn close_prompt(&mut self, live: &mut AsyncSession) {
        let doc = live.text().to_owned();
        let Some(block) = self.block(live).filter(|b| b.closed) else { return };
        let prompt = match self.prompt {
            Some(p) => Some(u2b(&doc, p)),
            None => Self::last_prompt_line(&doc, &block),
        };
        let Some(prompt) = prompt.filter(|p| *p >= block.content_start && *p <= block.close_start) else { return };
        let input = &doc[prompt..block.close_start];
        if empty_prompt(input) {
            Self::edit(live, b2u(&doc, prompt), utf16_len(input), &format!("{CLOSED_MARK}\n"));
        } else {
            Self::edit(live, b2u(&doc, block.close_start), 0, &format!("{CLOSED_MARK}\n"));
        }
        self.prompt = None;
        self.fence = None;
    }

    fn is_allowed(&self, user: Option<&Who>) -> bool {
        match &self.options.allowed {
            None => true,
            Some(ids) => user.and_then(|u| u.user_id.as_ref()).is_some_and(|id| ids.contains(id)),
        }
    }

    fn on_remote(&mut self, user: Option<Who>, client_id: Option<&str>, op: &TextOperation) {
        if let (Some(start), Some(end)) = (self.prompt, self.fence) {
            if touched(op).iter().any(|(s, e)| *e >= start && *s <= end) {
                if self.is_allowed(user.as_ref()) {
                    self.author = user;
                } else {
                    let who = user.unwrap_or_else(|| Who {
                        id: client_id.unwrap_or("unknown").to_owned(),
                        user_id: None,
                        name: None,
                    });
                    if !self.intruders.iter().any(|w| w.id == who.id) {
                        self.intruders.push(who);
                    }
                }
            }
        }
        self.prompt = self.prompt.map(|p| op.transform_position(p, false));
        self.fence = self.fence.map(|f| op.transform_position(f, true));
        if let Some(r) = &mut self.running {
            r.out_start = op.transform_position(r.out_start, false);
            r.out_end = r.out_start.max(op.transform_position(r.out_end, true));
        } else {
            self.due = Some(Instant::now() + DEBOUNCE);
        }
    }

    /// Looks at the prompt and runs what was submitted.
    async fn check(&mut self, live: &mut AsyncSession, report: &mut dyn FnMut(Report)) {
        for _ in 0..3 {
            if !self.started || self.running.is_some() {
                return;
            }
            let doc = live.text().to_owned();
            let block = self.block(live);
            let prompt = self.prompt.map(|p| u2b(&doc, p));
            let ok = match (&block, prompt) {
                (Some(b), Some(p)) => {
                    b.closed
                        && p >= b.content_start
                        && p < b.close_start
                        && doc[p..].starts_with('$')
                        && (p == 0 || doc[..p].ends_with('\n'))
                }
                _ => false,
            };
            if !ok {
                // Someone restructured the block: find (or make) the prompt again.
                let (intruders, author) = (std::mem::take(&mut self.intruders), self.author.take());
                self.setup_prompt(live, false, report);
                if self.prompt.is_none() {
                    return;
                }
                self.intruders = intruders;
                self.author = author;
                continue;
            }
            let (block, p) = (block.unwrap(), prompt.unwrap());
            self.fence = Some(b2u(&doc, block.close_start));
            let input = &doc[p + 1..block.close_start];
            if !input.ends_with("\n\n") {
                return;
            }
            let command = input.strip_prefix(' ').unwrap_or(input).trim_end().to_owned();
            let (p16, region) = (b2u(&doc, p), utf16_len(&doc[p..block.close_start]));
            if command.is_empty() {
                Self::edit(live, p16, region, &format!("{PROMPT}\n"));
                self.set_idle(p16, p16 + utf16_len(PROMPT) + 1);
                return;
            }
            if !self.intruders.is_empty() {
                let users = std::mem::take(&mut self.intruders);
                let names: Vec<&str> = users.iter().map(Who::shown).collect();
                let notice = format!("[refused: edited by {}, who may not run commands here]", names.join(", "));
                let text = format!("{PROMPT}{command}\n{notice}\n{PROMPT}\n");
                Self::edit(live, p16, region, &text);
                let next = p16 + utf16_len(&text) - utf16_len(PROMPT) - 1;
                self.set_idle(next, next + utf16_len(PROMPT) + 1);
                report(Report::Refused { command, users });
                return;
            }
            self.run_command(live, p16, region, command, report).await;
            return;
        }
    }

    fn ensure_shell(&mut self, report: &mut dyn FnMut(Report)) -> bool {
        if self.shell.is_some() {
            return true;
        }
        let mut cmd = tokio::process::Command::new(&self.options.shell);
        cmd.env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .envs(self.options.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(d) = &self.options.cwd {
            cmd.current_dir(d);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                report(Report::Warning(format!("Shell {} failed: {e}", self.options.shell)));
                return false;
            }
        };
        self.generation += 1;
        let generation = self.generation;
        let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let group = crate::shell::ProcessGroup(child.id());
        let stdin = child.stdin.take().unwrap();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let (t1, t2) = (tx.clone(), tx.clone());
            tokio::join!(
                read_text(out, |s| {
                    let _ = t1.send(Msg::Out(generation, s));
                }),
                read_text(err, |s| {
                    let _ = t2.send(Msg::Err(generation, s));
                })
            );
            let _ = child.wait().await;
            let _ = tx.send(Msg::Exited(generation));
        });
        self.shell = Some(Shell { generation, stdin, group });
        true
    }

    fn kill_shell(&mut self) {
        if let Some(mut s) = self.shell.take() {
            s.group.kill_hard();
        }
    }

    async fn run_command(
        &mut self,
        live: &mut AsyncSession,
        p16: usize,
        region: usize,
        command: String,
        report: &mut dyn FnMut(Report),
    ) {
        let header = format!("{PROMPT}{command}\n");
        Self::edit(live, p16, region, &header);
        let out_start = p16 + utf16_len(&header);
        self.prompt = None;
        self.fence = None;
        report(Report::Command { command: command.clone(), user: self.author.clone() });
        self.running = Some(Running {
            command: command.clone(),
            started: Instant::now(),
            out_start,
            out_end: out_start,
            written: String::new(),
            raw: String::new(),
            truncated: false,
            pending: String::new(),
            timed_out: false,
            deadline: self.options.timeout.map(|t| Instant::now() + t),
        });
        if !self.ensure_shell(report) {
            if let Some(done) = self.finish(live, None, "[the shell could not be started]") {
                report(done);
            }
            return;
        }
        let line = format!(
            "command eval {} </dev/null 2>&1; printf '\\n%s:%s\\n' '{}' \"$?\"\n",
            sh_quote(&command),
            self.marker
        );
        let shell = self.shell.as_mut().unwrap();
        if shell.stdin.write_all(line.as_bytes()).await.is_err() {
            // The shell is gone; its exit message finishes the command.
        }
    }

    fn append(&mut self, text: &str) {
        let cap = self.options.max_output * 2;
        let Some(r) = &mut self.running else { return };
        if text.is_empty() {
            return;
        }
        // Some slack beyond max_output: carriage returns can shrink what is shown.
        let have = r.raw.chars().count();
        let add = text.chars().count();
        if have + add > cap {
            r.raw.extend(text.chars().take(cap.saturating_sub(have)));
            r.truncated = true;
        } else {
            r.raw.push_str(text);
        }
    }

    fn on_stdout(&mut self, live: &mut AsyncSession, data: &str) -> Option<Report> {
        let r = self.running.as_mut()?;
        r.pending.push_str(data);
        let end_re = Regex::new(&format!(r"\n{}:(\d+)\n", regex::escape(&self.marker))).unwrap();
        if let Some(c) = end_re.captures(&r.pending) {
            let before = r.pending[..c.get(0).unwrap().start()].to_owned();
            let code: i32 = c[1].parse().unwrap_or(-1);
            r.pending.clear();
            self.append(&before);
            return self.finish(live, Some(code), "");
        }
        // Hold back a tail that could be the start of the end marker.
        let marker = format!("\n{}:", self.marker);
        let pending = r.pending.clone();
        let mut keep = 0;
        let chars: Vec<(usize, char)> = pending.char_indices().collect();
        let max = chars.len().min(marker.len() + 12);
        for n in (1..=max).rev() {
            let tail = &pending[chars[chars.len() - n].0..];
            let digits = tail.strip_prefix(marker.as_str()).is_some_and(|d| d.chars().all(|c| c.is_ascii_digit()));
            if marker.starts_with(tail) || digits {
                keep = tail.len();
                break;
            }
        }
        let (out, rest) = pending.split_at(pending.len() - keep);
        self.running.as_mut().unwrap().pending = rest.to_owned();
        self.append(out);
        None
    }

    /// Brings the output region up to date with the output so far.
    fn flush_output(&mut self, live: &mut AsyncSession, last: bool, trailer: &str) {
        let block = self.block(live);
        let max = self.options.max_output;
        let Some(r) = &mut self.running else { return };
        let (fc, fl) = block.as_ref().map_or(('`', 3), |b| (b.fence_char, b.fence_len));
        let mut text = sanitize(&r.raw, fc, fl);
        let mut truncated = r.truncated;
        if text.chars().count() > max {
            let limit = text.char_indices().nth(max).map_or(text.len(), |(i, _)| i);
            let cut = text[..limit].rfind('\n').filter(|c| *c > 0).map_or(limit, |c| c + 1);
            text.truncate(cut);
            truncated = true;
        }
        if truncated {
            if !(text.is_empty() || text.ends_with('\n')) {
                text.push('\n');
            }
            text.push_str("[output truncated]");
        }
        // End on a line break, so a partial line never runs into the fence.
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if last && !trailer.is_empty() {
            text.push_str(trailer);
            text.push('\n');
        }
        if text == r.written {
            return;
        }
        let common: usize =
            text.chars().zip(r.written.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
        let from = r.out_start + utf16_len(&text[..common]);
        let total = utf16_len(live.text());
        if from > total || r.out_end < from || r.out_end > total {
            return;
        }
        Self::edit(live, from, r.out_end - from, &text[common..]);
        r.out_end = r.out_start + utf16_len(&text);
        r.written = text;
    }

    fn finish(&mut self, live: &mut AsyncSession, code: Option<i32>, note: &str) -> Option<Report> {
        self.running.as_ref()?;
        let trailer = if !note.is_empty() {
            note.to_owned()
        } else if let Some(c) = code.filter(|c| *c != 0) {
            format!("[exit {c}]")
        } else {
            String::new()
        };
        self.flush_output(live, true, &trailer);
        let r = self.running.take().unwrap();
        if self.started {
            let at = r.out_end.min(utf16_len(live.text()));
            Self::edit(live, at, 0, &format!("{PROMPT}\n"));
            self.set_idle(at, at + utf16_len(PROMPT) + 1);
            // Input may have arrived meanwhile.
            self.due = Some(Instant::now() + DEBOUNCE);
        }
        Some(Report::Done { command: r.command, code, duration: r.started.elapsed(), timed_out: r.timed_out })
    }

    fn handle(&mut self, live: &mut AsyncSession, msg: Msg, report: &mut dyn FnMut(Report)) {
        let current = self.shell.as_ref().map(|s| s.generation);
        match msg {
            Msg::Out(g, s) if Some(g) == current => {
                if let Some(done) = self.on_stdout(live, &s) {
                    report(done);
                }
            }
            // The commands' stderr is merged into stdout; this is the shell's own.
            Msg::Err(g, s) if Some(g) == current => {
                if self.running.is_some() {
                    self.append(&s);
                } else {
                    report(Report::Warning(s.trim_end().to_owned()));
                }
            }
            Msg::Exited(g) if Some(g) == current => {
                self.shell = None;
                if let Some(r) = &mut self.running {
                    let p = std::mem::take(&mut r.pending);
                    let why = if r.timed_out {
                        format!(
                            "[timed out after {}s; started a new shell]",
                            self.options.timeout.map_or(0.0, |t| t.as_secs_f64())
                        )
                    } else {
                        "[shell exited; the next command starts a new one]".to_owned()
                    };
                    self.append(&p);
                    if let Some(done) = self.finish(live, None, &why) {
                        report(done);
                    }
                }
            }
            _ => {}
        }
    }

    /// Runs the terminal until `stop` fires or the note is deleted.
    pub async fn run(
        &mut self,
        live: &mut AsyncSession,
        stop: CancellationToken,
        report: &mut dyn FnMut(Report),
    ) -> hedgesync_core::Result<bool> {
        self.started = true;
        self.setup_prompt(live, true, report);
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        let deleted = loop {
            let due = self.due;
            let deadline = self.running.as_ref().and_then(|r| r.deadline.filter(|_| !r.timed_out));
            let running = self.running.is_some();
            tokio::select! {
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => {
                        let user = client_id.as_ref().and_then(|id| live.users().find(|u| &u.id == id)).map(|u| Who {
                            id: u.id.clone(),
                            user_id: u.user_id.clone(),
                            name: u.name.clone(),
                        });
                        self.on_remote(user, client_id.as_deref(), &operation);
                    }
                    Event::Resynced(_) => self.due = Some(Instant::now() + DEBOUNCE),
                    Event::Deleted => break true,
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                Some(msg) = self.rx.recv() => self.handle(live, msg, report),
                _ = tick.tick(), if running => self.flush_output(live, false, ""),
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    if let Some(r) = &mut self.running {
                        r.timed_out = true;
                    }
                    if let Some(s) = &mut self.shell {
                        s.group.kill_hard();
                    }
                }
                _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                    self.due = None;
                    self.check(live, report).await;
                }
                _ = stop.cancelled() => break false,
            }
        };
        self.started = false;
        if let Some(done) = self.finish(live, None, "[interrupted]") {
            report(done);
        }
        if !deleted {
            self.close_prompt(live);
        }
        self.kill_shell();
        let _ = live.flush(ACK).await;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_blocks() {
        let doc = "x\n```sh\n$ no\n```\n~~~~ terminal extra\n$ ls\n~~~~\n";
        let b = find_block(doc, "terminal").unwrap();
        assert!(b.closed);
        assert_eq!(&doc[b.content_start..b.close_start], "$ ls\n");
        assert_eq!((b.fence_char, b.fence_len), ('~', 4));
        let open = "```terminal\n$ a\n";
        let b = find_block(open, "terminal").unwrap();
        assert!(!b.closed);
        assert_eq!(b.close_start, open.len());
        assert!(find_block("```terminal`x\n```\n", "terminal").is_none());
    }

    #[test]
    fn sanitizes_output() {
        let raw = "\x1b[31mred\x1b[0m\n10%\r50%\r100%\n```\nbell\x07\r\n\x1b]0;title\x07ok";
        assert_eq!(sanitize(raw, '`', 3), "red\n100%\n\u{200b}```\nbell\nok");
    }

    #[test]
    fn empty_prompts() {
        assert!(empty_prompt("$ \n\n") && empty_prompt("$") && empty_prompt("$\n"));
        assert!(!empty_prompt("$ ls\n"));
    }
}
