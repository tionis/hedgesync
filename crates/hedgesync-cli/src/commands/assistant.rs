//! assistant: answer `@name ...` requests in a note with an agent of your
//! choice.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use tokio_util::sync::CancellationToken;

use crate::agents::{seconds, AgentArgs};
use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};
use crate::note_assistant::{Assistant as Runner, Ended, Options, Report, Responder, QUESTIONS};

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
With --questions (or --match <regex>), paragraphs ending in a question mark
are requests too, no mention needed; headings, quotes and code never are.
A request counts as written when typing pauses for --settle seconds (2) and
your cursor has left it; while your cursor is still in it, the pause must
be --hold seconds (15). Without cursor information (e.g. edits through the
API), --hold applies until it ends like a sentence (. ? ! : ...). Edit a
request while it is answered and the agent starts over; delete it and the
reply goes too.

PROJECT CONTEXT:
  --instructions <file>   Your rules for the agent, added to its system prompt
  --context <file>        Files the agent reads before the note (repeatable)
Both are read again for every request, so edits apply at once.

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
  hedgesync assistant https://md.example.com/abc --agent ollama:llama3.2 --allow alice
  hedgesync assistant https://md.example.com/abc --agent claude --no-tools --model sonnet \\
    --questions --settle 5 --instructions rules.md --context plan.md --context notes/*.md

KEEPING IT RUNNING:
  It runs until stopped and reconnects on its own. To keep it running after
  the terminal (or the agent session that started it) closes, on Linux:
    systemd-run --user --unit hedgesync-assistant hedgesync assistant <url> ...
    journalctl --user -u hedgesync-assistant -f      # its log
    systemctl --user stop hedgesync-assistant")]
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
    /// Pause in typing, in seconds, needed while a request may be
    /// unfinished: its author's cursor is still in it, or (without cursor)
    /// it does not end like a sentence (default 15)
    #[arg(long, value_name = "SECONDS")]
    hold: Option<f64>,
    /// Also answer requests already in the note
    #[arg(long)]
    answer_existing: bool,
    /// Log on stderr, one line per decision, why a request waits or is
    /// taken (the author's cursor as HedgeDoc reports it, the pause needed)
    #[arg(long)]
    debug: bool,
    /// Who answers from where, shown after the name in reply quotes:
    /// --via "main session" gives `> **claude (main session):**`
    #[arg(long, value_name = "TEXT")]
    via: Option<String>,
    /// Also take paragraphs matching this regular expression as requests
    /// (besides @<name> mentions)
    #[arg(long, value_name = "REGEX", conflicts_with = "questions")]
    r#match: Option<String>,
    /// Also answer paragraphs ending in a question mark (--match '[?？]\s*$')
    #[arg(long)]
    questions: bool,
    /// Add this file's text to the agent's instructions (its system prompt);
    /// read for every request
    #[arg(long, value_name = "FILE")]
    instructions: Option<PathBuf>,
    /// Give the agent this file before the note (repeatable; read for every
    /// request, so edits apply)
    #[arg(long, value_name = "FILE")]
    context: Vec<PathBuf>,
    /// Run --agent claude without tools or MCP servers (only answers from
    /// what it is given)
    #[arg(long)]
    no_tools: bool,
}

const USAGE: &str = "hedgesync assistant <url> (--agent <preset | command> | --api <url> --model <m>)";

impl Assistant {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        if self.no_tools && self.agent.agent.as_deref() != Some("claude") {
            return Err(CliError::new("--no-tools is for --agent claude")
                .hint("Other agents run as you configure them: pass their own options in --agent \"<command>\""));
        }
        let choice = self.agent.choose(USAGE, 300.0, self.no_tools, None)?;
        let pattern = match (self.questions, &self.r#match) {
            (true, _) => Some(QUESTIONS.to_owned()),
            (false, m) => m.clone(),
        };
        let pattern = pattern
            .map(|p| regex::Regex::new(&p).map_err(|e| CliError::new(format!("Invalid --match: {e}"))))
            .transpose()?;
        for f in self.instructions.iter().chain(&self.context) {
            if let Err(e) = std::fs::read_to_string(f) {
                return Err(CliError::new(format!("Could not read {}: {e}", f.display())));
            }
        }
        let name = self.name.clone().unwrap_or_else(|| choice.preset_name.clone().unwrap_or_else(|| "ai".into()));
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
            return Err(CliError::new(format!("Invalid name \"{name}\" (letters, digits, _ and - only)")));
        }
        let allow: Vec<String> = self.allow.iter().map(|a| a.to_lowercase()).collect();
        crate::note_assistant::check_via(self.via.as_deref()).map_err(CliError::new)?;
        let settle = seconds(self.settle, 2.0, "--settle")?;
        let hold = seconds(self.hold, 15.0, "--hold")?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(async move {
            let mut live = ctx.open_async_for_edit(&note).await?;
            let permission = live.note_info().permission.clone();
            if allow.is_empty() && (permission == "freely" || permission == "editable") {
                ctx.warn(&format!(
                    "The note is \"{permission}\": anyone who can open it can use your agent. Consider --allow <user>."
                ));
            }
            let mut runner = Runner::new(Options {
                name: name.clone(),
                pattern,
                instructions: self.instructions.clone(),
                context: self.context.clone(),
                responder: Responder::Agent(choice.agent),
                url: note.url(),
                settle,
                hold,
                allow: (!allow.is_empty()).then_some(allow),
                answer_existing: self.answer_existing,
                update: Duration::from_millis(300),
                memory: None,
                debug: self.debug,
                via: self.via.clone(),
            });
            let stop = CancellationToken::new();
            super::cancel_on_signals(stop.clone());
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
                    Report::Updated { request, .. } => {
                        format!(
                            "{} {} (the request changed: asking again)",
                            ctx.paint("36", "updated"),
                            preview(&request)
                        )
                    }
                    Report::Withdrawn { .. } => format!("{}: the request was deleted", ctx.paint("33", "withdrawn")),
                    Report::Claimed { id, .. } | Report::Expired { id } => format!("request {id}"),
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
