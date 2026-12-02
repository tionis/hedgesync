//! Commands over plain HTTP (no realtime session).

use std::path::PathBuf;

use clap::Args;
use hedgesync_core::api::PublicView;
use serde_json::json;

use crate::context::{note_arg, output, server_arg, Context};
use crate::error::Result;

/// Download a note's saved text over HTTP (no realtime session)
#[derive(Args)]
#[command(
    after_help = "HedgeDoc saves the realtime text every few seconds; hedgesync get reads the\nlive text instead.\n\nEXAMPLES:\n  hedgesync download https://md.example.com/abc123 -o note.md"
)]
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
        if ctx.json {
            ctx.result(json!({ "content": text }), || {});
            return Ok(());
        }
        output(ctx, self.output.as_ref(), text.as_bytes())
    }
}

/// Print a note's published URL (or its slide view)
#[derive(Args)]
#[command(
    after_help = "EXAMPLES:\n  hedgesync publish https://md.example.com/abc123\n  hedgesync publish https://md.example.com/abc123 --slides"
)]
pub struct Publish {
    /// The note's URL
    url: String,
    /// The slide view (/p/...) instead of the published page (/s/...)
    #[arg(long)]
    slides: bool,
}

impl Publish {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let view = if self.slides { PublicView::Slides } else { PublicView::Published };
        let url = ctx.client(&note.server_url, false)?.public_url(&note.note_id, view)?;
        ctx.result(json!({ "url": url }), || println!("{url}"));
        Ok(())
    }
}

/// Show the account a session cookie belongs to
#[derive(Args)]
#[command(after_help = "EXAMPLES:\n  hedgesync me https://md.example.com")]
pub struct Me {
    /// The server's URL
    server: String,
}

impl Me {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let server = server_arg(&self.server)?;
        let profile = ctx.client(&server, true)?.profile()?;
        ctx.result(json!({ "id": profile.id, "name": profile.name, "photo": profile.photo }), || {
            println!("{} ({})", profile.name, profile.id)
        });
        Ok(())
    }
}
