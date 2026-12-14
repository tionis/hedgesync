//! agent: set AI agents up to work with HedgeDoc notes: the bundled Agent
//! Skill (installed like the Neovim plugin: a marker records what was
//! written, so updates replace it and local edits are kept), and MCP server
//! registrations for agent clients.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde_json::json;

use crate::commands::editor::{self, Files, State};
use crate::context::{server_arg, store, Context};
use crate::error::{CliError, Result};

/// The skill's files (plugin/skills/hedgesync), by relative path.
pub const SKILL_FILES: Files = &[
    ("SKILL.md", include_str!("../../../../plugin/skills/hedgesync/SKILL.md")),
    ("references/cli.md", include_str!("../../../../plugin/skills/hedgesync/references/cli.md")),
    ("references/mcp.md", include_str!("../../../../plugin/skills/hedgesync/references/mcp.md")),
];

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Set up AI agents for HedgeDoc notes (skill, MCP config)
#[derive(Args)]
#[command(after_help = "USAGE:
  hedgesync agent install    [--for claude|agents] [--project] [--dir <path>] [--server <url>...] [--force]
  hedgesync agent status     [--for ...] [--project] [--dir <path>] [--server <url>...]
  hedgesync agent path       [--for ...] [--project]
  hedgesync agent uninstall  [--for ...] [--project] [--dir <path>] [--force]
  hedgesync agent config <claude|codex|cursor|gemini|vscode|json> [--server <url>] [--read-only] [--note <url>...]
                             [--channel <url> [--allow <user>] [--questions]]

THE SKILL:
  An Agent Skill (SKILL.md) that teaches agents to read and edit HedgeDoc
  notes with hedgesync: when to use it, the commands, how to edit safely
  while people type, and how to set up the MCP server. It ships inside this
  binary, so the installed copy matches it; run install again after updating.

  For user-level installs (without --project), hedgesync embeds all HedgeDoc
  servers from your saved logins (hedgesync sessions) plus any --server URLs
  into SKILL.md's frontmatter description and body, so agents recognize those
  domains upfront. Installed copies without local edits are refreshed
  automatically on hedgesync login --save and hedgesync logout. With
  --project, only explicit --server URLs are embedded so personal logins are
  not written into a shared repository.

  Targets:
    claude   ~/.claude/skills/hedgesync      (Claude Code; CLAUDE_CONFIG_DIR respected)
    agents   ~/.agents/skills/hedgesync      (Codex and other agents that read .agents)
  Without --for, every target that looks set up here (~/.claude, ~/.agents
  or ~/.codex exists). --project installs into ./.claude or ./.agents of the
  current directory instead, to share it with a repository. Copies you
  edited are not overwritten or removed without --force. status exits with
  1 unless every copy matches this binary.

  Claude Code users can also install it as a plugin, which also registers
  the MCP server:
    claude plugin marketplace add tionis/hedgesync
    claude plugin install hedgesync@hedgesync

MCP CONFIG:
  config prints how to register \"hedgesync mcp\" with a client: a command to
  run (claude) or the snippet for its config file. --server, --read-only,
  --note, --channel, --allow and --questions are passed on to hedgesync mcp.
  With --channel (Claude Code), requests written in that note are pushed
  into the session; it also prints how to start Claude Code for that.

EXAMPLES:
  hedgesync agent install
  hedgesync agent install --server https://md.example.com
  hedgesync agent install --for claude --project --server https://md.example.com
  hedgesync agent config codex --server https://md.example.com >> ~/.codex/config.toml")]
pub struct Agent {
    /// What to do
    #[arg(value_enum)]
    action: Action,
    /// config: the client (claude, codex, cursor, gemini, vscode or json)
    client: Option<String>,
    /// The agent to install the skill for: claude or agents (repeatable;
    /// default: those that look set up here)
    #[arg(long = "for", value_enum, value_name = "TARGET")]
    targets: Vec<Target>,
    /// The current directory's .claude / .agents, not your home
    #[arg(long)]
    project: bool,
    /// Install exactly here (one target)
    #[arg(long, value_name = "PATH")]
    dir: Option<PathBuf>,
    /// Overwrite or remove local changes
    #[arg(long)]
    force: bool,
    /// HedgeDoc server URL to embed in the skill (repeatable; install/status)
    /// or set as default for the MCP server (config)
    #[arg(short, long, value_name = "URL")]
    server: Vec<String>,
    /// config: only the read tools
    #[arg(long)]
    read_only: bool,
    /// config: only this note (repeatable)
    #[arg(long, value_name = "URL")]
    note: Vec<String>,
    /// config: push requests written in this note into the session (a
    /// Claude Code channel; repeatable)
    #[arg(long, value_name = "URL")]
    channel: Vec<String>,
    /// config: with --channel, only requests by this user (repeatable)
    #[arg(long, value_name = "USER", requires = "channel")]
    allow: Vec<String>,
    /// config: with --channel, also answer paragraphs ending in a question mark
    #[arg(long, requires = "channel")]
    questions: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Action {
    Install,
    Status,
    Path,
    Uninstall,
    Config,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Target {
    Claude,
    Agents,
}

impl Target {
    fn name(self) -> &'static str {
        match self {
            Target::Claude => "claude",
            Target::Agents => "agents",
        }
    }
}

fn claude_home() -> PathBuf {
    editor::env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| editor::home().join(".claude"))
}

/// Where a target's skills live: Claude Code reads .claude/skills, Codex
/// and others .agents/skills.
fn skill_dir(target: Target, project: Option<&Path>) -> PathBuf {
    match (project, target) {
        (Some(p), Target::Claude) => p.join(".claude/skills/hedgesync"),
        (Some(p), Target::Agents) => p.join(".agents/skills/hedgesync"),
        (None, Target::Claude) => claude_home().join("skills/hedgesync"),
        (None, Target::Agents) => editor::home().join(".agents/skills/hedgesync"),
    }
}

/// The targets to use when --for is not given: those that look set up here.
fn detect_targets(project: Option<&Path>) -> Vec<Target> {
    let base = project.map(Path::to_path_buf).unwrap_or_else(editor::home);
    let mut found = Vec::new();
    let claude = if project.is_some() { base.join(".claude") } else { claude_home() };
    if claude.exists() {
        found.push(Target::Claude);
    }
    if base.join(".agents").exists() || (project.is_none() && base.join(".codex").exists()) {
        found.push(Target::Agents);
    }
    found
}

/// Collect saved HedgeDoc server URLs from the cookie store (sorted, normalized).
fn saved_servers() -> Vec<String> {
    store().and_then(|s| s.list().ok()).unwrap_or_default().into_iter().map(|(url, _)| url).collect()
}

/// Merge saved servers (unless `project` is set) with explicit `--server` flags.
fn resolve_servers(project: bool, explicit: &[String]) -> Result<Vec<String>> {
    let mut set = BTreeSet::new();
    if !project {
        for s in saved_servers() {
            set.insert(s);
        }
    }
    for raw in explicit {
        if !raw.trim().is_empty() {
            set.insert(server_arg(raw)?);
        }
    }
    Ok(set.into_iter().collect())
}

/// Render `SKILL.md` with configured HedgeDoc server URLs embedded into both
/// the YAML frontmatter `description` (always visible upfront to agents) and
/// a `## Configured servers` section in the body.
fn render_skill_md(template: &str, servers: &[String]) -> String {
    if servers.is_empty() {
        return template.to_owned();
    }
    let server_list = servers.join(", ");
    let mut out = String::with_capacity(template.len() + server_list.len() * 2 + 128);
    let mut in_frontmatter = false;
    let mut frontmatter_done = false;
    let mut patched_description = false;

    for (idx, line) in template.split_inclusive('\n').enumerate() {
        let stripped = line.trim_end_matches(['\r', '\n']);
        let eol = &line[stripped.len()..];
        if idx == 0 && stripped == "---" {
            in_frontmatter = true;
            out.push_str(line);
            continue;
        }
        if in_frontmatter && !frontmatter_done {
            if stripped == "---" {
                frontmatter_done = true;
                out.push_str(line);
                continue;
            }
            if !patched_description && stripped.starts_with("description:") {
                patched_description = true;
                out.push_str(stripped);
                out.push_str(" Configured HedgeDoc servers: ");
                out.push_str(&server_list);
                out.push('.');
                out.push_str(eol);
                continue;
            }
        }
        out.push_str(line);
    }

    let mut section = String::from("\n## Configured servers\n\n");
    for s in servers {
        section.push_str("- ");
        section.push_str(s);
        section.push('\n');
    }

    if let Some(pos) = out.find("\n## MCP tools or CLI?\n") {
        out.insert_str(pos, &section);
    } else {
        out.push_str(&section);
    }
    out
}

/// Build the skill files with `SKILL.md` rendered for `servers`.
fn render_skill_files(servers: &[String]) -> Vec<(&'static str, String)> {
    SKILL_FILES
        .iter()
        .map(
            |&(path, content)| {
                if path == "SKILL.md" {
                    (path, render_skill_md(content, servers))
                } else {
                    (path, content.to_owned())
                }
            },
        )
        .collect()
}

/// Refresh any already-installed, unedited user-level hedgesync skills so their
/// embedded server list stays in sync with saved logins. Returns the paths that
/// were updated.
pub(crate) fn refresh_installed_skills() -> Vec<PathBuf> {
    // Don't touch home-directory skills when an alternate cookie file outside
    // HOME is in use (such as integration tests pointing at a temp store).
    if let Some(custom) = editor::env_dir("HEDGESYNC_COOKIE_FILE") {
        let home = editor::home();
        if home.as_os_str().is_empty() || !custom.starts_with(&home) {
            return Vec::new();
        }
    }
    let servers = saved_servers();
    let rendered = render_skill_files(&servers);
    let files: Vec<(&str, &str)> = rendered.iter().map(|(p, c)| (*p, c.as_str())).collect();
    let mut updated = Vec::new();
    for target in detect_targets(None) {
        let dir = skill_dir(target, None);
        let info = editor::inspect(&dir, &files);
        if info.state == State::Outdated
            && info.edited.is_empty()
            && info.missing.is_empty()
            && editor::install(&dir, &files, false, "", None).is_ok()
        {
            updated.push(dir);
        }
    }
    updated
}

/// A shell word, quoted if needed.
fn quote(s: &str) -> String {
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// MCP server registration for a client: (the file it goes in, the text).
fn mcp_config(client: &str, args: &[String]) -> Result<(Option<&'static str>, String)> {
    let command = "hedgesync";
    let all: Vec<String> = std::iter::once("mcp".to_owned()).chain(args.iter().cloned()).collect();
    let servers = || json!({ "mcpServers": { "hedgesync": { "command": command, "args": all } } });
    let pretty = |v: serde_json::Value| serde_json::to_string_pretty(&v).unwrap();
    Ok(match client {
        "claude" => (
            None,
            format!(
                "claude mcp add hedgesync -- {command} {}",
                all.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
            ),
        ),
        "codex" => (
            Some("~/.codex/config.toml"),
            format!(
                "[mcp_servers.hedgesync]\ncommand = \"{command}\"\nargs = {}",
                serde_json::to_string(&all).unwrap()
            ),
        ),
        "cursor" => (Some(".cursor/mcp.json (or ~/.cursor/mcp.json)"), pretty(servers())),
        "gemini" => (Some("~/.gemini/settings.json"), pretty(servers())),
        "vscode" => (
            Some(".vscode/mcp.json"),
            pretty(json!({ "servers": { "hedgesync": { "type": "stdio", "command": command, "args": all } } })),
        ),
        "json" => (None, pretty(servers())),
        other => {
            return Err(CliError::new(format!("Unknown client: {other}"))
                .hint("One of: claude, codex, cursor, gemini, vscode, json"))
        }
    })
}

impl Agent {
    pub fn run(self, ctx: &Context) -> Result<()> {
        if let Action::Config = self.action {
            return self.config(ctx);
        }
        if self.client.is_some() {
            return Err(CliError::new("Only config takes a client").hint("Usage: hedgesync agent config <client>"));
        }
        let cwd = std::env::current_dir().map_err(|e| CliError::new(format!("No current directory: {e}")))?;
        let project = self.project.then_some(cwd.as_path());
        let mut targets = self.targets.clone();
        targets.dedup();
        if targets.is_empty() {
            targets = detect_targets(project);
        }
        if targets.is_empty() && self.dir.is_none() {
            if let Action::Install = self.action {
                return Err(CliError::new("No agent found to install the skill for")
                    .hint("Pass --for claude or --for agents (or --dir <path>)."));
            }
            targets = vec![Target::Claude, Target::Agents];
        }
        let dirs: Vec<(String, PathBuf)> = match &self.dir {
            Some(d) => {
                if targets.len() > 1 {
                    return Err(CliError::new("--dir takes a single target").hint("Add --for claude or --for agents."));
                }
                let name = targets.first().map_or("custom", |t| t.name()).to_owned();
                vec![(name, std::path::absolute(d).unwrap_or_else(|_| d.clone()))]
            }
            None => targets.iter().map(|t| (t.name().to_owned(), skill_dir(*t, project))).collect(),
        };
        match self.action {
            Action::Path => {
                let installs: Vec<_> = dirs.iter().map(|(t, d)| json!({ "target": t, "dir": d })).collect();
                ctx.result(json!({ "installs": installs }), || {
                    for (_, d) in &dirs {
                        println!("{}", d.display());
                    }
                });
            }
            Action::Status => {
                let servers = resolve_servers(self.project, &self.server)?;
                let rendered = render_skill_files(&servers);
                let files: Vec<(&str, &str)> = rendered.iter().map(|(p, c)| (*p, c.as_str())).collect();
                let infos: Vec<_> = dirs.iter().map(|(t, d)| (t, d, editor::inspect(d, &files))).collect();
                let installs: Vec<_> = infos
                    .iter()
                    .map(|(t, d, i)| {
                        json!({ "target": t, "dir": d, "state": i.state.name(), "version": i.version, "edited": i.edited, "missing": i.missing })
                    })
                    .collect();
                ctx.result(json!({ "binaryVersion": VERSION, "servers": servers, "installs": installs }), || {
                    for (t, d, i) in &infos {
                        let by = i.version.as_deref().unwrap_or("an unknown version");
                        let line = match i.state {
                            State::Missing => ctx.paint_stdout("33", "not installed"),
                            State::Unmanaged => ctx.paint_stdout("33", "present, but not installed by hedgesync"),
                            State::Current => {
                                ctx.paint_stdout("32", &format!("installed, matches this binary ({VERSION})"))
                            }
                            State::Outdated if !i.edited.is_empty() || !i.missing.is_empty() => {
                                ctx.paint_stdout("33", &format!("installed by {by}, with local changes"))
                            }
                            State::Outdated if by == VERSION => ctx.paint_stdout(
                                "33",
                                &format!("installed by {by}, out of date (run hedgesync agent install to update)"),
                            ),
                            State::Outdated => ctx.paint_stdout(
                                "33",
                                &format!("installed by {by}, this binary bundles a different copy ({VERSION})"),
                            ),
                        };
                        println!(
                            "{} {line} {}",
                            ctx.paint_stdout("36", &format!("{t}:")),
                            ctx.paint_stdout("2", &d.display().to_string())
                        );
                    }
                });
                if infos.iter().any(|(_, _, i)| i.state != State::Current) {
                    return Err(CliError::exit(1));
                }
            }
            Action::Install => {
                let servers = resolve_servers(self.project, &self.server)?;
                let rendered = render_skill_files(&servers);
                let files: Vec<(&str, &str)> = rendered.iter().map(|(p, c)| (*p, c.as_str())).collect();
                let mut installs = Vec::new();
                for (target, dir) in &dirs {
                    let before = editor::inspect(dir, &files).state;
                    editor::install(dir, &files, self.force, "", None)?;
                    let done = match before {
                        State::Missing => "installed",
                        State::Current => "unchanged",
                        _ => "updated",
                    };
                    installs.push((done, target, dir));
                }
                let json_installs: Vec<_> = installs
                    .iter()
                    .map(|(done, target, dir)| {
                        json!({ "action": done, "target": target, "dir": dir, "version": VERSION })
                    })
                    .collect();
                ctx.result(json!({ "servers": servers, "installs": json_installs }), || {
                    for (done, target, dir) in &installs {
                        ctx.info(&format!(
                            "{}{}",
                            ctx.paint("32", &format!("✓ hedgesync skill {done} for {target} ({VERSION})")),
                            ctx.paint("2", &format!(" in {}", dir.display()))
                        ));
                    }
                });
            }
            Action::Uninstall => {
                let mut removed = Vec::new();
                for (target, dir) in &dirs {
                    if !dir.exists() && self.dir.is_none() && self.targets.is_empty() {
                        continue;
                    }
                    editor::uninstall(dir, SKILL_FILES, self.force)?;
                    removed.push((target, dir));
                }
                let json_installs: Vec<_> = removed
                    .iter()
                    .map(|(target, dir)| json!({ "action": "uninstalled", "target": target, "dir": dir }))
                    .collect();
                ctx.result(json!({ "installs": json_installs }), || {
                    for (_, dir) in &removed {
                        ctx.info(&ctx.paint("32", &format!("✓ Removed the hedgesync skill from {}", dir.display())));
                    }
                });
            }
            Action::Config => unreachable!(),
        }
        Ok(())
    }

    fn config(&self, ctx: &Context) -> Result<()> {
        let Some(client) = &self.client else {
            return Err(
                CliError::new("Which client?").hint("hedgesync agent config <claude|codex|cursor|gemini|vscode|json>")
            );
        };
        let mut args = Vec::new();
        if self.server.len() > 1 {
            return Err(CliError::new("config accepts at most one --server")
                .hint("Pass a single --server <url> as the MCP server's default."));
        }
        if let Some(s) = self.server.first().map(String::as_str).filter(|s| !s.is_empty()) {
            args.extend(["--server".to_owned(), s.to_owned()]);
        }
        if self.read_only {
            args.push("--read-only".into());
        }
        for n in &self.note {
            args.extend(["--note".to_owned(), n.clone()]);
        }
        for n in &self.channel {
            args.extend(["--channel".to_owned(), n.clone()]);
        }
        for a in &self.allow {
            args.extend(["--allow".to_owned(), a.clone()]);
        }
        if self.questions {
            args.push("--questions".into());
        }
        let (file, text) = mcp_config(client, &args)?;
        // Channels are a Claude Code feature, opted into per session.
        let start =
            (!self.channel.is_empty()).then_some("claude --dangerously-load-development-channels server:hedgesync");
        if !self.channel.is_empty() && client != "claude" {
            ctx.warn("Only Claude Code takes channel events; other clients can use wait_for_change.");
        }
        ctx.result(json!({ "client": client, "file": file, "config": text, "start": start }), || {
            if let Some(f) = file {
                ctx.info(&ctx.paint("2", &format!("# Add to {f}:")));
            }
            println!("{text}");
            if let (Some(start), "claude") = (start, client.as_str()) {
                ctx.info(&ctx.paint("2", "# Then start Claude Code with the channel on (each session):"));
                println!("{start}");
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_every_skill_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugin/skills/hedgesync");
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut on_disk = Vec::new();
        walk(&root, &root, &mut on_disk);
        on_disk.sort();
        let bundled: Vec<String> = SKILL_FILES.iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(bundled, on_disk, "add new plugin/skills/hedgesync files to SKILL_FILES");
    }

    #[test]
    fn mcp_configs() {
        let args =
            vec!["--server".to_owned(), "https://md.example.com".to_owned(), "--note".to_owned(), "a b".to_owned()];
        assert_eq!(
            mcp_config("claude", &args).unwrap().1,
            "claude mcp add hedgesync -- hedgesync mcp --server https://md.example.com --note 'a b'"
        );
        let (file, codex) = mcp_config("codex", &args).unwrap();
        assert_eq!(file, Some("~/.codex/config.toml"));
        assert!(codex.contains("args = [\"mcp\",\"--server\""), "{codex}");
        assert!(mcp_config("emacs", &args).is_err());
        let channel = vec!["--channel".to_owned(), "https://md.example.com/a".to_owned(), "--questions".to_owned()];
        assert_eq!(
            mcp_config("claude", &channel).unwrap().1,
            "claude mcp add hedgesync -- hedgesync mcp --channel https://md.example.com/a --questions"
        );
    }

    #[test]
    fn renders_skill_with_configured_servers() {
        let template = SKILL_FILES.iter().find(|(p, _)| *p == "SKILL.md").unwrap().1;
        assert_eq!(render_skill_md(template, &[]), template);

        let servers = vec!["https://md.tionis.dev".to_owned(), "https://pad.example.org".to_owned()];
        let rendered = render_skill_md(template, &servers);

        // Frontmatter description includes the configured servers.
        let desc = rendered.lines().find(|l| l.starts_with("description:")).unwrap();
        assert!(
            desc.ends_with("Configured HedgeDoc servers: https://md.tionis.dev, https://pad.example.org."),
            "unexpected description line: {desc}"
        );
        // Still valid frontmatter boundaries.
        assert_eq!(rendered.lines().next(), Some("---"));
        assert!(rendered.lines().skip(1).any(|l| l == "---"));

        // Body includes the Configured servers section before MCP tools or CLI?
        let section_pos = rendered
            .find("\n## Configured servers\n\n- https://md.tionis.dev\n- https://pad.example.org\n")
            .expect("missing Configured servers section");
        let mcp_pos = rendered.find("\n## MCP tools or CLI?\n").expect("missing MCP tools section");
        assert!(section_pos < mcp_pos);
    }
}
