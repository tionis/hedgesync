//! Pranks that play out over time: they keep positions and operations
//! around (anchors, tracked operations) and act from timers.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::rules::{find_quote, GhostAgent, GhostReply};
use super::{AnchorId, Api, Ctx, Edit, Piece, Prank, PrankUser, TimerId, TrackId};

fn ms(range: (f64, f64), api: &mut Api) -> Duration {
    Duration::from_secs_f64(api.between(range).max(0.0) / 1000.0)
}

/// Start and end (bytes) of the line containing `index`.
pub fn line_at(doc: &str, index: usize) -> (usize, usize) {
    let index = index.min(doc.len());
    let start = doc[..index].rfind('\n').map_or(0, |i| i + 1);
    let end = doc[index..].find('\n').map_or(doc.len(), |i| index + i);
    (start, end)
}

// ---- haunted undo -----------------------------------------------------------

struct Burst {
    haunted: bool,
    undo: Vec<TrackId>,
    timer: Option<TimerId>,
    user: Option<PrankUser>,
}

/// Now and then, a few seconds after someone stops typing, what they typed
/// quietly disappears.
pub struct HauntedUndo {
    pub probability: f64,
    bursts: HashMap<String, Burst>,
    /// Timer tokens: the burst ended (who), or its undo is due.
    ended: HashMap<u64, String>,
    due: HashMap<u64, (Vec<TrackId>, Option<PrankUser>)>,
    next: u64,
}

const BURST_GAP: Duration = Duration::from_millis(1500);
const UNDO_DELAY_MS: (f64, f64) = (3000.0, 10000.0);

impl HauntedUndo {
    pub fn new(probability: f64) -> HauntedUndo {
        HauntedUndo { probability, bursts: HashMap::new(), ended: HashMap::new(), due: HashMap::new(), next: 0 }
    }

    fn token(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
}

impl Prank for HauntedUndo {
    fn name(&self) -> &'static str {
        "haunt"
    }

    fn react(&mut self, _pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let who = PrankUser::key(ctx.user);
        if !self.bursts.contains_key(&who) {
            let haunted = api.random() < self.probability;
            self.bursts.insert(who.clone(), Burst { haunted, undo: Vec::new(), timer: None, user: ctx.user.cloned() });
        }
        let token = self.token();
        let burst = self.bursts.get_mut(&who).unwrap();
        if let Some(t) = burst.timer.take() {
            api.cancel(t);
        }
        if burst.haunted {
            // The inverse is based on the text right after this edit, the current one.
            if let Some(inverse) = ctx.previous.and_then(|p| ctx.operation.invert(p).ok()) {
                burst.undo.push(api.track(inverse));
            }
        }
        burst.timer = Some(api.later(BURST_GAP, token));
        self.ended.insert(token, who);
        Vec::new()
    }

    fn timer(&mut self, token: u64, api: &mut Api) {
        if let Some(who) = self.ended.remove(&token) {
            let Some(burst) = self.bursts.remove(&who) else { return };
            if !burst.haunted || burst.undo.is_empty() {
                for t in burst.undo {
                    api.untrack(t);
                }
                return;
            }
            let token = self.token();
            let wait = ms(UNDO_DELAY_MS, api);
            api.later(wait, token);
            self.due.insert(token, (burst.undo, burst.user));
        } else if let Some((undo, user)) = self.due.remove(&token) {
            // Newest first; each undo moves the ones still waiting.
            let mut changed = 0;
            for t in undo.into_iter().rev() {
                if let Some(op) = api.untrack(t) {
                    if !op.is_noop() && api.apply(op) {
                        changed += 1;
                    }
                }
            }
            if changed > 0 {
                api.report(user.as_ref(), format!("undid {changed} edit(s)"));
            }
        }
    }
}

// ---- ghost typist -----------------------------------------------------------

pub const GHOST_MESSAGES: &[&str] = &[
    "are you sure about this?",
    "hmm",
    "no.",
    "👀",
    "I disagree",
    "this is wrong",
    "who wrote this",
    "...",
    "interesting choice",
    "source?",
];

/// What the ghost says, and where.
pub struct Remark {
    pub say: String,
    /// A byte offset; without `inline`, the remark goes on a new line below
    /// the line holding it. Default: the victim's line.
    pub at: Option<usize>,
    /// Type it right at `at` (never on the victim's own line).
    pub inline: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Newline {
    Before,
    After,
}

struct Performance {
    anchor: AnchorId,
    message: Vec<char>,
    typed: usize,
    newline: Option<Newline>,
    say: String,
}

const SCHEDULE: u64 = 1;
const PAUSE: u64 = 2;
const TYPE: u64 = 3;
const ERASE: u64 = 4;
const DONE: u64 = 5;
const SPEAK: u64 = 6;

pub struct GhostOptions {
    /// Average time between appearances.
    pub every: Duration,
    /// What the ghost types, picked at random (without `speak`).
    pub messages: Vec<String>,
    /// An agent deciding what to say and where.
    pub speak: Option<Arc<GhostAgent>>,
    /// Haunt when a victim pauses typing this long, at most once per
    /// `every` on average. None: on a timer, wherever the victim is.
    pub settle: Option<Duration>,
    /// Leave the remark in the note.
    pub linger: bool,
}

/// Our cursor appears next to a victim, types a remark on a new line (or
/// inline, if the agent says so), thinks better of it and deletes it again.
pub struct GhostTypist {
    options: GhostOptions,
    busy: bool,
    history: Vec<String>,
    /// Pause mode: no haunting before this.
    next_allowed: Option<Instant>,
    pause: Option<TimerId>,
    last_user: Option<PrankUser>,
    show: Option<Performance>,
}

const ACTIVE_WITHIN: Duration = Duration::from_secs(120);
const KEYSTROKE_MS: (f64, f64) = (90.0, 220.0);
const LINGER_MS: (f64, f64) = (1500.0, 3500.0);

impl GhostTypist {
    pub fn new(options: GhostOptions) -> GhostTypist {
        GhostTypist {
            options,
            busy: false,
            history: Vec::new(),
            next_allowed: None,
            pause: None,
            last_user: None,
            show: None,
        }
    }

    fn cooldown(&self, api: &mut Api) -> Duration {
        self.options.every.mul_f64(0.5 + api.random())
    }

    /// Starts haunting, unless busy or nobody is around.
    fn haunt(&mut self, api: &mut Api) -> bool {
        let Some(victim_at) = api.victim_position() else { return false };
        let active = api.last_victim_activity().is_some_and(|t| t.elapsed() <= ACTIVE_WITHIN);
        if self.busy || !active {
            return false;
        }
        self.busy = true;
        match self.options.speak.clone() {
            Some(agent) => {
                let doc = api.document().to_owned();
                let user = self.last_user.as_ref().and_then(|u| u.name.clone());
                let (history, cancel) = (self.history.clone(), api.cancellation());
                api.spawn(SPEAK, async move { agent.speak(&doc, victim_at, user, &history, cancel).await });
            }
            None => {
                let messages = &self.options.messages;
                let i = ((api.random() * messages.len() as f64) as usize).min(messages.len().saturating_sub(1));
                let say = messages.get(i).cloned().unwrap_or_else(|| "...".into());
                self.speak(Remark { say, at: None, inline: false }, api);
            }
        }
        true
    }

    fn speak(&mut self, remark: Remark, api: &mut Api) {
        self.history.push(remark.say.clone());
        if self.history.len() > 10 {
            self.history.remove(0);
        }
        self.perform(remark, api);
    }

    fn perform(&mut self, remark: Remark, api: &mut Api) {
        let doc = api.document().to_owned();
        let victim = api.victim_position().map(|v| v.min(doc.len()));
        let at = remark.at.or(victim).unwrap_or(doc.len()).min(doc.len());
        let line = line_at(&doc, at);
        let on_victim_line = victim.is_some_and(|v| line_at(&doc, v).0 == line.0);
        let mut text = remark.say.split_whitespace().collect::<Vec<_>>().join(" ");
        let (mut pos, newline) = if remark.inline && !on_victim_line {
            if at > 0 && !doc[..at].ends_with(char::is_whitespace) {
                text.insert(0, ' ');
            }
            (at, None)
        } else if line.1 < doc.len() {
            // On a new line below, so the victim's cursor doesn't move.
            (line.1 + 1, Some(Newline::After))
        } else if on_victim_line {
            // Theirs is the last line: above it.
            (line.0, Some(Newline::After))
        } else {
            (line.1, Some(Newline::Before))
        };
        if newline.is_some() && !api.edit(&[Edit::Insert { index: pos, text: "\n".into() }]) {
            self.busy = false;
            return;
        }
        if newline == Some(Newline::Before) {
            pos += 1;
        }
        let anchor = api.anchor(pos, pos);
        self.show = Some(Performance { anchor, message: text.chars().collect(), typed: 0, newline, say: remark.say });
        api.report(None, "appears");
        api.set_cursor(Some(pos));
        let first = ms(KEYSTROKE_MS, api) * 3;
        api.later(first, TYPE);
    }

    fn done(&mut self, api: &mut Api) {
        api.set_cursor(None);
        if let Some(show) = self.show.take() {
            api.release(show.anchor);
        }
        self.busy = false;
    }

    fn type_next(&mut self, api: &mut Api) {
        let Some(show) = &mut self.show else { return };
        let Some((start, end)) = api.range(show.anchor) else { return self.done(api) };
        if show.typed == show.message.len() {
            let wait = ms(LINGER_MS, api);
            if self.options.linger {
                let message = format!("typed \"{}\"", show.say);
                api.report(None, message);
                api.later(wait, DONE);
            } else {
                api.later(wait, ERASE);
            }
            return;
        }
        let ch = show.message[show.typed];
        show.typed += 1;
        if !api.edit(&[Edit::Insert { index: end, text: ch.to_string() }]) {
            return self.done(api);
        }
        let end = end + ch.len_utf8();
        api.set_range(show.anchor, start, end);
        api.set_cursor(Some(end));
        let wait = ms(KEYSTROKE_MS, api);
        api.later(wait, TYPE);
    }

    fn erase(&mut self, api: &mut Api) {
        let Some(show) = &self.show else { return };
        let Some((start, end)) = api.range(show.anchor) else { return self.done(api) };
        let doc = api.document().to_owned();
        if let Some(last) = doc.get(start..end).and_then(|t| t.chars().next_back()) {
            let at = end - last.len_utf8();
            if !api.edit(&[Edit::Delete { index: at, len: last.len_utf8() }]) {
                return self.done(api);
            }
            api.set_cursor(Some(at));
            let wait = ms(KEYSTROKE_MS, api) / 2;
            api.later(wait, ERASE);
            return;
        }
        // Finally the line break we added.
        let nl = match show.newline {
            Some(Newline::After) => Some(start),
            Some(Newline::Before) => start.checked_sub(1),
            None => None,
        };
        if let Some(nl) = nl.filter(|nl| doc.get(*nl..nl + 1) == Some("\n")) {
            api.edit(&[Edit::Delete { index: nl, len: 1 }]);
        }
        let message = format!("typed and erased \"{}\"", show.say);
        api.report(None, message);
        self.done(api);
    }
}

impl Prank for GhostTypist {
    fn name(&self) -> &'static str {
        "ghost"
    }

    fn start(&mut self, api: &mut Api) {
        if self.options.settle.is_none() {
            let wait = self.cooldown(api);
            api.later(wait, SCHEDULE);
        }
    }

    fn react(&mut self, _pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        self.last_user = ctx.user.cloned();
        if let Some(settle) = self.options.settle {
            if let Some(t) = self.pause.take() {
                api.cancel(t);
            }
            self.pause = Some(api.later(settle, PAUSE));
        }
        Vec::new()
    }

    fn timer(&mut self, token: u64, api: &mut Api) {
        match token {
            SCHEDULE => {
                let wait = self.cooldown(api);
                api.later(wait, SCHEDULE);
                self.haunt(api);
            }
            PAUSE => {
                self.pause = None;
                if let Some(wait) = self.next_allowed.and_then(|t| t.checked_duration_since(Instant::now())) {
                    self.pause = Some(api.later(wait, PAUSE));
                    return;
                }
                if self.haunt(api) {
                    self.next_allowed = Some(Instant::now() + self.cooldown(api));
                }
            }
            TYPE => self.type_next(api),
            ERASE => self.erase(api),
            DONE => self.done(api),
            _ => {}
        }
    }

    fn done(&mut self, token: u64, result: Box<dyn Any + Send>, api: &mut Api) {
        if token != SPEAK {
            return;
        }
        let Ok(result) = result.downcast::<Result<Option<GhostReply>, String>>() else { return };
        match *result {
            Ok(Some(reply)) => {
                // People kept typing while the agent thought: find the quote now.
                let doc = api.document();
                let near = api.victim_position().unwrap_or(doc.len()).min(doc.len());
                let at = reply.quote.as_deref().and_then(|q| find_quote(doc, q, near));
                let inline = at.is_some() && reply.inline;
                self.speak(Remark { say: reply.say, at, inline }, api);
            }
            Ok(None) => self.busy = false,
            Err(e) => {
                self.busy = false;
                if !api.cancellation().is_cancelled() {
                    api.report(None, format!("stays quiet: {e}"));
                }
            }
        }
    }
}

// ---- bombs ------------------------------------------------------------------

pub const BOMB: &str = "💣";
pub const BLAST: char = '💥';
/// Rubble from the crater's centre outwards.
pub const RUBBLE: [char; 3] = ['▓', '▒', '░'];

/// The crater left by a bomb at [start, end) (bytes): 💥 in an ellipse of
/// rubble, `radius` characters wide each way and a third as many lines
/// high. Line breaks survive; short lines are padded with spaces so it
/// keeps its shape. Returns the byte range to replace and its new text.
pub fn crater(doc: &str, start: usize, end: usize, radius: usize) -> (usize, usize, String) {
    let rx = radius.max(1) as f64;
    let ry = ((rx / 3.0).round()).max(1.0) as usize;
    let lines: Vec<&str> = doc.split('\n').collect();
    let mut offsets = Vec::with_capacity(lines.len());
    let mut offset = 0;
    for line in &lines {
        offsets.push(offset);
        offset += line.len() + 1;
    }
    let mut row = lines.len() - 1;
    while row > 0 && offsets[row] > start {
        row -= 1;
    }
    let cx = doc[offsets[row]..start].chars().count();
    let first = row.saturating_sub(ry);
    let last = (row + ry).min(lines.len() - 1);
    let mut out = Vec::new();
    for (r, line) in lines.iter().enumerate().take(last + 1).skip(first) {
        let text = if r == row {
            format!("{}{BLAST}{}", &doc[offsets[r]..start], &doc[end..offsets[r] + line.len()])
        } else {
            (*line).to_owned()
        };
        let mut chars: Vec<char> = text.chars().collect();
        let dy = (r as f64 - row as f64) / (ry as f64 + 0.5);
        let half = rx * (1.0 - dy * dy).max(0.0).sqrt();
        let left = (cx as f64 - half).ceil().max(0.0) as usize;
        let right = (cx as f64 + half).floor() as usize;
        for col in left..=right {
            if r == row && col == cx {
                continue; // the 💥 itself
            }
            let dx = (col as f64 - cx as f64) / (rx + 0.5);
            let d = (dx * dx + dy * dy).sqrt();
            let rubble = RUBBLE[if d < 0.4 {
                0
            } else if d < 0.7 {
                1
            } else {
                2
            }];
            while chars.len() < col {
                chars.push(' ');
            }
            if col < chars.len() {
                chars[col] = rubble;
            } else {
                chars.push(rubble);
            }
        }
        // 💥 is two columns wide on screen: drop the rubble right after it,
        // so the crater's right half lines up with the lines around it.
        if r == row && chars.get(cx + 1).is_some_and(|c| RUBBLE.contains(c)) {
            chars.remove(cx + 1);
        }
        out.push(chars.into_iter().collect::<String>());
    }
    (offsets[first], offsets[last] + lines[last].len(), out.join("\n"))
}

fn bomb_text(seconds: u32) -> String {
    format!("{BOMB}{seconds:02}")
}

struct Bomb {
    anchor: AnchorId,
    left: u32,
    user: Option<PrankUser>,
}

pub struct BombOptions {
    pub probability: f64,
    /// Seconds to defuse (1 to 99).
    pub fuse: u32,
    /// Crater radius in characters.
    pub radius: usize,
}

/// Bombs with a countdown appear near where a victim is typing. Delete one
/// (or any part of it) to defuse it; otherwise it explodes into a crater.
pub struct Bombs {
    options: BombOptions,
    live: HashMap<u64, Bomb>,
    plant: HashMap<u64, Option<PrankUser>>,
    next: u64,
}

const SPREAD_LINES: usize = 2;
const MAX_BOMBS: usize = 3;

impl Bombs {
    pub fn new(mut options: BombOptions) -> Bombs {
        options.fuse = options.fuse.clamp(1, 99);
        Bombs { options, live: HashMap::new(), plant: HashMap::new(), next: 0 }
    }

    /// A spot between words on a line near `at`, off the victim's line if possible.
    fn pick_spot(doc: &str, at: usize, api: &mut Api) -> usize {
        let mut lines = Vec::new();
        let mut start = 0;
        for text in doc.split('\n') {
            lines.push((start, start + text.len()));
            start += text.len() + 1;
        }
        let mine = lines.iter().position(|(s, e)| at >= *s && at <= *e).unwrap_or(0);
        let near: Vec<usize> =
            (0..lines.len()).filter(|i| i.abs_diff(mine) <= SPREAD_LINES && (*i != mine || lines.len() == 1)).collect();
        let pick = |n: usize, api: &mut Api| ((api.random() * n as f64) as usize).min(n.saturating_sub(1));
        let line = if near.is_empty() { lines[mine] } else { lines[near[pick(near.len(), api)]] };
        let mut gaps = vec![line.1];
        gaps.extend(doc[line.0..line.1].match_indices(' ').map(|(i, _)| line.0 + i));
        gaps[pick(gaps.len(), api)]
    }

    fn do_plant(&mut self, user: Option<PrankUser>, api: &mut Api) {
        let Some(at) = api.victim_position() else { return };
        let doc = api.document().to_owned();
        let pos = Self::pick_spot(&doc, at.min(doc.len()), api);
        let bomb = bomb_text(self.options.fuse);
        let space = doc[..pos].chars().next_back().is_some_and(|c| c != ' ' && c != '\n');
        let text = format!("{}{bomb}", if space { " " } else { "" });
        if !api.edit(&[Edit::Insert { index: pos, text: text.clone() }]) {
            return;
        }
        // The anchor covers just the bomb, not the space before it.
        let end = pos + text.len();
        let anchor = api.anchor(end - bomb.len(), end);
        api.report(user.as_ref(), format!("planted, {}s fuse", self.options.fuse));
        self.next += 1;
        self.live.insert(self.next, Bomb { anchor, left: self.options.fuse, user });
        api.later(Duration::from_secs(1), self.next);
    }

    fn tick(&mut self, id: u64, api: &mut Api) {
        let Some(bomb) = self.live.get_mut(&id) else { return };
        let doc = api.document().to_owned();
        let range = api.range(bomb.anchor);
        let intact = range.is_some_and(|(s, e)| doc.get(s..e) == Some(bomb_text(bomb.left).as_str()));
        let Some((start, end)) = range.filter(|_| intact) else {
            let bomb = self.live.remove(&id).unwrap();
            api.release(bomb.anchor);
            api.report(bomb.user.as_ref(), "defused");
            return;
        };
        if bomb.left > 1 {
            bomb.left -= 1;
            let text = bomb_text(bomb.left);
            let edits =
                [Edit::Insert { index: start, text: text.clone() }, Edit::Delete { index: start, len: end - start }];
            if api.edit(&edits) {
                api.set_range(bomb.anchor, start, start + text.len());
                api.later(Duration::from_secs(1), id);
            } else {
                let bomb = self.live.remove(&id).unwrap();
                api.release(bomb.anchor);
            }
            return;
        }
        let bomb = self.live.remove(&id).unwrap();
        api.release(bomb.anchor);
        let (from, to, text) = crater(&doc, start, end, self.options.radius);
        api.edit(&[Edit::Insert { index: from, text }, Edit::Delete { index: from, len: to - from }]);
        api.report(bomb.user.as_ref(), "exploded");
    }
}

impl Prank for Bombs {
    fn name(&self) -> &'static str {
        "bombs"
    }

    fn react(&mut self, _pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        if self.live.len() + self.plant.len() < MAX_BOMBS && api.random() < self.options.probability {
            // After this edit has gone through, so the bomb lands where they are now.
            self.next += 1;
            self.plant.insert(self.next, ctx.user.cloned());
            api.later(Duration::ZERO, self.next);
        }
        Vec::new()
    }

    fn timer(&mut self, token: u64, api: &mut Api) {
        if let Some(user) = self.plant.remove(&token) {
            self.do_plant(user, api);
        } else {
            self.tick(token, api);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn craters() {
        let doc = "aaaaaaaaaa\nbbbb💣05bbbb\ncccccccccc\n";
        let start = doc.find('💣').unwrap();
        let (from, to, text) = crater(doc, start, start + bomb_text(5).len(), 3);
        assert_eq!((from, to), (0, doc.len() - 1));
        assert_eq!(text, "aa░░▒░░aaa\nb░▒▓💥▒░b\ncc░░▒░░ccc");
        // Line breaks survive; the line after is untouched.
        assert_eq!(text.matches('\n').count(), 2);
    }

    #[test]
    fn lines() {
        assert_eq!(line_at("ab\ncd\nef", 4), (3, 5));
        assert_eq!(line_at("ab", 2), (0, 2));
    }
}
