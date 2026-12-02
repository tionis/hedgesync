//! mirror: keep a target note in sync with a source note (or both ways).

use std::time::Duration;

use clap::Args;
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{ErrorKind, Event};
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::commands::settings::{clock_time, now_ms};
use crate::context::{iso_time, note_arg, read_only_reason, Context};
use crate::error::{CliError, Result};
use crate::filters::{self, Filter, FilterOptions, Layout};

/// Keep a note in sync with another, live
#[derive(Args)]
#[command(after_help = "Copies the source note to the target, then keeps the target in sync with every
edit to the source until Ctrl+C. One-way, edits made directly to the target
are overwritten by the next source edit. With --bidirectional, edits on either
side are copied to the other; when both change at once, both sets of edits
are kept (three-way merge with operational transformation).

FILTERS (repeatable; one-way only):
  Filters fail closed, to keep secrets secret: a block that is not closed
  hides everything after it, as does a comment still being typed (<!-- g...),
  and when --filter fails the target is not updated. With filters the target
  is updated after a 1 s pause in typing. The source should be readable by
  fewer people than the target; mirror warns if it is not.

With --json, events are printed one per line: ready, initial-sync, sync,
merge, disconnect, reconnect, error.

EXAMPLES:
  hedgesync mirror https://md.example.com/source https://md.example.com/target
  hedgesync mirror https://md.example.com/doc1 https://md.example.com/doc2 --bidirectional
  hedgesync mirror https://md.example.com/src https://md.example.com/dest --demote
  # A player handout from the GM's notes, without the secrets
  hedgesync mirror https://md.example.com/gm https://md.example.com/players --strip gm
  # Across servers
  hedgesync mirror https://md1.example.com/abc https://md2.example.com/xyz \\
    --source-cookie 'connect.sid=...' --target-cookie 'connect.sid=...'")]
pub struct Mirror {
    /// The source note's URL
    source: String,
    /// The target note's URL
    target: String,
    /// Sync edits both ways
    #[arg(short, long)]
    bidirectional: bool,
    /// Session cookie for the source's server
    #[arg(long, value_name = "COOKIE", hide_env_values = true)]
    source_cookie: Option<String>,
    /// Session cookie for the target's server
    #[arg(long, value_name = "COOKIE", hide_env_values = true)]
    target_cookie: Option<String>,
    /// Demote headings by one level in the target
    #[arg(long, help_heading = "Transforms", conflicts_with_all = ["promote", "shift"])]
    demote: bool,
    /// Promote headings by one level in the target
    #[arg(long, help_heading = "Transforms", conflicts_with = "shift")]
    promote: bool,
    /// Shift heading levels by N in the target
    #[arg(long, value_name = "N", help_heading = "Transforms", allow_hyphen_values = true)]
    shift: Option<i32>,
    /// Text at the start of the target
    #[arg(long, value_name = "TEXT", help_heading = "Transforms")]
    prepend: Option<String>,
    /// Text at the end of the target
    #[arg(long, value_name = "TEXT", help_heading = "Transforms")]
    append: Option<String>,
    /// Text before each plain paragraph line
    #[arg(long, value_name = "TEXT", help_heading = "Transforms")]
    wrap_prefix: Option<String>,
    /// Text after each plain paragraph line
    #[arg(long, value_name = "TEXT", help_heading = "Transforms")]
    wrap_suffix: Option<String>,
    /// Remove <!-- NAME --> ... <!-- /NAME --> blocks and ::NAME ...:: spans
    #[arg(long, value_name = "NAME", help_heading = "Filters")]
    strip: Vec<String>,
    /// Keep only the content of those blocks and spans
    #[arg(long, value_name = "NAME", help_heading = "Filters")]
    only: Vec<String>,
    /// Remove sections whose heading matches (with their subsections)
    #[arg(long, value_name = "REGEX", help_heading = "Filters")]
    strip_heading: Vec<String>,
    /// Rewrite matches: /re/flags=text ($1, $& work)
    #[arg(long, value_name = "SPEC", help_heading = "Filters")]
    replace: Vec<String>,
    /// Pipe the text through a shell command
    #[arg(long, value_name = "CMD", help_heading = "Filters")]
    filter: Vec<String>,
}

/// Who can read a note: 0 owner only, 1 signed-in users, 2 anyone with the link.
fn readers(permission: &str) -> u8 {
    match permission {
        "private" => 0,
        "limited" | "protected" => 1,
        _ => 2,
    }
}

/// Filtering hides nothing if the target's audience can read the source anyway.
pub fn audience_warning(source: &str, target: &str) -> Option<String> {
    if readers(source) == 0 || readers(source) < readers(target) {
        return None;
    }
    Some(format!(
        "The source note ({source}) is readable by everyone who can read the target ({target}): \
         filtering hides nothing from them. Restrict the source (hedgesync permission <url> private)."
    ))
}

pub struct SyncEvent {
    pub direction: &'static str,
    pub merged: bool,
    pub length: usize,
}

/// Where two notes last agreed, and how to bring them together.
pub struct NoteMirror {
    pub bidirectional: bool,
    pub transform: Option<Filter>,
    /// The last text both had (source space).
    pub base: String,
}

impl NoteMirror {
    fn desired(&self, source: &str) -> Result<String> {
        match &self.transform {
            Some(t) => t(source),
            None => Ok(source.to_owned()),
        }
    }

    /// Copy the source to the target.
    pub fn start(&mut self, source: &mut AsyncSession, target: &mut AsyncSession) -> Result<Option<SyncEvent>> {
        let content = source.text().to_owned();
        let desired = self.desired(&content)?;
        self.base = content;
        if target.text() == desired {
            return Ok(None);
        }
        target.set_text(&desired)?;
        Ok(Some(SyncEvent { direction: "source→target", merged: false, length: desired.len() }))
    }

    /// Bring the notes together; what was done, or None.
    pub fn sync_once(&mut self, source: &mut AsyncSession, target: &mut AsyncSession) -> Result<Option<SyncEvent>> {
        let s = source.text().to_owned();
        let t = target.text().to_owned();
        if !self.bidirectional {
            let desired = self.desired(&s)?;
            self.base = s;
            if t == desired {
                return Ok(None);
            }
            target.set_text(&desired)?;
            return Ok(Some(SyncEvent { direction: "source→target", merged: false, length: desired.len() }));
        }
        if s == t {
            self.base = s;
            return Ok(None);
        }
        if t == self.base {
            target.set_text(&s)?;
            self.base = s;
            return Ok(Some(SyncEvent { direction: "source→target", merged: false, length: self.base.len() }));
        }
        if s == self.base {
            source.set_text(&t)?;
            self.base = t;
            return Ok(Some(SyncEvent { direction: "target→source", merged: false, length: self.base.len() }));
        }
        let merged = hedgesync_core::merge::merge(&self.base, &s, &t)
            .map_err(|e| CliError::new(format!("Could not merge: {e}")))?
            .text;
        source.set_text(&merged)?;
        target.set_text(&merged)?;
        let length = merged.len();
        self.base = merged;
        Ok(Some(SyncEvent { direction: "both", merged: true, length }))
    }
}

fn check_editable(live: &AsyncSession, which: &str) -> Result<()> {
    if live.can_edit() {
        return Ok(());
    }
    let permission = &live.note_info().permission;
    let mut e = CliError::new(format!("No edit permission for the {which} note (permission: {permission})"));
    e.hint = read_only_reason(permission, live.server_url());
    Err(e)
}

enum Step {
    Event(&'static str, hedgesync_core::Result<Event>),
    Due,
    Stop,
}

impl Mirror {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(self.run_async(ctx))
    }

    fn layout(&self) -> Layout {
        let heading_shift = if self.demote {
            1
        } else if self.promote {
            -1
        } else {
            self.shift.unwrap_or(0)
        };
        Layout {
            heading_shift,
            wrap_prefix: self.wrap_prefix.clone().unwrap_or_default(),
            wrap_suffix: self.wrap_suffix.clone().unwrap_or_default(),
            prepend: self.prepend.clone().unwrap_or_default(),
            append: self.append.clone().unwrap_or_default(),
        }
    }

    async fn run_async(self, ctx: &Context) -> Result<()> {
        let source_ref =
            note_arg(&self.source).map_err(|e| CliError::new(format!("Invalid source URL: {}", e.message)))?;
        let target_ref =
            note_arg(&self.target).map_err(|e| CliError::new(format!("Invalid target URL: {}", e.message)))?;
        let filter = filters::create(&FilterOptions {
            only: &self.only,
            strip: &self.strip,
            strip_heading: &self.strip_heading,
            replace: &self.replace,
            filter: &self.filter,
        })?;
        let layout = self.layout();
        let filtered = filter.is_some();
        let transformed = !layout.is_identity();
        // Filters first (they look for markers and headings as written), then the layout.
        let transform: Option<Filter> = match (filter, transformed) {
            (None, false) => None,
            (None, true) => Some(Box::new(move |t| Ok(layout.apply(t)))),
            (Some(f), false) => Some(f),
            (Some(f), true) => Some(Box::new(move |t| Ok(layout.apply(&f(t)?)))),
        };
        if transform.is_some() && self.bidirectional {
            return Err(CliError::new(
                "Transforms and filters only work one-way; drop --bidirectional or those options",
            ));
        }

        let log = |event: &str, data: Value| {
            if ctx.json {
                let mut line = json!({ "event": event, "time": iso_time(now_ms()) });
                if let Value::Object(m) = data {
                    line.as_object_mut().unwrap().extend(m);
                }
                println!("{line}");
            } else if !ctx.quiet {
                let fields: Vec<String> = data
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| {
                                format!("{}={}", ctx.paint("33", k), v.as_str().map_or(v.to_string(), str::to_owned))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                eprintln!("{} {} {}", ctx.paint("2", &clock_time(now_ms())), ctx.paint("36", event), fields.join(" "));
            }
        };

        let mode = if self.bidirectional { "bidirectional" } else { "one-way" };
        ctx.info(&format!("{} {}", ctx.paint("36", "Source:"), source_ref.url()));
        ctx.info(&format!("{} {}", ctx.paint("36", "Target:"), target_ref.url()));
        let mut source = ctx.open_async(&source_ref, self.source_cookie.clone()).await?;
        let mut target = ctx.open_async(&target_ref, self.target_cookie.clone()).await?;
        check_editable(&target, "target")?;
        if self.bidirectional {
            check_editable(&source, "source")?;
        }
        if filtered {
            if let Some(w) = audience_warning(&source.note_info().permission, &target.note_info().permission) {
                ctx.warn(&w);
            }
        }
        // With a filter, wait for typing to pause: a marker half typed is not yet a marker.
        let debounce = Duration::from_millis(if filtered { 1000 } else { 150 });
        let mut mirror = NoteMirror { bidirectional: self.bidirectional, transform, base: String::new() };
        if let Some(e) = mirror.start(&mut source, &mut target)? {
            log("initial-sync", json!({ "direction": e.direction, "length": e.length }));
        }
        log("ready", json!({ "mode": mode }));
        ctx.info(&ctx.paint("2", "Press Ctrl+C to stop"));

        let mut due: Option<Instant> = None;
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        loop {
            let step = tokio::select! {
                e = source.next_event() => Step::Event("source", e),
                e = target.next_event() => Step::Event("target", e),
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => Step::Due,
                _ = &mut ctrl_c => Step::Stop,
            };
            match step {
                Step::Stop => break,
                Step::Due => {
                    due = None;
                    match mirror.sync_once(&mut source, &mut target) {
                        Ok(Some(e)) => log(
                            if e.merged { "merge" } else { "sync" },
                            json!({ "direction": e.direction, "length": e.length }),
                        ),
                        Ok(None) => {}
                        Err(e) => log("error", json!({ "message": e.message })),
                    }
                }
                Step::Event(which, event) => match event {
                    Ok(Event::Remote { .. }) => due = Some(Instant::now() + debounce),
                    Ok(Event::Resynced(r)) => {
                        log("reconnect", json!({ "document": which, "outcome": format!("{r:?}").to_lowercase() }));
                        due = Some(Instant::now() + debounce);
                    }
                    Ok(Event::Disconnected { error, .. }) => {
                        log("disconnect", json!({ "document": which, "reason": error.to_string() }))
                    }
                    Ok(Event::Deleted) => {
                        return Err(CliError::new(format!("The {which} note was deleted; mirror stopped")));
                    }
                    Ok(Event::Stopped(e)) | Err(e) => {
                        if e.kind() == ErrorKind::NotFound {
                            return Err(CliError::new(format!("The {which} note was deleted; mirror stopped")));
                        }
                        return Err(CliError::from(e));
                    }
                    Ok(_) => {}
                },
            }
        }
        if due.is_some() {
            let _ = mirror.sync_once(&mut source, &mut target);
        }
        let flush = Duration::from_secs(5);
        let _ = tokio::join!(source.flush(flush), target.flush(flush));
        ctx.info(&ctx.paint("36", "Mirror stopped."));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audience() {
        assert!(audience_warning("private", "freely").is_none());
        assert!(audience_warning("limited", "freely").is_none());
        assert!(audience_warning("limited", "limited").unwrap().contains("hides nothing"));
        assert!(audience_warning("freely", "private").unwrap().contains("hides nothing"));
    }
}
