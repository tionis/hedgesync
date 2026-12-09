//! macro: expand triggers in a note, once or as people type them.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use regex::Regex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};
use crate::macro_engine::{Action, Builtin, Engine, Macro, Options, Replacement, SectionFilter};

/// Run macros on a note (expand triggers)
#[derive(Args)]
#[command(after_help = "Macros replace patterns in a note with computed values: once, or with
--watch continuously, as people type the triggers.

MACRO FORMATS:
  --text 'trigger=replacement'      \"::sig::\" becomes the replacement; 'trigger=$(cmd)'
                                    uses a command's output (it gets no note content)
  --regex '/pattern/flags=replacement'
                                    $& is the match, $1, $2... the groups
  --exec '/pattern/flags:command'   The match becomes the command's output. If the
                                    command fails, the trigger stays.
  --block 'name:command'            ::BEGIN:name:: ... ::END:name:: (each marker on its
                                    own line) is replaced by the command's output; the
                                    content goes to its stdin
  --built-in                        ::date::, ::time::, ::datetime::, ::ts::
  --config <file>                   Macros from a JSON file (see below)

PLACEHOLDERS (in --exec and --block commands):
  {0} the match, {1}, {2}... its groups, {DOC} the whole note, {BEFORE} and
  {AFTER} the text around the match, {CONTENT} a block's content. Values are
  passed as environment variables (HS_0, HS_1, HS_DOC, ...), never pasted into
  the command, so note content cannot inject shell syntax. Write them bare or
  inside quotes; each expands to exactly one argument. Placeholders need a
  POSIX shell (sh): on Windows, where commands run in cmd, they do not work.

STREAMING:
  --stream shows an --exec command's output as it comes (LLMs, builds).
  --track-state keeps the trigger and marks it: \"→\" while running, \"✓\" when
  done, \"✗\" on failure; the output goes on the next line, and marked
  triggers never run again.

FILTERS:
  In --watch mode only text touched by someone else's edit can trigger a
  macro; macro output never does. --allow-user <id> limits that to HedgeDoc
  account ids (they cannot be spoofed: use it for --exec and --block; find
  yours with `hedgesync me <server>`). --user-filter matches display names,
  which people choose themselves: a convenience, not security.
  Sections: --section-heading <regex> (under matching headings, until the
  next heading of the same or a higher level), --section-lines 10-50 or 100-,
  --section-regex 'start'/'end' (between delimiters).

CONFIG FILE:
  { \"macros\": [
      { \"type\": \"text\", \"trigger\": \"::sig::\", \"replacement\": \"— Eric\" },
      { \"type\": \"regex\", \"pattern\": \"/TODO/i\", \"replacement\": \"DONE\" },
      { \"type\": \"exec\", \"pattern\": \"/::ask (.+?)::/\", \"command\": \"llm {1}\",
        \"streaming\": true, \"trackState\": true, \"lineBuffered\": true },
      { \"type\": \"block\", \"name\": \"sort\", \"command\": \"sort\" },
      { \"type\": \"builtin\", \"name\": \"date\" } ] }
  The older form { \"text\": { trigger: replacement }, \"regex\": { pattern:
  replacement } } still works; a replacement \"$cmd\" runs cmd (regex commands
  get MATCH and GROUP<n> in their environment).

SECURITY:
  Anyone who can edit the note can trigger your exec and block macros and
  choose their input. \"cat {1}\" lets collaborators read any file you can,
  and \"bash -c {1}\" runs whatever they write. Use --allow-user, and only
  template commands that are safe for any input.

EXAMPLES:
  hedgesync macro <url> --built-in --watch
  hedgesync macro <url> --exec '/::calc\\s+(.+?)::/i:echo {1} | bc -l' --watch
  hedgesync macro <url> --block 'sort:sort' --watch
  hedgesync macro <url> --exec '/::ask\\s+(.+?)::/i:llm {1}' --stream --track-state --watch")]
pub struct Macros {
    /// The note's URL
    url: String,
    /// A text macro: 'trigger=replacement' (repeatable)
    #[arg(short = 't', long = "text", value_name = "MACRO")]
    text: Vec<String>,
    /// A regex macro: '/pattern/flags=replacement' (repeatable)
    #[arg(short = 'r', long = "regex", value_name = "MACRO")]
    regex: Vec<String>,
    /// An exec macro: '/pattern/flags:command' (repeatable)
    #[arg(short = 'e', long = "exec", value_name = "MACRO")]
    exec: Vec<String>,
    /// A block macro: 'name:command' (repeatable)
    #[arg(short = 'B', long = "block", value_name = "MACRO")]
    block: Vec<String>,
    /// The built-in macros ::date::, ::time::, ::datetime::, ::ts::
    #[arg(short = 'b', long)]
    built_in: bool,
    /// Macros from a JSON file
    #[arg(short = 'C', long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Keep running and expand triggers as they are typed
    #[arg(short = 'w', long)]
    watch: bool,
    /// Stream --exec output into the note as it comes
    #[arg(short = 's', long)]
    stream: bool,
    /// With --stream: keep the trigger and mark it running, done or failed
    #[arg(short = 'T', long)]
    track_state: bool,
    /// Only edits by users whose display name matches this regex trigger macros
    #[arg(short = 'U', long, value_name = "REGEX")]
    user_filter: Option<String>,
    /// Only edits by this HedgeDoc account id trigger macros (repeatable)
    #[arg(long, value_name = "ID")]
    allow_user: Vec<String>,
    /// Only under headings matching this regex
    #[arg(long, value_name = "REGEX", conflicts_with_all = ["section_lines", "section_regex"])]
    section_heading: Option<String>,
    /// Only in these lines: START-END or START- (1-based)
    #[arg(long, value_name = "RANGE", conflicts_with = "section_regex")]
    section_lines: Option<String>,
    /// Only between delimiters: 'start'/'end'
    #[arg(long, value_name = "START/END")]
    section_regex: Option<String>,
    /// Kill exec and block commands after this many seconds
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
}

fn regex(pattern: &str, flags: &str, what: &str) -> Result<Regex> {
    let flags: String = flags.chars().filter(|f| *f != 'g' && *f != 'y').collect();
    crate::jsregex::build(pattern, &flags).map(|(r, _)| r).map_err(|e| {
        CliError::new(format!("Invalid {what} /{pattern}/: {}", e.message))
            .hint("Patterns use Rust's regex syntax, which has no lookaround or backreferences")
    })
}

/// "/source/flags" or a bare source.
fn parse_pattern(pattern: &str, what: &str) -> Result<Regex> {
    let slashed = Regex::new(r"(?s)^/(.+)/([a-z]*)$").unwrap();
    match slashed.captures(pattern) {
        Some(c) => regex(&c[1], &c[2], what),
        None => regex(pattern, "", what),
    }
}

/// `$(command)` or `$command` (prefix `start`) as a command, else literal.
fn replacement(value: &str, legacy: bool) -> Replacement {
    if legacy {
        if let Some(cmd) = value.strip_prefix('$') {
            return Replacement::Command(cmd.to_owned());
        }
    } else if let Some(cmd) = value.strip_prefix("$(").and_then(|v| v.strip_suffix(')')) {
        return Replacement::Command(cmd.to_owned());
    }
    Replacement::Literal(value.to_owned())
}

fn builtin(name: &str) -> Option<Macro> {
    Builtin::ALL
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(n, b)| Macro::text(&format!("::{n}::"), Replacement::Builtin(*b)))
}

fn exec_macro(pattern: Regex, template: &str, streaming: bool, track_state: bool, line_buffered: bool) -> Macro {
    Macro {
        name: format!("exec:{}", pattern.as_str()),
        pattern,
        action: Action::Exec { template: template.to_owned(), streaming, track_state, line_buffered },
    }
}

fn load_config(path: &PathBuf, macros: &mut Vec<Macro>) -> Result<()> {
    let shown = path.display().to_string();
    let text = crate::context::read_file(path)?;
    let config: Value =
        serde_json::from_str(&text).map_err(|e| CliError::new(format!("Error loading config {shown}: {e}")))?;
    if let Some(list) = config.get("macros").and_then(Value::as_array) {
        for (i, entry) in list.iter().enumerate() {
            let fail = |m: String| CliError::new(format!("{shown} macros[{i}]: {m}"));
            let s = |key: &str| {
                entry.get(key).and_then(Value::as_str).ok_or_else(|| fail(format!("\"{key}\" must be a string")))
            };
            let flag = |key: &str, default: bool| entry.get(key).and_then(Value::as_bool).unwrap_or(default);
            match entry.get("type").and_then(Value::as_str) {
                Some("text") => macros.push(Macro::text(s("trigger")?, Replacement::Literal(s("replacement")?.into()))),
                Some("regex") => {
                    let p = s("pattern")?;
                    macros.push(Macro {
                        name: p.to_owned(),
                        pattern: parse_pattern(p, "pattern")?,
                        action: Action::Regex(s("replacement")?.into()),
                    });
                }
                Some("exec") => macros.push(exec_macro(
                    parse_pattern(s("pattern")?, "pattern")?,
                    s("command")?,
                    flag("streaming", false),
                    flag("trackState", false),
                    flag("lineBuffered", true),
                )),
                Some("block") => macros.push(Macro::block(s("name")?, s("command")?)),
                Some("builtin") => {
                    let n = s("name")?;
                    macros.push(builtin(n).ok_or_else(|| fail(format!("unknown builtin \"{n}\"")))?);
                }
                other => {
                    return Err(fail(format!(
                        "unknown macro type {}",
                        other.map_or("(none)".into(), |o| format!("\"{o}\""))
                    )))
                }
            }
        }
    }
    if let Some(map) = config.get("text").and_then(Value::as_object) {
        for (trigger, r) in map {
            let r = r.as_str().ok_or_else(|| CliError::new(format!("{shown}: text \"{trigger}\" must be a string")))?;
            macros.push(Macro::text(trigger, replacement(r, true)));
        }
    }
    if let Some(map) = config.get("regex").and_then(Value::as_object) {
        for (pattern, r) in map {
            let r =
                r.as_str().ok_or_else(|| CliError::new(format!("{shown}: regex \"{pattern}\" must be a string")))?;
            let action = match r.strip_prefix('$') {
                Some(cmd) => Action::RegexCommand(cmd.to_owned()),
                None => Action::Regex(r.to_owned()),
            };
            macros.push(Macro { name: pattern.clone(), pattern: regex(pattern, "", "pattern")?, action });
        }
    }
    Ok(())
}

impl Macros {
    fn macros(&self, ctx: &Context) -> Result<Vec<Macro>> {
        let mut macros = Vec::new();
        if self.built_in {
            macros.extend(Builtin::ALL.iter().filter_map(|(n, _)| builtin(n)));
            ctx.info(&ctx.paint("36", "Loaded built-in macros: ::date::, ::time::, ::datetime::, ::ts::"));
        }
        if let Some(path) = &self.config {
            load_config(path, &mut macros)?;
            ctx.info(&ctx.paint("36", &format!("Loaded macros from {}", path.display())));
        }
        for m in &self.text {
            let Some((trigger, r)) = m.split_once('=').filter(|(t, _)| !t.is_empty()) else {
                return Err(CliError::new(format!("Invalid text macro: {m}"))
                    .hint("Use trigger=replacement (or trigger= for an empty replacement)"));
            };
            macros.push(Macro::text(trigger, replacement(r, false)));
        }
        let regex_form = Regex::new(r"^/(.+?)/([gimsuy]*)=(.+)$").unwrap();
        for m in &self.regex {
            let c = regex_form.captures(m).ok_or_else(|| {
                CliError::new(format!("Invalid regex macro: {m}")).hint("Use '/pattern/flags=replacement'")
            })?;
            macros.push(Macro {
                name: c[1].to_owned(),
                pattern: regex(&c[1], &c[2], "regex macro")?,
                action: Action::Regex(c[3].to_owned()),
            });
        }
        let exec_form = Regex::new(r"^/(.+?)/([gimsuy]*):(.+)$").unwrap();
        for m in &self.exec {
            let c = exec_form.captures(m).ok_or_else(|| {
                CliError::new(format!("Invalid exec macro: {m}")).hint("Use '/pattern/flags:command'")
            })?;
            macros.push(exec_macro(regex(&c[1], &c[2], "exec macro")?, &c[3], self.stream, self.track_state, true));
        }
        let block_form = Regex::new(r"^(\w+):(.+)$").unwrap();
        for m in &self.block {
            let c = block_form.captures(m).ok_or_else(|| {
                CliError::new(format!("Invalid block macro: {m}"))
                    .hint("Use name:command, e.g. \"sort:sort\" or \"upper:tr a-z A-Z\"")
            })?;
            macros.push(Macro::block(&c[1], &c[2]));
            ctx.info(&ctx.paint("36", &format!("Registered block macro: {}", &c[1])));
        }
        if macros.is_empty() {
            return Err(
                CliError::new("No macros defined").hint("Add --text, --regex, --exec, --block, --built-in or --config")
            );
        }
        Ok(macros)
    }

    fn section(&self) -> Result<Option<SectionFilter>> {
        if let Some(h) = &self.section_heading {
            return Ok(Some(SectionFilter::Heading(regex(h, "", "--section-heading")?)));
        }
        if let Some(l) = &self.section_lines {
            let c = Regex::new(r"^(\d+)(?:-(\d*))?$").unwrap().captures(l).ok_or_else(|| {
                CliError::new(format!("Invalid --section-lines: {l}"))
                    .hint("Use START-END (e.g. 10-50) or START- (e.g. 100-)")
            })?;
            let start: usize = c[1].parse().map_err(|_| CliError::new(format!("Invalid --section-lines: {l}")))?;
            let end = match c.get(2) {
                None => Some(start),
                Some(e) if e.as_str().is_empty() => None,
                Some(e) => {
                    Some(e.as_str().parse().map_err(|_| CliError::new(format!("Invalid --section-lines: {l}")))?)
                }
            };
            return Ok(Some(SectionFilter::Lines { start, end }));
        }
        if let Some(r) = &self.section_regex {
            let quoted = Regex::new(r"^'([^']+)'\s*/\s*'([^']+)'$").unwrap();
            let bare = Regex::new(r"^([^/]+)/(.+)$").unwrap();
            let c = quoted.captures(r).or_else(|| bare.captures(r)).ok_or_else(|| {
                CliError::new(format!("Invalid --section-regex: {r}")).hint("Use 'start'/'end' or start/end")
            })?;
            return Ok(Some(SectionFilter::Between {
                start: regex(&c[1], "", "--section-regex")?,
                end: regex(&c[2], "", "--section-regex")?,
            }));
        }
        Ok(None)
    }

    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let user_filter = match &self.user_filter {
            Some(f) => {
                ctx.info(&ctx.paint("36", &format!("User filter: /{f}/ (only matching users trigger macros)")));
                Some(regex(f, "", "--user-filter")?)
            }
            None => None,
        };
        let section = self.section()?;
        let timeout = match self.timeout {
            Some(t) if !(t.is_finite() && t > 0.0) => {
                return Err(CliError::new(format!("Invalid --timeout (seconds): {t}")));
            }
            Some(t) => Some(
                Duration::try_from_secs_f64(t)
                    .map_err(|_| CliError::new(format!("Invalid --timeout (seconds): {t}")))?,
            ),
            None => None,
        };
        if !self.allow_user.is_empty() {
            ctx.info(
                &ctx.paint("36", &format!("Only edits by user ids {} trigger macros", self.allow_user.join(", "))),
            );
        }
        let macros = self.macros(ctx)?;
        ctx.info(&ctx.paint("36", &format!("Registered {} macro(s)", macros.len())));
        let options = Options {
            macros,
            section,
            allow_ids: (!self.allow_user.is_empty()).then(|| self.allow_user.clone()),
            user_filter,
            timeout,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(async move {
            let mut live = ctx.open_async_for_edit(&note).await?;
            let stop = CancellationToken::new();
            let on_signal = stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                on_signal.cancel();
            });
            let mut engine = Engine::new(options, ctx.clone());
            if self.watch {
                ctx.info(&ctx.paint("36", "Watching for changes... (Ctrl+C to stop)"));
                engine.watch(&mut live, stop).await?;
                live.stop();
                return Ok(());
            }
            let results = engine.expand(&mut live, stop).await?;
            live.stop();
            ctx.result(json!({ "action": "macro", "results": results }), || {
                let list = results.as_array().unwrap();
                if list.is_empty() {
                    ctx.info(&ctx.paint("33", "No macros expanded"));
                }
                for r in list {
                    let n = r["matches"].as_array().map_or(0, Vec::len);
                    ctx.info(
                        &ctx.paint("32", &format!("✓ Expanded {}: {n} match(es)", r["macro"].as_str().unwrap_or(""))),
                    );
                }
            });
            Ok(())
        })
    }
}
