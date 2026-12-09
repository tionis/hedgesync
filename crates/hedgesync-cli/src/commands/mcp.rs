//! mcp: a Model Context Protocol server, so AI agents (Claude Code, Codex,
//! Cursor, ...) can read and edit HedgeDoc notes as collaborators.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use rmcp::ServiceExt;

use crate::agents::seconds;
use crate::context::{note_arg, server_arg, Context};
use crate::error::{CliError, Result};
use crate::mcp::channel::{ChannelInfo, ChannelOptions};
use crate::mcp::http::{is_loopback, parse_listen, HttpOptions};
use crate::mcp::server::Server;
use crate::mcp::tools::{group_names, Group, ToolOptions, Tools};
use crate::note_assistant::QUESTIONS;
use hedgesync_core::note_ref::NoteRef;

/// Serve HedgeDoc notes to AI agents (Model Context Protocol)
#[derive(Args)]
#[command(after_help = "Speaks MCP on stdin/stdout, for agents such as Claude Code:

  claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com

or over HTTP (--http, Streamable HTTP at /mcp), for agents elsewhere and
hosted ones. Without --token or --owner the server only listens on
loopback, and only answers requests for localhost (no web page can reach it).

With --owner, agents sign in like apps do (OAuth 2.1: PKCE, client metadata
documents or dynamic registration, refresh tokens). The person approves the
agent and proves who they are with IndieAuth (their website names their
IndieAuth server). The scopes read, edit and create pick the tool groups an
agent gets. Tokens are stored (hashed) in mcp-oauth.json next to your logins.

Edits go through live sessions, like a person typing: they merge with
concurrent edits, appear in everyone's editor at once, and the agent's cursor
shows where it worked (under your login's name). A session stays open ten
minutes after its last use. wait_for_change returns what people changed, so an
agent can take requests written into a note.

TOOLS (by group):
  read     list_notes, search_notes, read_note, wait_for_change
  edit     edit_note, edit_section, append_to_note, write_note (and reply,
           with --channel)
  create   create_note

Notes are also resources (their URL is the resource URI; subscribe to hear
about changes), and the prompt work_in_note sets an agent up to take requests
written into a note.

CHANNEL (Claude Code): with --channel <note>, requests people write in the
note (a paragraph mentioning @claude, or --questions) reach the running
Claude Code session as they happen, no polling: each is claimed with a
placeholder reply below it and pushed as a channel event; the agent answers
with the reply tool. Stdio only, and Claude Code must be started with the
channel enabled (a research preview):

  claude mcp add hedgesync -- hedgesync mcp --channel <url> --allow <your name>
  claude --dangerously-load-development-channels server:hedgesync
  # or, with the Claude Code plugin (its options name the note):
  claude --dangerously-load-development-channels plugin:hedgesync@hedgesync

Everyone who gets in works as this machine's HedgeDoc login. Logins are the
CLI's (hedgesync login <server> --save, or HEDGEDOC_COOKIE).

EXAMPLES:
  # An agent that may only read and comment on the team's planning note
  claude mcp add planning -- hedgesync mcp --note https://md.example.com/plan
  # Read-only access to everything in your history
  claude mcp add hedgedoc -- hedgesync mcp -s https://md.example.com --read-only
  # Over HTTP, for scripts that know the token
  hedgesync mcp --http 8788 --token \"$(openssl rand -hex 24)\"
  claude mcp add --transport http hedgedoc http://127.0.0.1:8788/mcp
  # On a server, behind a reverse proxy, for you only
  hedgesync mcp --http 8788 --public-url https://mcp.example.com --owner https://you.example.com
  claude mcp add --transport http hedgedoc https://mcp.example.com/mcp")]
pub struct Mcp {
    /// Default server for listing, searching and creating notes
    #[arg(short, long, value_name = "URL")]
    server: Option<String>,
    /// Only the read tools: the agent cannot change anything
    #[arg(long)]
    read_only: bool,
    /// Only these tool groups, comma-separated (read,edit,create)
    #[arg(long, value_name = "GROUPS")]
    tools: Option<String>,
    /// Only this note (repeatable): no other note can be read, edited or
    /// listed, and no notes can be created
    #[arg(long, value_name = "URL")]
    note: Vec<String>,
    /// Serve Streamable HTTP at /mcp here instead of stdio ([<host>:]<port>,
    /// host default 127.0.0.1)
    #[arg(long, value_name = "ADDR")]
    http: Option<String>,
    /// With --http: require this bearer token
    #[arg(long, value_name = "TOKEN", env = "HEDGESYNC_MCP_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// With --http: require OAuth sign-in by this person (repeatable): their
    /// website, checked with IndieAuth
    #[arg(long, value_name = "URL")]
    owner: Vec<String>,
    /// With --http: where clients reach the server, e.g. behind a reverse
    /// proxy: https://mcp.example.com (an origin)
    #[arg(long, value_name = "URL")]
    public_url: Option<String>,
    /// Push requests written in this note to the agent session, as a Claude
    /// Code channel (repeatable; stdio only)
    #[arg(long, value_name = "URL")]
    channel: Vec<String>,
    /// With --channel: the name people mention, @<name> (default claude)
    #[arg(long, value_name = "NAME", requires = "channel")]
    name: Option<String>,
    /// With --channel: only requests by this user (repeatable; HedgeDoc
    /// display names)
    #[arg(long, value_name = "USER", requires = "channel")]
    allow: Vec<String>,
    /// With --channel: also paragraphs ending in a question mark are requests
    /// (--questions=no turns it off again)
    #[arg(long, value_name = "yes|no", num_args = 0..=1, require_equals = true, default_missing_value = "yes",
          requires = "channel", conflicts_with = "match")]
    questions: Option<String>,
    /// With --channel: also paragraphs matching this regular expression are
    /// requests
    #[arg(long, value_name = "REGEX", requires = "channel")]
    r#match: Option<String>,
    /// With --channel: pause in typing, in seconds, before a request is taken
    /// (default 2)
    #[arg(long, value_name = "SECONDS", requires = "channel")]
    settle: Option<f64>,
    /// With --channel: pause in typing, in seconds, needed while a request
    /// may be unfinished: its author's cursor is still in it, or (without
    /// cursor) it does not end like a sentence (default 15; empty: the
    /// default)
    #[arg(long, value_name = "SECONDS", requires = "channel")]
    hold: Option<String>,
    /// With --channel: log on stderr (the MCP server log), one line per
    /// decision, why a request waits or is taken
    #[arg(long, requires = "channel")]
    debug: bool,
    /// With --channel: who answers from where, shown after the name in
    /// reply quotes (--via "main session": `> **claude (main session):**`)
    #[arg(long, value_name = "TEXT", requires = "channel")]
    via: Option<String>,
}

impl Mcp {
    /// The tool options from --server, --read-only, --tools and --note.
    fn tool_options(&self) -> Result<ToolOptions> {
        // Empty means unset (e.g. an unset plugin option).
        let default_server = self.server.as_deref().filter(|s| !s.is_empty()).map(server_arg).transpose()?;
        let mut groups: Vec<Group> = Group::ALL.into();
        if let Some(list) = self.tools.as_deref().filter(|s| !s.trim().is_empty()) {
            let wanted: Vec<&str> = list.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            let unknown: Vec<&str> = wanted.iter().copied().filter(|g| Group::parse(g).is_none()).collect();
            if !unknown.is_empty() {
                return Err(CliError::new(format!("Unknown tool group: {}", unknown.join(", ")))
                    .hint(format!("Groups: {}", group_names())));
            }
            groups.clear();
            for g in wanted.into_iter().filter_map(Group::parse) {
                if !groups.contains(&g) {
                    groups.push(g);
                }
            }
        }
        if self.read_only {
            groups.retain(|g| *g == Group::Read);
        }
        if groups.is_empty() {
            return Err(
                CliError::new("No tools left to serve").hint(format!("--tools takes some of: {}", group_names()))
            );
        }
        let mut notes = BTreeSet::new();
        for spec in &self.note {
            let bare = spec.split(['?', '#']).next().unwrap_or_default();
            let note = note_arg(bare).map_err(|e| {
                CliError::new(format!("Invalid --note \"{spec}\": {}", e.message))
                    .hint("Use --note <note-url> (repeatable)")
            })?;
            notes.insert(note.url());
        }
        let channel = if self.channel.is_empty() {
            None
        } else {
            if !groups.contains(&Group::Edit) {
                return Err(CliError::new("--channel needs the edit tools (its replies are edits)")
                    .hint("Drop --read-only, or add edit to --tools"));
            }
            let notes: Vec<String> = self.channel_notes()?.iter().map(|n| n.url()).collect();
            Some(ChannelInfo { replies: Arc::default(), notes, name: self.channel_name()? })
        };
        Ok(ToolOptions { default_server, groups, notes: (!notes.is_empty()).then_some(notes), channel })
    }

    fn channel_notes(&self) -> Result<Vec<NoteRef>> {
        self.channel
            .iter()
            .map(|spec| {
                note_arg(spec).map_err(|e| {
                    CliError::new(format!("Invalid --channel \"{spec}\": {}", e.message))
                        .hint("Use --channel <note-url> (repeatable)")
                })
            })
            .collect()
    }

    fn channel_name(&self) -> Result<String> {
        let name = self.name.clone().unwrap_or_else(|| "claude".into());
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
            return Err(CliError::new(format!("Invalid --name \"{name}\" (letters, digits, _ and - only)")));
        }
        Ok(name)
    }

    fn channel_options(&self) -> Result<ChannelOptions> {
        let questions = match self.questions.as_deref().map(str::trim) {
            None | Some("" | "no" | "false") => false,
            Some("yes" | "true") => true,
            Some(other) => return Err(CliError::new(format!("--questions takes yes or no, not \"{other}\""))),
        };
        let pattern = if questions { Some(QUESTIONS.to_owned()) } else { self.r#match.clone() };
        let pattern = pattern
            .map(|p| regex::Regex::new(&p).map_err(|e| CliError::new(format!("Invalid --match: {e}"))))
            .transpose()?;
        let allow: Vec<String> = self.allow.iter().map(|a| a.to_lowercase()).collect();
        let via = self.via.clone().filter(|v| !v.trim().is_empty());
        crate::note_assistant::check_via(via.as_deref()).map_err(CliError::new)?;
        Ok(ChannelOptions {
            notes: self.channel_notes()?,
            name: self.channel_name()?,
            allow: (!allow.is_empty()).then_some(allow),
            pattern,
            settle: seconds(self.settle, 2.0, "--settle")?,
            hold: seconds(
                self.hold
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse::<f64>().map_err(|_| CliError::new(format!("--hold takes seconds, not \"{s}\""))))
                    .transpose()?,
                15.0,
                "--hold",
            )?,
            debug: self.debug,
            via,
        })
    }

    pub fn run(mut self, ctx: &Context) -> Result<()> {
        // Empty values mean unset (unset plugin options arrive as "").
        self.channel.retain(|s| !s.trim().is_empty());
        self.allow.retain(|s| !s.trim().is_empty());
        self.name = self.name.filter(|s| !s.trim().is_empty());
        self.r#match = self.r#match.filter(|s| !s.is_empty());
        let options = self.tool_options()?;
        if self.http.is_some() && !self.channel.is_empty() {
            return Err(CliError::new("--channel works on stdio only").hint(
                "Claude Code runs channel servers as subprocesses: claude mcp add ... -- hedgesync mcp --channel <url>",
            ));
        }
        let channel = if self.channel.is_empty() { None } else { Some(self.channel_options()?) };
        if self.http.is_none() && (self.public_url.is_some() || !self.owner.is_empty()) {
            let option = if self.public_url.is_some() { "--public-url" } else { "--owner" };
            return Err(CliError::new(format!("{option} goes with --http")));
        }
        let http = match &self.http {
            None => None,
            Some(spec) => Some(self.http_options(spec, &options)?),
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        let mut quiet = ctx.clone();
        quiet.quiet = true; // stdout is the protocol; connection messages would only clutter stderr
        let quiet_ctx = quiet.clone();
        rt.block_on(async move {
            let tools = Tools::new(quiet, options);
            if let Some(http) = http {
                return serve_http(ctx, tools, http).await;
            }
            let server = Server::new(tools.clone(), false);
            // One connection on stdio; it ends when the agent closes stdin.
            let running = server
                .clone()
                .serve(rmcp::transport::stdio())
                .await
                .map_err(|e| CliError::new(format!("MCP handshake failed: {e}")))?;
            let stop = tokio_util::sync::CancellationToken::new();
            let watchers = match (channel, &tools.channel) {
                (Some(options), Some(info)) => crate::mcp::channel::start(
                    &quiet_ctx,
                    options,
                    info.replies.clone(),
                    running.peer().clone(),
                    stop.clone(),
                ),
                _ => Vec::new(),
            };
            let _ = running.waiting().await;
            // Leave no placeholder behind.
            stop.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                for w in watchers {
                    let _ = w.await;
                }
            })
            .await;
            server.release();
            tools.close_all().await;
            Ok(())
        })
    }

    fn http_options(&self, spec: &str, options: &ToolOptions) -> Result<HttpOptions> {
        let (host, port) = parse_listen(spec).ok_or_else(|| {
            CliError::new(format!("Invalid --http \"{spec}\"")).hint("Use --http <port> or --http <host>:<port>")
        })?;
        let token = self.token.clone().filter(|t| !t.is_empty());
        let owners: Vec<String> = self.owner.iter().filter(|o| !o.trim().is_empty()).cloned().collect();
        if token.is_some() && !owners.is_empty() {
            return Err(CliError::new("Use either --token or --owner, not both"));
        }
        if token.is_none() && owners.is_empty() && !is_loopback(&host) {
            return Err(CliError::new(format!("Refusing to serve {host} without authentication"))
                .hint("Add --owner <your website> (OAuth) or --token <secret>, or listen on 127.0.0.1"));
        }
        if !owners.is_empty() && self.public_url.is_none() && !is_loopback(&host) {
            return Err(CliError::new("--owner needs --public-url")
                .hint("The URL clients reach this server at, e.g. https://mcp.example.com"));
        }
        for o in &owners {
            if crate::mcp::oauth::canonical_profile(o).is_none() {
                return Err(CliError::new(format!("Invalid --owner \"{o}\""))
                    .hint("Use your website, e.g. https://you.example.com"));
            }
        }
        if let Some(p) = &self.public_url {
            let url = url::Url::parse(p).map_err(|_| CliError::new(format!("Invalid --public-url \"{p}\"")))?;
            if url.scheme() != "https" && !url.host_str().is_some_and(is_loopback) {
                return Err(CliError::new("--public-url must use https (except on localhost)"));
            }
        }
        // Next to the logins, like the TypeScript CLI's.
        let oauth_store = hedgesync_core::cookie_store::default_path()
            .and_then(|p| p.parent().map(|d| d.join("mcp-oauth.json")))
            .ok_or_else(|| CliError::new("Cannot find the configuration directory for mcp-oauth.json"))?;
        Ok(HttpOptions {
            host,
            port,
            public_url: self.public_url.clone(),
            token,
            owners,
            oauth_store,
            groups: options.groups.clone(),
        })
    }
}

async fn serve_http(ctx: &Context, tools: std::sync::Arc<Tools>, options: HttpOptions) -> Result<()> {
    let auth = if !options.owners.is_empty() {
        format!(" (OAuth, sign-in: {})", options.owners.join(", "))
    } else if options.token.is_some() {
        " (bearer token)".to_owned()
    } else {
        " (no authentication, this machine only)".to_owned()
    };
    let groups: Vec<&str> = options.groups.iter().map(|g| g.name()).collect();
    let running = crate::mcp::http::serve(tools.clone(), options).await.map_err(CliError::new)?;
    ctx.info(&format!("MCP server at {}{auth}", running.url));
    let notes =
        tools.allowed_notes.as_ref().map(|n| format!("; notes: {}", n.iter().cloned().collect::<Vec<_>>().join(", ")));
    ctx.info(&format!("Tools: {}{}. Ctrl+C stops.", groups.join(", "), notes.unwrap_or_default()));
    let _ = tokio::signal::ctrl_c().await;
    running.close().await;
    tools.close_all().await;
    Ok(())
}
