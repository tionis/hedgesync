//! Commands on a live session that read and write a note's text.

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Args;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::session::NoteInfo;
use hedgesync_core::text::{byte_index, utf16_len};
use hedgesync_core::TextOperation;
use regex::{NoExpand, Regex, RegexBuilder};
use serde_json::{json, Value};

use crate::context::{input, iso_time, note_arg, output, read_file, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};

/// Print a note's current text (live, including edits not yet saved)
#[derive(Args)]
#[command(after_help = "With --authors, the text is coloured by who wrote it (a legend goes to stderr);
with --json, the spans come as a list. HedgeDoc sends authorship when the
note is opened, so edits made since then are not attributed yet.

EXAMPLES:
  hedgesync get https://md.example.com/abc123 > note.md
  hedgesync get https://md.example.com/abc123 -o backup.md
  hedgesync get https://md.example.com/abc123 --authors --json")]
pub struct Get {
    /// The note's URL
    url: String,
    /// Write the text to a file instead of stdout
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Show who wrote which part
    #[arg(short = 'A', long)]
    authors: bool,
}

impl Get {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let live = ctx.open(&note)?;
        let text = live.text();
        if self.authors {
            return print_authorship(ctx, live.note_info(), text, self.output.as_ref());
        }
        if ctx.json {
            let data = json!({ "content": text, "revision": live.revision() });
            return json_or_file(ctx, data, self.output.as_ref());
        }
        if self.output.is_none() {
            write_text(text);
            return Ok(());
        }
        output(ctx, self.output.as_ref(), text.as_bytes())
    }
}

/// Text to stdout; a final newline is added only on a terminal.
fn write_text(text: &str) {
    print!("{text}");
    if std::io::stdout().is_terminal() && !text.ends_with('\n') {
        println!();
    }
}

/// `data` as the JSON result, or pretty-printed into `file`.
fn json_or_file(ctx: &Context, data: Value, file: Option<&PathBuf>) -> Result<()> {
    match file {
        Some(_) => {
            let mut data = data;
            data["success"] = Value::Bool(true);
            output(ctx, file, serde_json::to_string_pretty(&data).unwrap_or_default().as_bytes())
        }
        None => {
            ctx.result(data, || {});
            Ok(())
        }
    }
}

/// The part of `text` from UTF-16 offset `start` to `end`, clamped to it.
pub fn slice_utf16(text: &str, start: usize, end: usize) -> &str {
    let at = |u: usize| byte_index(text, u).unwrap_or(text.len());
    let (a, b) = (at(start), at(end.max(start)));
    &text[a..b.max(a)]
}

fn print_authorship(ctx: &Context, info: &NoteInfo, text: &str, file: Option<&PathBuf>) -> Result<()> {
    let name_of = |id: &Option<String>| {
        id.as_ref()
            .and_then(|id| info.authors.iter().find(|a| &a.user_id == id))
            .map(|a| a.name.clone())
            .unwrap_or_else(|| "Anonymous".into())
    };
    if ctx.json {
        let authors: serde_json::Map<String, Value> = info
            .authors
            .iter()
            .map(|a| (a.user_id.clone(), json!({ "name": a.name, "color": a.color, "photo": a.photo })))
            .collect();
        let spans: Vec<Value> = info
            .authorship
            .iter()
            .map(|s| {
                json!({
                    "userId": s.user_id,
                    "author": s.user_id.as_ref().map(|_| name_of(&s.user_id)),
                    "start": s.start,
                    "end": s.end,
                    "text": slice_utf16(text, s.start, s.end),
                    "createdAt": s.created.map(iso_time),
                    "updatedAt": s.updated.map(iso_time),
                })
            })
            .collect();
        return json_or_file(ctx, json!({ "content": text, "authors": authors, "authorship": spans }), file);
    }
    if file.is_some() {
        return output(ctx, file, text.as_bytes());
    }
    // Text coloured by author (gaps between spans uncoloured), legend on stderr.
    const PALETTE: [&str; 5] = ["36", "33", "35", "32", "34"];
    let mut colors: Vec<Option<String>> = Vec::new();
    let mut out = String::new();
    let mut pos = 0;
    for span in &info.authorship {
        if span.start > pos {
            out.push_str(slice_utf16(text, pos, span.start));
        }
        let index = colors.iter().position(|c| c == &span.user_id).unwrap_or_else(|| {
            colors.push(span.user_id.clone());
            colors.len() - 1
        });
        out.push_str(
            &ctx.paint_stdout(PALETTE[index % PALETTE.len()], slice_utf16(text, span.start.max(pos), span.end)),
        );
        pos = pos.max(span.end);
    }
    out.push_str(slice_utf16(text, pos, usize::MAX));
    if !ctx.quiet {
        eprintln!("{}", ctx.paint("1", "=== Authors ==="));
        for (i, id) in colors.iter().enumerate() {
            eprintln!("{}", ctx.paint(PALETTE[i % PALETTE.len()], &format!("█ {}", name_of(id))));
        }
        eprintln!();
    }
    write_text(&out);
    Ok(())
}

/// Text from an argument, a file or stdin.
#[derive(Args)]
struct TextInput {
    /// Read the text from a file (otherwise the arguments, else stdin)
    #[arg(short, long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// The text (several arguments are joined with spaces; put text that
    /// starts with - after --)
    text: Vec<String>,
}

impl TextInput {
    fn read(&self) -> Result<String> {
        input(self.file.as_ref(), &self.text)
    }
}

/// Replace a note's text (sent as a minimal edit, so cursors survive)
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync set https://md.example.com/abc123 -f document.md
  echo '# Hello' | hedgesync set https://md.example.com/abc123")]
pub struct Set {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Set {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        // Read the input first, so a slow pipe can't time out the session.
        let text = self.input.read()?;
        let mut live = ctx.open_for_edit(&note)?;
        let previous = utf16_len(live.text());
        let changed = live.text() != text;
        live.set_text(&text)?;
        finish(ctx, &mut live, "set", changed, json!({ "previousLength": previous }), "Note updated")
    }
}

/// Add text at the end of a note (on a new line)
#[derive(Args)]
#[command(after_help = "The text starts on a new line unless the note is empty or already ends with one.

EXAMPLES:
  hedgesync append https://md.example.com/abc123 '- [ ] buy milk'
  date | hedgesync append https://md.example.com/abc123")]
pub struct Append {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Append {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let text = self.input.read()?;
        let mut live = ctx.open_for_edit(&note)?;
        let doc = live.text();
        let sep = if doc.is_empty() || doc.ends_with('\n') { "" } else { "\n" };
        let at = utf16_len(doc);
        insert(ctx, &mut live, "append", at, &format!("{sep}{text}"), "Text appended")
    }
}

/// Add text at the start of a note (as its own line)
#[derive(Args)]
#[command(after_help = "A newline is added after the text unless it ends with one.

EXAMPLES:
  hedgesync prepend https://md.example.com/abc123 'Updated daily.'
  hedgesync prepend https://md.example.com/abc123 -f header.md")]
pub struct Prepend {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Prepend {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let mut text = self.input.read()?;
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let mut live = ctx.open_for_edit(&note)?;
        insert(ctx, &mut live, "prepend", 0, &text, "Text prepended")
    }
}

/// Insert text at a character position
#[derive(Args)]
#[command(after_help = "Positions count UTF-16 code units, as HedgeDoc does (most characters are one;
emoji are two).

EXAMPLES:
  hedgesync insert https://md.example.com/abc123 0 'Start: '
  hedgesync insert https://md.example.com/abc123 100 -f snippet.md")]
pub struct Insert {
    /// The note's URL
    url: String,
    /// Where to insert (0 is the start)
    position: usize,
    #[command(flatten)]
    input: TextInput,
}

impl Insert {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let text = self.input.read()?;
        let mut live = ctx.open_for_edit(&note)?;
        let len = utf16_len(live.text());
        if self.position > len {
            return Err(CliError::new(format!(
                "Position {} is past the end of the note (length {len})",
                self.position
            )));
        }
        if byte_index(live.text(), self.position).is_none() {
            return Err(CliError::new(format!("Position {} is inside a character (an emoji, say)", self.position)));
        }
        let message = format!("Inserted at position {}", self.position);
        insert(ctx, &mut live, "insert", self.position, &text, &message)
    }
}

fn insert(ctx: &Context, live: &mut LiveSession, action: &str, at: usize, text: &str, message: &str) -> Result<()> {
    let len = utf16_len(live.text());
    let mut op = TextOperation::new();
    op.retain(at).insert(text).retain(len - at);
    live.submit(op)?;
    let extra = json!({ "position": at, "inserted": utf16_len(text) });
    finish(ctx, live, action, !text.is_empty(), extra, message)
}

/// Search and replace in a note
#[derive(Args)]
#[command(after_help = "Without --regex the search is literal text and the replacement is used as is.
With --regex, the replacement can refer to groups: $1, $<name>, $& (the whole
match), $$ (a dollar sign).

EXAMPLES:
  hedgesync replace https://md.example.com/abc123 old new
  hedgesync replace https://md.example.com/abc123 '\\d+' NUM --regex --all
  hedgesync replace https://md.example.com/abc123 todo TODO --all --flags i")]
pub struct Replace {
    /// The note's URL
    url: String,
    /// What to search for
    search: String,
    /// What to put instead (default: nothing, i.e. delete the matches)
    #[arg(default_value = "")]
    replacement: String,
    /// Treat the search as a regular expression
    #[arg(short, long)]
    regex: bool,
    /// Replace every match, not just the first (also --global)
    #[arg(short, long, alias = "global")]
    all: bool,
    /// Regular expression flags: i (ignore case), m (^ and $ match at lines),
    /// s (. matches newlines), g (same as --all)
    #[arg(long, value_name = "FLAGS")]
    flags: Option<String>,
}

impl Replace {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let mut all = self.all;
        let mut builder =
            RegexBuilder::new(&if self.regex { self.search.clone() } else { regex::escape(&self.search) });
        for flag in self.flags.as_deref().unwrap_or("").chars() {
            match flag {
                'i' => builder.case_insensitive(true),
                'm' => builder.multi_line(true),
                's' => builder.dot_matches_new_line(true),
                'g' => {
                    all = true;
                    &mut builder
                }
                'u' => &mut builder,
                other => return Err(CliError::new(format!("Unknown flag '{other}'")).hint("Flags: i, m, s, g")),
            };
        }
        let pattern = builder.build().map_err(|e| CliError::new(format!("Invalid regular expression: {e}")))?;
        let mut live = ctx.open_for_edit(&note)?;
        let doc = live.text().to_owned();
        let limit = if all { usize::MAX } else { 1 };
        let count = pattern.find_iter(&doc).take(limit).count();
        let new = if self.regex {
            replace(&pattern, &doc, limit, &js_replacement(&self.replacement))
        } else {
            replace(&pattern, &doc, limit, NoExpand(&self.replacement))
        };
        live.set_text(&new)?;
        let extra = json!({ "pattern": self.search, "replacement": self.replacement, "count": count });
        finish(ctx, &mut live, "replace", new != doc, extra, &format!("Replaced {count} occurrence(s)"))
    }
}

fn replace<R: regex::Replacer>(pattern: &Regex, doc: &str, limit: usize, rep: R) -> String {
    if limit == usize::MAX {
        pattern.replace_all(doc, rep).into_owned()
    } else {
        pattern.replacen(doc, limit, rep).into_owned()
    }
}

/// A JavaScript replacement string ($1, $&, $<name>, $$) in the regex
/// crate's syntax (${1}, ${0}, ${name}, $$).
fn js_replacement(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                out.push_str("$$");
            }
            Some('&') => {
                chars.next();
                out.push_str("${0}");
            }
            Some(d) if d.is_ascii_digit() => {
                let mut n = String::new();
                while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
                    n.push(d);
                    chars.next();
                    if n.len() == 2 {
                        break;
                    }
                }
                out.push_str(&format!("${{{n}}}"));
            }
            Some('<') => {
                let rest: String = chars.clone().collect();
                match rest.find('>') {
                    Some(end) => {
                        out.push_str(&format!("${{{}}}", &rest[1..end]));
                        for _ in 0..=end {
                            chars.next();
                        }
                    }
                    None => out.push_str("$$"),
                }
            }
            _ => out.push_str("$$"),
        }
    }
    out
}

/// Print or replace one line (counted from 0)
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync line https://md.example.com/abc123 0              # print the first line
  hedgesync line https://md.example.com/abc123 0 '# Title'    # replace it")]
pub struct Line {
    /// The note's URL
    url: String,
    /// Which line (0 is the first)
    number: usize,
    /// Set the line to a file's content (its final newline dropped)
    #[arg(short, long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// The new content (several arguments are joined with spaces)
    content: Vec<String>,
}

impl Line {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let missing = |count: usize| {
            CliError::new(format!("Line {} does not exist", self.number))
                .hint(format!("The note has {count} lines (0 to {}).", count.saturating_sub(1)))
        };
        let new = match &self.file {
            Some(path) => Some(read_file(path)?.strip_suffix('\n').map(str::to_owned).unwrap_or_default()),
            None if !self.content.is_empty() => Some(self.content.join(" ")),
            None => None,
        };
        let Some(new) = new else {
            let live = ctx.open(&note)?;
            let lines: Vec<&str> = live.text().split('\n').collect();
            let line = lines.get(self.number).ok_or_else(|| missing(lines.len()))?;
            let line = line.strip_suffix('\r').unwrap_or(line);
            ctx.result(json!({ "action": "get-line", "line": self.number, "content": line }), || write_text(line));
            return Ok(());
        };
        let mut live = ctx.open_for_edit(&note)?;
        let doc = live.text();
        let mut lines: Vec<&str> = doc.split('\n').collect();
        let count = lines.len();
        let old = lines.get_mut(self.number).ok_or_else(|| missing(count))?;
        let cr = if old.ends_with('\r') { "\r" } else { "" };
        let replaced = format!("{new}{cr}");
        *old = &replaced;
        let text = lines.join("\n");
        let changed = text != doc;
        live.set_text(&text)?;
        let message = format!("Line {} updated", self.number);
        finish(ctx, &mut live, "set-line", changed, json!({ "line": self.number }), &message)
    }
}

/// Wait until the server has the edit, then report.
fn finish(
    ctx: &Context,
    live: &mut LiveSession,
    action: &str,
    changed: bool,
    extra: Value,
    message: &str,
) -> Result<()> {
    live.flush(ACK_TIMEOUT)?;
    let length = utf16_len(live.text());
    let mut data = json!({ "action": action, "changed": changed, "length": length, "revision": live.revision() });
    if let (Value::Object(d), Value::Object(e)) = (&mut data, extra) {
        d.extend(e);
    }
    ctx.result(data, || {
        if changed {
            ctx.info(&ctx.paint("32", &format!("✓ {message}")));
        } else {
            ctx.info("No change");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_replacements() {
        assert_eq!(js_replacement("a$1b$&c$$d$<x>e$"), "a${1}b${0}c$$d${x}e$$");
        assert_eq!(js_replacement("$12$123"), "${12}${12}3");
        let re = Regex::new(r"(\d)(?<x>\w)").unwrap();
        assert_eq!(re.replace_all("1a 2b", js_replacement("[$<x>$1]").as_str()), "[a1] [b2]");
    }

    #[test]
    fn utf16_slices_clamp() {
        assert_eq!(slice_utf16("a😀b", 1, 3), "😀");
        assert_eq!(slice_utf16("ab", 1, 99), "b");
        assert_eq!(slice_utf16("ab", 5, 9), "");
    }
}
