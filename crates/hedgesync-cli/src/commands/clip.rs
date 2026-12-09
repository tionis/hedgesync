//! clip: a private note as a clipboard across devices.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use hedgesync_core::api::CreateNote;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::cookie_store;
use hedgesync_core::note_ref::NoteRef;
use hedgesync_core::Event;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::clip_note::{self, CLIP_TEMPLATE};
use crate::commands::files::{default_server, server_only};
use crate::commands::http::image_type;
use crate::commands::settings::{local_time, now_ms};
use crate::context::{note_arg, read_stdin, Context, ACK_TIMEOUT};
use crate::error::{CliError, Result};
use crate::interrupt;
use crate::system_clipboard::{has_image, is_concealed, SystemClipboard};

/// A private note as a clipboard across devices
#[derive(Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Without a subcommand, clip copies what is piped in (or the text arguments), and
pastes on a terminal. Entries are kept newest first, each under a heading with
time and device, the text in a code block. On another device, open the note in
a browser to copy from it, or write a new entry at the top (a ## heading and
the text below it), and paste it here.

The note is created private (only you, signed in, can read it); setup needs a
saved login for that. HEDGESYNC_CLIP_NOTE overrides the remembered note.

EXAMPLES:
  hedgesync clip setup https://md.example.com
  echo hello | hedgesync clip
  hedgesync clip > pasted.txt
  hedgesync clip copy --image screenshot.png
  hedgesync clip watch --to-clipboard --from-clipboard"
)]
pub struct Clip {
    #[command(subcommand)]
    command: Option<ClipCommand>,
    /// Text to copy (without a subcommand)
    text: Vec<String>,
    /// Keep at most this many entries
    #[arg(long, value_name = "N", default_value_t = 50)]
    keep: usize,
}

#[derive(Subcommand)]
enum ClipCommand {
    /// Create the clipboard note (private) and remember it
    Setup {
        /// The server (default: your saved login's)
        server: Option<String>,
        /// Use this existing note instead
        #[arg(long, value_name = "URL")]
        note: Option<String>,
        /// Replace the remembered note (the old note stays)
        #[arg(short, long)]
        force: bool,
    },
    /// Copy text (the arguments, or stdin) into the note
    Copy {
        /// Text to copy (joined with spaces; omit to read from stdin)
        text: Vec<String>,
        /// An image file (- for stdin) instead of text; uploaded to the server
        #[arg(short, long, value_name = "FILE")]
        image: Option<String>,
        /// Keep at most this many entries
        #[arg(long, value_name = "N", default_value_t = 50)]
        keep: usize,
    },
    /// Print the newest entry, or the n-th
    Paste {
        /// Which entry to print (1 is the newest)
        #[arg(default_value_t = 1)]
        n: usize,
        /// Write the entry (an image's bytes) to a file
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// List the entries
    #[command(visible_alias = "ls")]
    List,
    /// Print the note's URL
    Url,
    /// Keep the system clipboard and the note in step
    #[command(after_help = "--to-clipboard copies new entries to this machine's clipboard,
--from-clipboard adds what you copy here to the note, skipping entries that
password managers mark as secret (KeePassXC, 1Password, Bitwarden and others
set such a mark). Images move too: a screenshot copied here goes to the note,
an image entry from elsewhere onto this clipboard.

Tools: wl-copy/wl-paste or xclip (Linux), pbcopy/pbpaste (macOS), PowerShell
(Windows), xsel (which cannot see the mark, so nothing is skipped);
HEDGESYNC_CLIP_COPY_CMD, HEDGESYNC_CLIP_PASTE_CMD, HEDGESYNC_CLIP_TYPES_CMD,
HEDGESYNC_CLIP_IMAGE_COPY_CMD and HEDGESYNC_CLIP_IMAGE_PASTE_CMD override
them.")]
    Watch {
        /// Copy new entries to this machine's clipboard
        #[arg(long)]
        to_clipboard: bool,
        /// Add what is copied on this machine to the note
        #[arg(long)]
        from_clipboard: bool,
        /// How often to look at the clipboard, in milliseconds
        #[arg(long, value_name = "MS", default_value_t = 1000)]
        interval: u64,
        /// Keep at most this many entries
        #[arg(long, value_name = "N", default_value_t = 50)]
        keep: usize,
    },
}

/// Where the clipboard note's URL is remembered.
fn config_path() -> Option<PathBuf> {
    Some(cookie_store::default_path()?.parent()?.join("clip.json"))
}

fn clip_note() -> Result<NoteRef> {
    let missing = || {
        CliError::new("No clipboard note yet").hint("Run: hedgesync clip setup [<server>] (or set HEDGESYNC_CLIP_NOTE)")
    };
    let url = match std::env::var("HEDGESYNC_CLIP_NOTE").ok().filter(|u| !u.is_empty()) {
        Some(u) => u,
        None => {
            let path = config_path().ok_or_else(missing)?;
            let text = std::fs::read_to_string(path).map_err(|_| missing())?;
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| missing())?;
            v["url"].as_str().ok_or_else(missing)?.to_owned()
        }
    };
    note_arg(&url)
}

fn device() -> String {
    let name = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        })
        .unwrap_or_default();
    let short = name.trim().split('.').next().unwrap_or("").to_owned();
    if short.is_empty() {
        "this device".into()
    } else {
        short
    }
}

/// "2026-11-16 14:02 · laptop" in local time.
fn label() -> String {
    format!("{} · {}", local_time(now_ms(), "%Y-%m-%d %H:%M"), device())
}

fn sha(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

fn open_note(ctx: &Context) -> Result<LiveSession> {
    ctx.open(&clip_note()?)
}

/// Upload an image to the clipboard note's server; the entry's text.
fn upload_image(ctx: &Context, data: &[u8], name: &str) -> Result<String> {
    let note = clip_note()?;
    let name = if name.rsplit_once('.').is_some() { name.to_owned() } else { format!("{name}.png") };
    let client = ctx.client(&note.server_url, false)?;
    let link = client.run(client.api().upload_image(data, &name, image_type(std::path::Path::new(&name))))?;
    let alt: String =
        name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s).chars().filter(|c| !matches!(c, '[' | ']')).collect();
    Ok(format!("![{alt}]({link})"))
}

/// An image entry's bytes (relative links resolve against the server).
fn download_image(ctx: &Context, url: &str) -> Result<Vec<u8>> {
    let note = clip_note()?;
    let base = url::Url::parse(&format!("{}/", note.server_url)).map_err(|e| CliError::new(e.to_string()))?;
    let absolute = base.join(url).map_err(|e| CliError::new(format!("Bad image link {url}: {e}")))?;
    let fail = |e: String| CliError::new(format!("Could not download {absolute}: {e}"));
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| fail(e.to_string()))?;
    let mut req = client.get(absolute.as_str());
    // Send session cookie and custom headers only to the HedgeDoc server's origin.
    if absolute.origin() == base.origin() {
        if let Some(cookie) = ctx.cookie_for(&note.server_url)? {
            req = req.header(reqwest::header::COOKIE, cookie);
        }
        for (k, v) in &ctx.headers {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    let resp = req.send().map_err(|e| fail(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(fail(format!("HTTP {}", resp.status().as_u16())));
    }
    Ok(resp.bytes().map_err(|e| fail(e.to_string()))?.to_vec())
}

fn add(live: &mut LiveSession, text: &str, keep: usize, raw: bool) -> Result<()> {
    let doc = clip_note::add_entry(live.text(), text, &label(), keep, raw);
    live.set_text(&doc)?;
    Ok(())
}

fn copy(ctx: &Context, text: &str, keep: usize, raw: bool) -> Result<()> {
    if text.is_empty() {
        return Err(CliError::new("Nothing to copy"));
    }
    let mut live = ctx.open_for_edit(&clip_note()?)?;
    add(&mut live, text, keep, raw)?;
    live.flush(ACK_TIMEOUT)?;
    let n = text.chars().count();
    ctx.result(json!({ "action": "copy", "length": n }), || {
        ctx.info(&ctx.paint("32", &format!("✓ Copied ({n} characters)")))
    });
    Ok(())
}

/// Strip one final newline, the one `echo` and most commands add.
fn chomp(s: &str) -> &str {
    s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(s)
}

impl Clip {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let command = match self.command {
            Some(c) => c,
            None if !self.text.is_empty() || !std::io::stdin().is_terminal() => {
                ClipCommand::Copy { text: self.text, image: None, keep: self.keep }
            }
            None => ClipCommand::Paste { n: 1, output: None },
        };
        match command {
            ClipCommand::Setup { server, note, force } => setup(ctx, server, note, force),
            ClipCommand::Url => {
                let url = clip_note()?.url();
                ctx.result(json!({ "url": url }), || println!("{url}"));
                Ok(())
            }
            ClipCommand::Copy { text, image: Some(image), keep } => {
                if !text.is_empty() {
                    return Err(CliError::new("Either text or --image, not both"));
                }
                let (data, name) = if image == "-" {
                    let mut stdin = std::io::stdin();
                    if stdin.is_terminal() {
                        return Err(
                            CliError::new("No image on stdin").hint("Usage: hedgesync clip copy --image <file | ->")
                        );
                    }
                    let mut b = Vec::new();
                    stdin.read_to_end(&mut b)?;
                    (b, "image.png".to_owned())
                } else {
                    let b = std::fs::read(&image).map_err(|e| CliError::new(format!("Cannot read {image}: {e}")))?;
                    let name = std::path::Path::new(&image)
                        .file_name()
                        .map_or("image.png".into(), |n| n.to_string_lossy().into_owned());
                    (b, name)
                };
                if data.is_empty() {
                    return Err(CliError::new("The image is empty"));
                }
                copy(ctx, &upload_image(ctx, &data, &name)?, keep, true)
            }
            ClipCommand::Copy { text, image: None, keep } => {
                let text = if text.is_empty() {
                    chomp(&read_stdin("Usage: hedgesync clip copy [text...]")?).to_owned()
                } else {
                    text.join(" ")
                };
                copy(ctx, &text, keep, false)
            }
            ClipCommand::List => {
                let entries = clip_note::parse(open_note(ctx)?.text());
                let list: Vec<_> = entries.iter().map(|e| json!({ "label": e.label, "text": e.text })).collect();
                ctx.result(json!({ "entries": list }), || {
                    if entries.is_empty() {
                        ctx.info("No entries yet.");
                    }
                    for (i, e) in entries.iter().enumerate() {
                        let first = e.text.split('\n').next().unwrap_or("");
                        let preview: String = first.chars().take(60).collect();
                        let more = if e.text.contains('\n') || first.chars().count() > 60 {
                            ctx.paint_stdout("2", " …")
                        } else {
                            String::new()
                        };
                        println!(
                            "{} {}  {preview}{more}",
                            ctx.paint_stdout("36", &format!("{:2}", i + 1)),
                            ctx.paint_stdout("2", &e.label)
                        );
                    }
                });
                Ok(())
            }
            ClipCommand::Paste { n, output } => paste(ctx, n, output),
            ClipCommand::Watch { to_clipboard, from_clipboard, interval, keep } => {
                watch(ctx, to_clipboard, from_clipboard, Duration::from_millis(interval.max(250)), keep)
            }
        }
    }
}

fn setup(ctx: &Context, server: Option<String>, note: Option<String>, force: bool) -> Result<()> {
    let path = config_path().ok_or_else(|| CliError::new("No place for the configuration (no home directory)"))?;
    if path.exists() && !force {
        let current = clip_note().map(|n| n.url()).unwrap_or_else(|_| path.display().to_string());
        return Err(CliError::new(format!("Already set up: {current}"))
            .hint("Pass --force to replace it (the old note stays)."));
    }
    let url = match note {
        Some(u) => note_arg(&u)?.url(),
        None => {
            let server = match server {
                Some(s) => server_only(&s).ok_or_else(|| {
                    CliError::new(format!("Not a server URL: {s}")).hint("Usage: hedgesync clip setup [<server-url>]")
                })?,
                None => default_server("hedgesync clip setup <server-url>")?,
            };
            let created =
                ctx.client(&server, false)?.create(&CreateNote { text: CLIP_TEMPLATE, ..Default::default() })?;
            let private = ctx.open(&created).and_then(|mut l| Ok(l.set_permission("private", ACK_TIMEOUT)?));
            if let Err(e) = private {
                ctx.warn(&format!(
                    "Could not make it private ({}); anyone with the link can read it. Log in (hedgesync login <server> --save) and set it: hedgesync permission <url> private",
                    e.message
                ));
            }
            created.url()
        }
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &format!("{}\n", serde_json::to_string_pretty(&json!({ "url": url })).unwrap()))?;
    ctx.result(json!({ "action": "setup", "url": url }), || {
        ctx.info(&ctx.paint("32", "✓ Clipboard note ready"));
        println!("{url}");
    });
    Ok(())
}

fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())?;
    Ok(())
}

fn paste(ctx: &Context, n: usize, output: Option<PathBuf>) -> Result<()> {
    if n == 0 {
        return Err(CliError::new("Entries are numbered from 1"));
    }
    let entries = clip_note::parse(open_note(ctx)?.text());
    let Some(entry) = entries.get(n - 1) else {
        return Err(CliError::new(if entries.is_empty() {
            "The clipboard note is empty".to_owned()
        } else {
            format!("There are only {} entries", entries.len())
        }));
    };
    let image = clip_note::image(&entry.text);
    // An image goes to a file, or to stdout when that is not a terminal.
    if let Some((_, url)) = &image {
        if output.is_some() || (!std::io::stdout().is_terminal() && !ctx.json) {
            let png = download_image(ctx, url)?;
            match &output {
                Some(path) => {
                    std::fs::write(path, &png)?;
                    ctx.info(&ctx.paint("32", &format!("✓ Saved {} ({} bytes)", path.display(), png.len())));
                }
                None => std::io::stdout().write_all(&png)?,
            }
            return Ok(());
        }
    }
    let with_newline = if entry.text.ends_with('\n') { entry.text.clone() } else { format!("{}\n", entry.text) };
    if let Some(path) = &output {
        std::fs::write(path, &with_newline)?;
    }
    let mut data = json!({ "label": entry.label, "text": entry.text });
    if let Some((_, url)) = &image {
        data["image"] = json!(url);
    }
    ctx.result(data, || {
        if output.is_none() {
            print!("{with_newline}");
        }
    });
    Ok(())
}

fn watch(ctx: &Context, to_clipboard: bool, from_clipboard: bool, interval: Duration, keep: usize) -> Result<()> {
    if !to_clipboard && !from_clipboard {
        return Err(CliError::new("Which direction?")
            .hint("Pass --to-clipboard (note → this machine), --from-clipboard (this machine → note), or both."));
    }
    let system = SystemClipboard::detect().ok_or_else(|| {
        CliError::new("No clipboard tool found").hint(
            "Install wl-clipboard (Wayland) or xclip (X11), or set HEDGESYNC_CLIP_COPY_CMD / HEDGESYNC_CLIP_PASTE_CMD.",
        )
    })?;
    if from_clipboard && system.types().is_none() {
        ctx.warn(&format!(
            "{} cannot list the clipboard's content types, so entries password managers mark as secret are not recognised and will be copied to the note too.",
            system.name()
        ));
    }
    let note = clip_note()?;
    let mut live = if from_clipboard { ctx.open_for_edit(&note)? } else { ctx.open(&note)? };
    let newest = |live: &LiveSession| clip_note::parse(live.text()).into_iter().next().map(|e| e.text);
    let mut last_note = newest(&live);
    let mut last_system = system.paste();
    let image_now = || {
        let blank = system.paste().is_none_or(|t| t.trim().is_empty());
        let types = system.types().unwrap_or_else(|| vec!["image/png".into()]);
        (system.supports_images() && blank && has_image(&types)).then(|| system.paste_image()).flatten()
    };
    let mut last_image = if from_clipboard { image_now().map(|p| sha(&p)) } else { None };
    // The clipboard may hand an image we put there back re-encoded.
    let mut echo_image = false;
    let log = |msg: &str| ctx.info(&format!("{} {msg}", ctx.paint("2", &local_time(now_ms(), "%H:%M:%S"))));
    let directions: Vec<&str> = [(to_clipboard, "note → clipboard"), (from_clipboard, "clipboard → note")]
        .iter()
        .filter(|d| d.0)
        .map(|d| d.1)
        .collect();
    ctx.info(&format!(
        "{} {} {}",
        ctx.paint("36", "Watching"),
        note.url(),
        ctx.paint("2", &format!("({}; {}; Ctrl+C stops)", directions.join(", "), system.name()))
    ));
    interrupt::install();
    let mut remote_due: Option<Instant> = None;
    let mut next_poll = Instant::now() + interval;
    while !interrupt::requested() {
        let deadline =
            remote_due.map_or(next_poll, |r| r.min(next_poll)).min(Instant::now() + Duration::from_millis(250));
        match live.next_event(Some(deadline))? {
            // Wait for typing on the phone to pause.
            Some(Event::Remote { .. } | Event::Resynced(_)) => {
                remote_due = Some(Instant::now() + Duration::from_millis(800))
            }
            Some(Event::Deleted) => {
                ctx.warn("The clipboard note was deleted");
                return Err(CliError::silent());
            }
            Some(Event::Stopped(e)) => return Err(e.into()),
            _ => {}
        }
        let now = Instant::now();
        if remote_due.is_some_and(|r| now >= r) {
            remote_due = None;
            if let Some(text) = newest(&live).filter(|t| Some(t) != last_note.as_ref()) {
                last_note = Some(text.clone());
                if to_clipboard && Some(&text) != last_system.as_ref() {
                    match clip_note::image(&text) {
                        Some((_, url)) if system.supports_images() => match download_image(ctx, &url).and_then(|png| {
                            system.copy_image(&png).map_err(CliError::new)?;
                            Ok(png)
                        }) {
                            Ok(png) => {
                                last_image = Some(sha(&png));
                                echo_image = true;
                                log(&format!("note → clipboard (image, {} bytes)", png.len()));
                            }
                            Err(e) => ctx.warn(&e.message),
                        },
                        _ => match system.copy(&text) {
                            Ok(()) => {
                                log(&format!("note → clipboard ({} characters)", text.chars().count()));
                                last_system = Some(text);
                            }
                            Err(e) => ctx.warn(&e),
                        },
                    }
                }
            }
        }
        if !from_clipboard || now < next_poll {
            continue;
        }
        next_poll = now + interval;
        let text = system.paste();
        if text.as_deref().is_none_or(|t| t.trim().is_empty()) && system.supports_images() {
            // No text: maybe an image (a screenshot).
            if let Some(png) = image_now() {
                let hash = sha(&png);
                if Some(&hash) == last_image.as_ref() {
                    echo_image = false;
                } else {
                    last_image = Some(hash);
                    if echo_image {
                        echo_image = false;
                    } else if !is_concealed(&system.types().unwrap_or_default()) {
                        let name = format!("clipboard-{}.png", local_time(now_ms(), "%Y-%m-%d-%H%M%S"));
                        match upload_image(ctx, &png, &name) {
                            Ok(entry) => {
                                add(&mut live, &entry, keep, true)?;
                                last_note = Some(entry);
                                log(&format!("clipboard → note (image, {} bytes)", png.len()));
                            }
                            Err(e) => ctx.warn(&format!("Image upload failed: {}", e.message)),
                        }
                    }
                }
            }
        }
        let Some(text) = text else { continue };
        if Some(&text) == last_system.as_ref() {
            continue;
        }
        last_system = Some(text.clone());
        if text.trim().is_empty() || Some(&text) == last_note.as_ref() {
            continue;
        }
        if is_concealed(&system.types().unwrap_or_default()) {
            log("skipped a secret (marked by a password manager)");
            continue;
        }
        add(&mut live, &text, keep, false)?;
        log(&format!("clipboard → note ({} characters)", text.chars().count()));
        last_note = Some(text);
    }
    let _ = live.flush(ACK_TIMEOUT);
    Ok(())
}
