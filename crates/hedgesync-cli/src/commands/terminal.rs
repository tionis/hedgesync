//! terminal: a shared shell session inside a note.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};
use crate::terminal::{default_shell, Options, Report, Terminal as Engine};

/// Share a shell session through a note
#[derive(Args)]
#[command(
    visible_alias = "term",
    after_help = "Turns a code block in the note into a terminal. Type a command after the $
prompt and press Enter: hedgesync runs it on this machine, streams the output
into the note and adds a new prompt. One shell runs for the whole session,
so cd, variables and functions persist.

  ```terminal
  $ uname -a
  Linux box 6.12.0 x86_64 GNU/Linux
  $
  ```

The block is added at the end of the note if it has none. Multi-line input
(heredocs, pasted scripts) runs once it ends in an empty line. Commands get
no input (stdin is /dev/null) and no TTY, so interactive programs such as
editors, pagers and password prompts do not work. Ctrl+C stops the session
and marks the block [terminal closed]. With --json, events are printed as
JSON lines.

SECURITY:
  Whoever may run commands gets a shell on this machine as you. By default
  only your own account (from the session cookie) may; input that anyone
  else edited is refused, not run. Without a signed-in session you must say
  who may run commands.

EXAMPLES:
  hedgesync terminal https://md.example.com/ops
  hedgesync terminal https://md.example.com/ops --cwd ~/project --timeout 300
  hedgesync terminal https://md.example.com/demo --shell sh -u 7f3c..."
)]
pub struct Terminal {
    /// The note's URL
    url: String,
    /// Account id allowed to run commands (repeatable; replaces the default
    /// of your own account). See ids with: hedgesync users <url> --json
    #[arg(short = 'u', long, value_name = "ID", conflicts_with = "anyone")]
    allow_user: Vec<String>,
    /// Let everyone who can edit the note run commands
    #[arg(long)]
    anyone: bool,
    /// POSIX shell to use (default: bash, else sh)
    #[arg(long, value_name = "SHELL")]
    shell: Option<String>,
    /// Directory the shell starts in
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Info string of the terminal block
    #[arg(long, value_name = "NAME", default_value = "terminal")]
    block: String,
    /// Kill commands after this many seconds (restarts the shell, so its
    /// state is lost)
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// Output shown per command, in characters
    #[arg(long, value_name = "CHARS", default_value_t = 20000)]
    max_output: usize,
}

impl Terminal {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let timeout = match self.timeout {
            Some(t) if !(t.is_finite() && t > 0.0) => {
                return Err(CliError::new(format!("--timeout must be a number of seconds, got '{t}'")));
            }
            Some(t) => Some(
                Duration::try_from_secs_f64(t)
                    .map_err(|_| CliError::new(format!("--timeout is out of range, got '{t}'")))?,
            ),
            None => None,
        };
        if self.max_output < 1 {
            return Err(CliError::new("--max-output must be positive"));
        }
        let cwd = match &self.cwd {
            Some(d) if !d.is_dir() => return Err(CliError::new(format!("Not a directory: {}", d.display()))),
            Some(d) => Some(std::path::absolute(d).unwrap_or_else(|_| d.clone())),
            None => None,
        };
        let allowed = if self.anyone {
            None
        } else if !self.allow_user.is_empty() {
            Some(self.allow_user.clone())
        } else {
            let profile = match ctx.cookie_for(&note.server_url)? {
                Some(_) => ctx.client(&note.server_url, true)?.profile().ok(),
                None => None,
            };
            let Some(profile) = profile else {
                return Err(CliError::new("Not signed in, so there is no account to limit commands to").hint(
                    "Sign in (hedgesync login <server> --save), name accounts with --allow-user <id>, or pass --anyone.",
                ));
            };
            ctx.info(&ctx.paint("2", &format!("Only {} may run commands", profile.name)));
            Some(vec![profile.id])
        };
        let shell = self.shell.clone().unwrap_or_else(default_shell);
        let mut engine = Engine::new(Options {
            block: self.block.clone(),
            shell: shell.clone(),
            cwd,
            env: vec![("HEDGESYNC_NOTE".into(), note.url())],
            allowed,
            timeout,
            max_output: self.max_output,
        })
        .map_err(CliError::new)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(async move {
            let mut live = ctx.open_async_for_edit(&note).await?;
            if self.anyone {
                let permission = live.note_info().permission.clone();
                ctx.warn(&format!("Anyone who can edit this note (permission: {permission}) can run commands as you."));
            }
            let stop = CancellationToken::new();
            let on_signal = stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                on_signal.cancel();
            });
            ctx.info(&ctx.paint(
                "36",
                &format!("Terminal running in the ```{} block (shell: {shell}). Ctrl+C to stop.", self.block),
            ));
            let log = |record: serde_json::Value, human: String| {
                if ctx.json {
                    let mut record = record;
                    record["time"] = json!(jiff::Timestamp::now().to_string());
                    println!("{record}");
                } else {
                    ctx.info(&human);
                }
            };
            let first_line = |c: &str| {
                let more = if c.contains('\n') { ctx.paint("2", " …") } else { String::new() };
                format!("{}{more}", c.lines().next().unwrap_or(""))
            };
            let mut report = |r: Report| match r {
                Report::Command { command, user } => {
                    let who = user.as_ref().map_or("unknown", |u| u.shown()).to_owned();
                    log(
                        json!({ "event": "command", "command": command,
                            "user": user.as_ref().and_then(|u| u.name.clone()),
                            "userid": user.as_ref().and_then(|u| u.user_id.clone()) }),
                        format!("{} {} {}", ctx.paint("2", &format!("[{who}]")), ctx.paint("36", "$"), first_line(&command)),
                    );
                }
                Report::Done { command, code, duration, timed_out } => {
                    let status = if timed_out {
                        "timed out".to_owned()
                    } else {
                        code.map_or("killed".to_owned(), |c| format!("exit {c}"))
                    };
                    log(
                        json!({ "event": "done", "command": command, "code": code, "timedOut": timed_out,
                            "durationMs": duration.as_millis() as u64 }),
                        ctx.paint(
                            if code == Some(0) { "2" } else { "33" },
                            &format!("  {status}, {:.1}s", duration.as_secs_f64()),
                        ),
                    );
                }
                Report::Refused { command, users } => {
                    let names: Vec<&str> = users.iter().map(|u| u.shown()).collect();
                    log(
                        json!({ "event": "refused", "command": command,
                            "users": users.iter().map(|u| json!({ "name": u.name, "userid": u.user_id })).collect::<Vec<_>>() }),
                        ctx.paint("31", &format!("  refused (edited by {}): {}", names.join(", "), first_line(&command))),
                    );
                }
                Report::Warning(w) => ctx.warn(&w),
            };
            let deleted = engine.run(&mut live, stop, &mut report).await?;
            live.stop();
            if deleted {
                ctx.warn("Note was deleted");
            }
            ctx.info(&ctx.paint("36", "Terminal closed."));
            Ok(())
        })
    }
}
