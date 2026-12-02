//! Commands on a live session: read and write a note's text.

use std::path::PathBuf;

use clap::Args;
use hedgesync_core::blocking::LiveSession;
use hedgesync_core::text::utf16_len;
use hedgesync_core::TextOperation;
use serde_json::json;

use crate::context::{input, note_arg, output, Context, ACK_TIMEOUT};
use crate::error::Result;

/// Print a note's current text (live, including edits not yet saved)
#[derive(Args)]
#[command(
    after_help = "EXAMPLES:\n  hedgesync get https://md.example.com/abc123 > note.md\n  hedgesync get https://md.example.com/abc123 -o backup.md"
)]
pub struct Get {
    /// The note's URL
    url: String,
    /// Write the text to a file instead of stdout
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
}

impl Get {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let live = ctx.open(&note)?;
        let text = live.text();
        if ctx.json {
            ctx.result(json!({ "content": text, "revision": live.revision() }), || {});
            return Ok(());
        }
        output(ctx, self.output.as_ref(), text.as_bytes())
    }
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

/// Replace a note's text (sent as a minimal edit, so cursors survive)
#[derive(Args)]
#[command(
    after_help = "EXAMPLES:\n  hedgesync set https://md.example.com/abc123 -f document.md\n  echo '# Hello' | hedgesync set https://md.example.com/abc123"
)]
pub struct Set {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Set {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let text = input(self.input.file.as_ref(), &self.input.text)?;
        let mut live = ctx.open_for_edit(&note)?;
        let changed = live.text() != text;
        live.set_text(&text)?;
        finish(ctx, &mut live, "set", changed)
    }
}

/// Add text at the end of a note
#[derive(Args)]
#[command(
    after_help = "EXAMPLES:\n  hedgesync append https://md.example.com/abc123 '- [ ] buy milk'\n  date | hedgesync append https://md.example.com/abc123"
)]
pub struct Append {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Append {
    pub fn run(self, ctx: &Context) -> Result<()> {
        insert_at(ctx, &self.url, &self.input, "append", |live| utf16_len(live.text()))
    }
}

/// Add text at the start of a note
#[derive(Args)]
#[command(
    after_help = "EXAMPLES:\n  hedgesync prepend https://md.example.com/abc123 'Updated daily.'\n  hedgesync prepend https://md.example.com/abc123 -f header.md"
)]
pub struct Prepend {
    /// The note's URL
    url: String,
    #[command(flatten)]
    input: TextInput,
}

impl Prepend {
    pub fn run(self, ctx: &Context) -> Result<()> {
        insert_at(ctx, &self.url, &self.input, "prepend", |_| 0)
    }
}

fn insert_at(
    ctx: &Context,
    url: &str,
    input_args: &TextInput,
    action: &str,
    position: impl Fn(&LiveSession) -> usize,
) -> Result<()> {
    let note = note_arg(url)?;
    let text = input(input_args.file.as_ref(), &input_args.text)?;
    let mut live = ctx.open_for_edit(&note)?;
    let len = utf16_len(live.text());
    let at = position(&live);
    let mut op = TextOperation::new();
    op.retain(at).insert(&text).retain(len - at);
    live.submit(op)?;
    finish(ctx, &mut live, action, !text.is_empty())
}

/// Wait until the server has the edit, then report.
fn finish(ctx: &Context, live: &mut LiveSession, action: &str, changed: bool) -> Result<()> {
    live.flush(ACK_TIMEOUT)?;
    let length = utf16_len(live.text());
    ctx.result(json!({ "action": action, "changed": changed, "length": length, "revision": live.revision() }), || {
        if !changed {
            ctx.info("No change: the note already had this text");
        } else if !ctx.quiet {
            eprintln!("{}", ctx.paint("32", &format!("✓ Note updated ({length} characters)")));
        }
    });
    Ok(())
}

/// Show a note's title, permission, owner, size and who is in it
#[derive(Args)]
pub struct Info {
    /// The note's URL
    url: String,
}

impl Info {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let live = ctx.open(&note)?;
        // The view count and description come over HTTP; left out if that fails.
        let details = ctx.client(&note.server_url, false).ok().and_then(|c| c.info(&note.note_id).ok());
        let info = live.note_info();
        let text = live.text();
        let lines = text.lines().count();
        let length = utf16_len(text);
        let others: Vec<_> = live
            .others()
            .map(|u| json!({ "name": u.name, "signedIn": u.user_id.is_some() || u.login, "color": u.color }))
            .collect();
        let data = json!({
            "title": info.title,
            "permission": info.permission,
            "owner": info.owner,
            "lastChangeUser": info.last_change_user,
            "updateTime": info.update_time,
            "revision": live.revision(),
            "length": length,
            "lines": lines,
            "canEdit": live.can_edit(),
            "online": others,
            "viewCount": details.as_ref().map(|d| d.view_count),
            "description": details.as_ref().and_then(|d| d.description.clone()),
            "createTime": details.as_ref().and_then(|d| d.create_time.clone()),
        });
        ctx.result(data, || {
            let b = |s: &str| ctx.paint("1", s);
            let none = |v: &Option<String>| v.clone().unwrap_or_else(|| "(none)".into());
            println!("{} {}", b("Title:"), if info.title.is_empty() { "(untitled)" } else { &info.title });
            let ro = if live.can_edit() { String::new() } else { ctx.paint("2", " (read-only for you)") };
            println!("{} {}{ro}", b("Permission:"), info.permission);
            println!("{} {}", b("Owner:"), none(&info.owner));
            if let Some(d) = &details {
                println!("{} {}", b("Created:"), none(&d.create_time));
                println!("{} {}", b("Updated:"), none(&d.update_time));
                println!("{} {}", b("Views:"), d.view_count);
                if let Some(desc) = &d.description {
                    println!("{} {desc}", b("Description:"));
                }
            }
            println!("{} {length} characters, {lines} lines (revision {})", b("Size:"), live.revision());
            let names: Vec<String> = live
                .others()
                .map(|u| {
                    let guest = u.user_id.is_none() && !u.login;
                    format!(
                        "{}{}",
                        u.name.as_deref().unwrap_or("Guest"),
                        if guest { ctx.paint("2", " (guest)") } else { String::new() }
                    )
                })
                .collect();
            println!("{} {}", b("Online:"), if names.is_empty() { "nobody else".into() } else { names.join(", ") });
        });
        Ok(())
    }
}
