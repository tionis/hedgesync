//! prank: mess with whoever is typing in a note (see src/prank/).

use std::sync::Arc;

use clap::Args;
use regex::Regex;
use tokio_util::sync::CancellationToken;

use crate::agents::{seconds, AgentArgs};
use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};
use crate::prank::rules::{GhostAgent, RulesKeeper, RulesOptions};
use crate::prank::timed::{BombOptions, Bombs, GhostOptions, GhostTypist, HauntedUndo, GHOST_MESSAGES};
use crate::prank::typing::{Echo, FatFingers, Homoglyphs, Layout, StickyCaps, Stutter, Transposer};
use crate::prank::{Deny, Engine, Options, Prank as Mischief, PrankUser, Report, UserMatcher};

/// Annoy people typing in a note (typos, bombs, a ghost, an AI enforcing rules, ...)
#[derive(Args)]
#[command(after_help = "Pranks run until Ctrl+C. Chances are percentages (\"10\" or \"10%\"), per typed
character unless said otherwise. Pastes (inserts over 10 characters) are left
alone; edits hedgesync itself makes are never pranked.

TYPING (per typed character):
  --stutter        The character appears twice (--stutter-deletes: backspace too)
  --fat-fingers    A neighbouring key is hit instead (--keyboard qwerty|qwertz)
  --transpose      The letter swaps places with the one before (\"teh\")
  --sticky-caps    Shift sticks: a run of CAPS or aLtErNaTiNg letters
  --echo           Per finished word: it is repeated (\"the the\")
  --homoglyphs     The letter becomes a look-alike from another script

OVER TIME:
  --haunt          Per burst of typing: a few seconds after it, it disappears
  --ghost <s>      Every <s> seconds on average our cursor appears next to a
                   victim, types a remark and erases it (--ghost-linger keeps
                   it; --ghost-message picks the remarks)
  --bombs          Per edit: a 💣15 countdown appears nearby. Delete it to defuse
                   it; otherwise it explodes into a crater of ▓▒░ rubble that
                   reaches the lines around it too. At most 3 at once.

CONTROL:
  --deny <user>    Revert everything this user types, instantly. Picks its own
                   targets: --only and the other filters don't apply, but
                   --except and --spare-me do.
  --rule <text>    An AI agent rewrites what victims write so it follows the
                   rule: \"write everything in pirate speak\"

  How --rule works: once a victim pauses (--settle), each paragraph they
  touched goes to the agent on its own, with up to 3000 characters of the
  note around it, and the answer is applied as a minimal edit if the
  paragraph is still unchanged; otherwise it is tried again at the next
  pause. The agent's response time is the delay people notice: --api is
  quickest, --agent claude takes a few seconds per rewrite. The ghost with
  --ghost-persona works alike: on a pause the agent sees the note around
  the victim's cursor and answers with a remark (or nothing).

  What victims write ends up in the agent's prompt, so --agent claude runs
  without tools or MCP servers, and defaults to haiku here. A custom
  --agent command runs as you, with whatever access it has.

WHO GETS PRANKED:
  Without filters: everyone who edits the note, your own browser included.
  A <user> is an account id (exact) or a display-name regex (case-insensitive:
  \"bob\" also matches \"Bobby\", \"^bob$\" only Bob). People can rename
  themselves, so ids are safer. The online users and their ids are listed at
  start. A user must pass every filter given.

EXAMPLES:
  # Light typos for everyone but you
  hedgesync prank https://md.example.com/abc --stutter 5 --fat-fingers 3 --spare-me

  # Make Bob's afternoon interesting
  hedgesync prank https://md.example.com/abc --only '^bob$' --transpose 5 --echo 10 --bombs 3 --ghost 90

  # Lock Mallory out of the note without changing its permissions
  hedgesync prank https://md.example.com/abc --deny mallory

  # Pirate speak for everyone except Alice and you
  hedgesync prank https://md.example.com/abc --rule 'Everything is written in pirate speak' \\
    --except alice --spare-me --agent claude

  # A ghost with opinions about what Bob writes
  hedgesync prank https://md.example.com/abc --only '^bob$' --ghost 45 \\
    --ghost-persona 'a sarcastic, snarky ghost' --agent claude")]
pub struct Prank {
    /// The note's URL
    url: String,
    /// Chance that a typed character appears twice
    #[arg(long, value_name = "PERCENT")]
    stutter: Option<String>,
    /// With --stutter: backspaces may delete twice
    #[arg(long, requires = "stutter")]
    stutter_deletes: bool,
    /// Chance that a neighbouring key is hit instead
    #[arg(long, value_name = "PERCENT")]
    fat_fingers: Option<String>,
    /// Keyboard layout for --fat-fingers: qwerty or qwertz
    #[arg(long, value_name = "LAYOUT", requires = "fat_fingers")]
    keyboard: Option<String>,
    /// Chance that a typed letter swaps with the one before
    #[arg(long, value_name = "PERCENT")]
    transpose: Option<String>,
    /// Chance that shift sticks for a run of letters
    #[arg(long, value_name = "PERCENT")]
    sticky_caps: Option<String>,
    /// Chance that a finished word is repeated
    #[arg(long, value_name = "PERCENT")]
    echo: Option<String>,
    /// Chance that a letter becomes a look-alike
    #[arg(long, value_name = "PERCENT")]
    homoglyphs: Option<String>,
    /// Chance that a burst of typing disappears a few seconds later
    #[arg(long, value_name = "PERCENT")]
    haunt: Option<String>,
    /// Chance per edit that a bomb is planted nearby
    #[arg(long, value_name = "PERCENT")]
    bombs: Option<String>,
    /// Bomb countdown in seconds (default 15, at most 99)
    #[arg(long, value_name = "SECONDS", requires = "bombs")]
    fuse: Option<f64>,
    /// Crater radius in characters (default 10); a third as many lines up and down
    #[arg(long, value_name = "CHARS", requires = "bombs")]
    blast: Option<usize>,
    /// A ghost appears every this many seconds on average
    #[arg(long, value_name = "SECONDS")]
    ghost: Option<f64>,
    /// What the ghost types (repeatable; default: a built-in list)
    #[arg(long, value_name = "TEXT", requires = "ghost", conflicts_with = "ghost_persona")]
    ghost_message: Vec<String>,
    /// The ghost's remarks come from the agent with this persona
    #[arg(long, value_name = "TEXT", requires = "ghost")]
    ghost_persona: Option<String>,
    /// The ghost leaves its remarks in the note
    #[arg(long, requires = "ghost")]
    ghost_linger: bool,
    /// Revert everything this user types (repeatable)
    #[arg(long, value_name = "USER")]
    deny: Vec<String>,
    /// A rule an AI agent enforces by rewriting paragraphs (repeatable)
    #[arg(long, value_name = "TEXT")]
    rule: Vec<String>,
    #[command(flatten)]
    agent: AgentArgs,
    /// Typing pause in seconds before paragraphs are checked, or the ghost
    /// with a persona speaks up (default 1.5)
    #[arg(long, value_name = "SECONDS")]
    settle: Option<f64>,
    /// Only prank these users (repeatable)
    #[arg(long, value_name = "USER")]
    only: Vec<String>,
    /// Never prank these users, with any prank, --deny included (repeatable)
    #[arg(long, value_name = "USER")]
    except: Vec<String>,
    /// Never prank the account you are signed in as
    #[arg(long)]
    spare_me: bool,
    /// Only prank this account id (exact; repeatable)
    #[arg(long, value_name = "ID")]
    allow_user: Vec<String>,
    /// Only prank users whose display name matches this (case-sensitive) regex
    #[arg(short = 'U', long, value_name = "REGEX")]
    user_filter: Option<String>,
}

/// "30" or "30%" to a probability in 0..1.
pub fn parse_percent(value: &str, option: &str) -> Result<f64> {
    let v = value.trim();
    let n: f64 = v.strip_suffix('%').unwrap_or(v).trim().parse().unwrap_or(f64::NAN);
    if !(0.0..=100.0).contains(&n) {
        return Err(CliError::new(format!("{option} must be a percentage between 0 and 100, got '{value}'")));
    }
    Ok(n / 100.0)
}

const USAGE: &str = "hedgesync prank <url> --stutter 10 [more pranks] [options]";

impl Prank {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        let mut pranks: Vec<Box<dyn Mischief>> = Vec::new();
        let chance = |v: &Option<String>, name: &str| v.as_deref().map(|v| parse_percent(v, name)).transpose();
        if let Some(p) = chance(&self.stutter, "--stutter")? {
            pranks.push(Box::new(Stutter { probability: p, deletes: self.stutter_deletes }));
        }
        if let Some(p) = chance(&self.fat_fingers, "--fat-fingers")? {
            let name = self.keyboard.as_deref().unwrap_or("qwerty");
            let layout = Layout::parse(name).ok_or_else(|| {
                CliError::new(format!("Unknown --keyboard '{name}'"))
                    .hint(format!("One of: {}", Layout::NAMES.join(", ")))
            })?;
            pranks.push(Box::new(FatFingers::new(p, layout)));
        }
        if let Some(p) = chance(&self.transpose, "--transpose")? {
            pranks.push(Box::new(Transposer { probability: p }));
        }
        if let Some(p) = chance(&self.sticky_caps, "--sticky-caps")? {
            pranks.push(Box::new(StickyCaps::new(p)));
        }
        if let Some(p) = chance(&self.echo, "--echo")? {
            pranks.push(Box::new(Echo { probability: p }));
        }
        if let Some(p) = chance(&self.homoglyphs, "--homoglyphs")? {
            pranks.push(Box::new(Homoglyphs { probability: p }));
        }
        if let Some(p) = chance(&self.haunt, "--haunt")? {
            pranks.push(Box::new(HauntedUndo::new(p)));
        }
        if let Some(p) = chance(&self.bombs, "--bombs")? {
            let fuse = seconds(self.fuse, 15.0, "--fuse")?.as_secs_f64().round() as u32;
            pranks.push(Box::new(Bombs::new(BombOptions { probability: p, fuse, radius: self.blast.unwrap_or(10) })));
        }

        let persona = self.ghost_persona.clone();
        if persona.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(CliError::new("--ghost-persona is empty"));
        }
        let choice = if !self.rule.is_empty() || persona.is_some() {
            // Victims' text goes into the prompt; with tools, they could make
            // the agent read your files into the note. Haiku is plenty here.
            Some(self.agent.choose(USAGE, 60.0, true, Some("haiku"))?)
        } else if self.agent.agent.is_some() || self.agent.api.is_some() {
            return Err(CliError::new("--agent and --api go with --rule or --ghost-persona"));
        } else {
            None
        };
        let agent = choice.as_ref().map(|c| Arc::new(c.agent.clone()));
        let settle = seconds(self.settle, 1.5, "--settle")?;

        if let Some(every) = self.ghost {
            let every = seconds(Some(every), 60.0, "--ghost")?;
            let speak = persona.clone().zip(agent.clone()).map(|(persona, agent)| {
                Arc::new(GhostAgent { agent, persona, url: note.url(), linger: self.ghost_linger })
            });
            let messages = if self.ghost_message.is_empty() {
                GHOST_MESSAGES.iter().map(|s| s.to_string()).collect()
            } else {
                self.ghost_message.clone()
            };
            pranks.push(Box::new(GhostTypist::new(GhostOptions {
                every,
                messages,
                // With an agent, react to what was just written.
                settle: speak.is_some().then_some(settle),
                speak,
                linger: self.ghost_linger,
            })));
        }
        if !self.deny.is_empty() {
            pranks.push(Box::new(Deny { targets: UserMatcher::new(&self.deny) }));
        }
        if let (false, Some(agent)) = (self.rule.is_empty(), agent.clone()) {
            pranks.push(Box::new(RulesKeeper::new(RulesOptions {
                rules: self.rule.clone(),
                agent,
                url: note.url(),
                settle,
            })));
        }
        if pranks.is_empty() {
            return Err(CliError::new("No prank chosen").hint(format!("Try: {USAGE}")));
        }

        let user_filter = self
            .user_filter
            .as_deref()
            .map(|f| Regex::new(f).map_err(|_| CliError::new(format!("Invalid --user-filter regex: {f}"))))
            .transpose()?;
        let mut except = self.except.clone();
        for spec in UserMatcher::invalid(&[self.only.clone(), except.clone(), self.deny.clone()].concat()) {
            // Still usable as an account id; say so, since a name was probably meant.
            ctx.warn(&format!("'{spec}' is not a valid regex, so it only matches the account id '{spec}'"));
        }
        if self.spare_me {
            let profile = match ctx.cookie_for(&note.server_url)? {
                Some(_) => ctx.client(&note.server_url, true)?.profile().ok(),
                None => None,
            };
            let Some(profile) = profile else {
                return Err(CliError::new("--spare-me needs a login")
                    .hint("Sign in (hedgesync login <server> --save) or pass --except <your name>"));
            };
            ctx.info(&ctx.paint("2", &format!("  Sparing you ({}, {})", profile.name, profile.id)));
            except.push(profile.id);
        }

        let mut engine = Engine::new(
            Options {
                only: (!self.only.is_empty()).then(|| UserMatcher::new(&self.only)),
                except: (!except.is_empty()).then(|| UserMatcher::new(&except)),
                allow_ids: self.allow_user.clone(),
                user_filter,
                seed: None,
            },
            pranks,
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::new(format!("Could not start the runtime: {e}")))?;
        rt.block_on(async move {
            let mut live = ctx.open_async_for_edit(&note).await?;
            let mut targets: Vec<String> = self.only.clone();
            targets.extend(self.allow_user.iter().map(|id| format!("account {id}")));
            if let Some(f) = &self.user_filter {
                targets.push(format!("names matching /{f}/"));
            }
            let except_shown = if except.is_empty() { String::new() } else { format!(" except {}", except.join(", ")) };
            let pranked: Vec<&str> = engine.names().into_iter().filter(|n| *n != "deny").collect();
            if !pranked.is_empty() {
                ctx.info(&format!(
                    "{} {}{except_shown} {}",
                    ctx.paint("32", "✓ Pranking"),
                    if targets.is_empty() { "everyone".to_owned() } else { targets.join(" + ") },
                    ctx.paint("2", &format!("with {} (Ctrl+C stops)", pranked.join(", ")))
                ));
            }
            if !self.deny.is_empty() {
                ctx.info(&format!(
                    "{} edits by {}{except_shown} {}",
                    ctx.paint("32", "✓ Denying"),
                    self.deny.join(", "),
                    ctx.paint("2", "(Ctrl+C stops)")
                ));
            }
            if let Some(c) = &choice {
                if !self.rule.is_empty() {
                    ctx.info(
                        &ctx.paint("2", &format!("  Rules enforced by {}: {}", c.described, self.rule.join("; "))),
                    );
                }
                if let Some(p) = &persona {
                    ctx.info(&ctx.paint("2", &format!("  The ghost is {p} ({})", c.described)));
                }
            }
            // Who is here, so victims can be picked by name or id next time.
            let own = live.own_user().map(|u| u.id.clone());
            let online: Vec<String> = live
                .users()
                .filter(|u| Some(&u.id) != own.as_ref())
                .map(|u| {
                    let pu = PrankUser { id: Some(u.id.clone()), user_id: u.user_id.clone(), name: u.name.clone() };
                    let name = u.name.clone().unwrap_or_else(|| "?".into());
                    let shown = if engine.is_target(Some(&pu)) { ctx.paint("35", &name) } else { name };
                    format!("{shown}{}", u.user_id.as_ref().map(|id| format!(" ({id})")).unwrap_or_default())
                })
                .collect();
            if !online.is_empty() {
                ctx.info(&ctx.paint("2", &format!("  Online: {}", online.join(", "))));
            }

            let stop = CancellationToken::new();
            let on_signal = stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                on_signal.cancel();
            });
            let mut report = |r: Report| {
                let time = jiff::Zoned::now().strftime("%H:%M:%S").to_string();
                let who = r.user.and_then(|u| u.name).map(|n| format!("{n}: ")).unwrap_or_default();
                ctx.info(&format!("{} {} {who}{}", ctx.paint("2", &time), ctx.paint("35", &r.prank), r.message));
            };
            let deleted = engine.run(&mut live, stop, &mut report).await;
            live.stop();
            if deleted? {
                return Err(CliError::new("The note was deleted"));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages() {
        assert_eq!(parse_percent("30", "--x").unwrap(), 0.3);
        assert_eq!(parse_percent(" 5% ", "--x").unwrap(), 0.05);
        assert!(parse_percent("101", "--x").is_err());
        assert!(parse_percent("lots", "--x").is_err());
    }
}
