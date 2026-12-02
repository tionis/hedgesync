//! assistant: answer `@name ...` requests in a note with an agent of your
//! choice.

use std::time::Duration;

use clap::Args;
use tokio_util::sync::CancellationToken;

use crate::agents::{seconds, AgentArgs};
use crate::context::{note_arg, read_only_reason, Context};
use crate::error::{CliError, Result};
use crate::note_assistant::{Assistant as Runner, Ended, Options, Report};

/// Answer @mentions in a note with an AI agent (any CLI or API)
#[derive(Args)]
#[command(after_help = "Watches the note. When someone writes a paragraph mentioning @<name> and
pauses typing, the agent is asked, and its answer streams in right below the
request as a quote, with the assistant's cursor following along:

  @claude summarise the decisions above

  > **claude:** Two decisions: ...

The agent sees the whole note, so follow-up questions work. A request is
answered when a reply quote follows it: delete the reply to ask again.
Requests already in the note at start are left alone (--answer-existing).

AGENTS:
  --agent claude          Claude Code (claude -p), name \"claude\"
  --agent llm             Simon Willison's llm, with its default model
  --agent ollama:<model>  A local model through Ollama
  --agent \"<command>\"     Any command: the prompt arrives on stdin, stdout is
                          the answer. Also set: HEDGESYNC_NOTE_URL, HEDGESYNC_NOTE_FILE,
                          HEDGESYNC_REQUEST, HEDGESYNC_REQUEST_USER, HEDGESYNC_ASSISTANT_NAME
  --api <base-url>        An OpenAI-compatible API (…/v1), with --model:
                          OpenAI, OpenRouter, Ollama (http://localhost:11434/v1),
                          LM Studio, vLLM, Anthropic (https://api.anthropic.com/v1)

Everyone who can edit the note can use your agent (and your API credits),
and the agent sees the whole note. With a note anyone can edit, pass --allow.
An agent command such as Claude Code may use tools, as configured for it.

EXAMPLES:
  hedgesync assistant https://md.example.com/abc --agent claude
  hedgesync assistant https://md.example.com/abc --agent claude --model haiku
  hedgesync assistant https://md.example.com/abc --api https://openrouter.ai/api/v1 \\
    --model anthropic/claude-sonnet-4.5 --api-key-env OPENROUTER_API_KEY --name ai
  hedgesync assistant https://md.example.com/abc --agent ollama:llama3.2 --allow alice")]
pub struct Assistant {
    /// The note to watch
    url: String,
    #[command(flatten)]
    agent: AgentArgs,
    /// The name to mention (default: claude for --agent claude, else ai)
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Only answer requests by this user (repeatable; HedgeDoc display names)
    #[arg(long, value_name = "USER")]
    allow: Vec<String>,
    /// Pause in typing, in seconds, before a request is taken (default 2)
    #[arg(long, value_name = "SECONDS")]
    settle: Option<f64>,
    /// Also answer requests already in the note
    #[arg(long)]
    answer_existing: bool,
}

const USAGE: &str = "hedgesync assistant <url> (--agent <preset | command> | --api <url> --model <m>)";

impl Assistant {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let choice = self.agent.choose(USAGE, 300.0, false)?;
        let name = self.name.clone().unwrap_or_else(|| choice.preset_name.clone().unwrap_or_else(|| "ai".into()));
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
            return Err(CliError::new(format!("Invalid name \"{name}\" (letters, digits, _ and - only)")));
        }
        let allow: Vec<String> = self.allow.iter().map(|a| a.to_lowercase()).collect();
        let settle = seconds(self.settle, 2.0, "--settle")?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(async move {
            let mut live = ctx.open_async(&note, None).await?;
            if !live.can_edit() {
                let permission = live.note_info().permission.clone();
                let mut e = CliError::new(format!("No edit permission for this note (permission: {permission})"));
                e.hint = read_only_reason(&permission, &note.server_url);
                return Err(e);
            }
            let permission = live.note_info().permission.clone();
            if allow.is_empty() && (permission == "freely" || permission == "editable") {
                ctx.warn(&format!(
                    "The note is \"{permission}\": anyone who can open it can use your agent. Consider --allow <user>."
                ));
            }
            let mut runner = Runner::new(Options {
                name: name.clone(),
                agent: choice.agent,
                url: note.url(),
                settle,
                allow: (!allow.is_empty()).then_some(allow),
                answer_existing: self.answer_existing,
                update: Duration::from_millis(300),
            });
            let stop = CancellationToken::new();
            let on_signal = stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                on_signal.cancel();
            });
            ctx.info(&format!(
                "{} @{name} {}",
                ctx.paint("32", "✓ Listening for"),
                ctx.paint("2", &format!("({}; Ctrl+C stops)", choice.described))
            ));
            let preview = |t: &str| {
                let short: String =
                    if t.chars().count() > 60 { t.chars().take(57).collect::<String>() + "..." } else { t.to_owned() };
                serde_json::to_string(&short).unwrap_or_default()
            };
            let mut report = |r: Report| {
                let time = jiff::Zoned::now().strftime("%H:%M:%S").to_string();
                let msg = match r {
                    Report::Asked { request, user } => format!(
                        "{} {}{}",
                        ctx.paint("36", "asked"),
                        preview(&request),
                        user.map(|u| format!(" by {u}")).unwrap_or_default()
                    ),
                    Report::Answered { chars } => format!("{} ({chars} characters)", ctx.paint("32", "answered")),
                    Report::Refused { request, user } => format!(
                        "{} {} by {} (not in --allow)",
                        ctx.paint("33", "ignored"),
                        preview(&request),
                        user.as_deref().unwrap_or("an unknown user")
                    ),
                    Report::Cancelled => format!("{}: the reply was deleted", ctx.paint("33", "cancelled")),
                    Report::AgentError(e) => format!("{}: {e}", ctx.paint("31", "agent error")),
                };
                ctx.info(&format!("{} {msg}", ctx.paint("2", &time)));
            };
            let ended = runner.run(&mut live, stop, &mut report).await;
            let _ = live.flush(Duration::from_secs(5)).await;
            live.stop();
            match ended? {
                Ended::Stopped => Ok(()),
                Ended::Deleted => Err(CliError::new("The note was deleted")),
            }
        })
    }
}
