//! mcp: a Model Context Protocol server, so AI agents (Claude Code, Codex,
//! Cursor, ...) can read and edit HedgeDoc notes as collaborators.

use std::collections::BTreeSet;

use clap::Args;
use rmcp::ServiceExt;

use crate::context::{note_arg, server_arg, Context};
use crate::error::{CliError, Result};
use crate::mcp::server::Server;
use crate::mcp::tools::{group_names, Group, ToolOptions, Tools};

/// Serve HedgeDoc notes to AI agents (Model Context Protocol)
#[derive(Args)]
#[command(after_help = "Speaks MCP on stdin/stdout, for agents such as Claude Code:

  claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com

Edits go through live sessions, like a person typing: they merge with
concurrent edits, appear in everyone's editor at once, and the agent's cursor
shows where it worked (under your login's name). A session stays open ten
minutes after its last use. wait_for_change returns what people changed, so an
agent can take requests written into a note.

TOOLS (by group):
  read     list_notes, search_notes, read_note, wait_for_change
  edit     edit_note, edit_section, append_to_note, write_note
  create   create_note

Notes are also resources (their URL is the resource URI; subscribe to hear
about changes), and the prompt work_in_note sets an agent up to take requests
written into a note.

Everyone who gets in works as this machine's HedgeDoc login. Logins are the
CLI's (hedgesync login <server> --save, or HEDGEDOC_COOKIE).

EXAMPLES:
  # An agent that may only read and comment on the team's planning note
  claude mcp add planning -- hedgesync mcp --note https://md.example.com/plan
  # Read-only access to everything in your history
  claude mcp add hedgedoc -- hedgesync mcp -s https://md.example.com --read-only")]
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
            groups = wanted.into_iter().filter_map(Group::parse).collect();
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
        Ok(ToolOptions { default_server, groups, notes: (!notes.is_empty()).then_some(notes) })
    }

    pub fn run(self, ctx: &Context) -> Result<()> {
        let options = self.tool_options()?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        let mut quiet = ctx.clone();
        quiet.quiet = true; // stdout is the protocol; connection messages would only clutter stderr
        rt.block_on(async move {
            let tools = Tools::new(quiet, options);
            let server = Server::new(tools.clone(), None, false);
            // One connection on stdio; it ends when the agent closes stdin.
            let running = server
                .clone()
                .serve(rmcp::transport::stdio())
                .await
                .map_err(|e| CliError::new(format!("MCP handshake failed: {e}")))?;
            let _ = running.waiting().await;
            server.release().await;
            tools.close_all().await;
            Ok(())
        })
    }
}
