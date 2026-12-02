//! bridge: keystroke-level live editing from an editor plugin. JSON lines on
//! stdin/stdout (see crate::bridge for the protocol); status on stderr.

use std::io::{BufRead, Write};
use std::time::Duration;

use clap::Args;
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{ErrorKind, Event, TextOperation};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::bridge::{Doc, EditorBridge, PROTOCOL};
use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};

/// Live-edit a note from an editor plugin (JSON lines over stdio)
#[derive(Args)]
#[command(after_help = "Used by the Neovim plugin; not meant to be run by hand. Speaks newline-delimited
JSON on stdin and stdout. HEDGESYNC_BRIDGE_LOG=<file> traces the protocol.

EXAMPLES:
  hedgesync bridge --info")]
pub struct Bridge {
    /// The note's URL
    #[arg(required_unless_present = "info")]
    url: Option<String>,
    /// Print the protocol version this binary speaks, and exit
    #[arg(long)]
    info: bool,
}

struct SessionDoc<'a>(&'a mut AsyncSession);

impl Doc for SessionDoc<'_> {
    fn text(&self) -> &str {
        self.0.text()
    }
    fn submit(&mut self, op: TextOperation) -> std::result::Result<(), String> {
        self.0.submit(op).map_err(|e| e.to_string())
    }
}

/// Why the note is read-only, short enough for one editor message line.
fn short_reason(permission: &str, server: &str) -> Option<String> {
    match permission {
        "editable" | "limited" => Some(format!("log in: hedgesync login {server} --save")),
        "locked" | "private" | "protected" => Some("only the owner can edit".into()),
        _ => None,
    }
}

fn note_state(live: &AsyncSession) -> Value {
    let editable = live.can_edit();
    let mut v = json!({ "title": live.note_info().title, "editable": editable });
    if !editable {
        if let Some(r) = short_reason(&live.note_info().permission, live.server_url()) {
            v["reason"] = json!(r);
        }
    }
    v
}

struct Out {
    log: Option<std::fs::File>,
}

impl Out {
    fn send(&mut self, mut message: Value, extra: Option<Value>) {
        if let (Some(Value::Object(e)), Value::Object(m)) = (extra, &mut message) {
            m.extend(e);
        }
        let line = message.to_string();
        self.trace('>', &line);
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }

    fn trace(&mut self, dir: char, line: &str) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{} {dir} {line}", crate::commands::settings::now_ms());
        }
    }
}

impl Bridge {
    pub fn run(self, ctx: &Context) -> Result<()> {
        if self.info {
            // For editor health checks: which protocol this binary speaks.
            println!("{}", json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") }));
            return Ok(());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(self.run_async(ctx))
    }

    async fn run_async(self, ctx: &Context) -> Result<()> {
        let log = std::env::var_os("HEDGESYNC_BRIDGE_LOG")
            .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        let mut out = Out { log };
        let note = note_arg(self.url.as_deref().unwrap_or_default())?;
        // Status goes to stderr only through `out`; keep the connect quiet.
        let mut quiet = ctx.clone();
        quiet.quiet = true;
        let mut live = match quiet.open_async(&note, None).await {
            Ok(l) => l,
            Err(e) => {
                out.send(json!({ "t": "error", "message": e.message, "fatal": true }), None);
                return Err(e);
            }
        };
        out.send(
            json!({ "t": "ready", "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION"), "url": note.url(), "noteId": note.note_id }),
            Some(note_state(&live)),
        );
        let (mut bridge, reset) = EditorBridge::new(live.text());
        out.send(reset, None);

        // Lines from stdin, read on a thread; None at the end.
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<String>>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.send(Some(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });

        let mut cursors_due: Option<Instant> = Some(Instant::now());
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        'run: loop {
            tokio::select! {
                first = rx.recv() => {
                    // Everything that arrived together, as one batch.
                    let mut lines = vec![first.flatten()];
                    while let Ok(l) = rx.try_recv() {
                        lines.push(l);
                    }
                    let mut messages = Vec::new();
                    let mut close = false;
                    for line in lines {
                        let Some(line) = line else { close = true; break };
                        if line.trim().is_empty() {
                            continue;
                        }
                        out.trace('<', &line);
                        match serde_json::from_str::<Value>(&line) {
                            Ok(m) if m["t"] == "close" => close = true,
                            Ok(m) => messages.push(m),
                            Err(_) => eprintln!("bridge: ignoring malformed message: {}", line.chars().take(200).collect::<String>()),
                        }
                    }
                    let fx = bridge.handle_batch(&mut SessionDoc(&mut live), &messages);
                    for e in fx.submit_errors {
                        out.send(json!({ "t": "error", "message": format!("Edit not sent: {e}") }), None);
                    }
                    for reason in fx.desyncs {
                        out.send(json!({ "t": "status", "state": "desync", "message": format!("Buffer resynchronised ({reason})") }), None);
                    }
                    for m in fx.messages {
                        out.send(m, None);
                    }
                    if let Some(cursor) = fx.cursor {
                        let _ = live.set_cursor(cursor);
                    }
                    if close {
                        break 'run;
                    }
                }
                event = live.next_event() => match event {
                    Ok(Event::Remote { operation, .. }) => {
                        if let Some(m) = bridge.on_remote(operation) {
                            out.send(m, None);
                        }
                        cursors_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(30));
                    }
                    Ok(Event::Resynced(_)) => {
                        if let Some(m) = bridge.catch_up(live.text()) {
                            out.send(m, None);
                        }
                        out.send(json!({ "t": "status", "state": "connected" }), None);
                    }
                    Ok(Event::Presence) => {
                        cursors_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(30));
                    }
                    Ok(Event::NoteInfo(_)) => {
                        out.send(json!({ "t": "note" }), Some(note_state(&live)));
                    }
                    Ok(Event::Disconnected { error, .. }) => {
                        out.send(json!({ "t": "status", "state": "disconnected", "message": error.to_string() }), None);
                        out.send(json!({ "t": "status", "state": "reconnecting" }), None);
                    }
                    Ok(Event::Deleted) => {
                        out.send(json!({ "t": "error", "message": "The note was deleted", "fatal": true }), None);
                        return Ok(());
                    }
                    Ok(Event::Stopped(e)) | Err(e) => {
                        let message = if e.kind() == ErrorKind::NotFound {
                            "The note was deleted".to_owned()
                        } else {
                            format!("Reconnecting failed; edits are no longer synced ({e})")
                        };
                        out.send(json!({ "t": "error", "message": message, "fatal": true }), None);
                        return Err(CliError::silent());
                    }
                    Ok(_) => {}
                },
                _ = tokio::time::sleep_until(cursors_due.unwrap_or_else(Instant::now)), if cursors_due.is_some() => {
                    cursors_due = None;
                    out.send(bridge.cursors(live.others()), None);
                }
                _ = &mut ctrl_c => break 'run,
            }
        }
        if let Err(e) = live.flush(Duration::from_secs(5)).await {
            eprintln!("bridge: last edits may not have reached the server: {e}");
        }
        Ok(())
    }
}
