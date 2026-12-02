//! Commands over plain HTTP (no realtime session, except to set a new
//! note's permission or restore a revision).

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use clap::Args;
use hedgesync_core::api::{CreateNote, HistoryEntry, PublicView, RevisionInfo};
use hedgesync_core::blocking::Client;
use hedgesync_core::note_ref::NoteRef;
use hedgesync_core::ErrorKind;
use regex::RegexBuilder;
use serde_json::{json, Value};

use crate::commands::settings::{check_permission, now_ms};
use crate::context::{iso_time, note_arg, output, read_file, read_stdin, server_arg, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};
use crate::line_diff::{diff_lines, hunks, prefix, stat, Kind};
use crate::note_cache::{NoteCache, Outcome, Ranked};

/// Download a note's saved text over HTTP (no realtime session)
#[derive(Args)]
#[command(after_help = "HedgeDoc saves the realtime text every few seconds; hedgesync get reads the
live text instead.

EXAMPLES:
  hedgesync download https://md.example.com/abc123 -o note.md")]
pub struct Download {
    /// The note's URL
    url: String,
    /// Write the text to a file instead of stdout
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
}

impl Download {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let text = ctx.client(&note.server_url, false)?.download(&note.note_id)?;
        if self.output.is_some() {
            output(ctx, self.output.as_ref(), text.as_bytes())?;
            ctx.result(json!({ "action": "download", "file": self.output, "length": text.len() }), || {});
        } else if ctx.json {
            ctx.result(json!({ "action": "download", "content": text }), || {});
        } else {
            output(ctx, None, text.as_bytes())?;
        }
        Ok(())
    }
}

/// Print a note's published URL (or its slide view, or all its links)
#[derive(Args)]
#[command(
    visible_alias = "links",
    after_help = "HedgeDoc 1 has no separate publish step: every note has a published page
(/s/<id>) and a slide view (/p/<id>), and who can open them is decided by the
note's permission (see hedgesync permission). The short ID in those URLs is
assigned by the server, so this asks the server for it.

EXAMPLES:
  hedgesync publish https://md.example.com/abc123
  hedgesync publish https://md.example.com/abc123 --slides
  hedgesync links https://md.example.com/abc123 --all"
)]
pub struct Publish {
    /// The note's URL
    url: String,
    /// The slide view (/p/...) instead of the published page (/s/...)
    #[arg(long, alias = "slide")]
    slides: bool,
    /// Every link: edit, view, both, publish, slide, download
    #[arg(short, long)]
    all: bool,
}

impl Publish {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let client = ctx.client(&note.server_url, false)?;
        let publish = client.public_url(&note.note_id, PublicView::Published)?;
        let slide = client.public_url(&note.note_id, PublicView::Slides)?;
        let edit = note.url();
        let links = [
            ("edit", edit.clone()),
            ("view", format!("{edit}?view")),
            ("both", format!("{edit}?both")),
            ("publish", publish.clone()),
            ("slide", slide.clone()),
            ("download", format!("{edit}/download")),
        ];
        let mut data = json!({ "action": "publish", "noteId": note.note_id });
        for (k, v) in &links {
            data[k] = Value::from(v.as_str());
        }
        ctx.result(data, || {
            if self.all {
                for (k, v) in &links {
                    println!("{} {v}", ctx.paint_stdout("36", &format!("{k:9}")));
                }
            } else {
                println!("{}", if self.slides { &slide } else { &publish });
            }
        });
        Ok(())
    }
}

/// Show the account a session cookie belongs to
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync me https://md.example.com")]
pub struct Me {
    /// The server's URL
    server: String,
}

impl Me {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let profile = ctx.client(&server, true)?.profile()?;
        ctx.result(json!({ "id": profile.id, "name": profile.name, "photo": profile.photo }), || {
            println!("  {}    {}", ctx.paint_stdout("36", "ID:"), profile.id);
            println!("  {}  {}", ctx.paint_stdout("36", "Name:"), profile.name);
            if let Some(photo) = &profile.photo {
                println!("  {} {photo}", ctx.paint_stdout("36", "Photo:"));
            }
        });
        Ok(())
    }
}

/// Create a new note
#[derive(Args)]
#[command(after_help = "The text comes from --file, else from stdin when it is not a terminal; without
either the note starts empty.

EXAMPLES:
  hedgesync create https://md.example.com
  hedgesync create https://md.example.com -n my-note-name
  echo '# Hello' | hedgesync create https://md.example.com
  hedgesync create https://md.example.com -f secret.md -p private")]
pub struct Create {
    /// The server's URL
    server: String,
    /// Initial text from a file
    #[arg(short, long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// A name (alias) for the note; the server must allow FreeURL mode
    #[arg(short, long, alias = "alias")]
    name: Option<String>,
    /// Set the permission right away (needs a login; see hedgesync permission --help)
    #[arg(short, long)]
    permission: Option<String>,
}

impl Create {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let permission = self.permission.as_deref().map(check_permission).transpose()?;
        if permission.is_some() {
            // Only an owned (signed-in) note can have its permission set.
            ctx.require_cookie(&server)?;
        }
        let text = match &self.file {
            Some(f) => read_file(f)?,
            None if !std::io::stdin().is_terminal() => read_stdin("")?,
            None => String::new(),
        };
        let client = ctx.client(&server, false)?;
        let note = client
            .create(&CreateNote { text: &text, alias: self.name.as_deref(), ..Default::default() })
            .map_err(|e| {
                let named = self.name.is_some() && matches!(e.kind(), ErrorKind::Forbidden | ErrorKind::NotFound);
                let e = CliError::from(e);
                if named {
                    e.hint("Choosing a name needs the server's FreeURL mode (allowFreeURL), or the name is taken.")
                } else {
                    e
                }
            })?;
        let url = note.url();
        if let Some(p) = &permission {
            let set = ctx.open(&note).and_then(|mut live| Ok(live.set_permission(p, ACK_TIMEOUT)?));
            if let Err(e) = set {
                return Err(CliError::new(format!("Created {url}, but could not set its permission: {}", e.message)));
            }
        }
        let data = json!({ "action": "create", "noteId": note.note_id, "alias": self.name, "url": url, "permission": permission });
        ctx.result(data, || println!("{}", if ctx.quiet { &note.note_id } else { &url }));
        Ok(())
    }
}

/// Upload images and print Markdown links
#[derive(Args)]
#[command(after_help = "Uploads through the server's image upload (the same as pasting an image in the
editor) and prints ![name](link) for each, ready to append to a note.

EXAMPLES:
  hedgesync upload https://md.example.com diagram.png
  hedgesync upload https://md.example.com shot.png | hedgesync append https://md.example.com/abc")]
pub struct Upload {
    /// The server's URL
    server: String,
    /// The images
    #[arg(required = true)]
    files: Vec<PathBuf>,
    /// Print only the links
    #[arg(short, long)]
    url_only: bool,
}

pub fn image_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("tif" | "tiff") => "image/tiff",
        Some("avif") => "image/avif",
        _ => "application/octet-stream",
    }
}

impl Upload {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let client = ctx.client(&server, false)?;
        let mut uploaded = Vec::new();
        for file in &self.files {
            let data =
                std::fs::read(file).map_err(|e| CliError::new(format!("Cannot read {}: {e}", file.display())))?;
            let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ctx.info(&ctx.paint("2", &format!("Uploading {}...", file.display())));
            let link = client.run(client.api().upload_image(&data, &name, image_type(file)))?;
            uploaded.push((file.clone(), name, link));
        }
        let files: Vec<Value> = uploaded.iter().map(|(f, _, l)| json!({ "file": f, "link": l })).collect();
        ctx.result(json!({ "action": "upload", "files": files }), || {
            for (_, name, link) in &uploaded {
                if self.url_only {
                    println!("{link}");
                } else {
                    let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
                    let alt: String = stem.chars().filter(|c| !matches!(c, '[' | ']')).collect();
                    println!("![{alt}]({link})");
                }
            }
        });
        Ok(())
    }
}

/// Export all your notes as a zip archive
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync export https://md.example.com -o notes.zip")]
pub struct Export {
    /// The server's URL
    server: String,
    /// The zip file to write
    #[arg(short, long, value_name = "FILE", required = true)]
    output: PathBuf,
}

impl Export {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        ctx.info(&ctx.paint("2", "Exporting notes..."));
        let zip = ctx.client(&server, true)?.export()?;
        output(ctx, Some(&self.output), &zip)?;
        ctx.result(json!({ "action": "export", "file": self.output, "size": zip.len() }), || {});
        Ok(())
    }
}

/// Filters for history listings.
#[derive(Args)]
struct HistoryFilter {
    /// Only notes with this tag (repeatable: all must match)
    #[arg(short, long, value_name = "TAG")]
    tag: Vec<String>,
    /// Only pinned notes
    #[arg(long)]
    pinned: bool,
    /// At most this many notes (the most recently visited)
    #[arg(short = 'n', long, value_name = "N")]
    limit: Option<usize>,
}

impl HistoryFilter {
    /// History entries filtered and sorted: pinned first, then most recent.
    fn entries(&self, client: &Client, title: Option<&str>) -> Result<Vec<HistoryEntry>> {
        Ok(self.apply(client.history()?, title))
    }

    fn apply(&self, mut entries: Vec<HistoryEntry>, title: Option<&str>) -> Vec<HistoryEntry> {
        let tags: Vec<String> = self.tag.iter().map(|t| t.to_lowercase()).collect();
        entries.retain(|e| tags.iter().all(|t| e.tags.iter().any(|tag| tag.to_lowercase() == *t)));
        if self.pinned {
            entries.retain(|e| e.pinned);
        }
        if let Some(needle) = title.map(str::to_lowercase) {
            entries.retain(|e| e.title.to_lowercase().contains(&needle) || e.id.to_lowercase().contains(&needle));
        }
        entries.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.time.cmp(&a.time)));
        if let Some(limit) = self.limit.filter(|l| *l > 0) {
            entries.truncate(limit);
        }
        entries
    }
}

fn note_url(server: &str, id: &str) -> String {
    NoteRef { server_url: server.to_owned(), note_id: id.to_owned() }.url()
}

fn entry_json(server: &str, e: &HistoryEntry) -> Value {
    json!({ "id": e.id, "title": e.title, "url": note_url(server, &e.id), "time": iso_time(e.time), "tags": e.tags, "pinned": e.pinned })
}

pub fn relative_time(ms: i64) -> String {
    let s = (now_ms() - ms) / 1000;
    if s < 60 {
        return "just now".into();
    }
    let units = [
        (31_557_600, "year"),
        (2_629_800, "month"),
        (604_800, "week"),
        (86_400, "day"),
        (3600, "hour"),
        (60, "minute"),
    ];
    let (size, name) = units.into_iter().find(|(size, _)| s >= *size).unwrap_or((60, "minute"));
    let n = s / size;
    format!("{n} {name}{} ago", if n == 1 { "" } else { "s" })
}

/// List your notes (from your history)
#[derive(Args)]
#[command(
    visible_alias = "ls",
    after_help = "Lists the notes in your HedgeDoc history (the notes you have opened while signed
in), pinned first, then most recently visited. HedgeDoc 1 has no way to list
notes you own but never opened; hedgesync export gets those. With --quiet, only
the URLs (for scripts).

EXAMPLES:
  hedgesync ls https://md.example.com
  hedgesync ls https://md.example.com -t project -n 10
  hedgesync ls https://md.example.com -q -t journal | xargs -n1 hedgesync get"
)]
pub struct List {
    /// The server's URL
    server: String,
    /// Only notes whose title or ID contains this text
    #[arg(short, long, value_name = "TEXT")]
    search: Option<String>,
    #[command(flatten)]
    filter: HistoryFilter,
}

impl List {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let entries = self.filter.entries(&ctx.client(&server, true)?, self.search.as_deref())?;
        let notes: Vec<Value> = entries.iter().map(|e| entry_json(&server, e)).collect();
        ctx.result(json!({ "action": "list", "count": notes.len(), "notes": notes }), || {
            if ctx.quiet {
                entries.iter().for_each(|e| println!("{}", note_url(&server, &e.id)));
                return;
            }
            if entries.is_empty() {
                println!("(no matching notes in your history)");
            }
            for e in &entries {
                let star = if e.pinned { ctx.paint_stdout("33", "★ ") } else { "  ".into() };
                println!("{star}{}", ctx.paint_stdout("1", if e.title.is_empty() { "(untitled)" } else { &e.title }));
                let tags = if e.tags.is_empty() {
                    String::new()
                } else {
                    format!("  {}", e.tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" "))
                };
                println!(
                    "    {}  {}{}",
                    ctx.paint_stdout("36", &note_url(&server, &e.id)),
                    ctx.paint_stdout("2", &relative_time(e.time)),
                    ctx.paint_stdout("35", &tags)
                );
            }
        });
        Ok(())
    }
}

/// Search the text of your notes
#[derive(Args)]
#[command(after_help = "Searches the notes in your history and prints the lines that match. Notes that
no longer exist or that you cannot read are skipped. Exits with status 1 when
nothing matches, like grep.

HedgeDoc has no search of its own, so hedgesync keeps a copy of your notes in a
local cache (readable only by you) and downloads only the notes that changed
since the last search; checking the others costs one small request each.
--offline searches the cache without contacting the server; hedgesync cache
shows or clears it.

--ranked searches by words instead of lines, best matches first, with a full-text
index: notes are ranked by how often and how prominently (title, tags) the words
occur. Its query language: words (all must occur), \"a phrase\", OR, NOT,
prefix* (meet* finds meeting), title:word, tags:word, and parentheses. Case and
accents don't matter.

EXAMPLES:
  hedgesync search https://md.example.com TODO
  hedgesync search https://md.example.com -ri 'meeting (notes|minutes)' -l
  hedgesync search https://md.example.com --offline -t project deadline
  hedgesync search https://md.example.com --ranked 'release date'
  hedgesync search https://md.example.com --ranked 'meet* NOT title:draft' --top 5")]
pub struct Search {
    /// The server's URL
    server: String,
    /// What to search for
    pattern: String,
    /// Treat the pattern as a regular expression
    #[arg(short, long, conflicts_with = "ranked")]
    regex: bool,
    /// Rank notes by the words in the pattern, best first, instead of listing lines
    #[arg(short = 'R', long)]
    ranked: bool,
    /// With --ranked: show only the best N notes (0 for all)
    #[arg(long, value_name = "N", default_value_t = 20, requires = "ranked")]
    top: usize,
    /// Ignore case
    #[arg(short, long)]
    ignore_case: bool,
    /// Only list the matching notes
    #[arg(short = 'l', long)]
    files_with_matches: bool,
    /// Search the local cache only, without contacting the server
    #[arg(long, conflicts_with = "no_cache")]
    offline: bool,
    /// Download every note, and neither read nor update the local cache
    #[arg(long)]
    no_cache: bool,
    #[command(flatten)]
    filter: HistoryFilter,
}

struct Hit {
    index: usize,
    entry: HistoryEntry,
    lines: Vec<(usize, String)>,
}

impl Search {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        if self.ranked && self.pattern.trim().is_empty() {
            return Err(CliError::new("Nothing to search for").hint("Give one or more words."));
        }
        let source = if self.regex { self.pattern.clone() } else { regex::escape(&self.pattern) };
        let re = RegexBuilder::new(&source)
            .case_insensitive(self.ignore_case)
            .build()
            .map_err(|e| CliError::new(format!("Invalid regular expression: {e}")))?;
        let Searched { entries, texts, report, cache } =
            if self.offline { self.cached(&server)? } else { self.fetched(ctx, &server)? };
        ctx.info(&ctx.paint("2", &report));
        if self.ranked {
            return self.show_ranked(ctx, &server, &entries, &texts, cache);
        }
        let mut hits = Vec::new();
        let skipped = texts.iter().filter(|t| t.is_none()).count();
        for (i, (entry, text)) in entries.iter().zip(&texts).enumerate() {
            let Some(text) = text else { continue };
            let lines: Vec<(usize, String)> = text
                .split('\n')
                .enumerate()
                .filter(|(_, l)| re.is_match(l))
                .map(|(n, l)| (n + 1, l.to_owned()))
                .collect();
            if !lines.is_empty() {
                hits.push(Hit { index: i, entry: entry.clone(), lines });
            }
        }
        hits.sort_by_key(|h| h.index);
        let notes: Vec<Value> = hits
            .iter()
            .map(|h| {
                let lines: Vec<Value> = h.lines.iter().map(|(n, t)| json!({ "line": n, "text": t })).collect();
                json!({ "id": h.entry.id, "title": h.entry.title, "url": note_url(&server, &h.entry.id), "lines": lines })
            })
            .collect();
        let data = json!({
            "action": "search", "pattern": self.pattern, "searched": entries.len(), "skipped": skipped,
            "count": hits.len(), "notes": notes,
        });
        ctx.result(data, || {
            for h in &hits {
                let title = if h.entry.title.is_empty() { "(untitled)" } else { &h.entry.title };
                let url = note_url(&server, &h.entry.id);
                if self.files_with_matches && ctx.quiet {
                    println!("{url}");
                    continue;
                }
                println!("{}  {}", ctx.paint_stdout("1", title), ctx.paint_stdout("36", &url));
                if self.files_with_matches {
                    continue;
                }
                for (n, text) in &h.lines {
                    let marked = re.replace_all(text, |c: &regex::Captures| ctx.paint_stdout("31", &c[0]));
                    println!("  {}: {marked}", ctx.paint_stdout("32", &format!("{n:4}")));
                }
                println!();
            }
            let unread = if skipped > 0 { format!(" ({skipped} could not be read)") } else { String::new() };
            ctx.info(&ctx.paint("2", &format!("{} of {} note(s) match{unread}", hits.len(), entries.len())));
        });
        if hits.is_empty() {
            return Err(CliError::silent());
        }
        Ok(())
    }
}

impl Search {
    /// The notes from the cache alone.
    fn cached(&self, server: &str) -> Result<Searched> {
        let cache = NoteCache::open(server).map_err(CliError::new)?;
        let mut texts: HashMap<String, Option<String>> = HashMap::new();
        let mut all = Vec::new();
        for c in cache.notes().map_err(CliError::new)? {
            texts.insert(c.entry.id.clone(), c.text);
            all.push(c.entry);
        }
        if all.is_empty() {
            return Err(CliError::new(format!("Nothing cached for {server}"))
                .hint(format!("Search once while online: hedgesync search {server} <pattern>")));
        }
        let entries = self.filter.apply(all, None);
        let texts: Vec<Option<String>> = entries.iter().map(|e| texts.remove(&e.id).flatten()).collect();
        let report = format!("Searching {} cached note(s), offline...", entries.len());
        Ok(Searched { entries, texts, report, cache: Some(cache) })
    }

    /// The notes from the server, downloading only those that changed since
    /// the cached copy.
    fn fetched(&self, ctx: &Context, server: &str) -> Result<Searched> {
        let client = ctx.client(server, true)?;
        let history = client.history()?;
        let mut cache = if self.no_cache {
            None
        } else {
            match NoteCache::open(server).and_then(|mut c| c.set_history(&history).map(|()| c)) {
                Ok(c) => Some(c),
                Err(e) => {
                    ctx.warn(&format!("Searching without the cache: {e}"));
                    None
                }
            }
        };
        let mut copies = match &cache {
            Some(c) => c.copies().unwrap_or_default(),
            None => HashMap::new(),
        };
        let entries = self.filter.apply(history, None);
        ctx.info(&ctx.paint("2", &format!("Checking {} note(s)...", entries.len())));
        let outcomes: Vec<Mutex<Option<Outcome>>> = entries.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..PARALLEL.min(entries.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = entries.get(i) else { break };
                    let etag = copies.get(&entry.id).and_then(|(etag, _)| etag.as_deref());
                    let outcome = Outcome::of(client.download_if_changed(&entry.id, etag));
                    *outcomes[i].lock().unwrap() = Some(outcome);
                });
            }
        });
        let (mut downloaded, mut unchanged, mut stale) = (0, 0, 0);
        let mut texts = Vec::with_capacity(entries.len());
        let mut changes = Vec::new();
        for (entry, outcome) in entries.iter().zip(outcomes) {
            let outcome = outcome.into_inner().unwrap().unwrap_or(Outcome::Failed);
            let text = match &outcome {
                Outcome::Changed { text, .. } => {
                    downloaded += 1;
                    Some(text.clone())
                }
                Outcome::Unchanged => {
                    unchanged += 1;
                    copies.remove(&entry.id).map(|(_, t)| t)
                }
                Outcome::Gone => None,
                Outcome::Failed => {
                    let copy = copies.remove(&entry.id).map(|(_, t)| t);
                    stale += usize::from(copy.is_some());
                    copy
                }
            };
            texts.push(text);
            changes.push((entry.id.clone(), outcome));
        }
        if let Some(cache) = &mut cache {
            if let Err(e) = cache.apply(changes) {
                ctx.warn(&format!("Could not update the cache: {e}"));
            }
        }
        let mut report = format!("Searching {} note(s)", entries.len());
        if cache.is_some() {
            report.push_str(&format!(" ({downloaded} downloaded, {unchanged} unchanged"));
            if stale > 0 {
                report.push_str(&format!(", {stale} from the cache: the server did not answer"));
            }
            report.push(')');
        }
        report.push_str("...");
        Ok(Searched { entries, texts, report, cache })
    }

    /// The notes ranked by the words of the pattern.
    fn show_ranked(
        &self,
        ctx: &Context,
        server: &str,
        entries: &[HistoryEntry],
        texts: &[Option<String>],
        cache: Option<NoteCache>,
    ) -> Result<()> {
        let cache = match cache {
            Some(c) => c,
            None => NoteCache::index(server, entries, texts).map_err(CliError::new)?,
        };
        let mark = if ctx.color_stdout { ("\x1b[1;31m", "\x1b[0m") } else { ("**", "**") };
        let by_id: HashMap<&str, &HistoryEntry> = entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut ranked: Vec<(Ranked, &HistoryEntry)> = cache
            .ranked(&self.pattern, mark)
            .map_err(|e| CliError::new(format!("Cannot search: {e}")))?
            .into_iter()
            .filter_map(|r| {
                let entry = by_id.get(r.id.as_str())?;
                Some((r, *entry))
            })
            .collect();
        let found = ranked.len();
        if self.top > 0 {
            ranked.truncate(self.top);
        }
        let skipped = texts.iter().filter(|t| t.is_none()).count();
        let notes: Vec<Value> = ranked
            .iter()
            .map(|(r, e)| {
                json!({
                    "id": e.id, "title": e.title, "url": note_url(server, &e.id), "tags": e.tags,
                    "score": (r.score * 1000.0).round() / 1000.0, "snippet": r.snippet,
                })
            })
            .collect();
        let data = json!({
            "action": "search", "query": self.pattern, "ranked": true, "searched": entries.len(),
            "skipped": skipped, "found": found, "count": notes.len(), "notes": notes,
        });
        ctx.result(data, || {
            for (r, e) in &ranked {
                let url = note_url(server, &e.id);
                if self.files_with_matches && ctx.quiet {
                    println!("{url}");
                    continue;
                }
                let title = if e.title.is_empty() { "(untitled)" } else { &e.title };
                println!("{}  {}", ctx.paint_stdout("1", title), ctx.paint_stdout("36", &url));
                if !self.files_with_matches {
                    println!("  {}\n", r.snippet);
                }
            }
            let shown = if ranked.len() < found { format!(", best {} shown", ranked.len()) } else { String::new() };
            ctx.info(&ctx.paint("2", &format!("{found} of {} note(s) match{shown}", entries.len())));
        });
        if ranked.is_empty() {
            return Err(CliError::silent());
        }
        Ok(())
    }
}

/// The notes to search, with their text (None: unreadable), and the cache
/// they came through.
struct Searched {
    entries: Vec<HistoryEntry>,
    texts: Vec<Option<String>>,
    report: String,
    cache: Option<NoteCache>,
}

/// Notes checked at once. Over HTTP/2 they share one connection; the
/// server's own speed is the limit beyond this.
const PARALLEL: usize = 32;

/// Show or clear the local copy of your notes that search uses
#[derive(Args)]
#[command(after_help = "search keeps a copy of the notes in your history in a local SQLite file,
readable only by you, so it only downloads notes that changed. Notes leave it
when they leave your history or can no longer be read; clear removes a
server's notes at once (search then downloads them all again).
HEDGESYNC_CACHE_DIR moves the file.

EXAMPLES:
  hedgesync cache status https://md.example.com
  hedgesync cache clear https://md.example.com
  hedgesync cache path")]
pub struct Cache {
    /// What to do
    #[arg(value_enum)]
    action: CacheAction,
    /// The server's URL (status and clear)
    server: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CacheAction {
    /// How many notes are cached for the server
    Status,
    /// Forget the server's cached notes
    Clear,
    /// Print where the cache file is
    Path,
}

impl Cache {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let path = crate::note_cache::path()
            .ok_or_else(|| CliError::new("No cache directory").hint("Set HEDGESYNC_CACHE_DIR."))?;
        if let CacheAction::Path = self.action {
            ctx.result(json!({ "action": "cache-path", "path": path }), || println!("{}", path.display()));
            return Ok(());
        }
        let server = server_arg(self.server.as_deref().ok_or_else(|| {
            CliError::new("Name the server").hint("e.g. hedgesync cache status https://md.example.com")
        })?)?;
        let mut cache = NoteCache::open(&server).map_err(CliError::new)?;
        match self.action {
            CacheAction::Status => {
                let (notes, with_text) = cache.counts().map_err(CliError::new)?;
                ctx.result(
                    json!({ "action": "cache-status", "server": server, "path": path, "notes": notes, "downloaded": with_text }),
                    || println!("{with_text} of {notes} note(s) in your history are cached for {server} ({})", path.display()),
                );
            }
            CacheAction::Clear => {
                let removed = cache.clear().map_err(CliError::new)?;
                ctx.result(json!({ "action": "cache-clear", "server": server, "removed": removed }), || {
                    ctx.info(&ctx.paint("32", &format!("✓ Forgot {removed} cached note(s) for {server}")))
                });
            }
            CacheAction::Path => unreachable!(),
        }
        Ok(())
    }
}

/// Show or clear your note history
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync history https://md.example.com
  hedgesync history https://md.example.com --clear")]
pub struct History {
    /// The server's URL
    server: String,
    /// Only pinned notes
    #[arg(long)]
    pinned: bool,
    /// Clear the whole history (the notes themselves stay)
    #[arg(long, alias = "delete")]
    clear: bool,
}

/// The session's userToken, which authorizes history changes.
fn user_token(client: &Client) -> Result<String> {
    let config = client.run(client.api().server_config())?;
    config["userToken"].as_str().filter(|t| !t.is_empty()).map(str::to_owned).ok_or_else(|| {
        CliError::new("The server did not hand out a token for history changes")
            .hint("Is the session signed in? Check with hedgesync me <server>.")
    })
}

impl History {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let client = ctx.client(&server, true)?;
        if self.clear {
            client.run(client.api().clear_history(&user_token(&client)?))?;
            ctx.result(json!({ "action": "clear-history" }), || ctx.info(&ctx.paint("32", "✓ History cleared")));
            return Ok(());
        }
        let mut entries = client.history()?;
        if self.pinned {
            entries.retain(|e| e.pinned);
        }
        let list: Vec<Value> = entries.iter().map(|e| entry_json(&server, e)).collect();
        ctx.result(json!({ "action": "history", "count": list.len(), "entries": list }), || {
            if entries.is_empty() {
                println!("(no notes in history)");
                return;
            }
            for e in &entries {
                let star = if e.pinned { ctx.paint_stdout("33", "★ ") } else { "  ".into() };
                let title = if e.title.is_empty() { "(untitled)" } else { &e.title };
                println!("{star}{}  {title}", ctx.paint_stdout("36", &e.id));
                let tags = if e.tags.is_empty() { String::new() } else { format!("  tags: {}", e.tags.join(", ")) };
                println!("{}", ctx.paint_stdout("2", &format!("    {}{tags}", iso_time(e.time))));
            }
            println!();
            println!("Total: {} note(s)", entries.len());
        });
        Ok(())
    }
}

/// Pin a note in your history
#[derive(Args)]
pub struct Pin {
    /// The note's URL
    url: String,
}

impl Pin {
    pub fn run(self, ctx: &Context) -> Result<()> {
        set_pinned(ctx, &self.url, true)
    }
}

/// Unpin a note in your history
#[derive(Args)]
pub struct Unpin {
    /// The note's URL
    url: String,
}

impl Unpin {
    pub fn run(self, ctx: &Context) -> Result<()> {
        set_pinned(ctx, &self.url, false)
    }
}

fn set_pinned(ctx: &Context, url: &str, pinned: bool) -> Result<()> {
    let note = note_arg(url)?;
    let client = ctx.client(&note.server_url, true)?;
    client.set_history_pinned(&note.note_id, pinned).map_err(|e| {
        let mut e = CliError::from(e);
        if e.data["kind"] == "not_found" {
            e.hint = Some("Only notes in your history can be pinned: open the note once while signed in.".into());
        }
        e
    })?;
    let action = if pinned { "pin" } else { "unpin" };
    ctx.result(json!({ "action": action, "noteId": note.note_id }), || {
        ctx.info(&ctx.paint("32", if pinned { "✓ Note pinned" } else { "✓ Note unpinned" }))
    });
    Ok(())
}

/// Remove a note from your history (the note itself stays)
#[derive(Args)]
pub struct HistoryDelete {
    /// The note's URL
    url: String,
}

impl HistoryDelete {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let client = ctx.client(&note.server_url, true)?;
        client.run(client.api().delete_history_entry(&note.note_id, &user_token(&client)?))?;
        ctx.result(json!({ "action": "history-delete", "noteId": note.note_id }), || {
            ctx.info(&ctx.paint("32", "✓ Note removed from history"))
        });
        Ok(())
    }
}

/// What kind of server answers at a URL.
pub enum ServerKind {
    HedgeDoc1(Option<String>),
    HedgeDoc2(String),
    Unknown,
}

pub fn detect_server(client: &Client) -> ServerKind {
    if let Ok(Some(version)) = client.run(client.api().hedgedoc2_version()) {
        return ServerKind::HedgeDoc2(version);
    }
    match client.run(client.api().server_config()) {
        Ok(config) if !config.is_empty() => ServerKind::HedgeDoc1(
            config.get("version").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned),
        ),
        _ => ServerKind::Unknown,
    }
}

/// Show a server's status: version, online users and notes
#[derive(Args)]
#[command(after_help = "EXAMPLES:
  hedgesync status https://md.example.com")]
pub struct Status {
    /// The server's URL
    server: String,
}

impl Status {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let client = ctx.anonymous_client(&server)?;
        let label = |k: &str| ctx.paint_stdout("36", &format!("{:28}", format!("{k}:")));
        let (protocol, version) = match detect_server(&client) {
            ServerKind::HedgeDoc2(v) => {
                let data = json!({ "action": "status", "server": { "protocol": "hedgedoc2", "version": v } });
                ctx.result(data, || println!("  {} HedgeDoc {v} (not supported by hedgesync yet)", label("Server")));
                return Ok(());
            }
            ServerKind::HedgeDoc1(v) => (Some("hedgedoc1"), v),
            ServerKind::Unknown => (None, None),
        };
        let status = client.run(client.api().status())?;
        let data =
            json!({ "action": "status", "server": { "protocol": protocol, "version": version }, "status": status });
        ctx.result(data, || {
            let name = match (protocol, &version) {
                (Some(_), Some(v)) => format!("HedgeDoc {v}"),
                (Some(_), None) => "HedgeDoc 1.x".into(),
                _ => "unknown".into(),
            };
            println!("  {} {name}", label("Server"));
            let rows = [
                ("Online users", "onlineUsers"),
                ("Online notes", "onlineNotes"),
                ("Distinct online users", "distinctOnlineUsers"),
                ("Notes", "notesCount"),
                ("Registered users", "registeredUsers"),
                ("Online registered users", "onlineRegisteredUsers"),
                ("Distinct online registered", "distinctOnlineRegisteredUsers"),
                ("Connection queue", "connectionSocketQueueLength"),
                ("Disconnect queue", "disconnectSocketQueueLength"),
            ];
            for (name, key) in rows {
                if let Some(v) = status.get(key) {
                    println!("  {} {v}", label(name));
                }
            }
        });
        Ok(())
    }
}

/// List, show, diff or restore a note's revisions
#[derive(Args)]
#[command(after_help = "USAGE:
  hedgesync revisions <url>                       List revisions, newest first
  hedgesync revisions <url> <rev>                 Print a revision's text
  hedgesync revisions <url> <rev> --diff          Changes from <rev> to the current note
  hedgesync revisions <url> <rev> <rev2> --diff   Changes from <rev> to <rev2>
  hedgesync revisions <url> <rev> --restore       Make the note's text <rev> again

A revision is ~N (the N-th before the newest; ~0 is the newest) or the timestamp
shown in the list. HedgeDoc saves revisions periodically while a note is
edited, so the newest revision may lag a little behind the note.

--restore applies the difference as one edit, so collaborators' cursors survive
and the restore itself can be undone by restoring again.

EXAMPLES:
  hedgesync revisions https://md.example.com/abc
  hedgesync revisions https://md.example.com/abc ~1 --diff
  hedgesync revisions https://md.example.com/abc ~3 --restore")]
pub struct Revisions {
    /// The note's URL
    url: String,
    /// A revision (~N or a timestamp)
    rev: Option<String>,
    /// A second revision, to diff against instead of the current note
    rev2: Option<String>,
    /// Show a unified diff instead of the text
    #[arg(short, long)]
    diff: bool,
    /// Restore the revision (needs edit permission)
    #[arg(long, conflicts_with = "diff")]
    restore: bool,
    /// List at most this many revisions
    #[arg(short = 'n', long, value_name = "N")]
    limit: Option<usize>,
    /// Write the revision's text to a file
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
}

/// A revision reference: a timestamp, or ~N counted from the newest.
fn resolve(reference: &str, list: &[RevisionInfo]) -> Result<usize> {
    let digits = reference.strip_prefix('~').unwrap_or(reference);
    let bad = || {
        CliError::new(format!("Invalid revision '{reference}'"))
            .hint("Use a timestamp from the list, or ~N for the N-th revision before the newest.")
    };
    let n: i64 = digits.parse().map_err(|_| bad())?;
    if n < 0 {
        return Err(bad());
    }
    let found = if reference.starts_with('~') || n < 100_000_000_000 {
        usize::try_from(n).ok().filter(|i| *i < list.len())
    } else {
        list.iter().position(|r| r.time == n)
    };
    found.ok_or_else(|| {
        let hint = if list.is_empty() {
            "This note has no revisions yet.".to_owned()
        } else {
            format!("This note has {} revision(s); ~0 is the newest.", list.len())
        };
        CliError::new(format!("No revision {reference}")).hint(hint)
    })
}

impl Revisions {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let client = ctx.client(&note.server_url, false)?;
        let mut list = client.revisions(&note.note_id)?;
        list.sort_by_key(|r| std::cmp::Reverse(r.time));
        let label = |i: usize| format!("~{i} ({})", iso_time(list[i].time));
        let Some(reference) = &self.rev else {
            if self.diff || self.restore {
                return Err(CliError::new("Which revision?").hint("Usage: hedgesync revisions <url> <rev> --diff"));
            }
            let shown = &list[..self.limit.filter(|l| *l > 0).unwrap_or(list.len()).min(list.len())];
            let revs: Vec<Value> =
                shown.iter().map(|r| json!({ "time": r.time, "date": iso_time(r.time), "length": r.length })).collect();
            ctx.result(
                json!({ "action": "revisions", "noteId": note.note_id, "count": list.len(), "revisions": revs }),
                || {
                    if list.is_empty() {
                        println!("{}", ctx.paint_stdout("2", "No revisions yet"));
                    }
                    for (i, r) in shown.iter().enumerate() {
                        let delta = list.get(i + 1).map(|older| r.length as i64 - older.length as i64);
                        let delta = match delta {
                            None => String::new(),
                            Some(0) => ctx.paint_stdout("2", "  ±0"),
                            Some(d) if d > 0 => ctx.paint_stdout("32", &format!("  +{d}")),
                            Some(d) => ctx.paint_stdout("31", &format!("  {d}")),
                        };
                        println!(
                            "  {} {}  {}  {} {:>7} chars{delta}",
                            ctx.paint_stdout("33", &format!("{:4}", format!("~{i}"))),
                            ctx.paint_stdout("36", &r.time.to_string()),
                            iso_time(r.time),
                            ctx.paint_stdout("2", &format!("{:15}", relative_time(r.time))),
                            r.length
                        );
                    }
                    if shown.len() < list.len() {
                        println!("{}", ctx.paint_stdout("2", &format!("  ... {} older", list.len() - shown.len())));
                    }
                },
            );
            return Ok(());
        };
        let i = resolve(reference, &list)?;
        let text = client.revision(&note.note_id, list[i].time)?;

        if self.restore {
            if self.rev2.is_some() {
                return Err(CliError::new("--restore takes one revision"));
            }
            let mut live = ctx.open_for_edit(&note)?;
            let before = live.text().to_owned();
            live.set_text(&text)?;
            live.flush(ACK_TIMEOUT)?;
            let (added, removed) = stat(&diff_lines(&before, &text));
            let data = json!({ "action": "restore", "noteId": note.note_id, "revision": list[i].time, "added": added, "removed": removed });
            ctx.result(data, || {
                if added + removed > 0 {
                    ctx.info(&ctx.paint("32", &format!("✓ Restored {}: +{added} -{removed} lines", label(i))));
                } else {
                    ctx.info("The note already matches that revision");
                }
            });
            return Ok(());
        }

        if self.diff {
            let (to, to_label, to_time) = match &self.rev2 {
                Some(r2) => {
                    let j = resolve(r2, &list)?;
                    (client.revision(&note.note_id, list[j].time)?, label(j), Value::from(list[j].time))
                }
                None => (client.download(&note.note_id)?, "current".to_owned(), Value::from("current")),
            };
            let d = diff_lines(&text, &to);
            let (added, removed) = stat(&d);
            let hs = hunks(&d, 3);
            let data = json!({
                "action": "diff", "noteId": note.note_id, "from": list[i].time, "to": to_time,
                "added": added, "removed": removed, "hunks": hs.iter().map(|h| h.to_json()).collect::<Vec<_>>(),
            });
            ctx.result(data, || {
                if hs.is_empty() {
                    ctx.info("No differences");
                    return;
                }
                println!("{}", ctx.paint_stdout("1", &format!("--- {}", label(i))));
                println!("{}", ctx.paint_stdout("1", &format!("+++ {to_label}")));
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

        if self.rev2.is_some() {
            return Err(CliError::new("A second revision only makes sense with --diff"));
        }
        if self.output.is_some() {
            output(ctx, self.output.as_ref(), text.as_bytes())?;
            ctx.result(json!({ "action": "revision", "revision": list[i].time, "file": self.output }), || {});
        } else if ctx.json {
            ctx.result(json!({ "action": "revision", "revision": list[i].time, "content": text }), || {});
        } else {
            output(ctx, None, text.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_references() {
        let list: Vec<RevisionInfo> =
            [300_000_000_000, 200_000_000_000].iter().map(|t| RevisionInfo { time: *t, length: 1 }).collect();
        assert_eq!(resolve("~1", &list).unwrap(), 1);
        assert_eq!(resolve("0", &list).unwrap(), 0);
        assert_eq!(resolve("200000000000", &list).unwrap(), 1);
        assert!(resolve("~2", &list).unwrap_err().hint.unwrap().contains("2 revision(s)"));
        assert!(resolve("x", &list).is_err());
    }
}
