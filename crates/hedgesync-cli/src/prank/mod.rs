//! Pranks: mischief for live notes.
//!
//! Pranks react to remote edits (answering with edits of their own) and/or
//! act later, from timers and agent answers. They only ever see remote
//! edits (optionally only from chosen users), so the engine's own output
//! never feeds back into it.
//!
//! One task owns the session. Positions a prank sees are byte offsets in the
//! current text; anchors and tracked operations are kept in UTF-16 units
//! (as operations count them) and follow every edit to the note.

pub mod rules;
pub mod timed;
pub mod typing;

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use hedgesync_core::operation::Op;
use hedgesync_core::presence::Cursor;
use hedgesync_core::text::{byte_index, utf16_len};
use hedgesync_core::tokio_client::AsyncSession;
use hedgesync_core::{Event, TextOperation};
use regex::{Regex, RegexBuilder};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Who made an edit.
#[derive(Clone, Debug, Default)]
pub struct PrankUser {
    /// The connection.
    pub id: Option<String>,
    /// The account.
    pub user_id: Option<String>,
    pub name: Option<String>,
}

impl PrankUser {
    /// A key for per-person state.
    pub fn key(user: Option<&PrankUser>) -> String {
        user.and_then(|u| u.id.clone().or(u.user_id.clone()).or(u.name.clone())).unwrap_or_default()
    }
}

/// One piece of a remote edit, by byte offset in the text after it.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Insert {
        index: usize,
        text: String,
    },
    /// `text`: what was deleted, when known.
    Delete {
        index: usize,
        len: usize,
        text: Option<String>,
    },
}

impl Piece {
    pub fn index(&self) -> usize {
        match self {
            Piece::Insert { index, .. } | Piece::Delete { index, .. } => *index,
        }
    }
}

/// An edit a prank wants, by byte offset in the text it was shown.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Insert { index: usize, text: String },
    Delete { index: usize, len: usize },
}

impl Edit {
    fn index(&self) -> usize {
        match self {
            Edit::Insert { index, .. } | Edit::Delete { index, .. } => *index,
        }
    }
}

/// A predicate over users: account ids (exact) or display-name regexes
/// (case-insensitive: "bob" also matches "Bobby"; "^bob$" only Bob).
#[derive(Clone)]
pub struct UserMatcher {
    specs: Vec<(String, Option<Regex>)>,
}

impl UserMatcher {
    pub fn new(specs: &[String]) -> UserMatcher {
        UserMatcher {
            specs: specs
                .iter()
                .map(|s| (s.clone(), RegexBuilder::new(s).case_insensitive(true).build().ok()))
                .collect(),
        }
    }

    /// Specs that are not regexes (so they only match account ids).
    pub fn invalid(specs: &[String]) -> Vec<&String> {
        specs.iter().filter(|s| Regex::new(s).is_err()).collect()
    }

    pub fn matches(&self, user: Option<&PrankUser>) -> bool {
        let Some(u) = user else { return false };
        self.specs.iter().any(|(spec, re)| {
            u.user_id.as_deref() == Some(spec.as_str())
                || re.as_ref().zip(u.name.as_deref()).is_some_and(|(re, n)| re.is_match(n))
        })
    }
}

/// What one remote edit looks like to a prank.
pub struct Ctx<'a> {
    /// The text after the edit (and earlier pranks' answers to it).
    pub document: &'a str,
    pub user: Option<&'a PrankUser>,
    /// The remote edit, based on the text before it.
    pub operation: &'a TextOperation,
    /// The text before the edit, when known.
    pub previous: Option<&'a str>,
}

pub trait Prank: Send {
    fn name(&self) -> &'static str;
    /// When this prank answers an edit, later pranks leave that edit alone.
    /// Such pranks run first.
    fn exclusive(&self) -> bool {
        false
    }
    /// Whose edits this prank reacts to, replacing the engine's choice
    /// (`except` still applies). None: the engine's.
    fn targets(&self, _user: Option<&PrankUser>) -> Option<bool> {
        None
    }
    fn start(&mut self, _api: &mut Api) {}
    /// Answers one remote edit; the edits must not overlap.
    fn react(&mut self, _pieces: &[Piece], _ctx: &Ctx, _api: &mut Api) -> Vec<Edit> {
        Vec::new()
    }
    /// A timer set with [`Api::later`] fired.
    fn timer(&mut self, _token: u64, _api: &mut Api) {}
    /// A task started with [`Api::spawn`] finished.
    fn done(&mut self, _token: u64, _result: Box<dyn Any + Send>, _api: &mut Api) {}
}

/// Something a prank did, for the log.
pub struct Report {
    pub prank: String,
    pub user: Option<PrankUser>,
    pub message: String,
}

#[derive(Clone, Copy)]
struct Anchor {
    start: usize,
    end: usize,
}

impl Anchor {
    /// Inserts at its edges stay outside.
    fn transform(&mut self, op: &TextOperation) {
        let empty = self.start == self.end;
        self.start = op.transform_position(self.start, true);
        self.end = if empty { self.start } else { self.start.max(op.transform_position(self.end, false)) };
    }
}

pub type AnchorId = u64;
pub type TrackId = u64;
pub type TimerId = u64;

struct Victim {
    anchor: AnchorId,
    client_id: Option<String>,
    at: Instant,
}

struct Shared {
    anchors: HashMap<AnchorId, Anchor>,
    tracked: HashMap<TrackId, TextOperation>,
    /// (when, id, prank, token)
    timers: Vec<(Instant, TimerId, usize, u64)>,
    next_id: u64,
    victim: Option<Victim>,
    reports: Vec<Report>,
    rng: u64,
    tx: mpsc::UnboundedSender<(usize, u64, Box<dyn Any + Send>)>,
    cancel: CancellationToken,
    /// The text as of the last change, to recover deleted text.
    shadow: String,
}

/// What pranks can do. Offsets are bytes in the current text.
pub struct Api<'a> {
    live: &'a mut AsyncSession,
    shared: &'a mut Shared,
    prank: usize,
    name: &'static str,
}

fn u2b(doc: &str, u: usize) -> usize {
    byte_index(doc, u).unwrap_or(doc.len())
}

fn b2u(doc: &str, b: usize) -> usize {
    let mut b = b.min(doc.len());
    while !doc.is_char_boundary(b) {
        b -= 1;
    }
    utf16_len(&doc[..b])
}

/// One operation from non-overlapping edits (bytes) against `doc`.
pub fn edits_to_operation(edits: &[Edit], doc: &str) -> TextOperation {
    let mut sorted: Vec<&Edit> = edits.iter().collect();
    sorted.sort_by_key(|e| (e.index(), matches!(e, Edit::Delete { .. })));
    let mut op = TextOperation::new();
    let mut at = 0; // bytes
    for e in sorted {
        let index = e.index().max(at).min(doc.len());
        op.retain(utf16_len(&doc[at..index]));
        at = index;
        match e {
            Edit::Insert { text, .. } => {
                op.insert(text);
            }
            Edit::Delete { len, .. } => {
                let end = (at + len).min(doc.len());
                op.delete(utf16_len(&doc[at..end]));
                at = end;
            }
        }
    }
    op.retain(utf16_len(&doc[at..]));
    op
}

/// The inserts and deletes of `op`, by byte offset in `after` (the text
/// after it); deleted text from `previous`, when known.
pub fn edit_pieces(op: &TextOperation, after: &str, previous: Option<&str>) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let (mut index, mut old) = (0usize, 0usize); // UTF-16, new and old text
    for o in op.ops() {
        match o {
            Op::Insert(s) => {
                pieces.push(Piece::Insert { index: u2b(after, index), text: s.clone() });
                index += utf16_len(s);
            }
            Op::Retain(n) => {
                index += n;
                old += n;
            }
            Op::Delete(n) => {
                let text = previous.map(|p| p[u2b(p, old)..u2b(p, old + n)].to_owned());
                let len = text.as_ref().map_or(*n, String::len);
                pieces.push(Piece::Delete { index: u2b(after, index), len, text });
                old += n;
            }
        }
    }
    pieces
}

/// Moves pieces past edits made before them (bytes).
fn shift_pieces(pieces: &mut [Piece], edits: &[Edit]) {
    for p in pieces.iter_mut() {
        let at = p.index();
        let mut shift: isize = 0;
        for e in edits {
            match e {
                Edit::Insert { index, text } if *index <= at => shift += text.len() as isize,
                Edit::Delete { index, len } if *index < at => shift -= (*len).min(at - index) as isize,
                _ => {}
            }
        }
        let new = (at as isize + shift).max(0) as usize;
        match p {
            Piece::Insert { index, .. } | Piece::Delete { index, .. } => *index = new,
        }
    }
}

impl Api<'_> {
    pub fn document(&self) -> &str {
        self.live.text()
    }

    /// A random number in [0, 1).
    pub fn random(&mut self) -> f64 {
        next_random(&mut self.shared.rng)
    }

    pub fn between(&mut self, (min, max): (f64, f64)) -> f64 {
        min + self.random() * (max - min)
    }

    /// Applies an operation based on the current text; false if the note
    /// cannot be edited right now.
    pub fn apply(&mut self, op: TextOperation) -> bool {
        if op.is_noop() {
            return true;
        }
        if self.live.submit(op.clone()).is_err() {
            return false;
        }
        self.shared.after_edit(&op);
        self.shared.shadow = self.live.text().to_owned();
        true
    }

    pub fn edit(&mut self, edits: &[Edit]) -> bool {
        let op = edits_to_operation(edits, self.live.text());
        self.apply(op)
    }

    pub fn anchor(&mut self, start: usize, end: usize) -> AnchorId {
        let doc = self.live.text();
        let a = Anchor { start: b2u(doc, start), end: b2u(doc, end) };
        self.shared.next_id += 1;
        self.shared.anchors.insert(self.shared.next_id, a);
        self.shared.next_id
    }

    /// Where an anchor is now (bytes); None once released.
    pub fn range(&self, id: AnchorId) -> Option<(usize, usize)> {
        let a = self.shared.anchors.get(&id)?;
        let doc = self.live.text();
        Some((u2b(doc, a.start), u2b(doc, a.end)))
    }

    pub fn set_range(&mut self, id: AnchorId, start: usize, end: usize) {
        let doc = self.live.text();
        let (s, e) = (b2u(doc, start), b2u(doc, end));
        if let Some(a) = self.shared.anchors.get_mut(&id) {
            a.start = s;
            a.end = e;
        }
    }

    pub fn release(&mut self, id: AnchorId) {
        self.shared.anchors.remove(&id);
    }

    /// Keeps `op` (based on the current text) valid through later edits.
    pub fn track(&mut self, op: TextOperation) -> TrackId {
        self.shared.next_id += 1;
        self.shared.tracked.insert(self.shared.next_id, op);
        self.shared.next_id
    }

    /// Takes a tracked operation back, valid against the current text.
    pub fn untrack(&mut self, id: TrackId) -> Option<TextOperation> {
        self.shared.tracked.remove(&id)
    }

    /// Shows our cursor at a byte offset (None hides it).
    pub fn set_cursor(&mut self, at: Option<usize>) {
        let cursor = at.map(|b| Cursor::from_offset(self.live.text(), b));
        let _ = self.live.set_cursor(cursor);
    }

    /// Where the latest victim is: their cursor if known, else their last edit.
    pub fn victim_position(&self) -> Option<usize> {
        let v = self.shared.victim.as_ref()?;
        let doc = self.live.text();
        let cursor = v.client_id.as_ref().and_then(|id| self.live.users().find(|u| &u.id == id)).and_then(|u| u.cursor);
        match cursor {
            Some(c) => Some(c.to_offset(doc)),
            None => self.shared.anchors.get(&v.anchor).map(|a| u2b(doc, a.start)),
        }
    }

    /// When a victim last edited.
    pub fn last_victim_activity(&self) -> Option<Instant> {
        self.shared.victim.as_ref().map(|v| v.at)
    }

    /// Calls this prank's `timer` with `token` after `delay`.
    pub fn later(&mut self, delay: Duration, token: u64) -> TimerId {
        self.shared.next_id += 1;
        let id = self.shared.next_id;
        self.shared.timers.push((Instant::now() + delay, id, self.prank, token));
        id
    }

    pub fn cancel(&mut self, id: TimerId) {
        self.shared.timers.retain(|t| t.1 != id);
    }

    /// Runs `work`; its result goes to this prank's `done` with `token`.
    pub fn spawn<F, T>(&mut self, token: u64, work: F)
    where
        F: Future<Output = T> + Send + 'static,
        T: Any + Send,
    {
        let (tx, prank) = (self.shared.tx.clone(), self.prank);
        tokio::spawn(async move {
            let result = work.await;
            let _ = tx.send((prank, token, Box::new(result)));
        });
    }

    /// Cancelled when the engine stops (for agent calls).
    pub fn cancellation(&self) -> CancellationToken {
        self.shared.cancel.clone()
    }

    pub fn report(&mut self, user: Option<&PrankUser>, message: impl Into<String>) {
        self.shared.reports.push(Report { prank: self.name.to_owned(), user: user.cloned(), message: message.into() });
    }
}

fn next_random(state: &mut u64) -> f64 {
    // xorshift64*
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
}

impl Shared {
    fn after_edit(&mut self, op: &TextOperation) {
        for a in self.anchors.values_mut() {
            a.transform(op);
        }
        for t in self.tracked.values_mut() {
            if let Ok((a, _)) = TextOperation::transform(t, op) {
                *t = a;
            }
        }
    }
}

pub struct Options {
    /// Only these users are pranked.
    pub only: Option<UserMatcher>,
    /// These users are never pranked, by any prank.
    pub except: Option<UserMatcher>,
    /// Only these account ids are pranked.
    pub allow_ids: Vec<String>,
    /// Only users whose display name matches are pranked.
    pub user_filter: Option<Regex>,
    /// A fixed seed, for tests; else random.
    pub seed: Option<u64>,
}

pub struct Engine {
    pranks: Vec<Box<dyn Prank>>,
    options: Options,
    shared: Shared,
    rx: mpsc::UnboundedReceiver<(usize, u64, Box<dyn Any + Send>)>,
}

impl Engine {
    pub fn new(options: Options, mut pranks: Vec<Box<dyn Prank>>) -> Engine {
        // Exclusive pranks run first.
        pranks.sort_by_key(|p| !p.exclusive());
        let seed = options.seed.unwrap_or_else(|| {
            let mut b = [0u8; 8];
            let _ = getrandom::fill(&mut b);
            u64::from_le_bytes(b)
        });
        let (tx, rx) = mpsc::unbounded_channel();
        Engine {
            pranks,
            options,
            shared: Shared {
                anchors: HashMap::new(),
                tracked: HashMap::new(),
                timers: Vec::new(),
                next_id: 0,
                victim: None,
                reports: Vec::new(),
                rng: seed | 1,
                tx,
                cancel: CancellationToken::new(),
                shadow: String::new(),
            },
            rx,
        }
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.pranks.iter().map(|p| p.name()).collect()
    }

    pub fn is_excluded(&self, user: Option<&PrankUser>) -> bool {
        self.options.except.as_ref().is_some_and(|m| m.matches(user))
    }

    /// Whether this user is pranked (by pranks without their own targets).
    pub fn is_target(&self, user: Option<&PrankUser>) -> bool {
        if self.is_excluded(user) {
            return false;
        }
        if self.options.only.as_ref().is_some_and(|m| !m.matches(user)) {
            return false;
        }
        if !self.options.allow_ids.is_empty()
            && !user.and_then(|u| u.user_id.as_ref()).is_some_and(|id| self.options.allow_ids.contains(id))
        {
            return false;
        }
        if let Some(f) = &self.options.user_filter {
            if !f.is_match(user.and_then(|u| u.name.as_deref()).unwrap_or("")) {
                return false;
            }
        }
        true
    }

    fn with_api<R>(&mut self, live: &mut AsyncSession, i: usize, f: impl FnOnce(&mut dyn Prank, &mut Api) -> R) -> R {
        let name = self.pranks[i].name();
        let mut api = Api { live, shared: &mut self.shared, prank: i, name };
        f(self.pranks[i].as_mut(), &mut api)
    }

    fn on_remote(&mut self, live: &mut AsyncSession, client_id: Option<String>, operation: &TextOperation) {
        let previous = (utf16_len(&self.shared.shadow) == operation.base_len()).then(|| self.shared.shadow.clone());
        self.shared.shadow = live.text().to_owned();
        self.shared.after_edit(operation);
        let user = client_id.as_ref().map(|id| {
            let u = live.users().find(|u| &u.id == id);
            PrankUser {
                id: Some(id.clone()),
                user_id: u.and_then(|u| u.user_id.clone()),
                name: u.and_then(|u| u.name.clone()),
            }
        });
        let mut pieces = edit_pieces(operation, live.text(), previous.as_deref());
        let Some(last) = pieces.last() else { return };
        if self.is_target(user.as_ref()) {
            let at = match last {
                Piece::Insert { index, text } => index + text.len(),
                Piece::Delete { index, .. } => *index,
            };
            if let Some(v) = self.shared.victim.take() {
                self.shared.anchors.remove(&v.anchor);
            }
            let doc = live.text();
            self.shared.next_id += 1;
            let id = self.shared.next_id;
            let u = b2u(doc, at);
            self.shared.anchors.insert(id, Anchor { start: u, end: u });
            self.shared.victim = Some(Victim { anchor: id, client_id: client_id.clone(), at: Instant::now() });
        }
        let mut document = live.text().to_owned();
        let mut op = TextOperation::identity(utf16_len(&document));
        let mut fired: Vec<(&'static str, Vec<Edit>)> = Vec::new();
        for i in 0..self.pranks.len() {
            let targeted = match self.pranks[i].targets(user.as_ref()) {
                Some(t) => t && !self.is_excluded(user.as_ref()),
                None => self.is_target(user.as_ref()),
            };
            if !targeted {
                continue;
            }
            // Each prank sees the text as left by the one before.
            let edits = {
                let ctx = Ctx { document: &document, user: user.as_ref(), operation, previous: previous.as_deref() };
                let name = self.pranks[i].name();
                let mut api = Api { live, shared: &mut self.shared, prank: i, name };
                self.pranks[i].react(&pieces, &ctx, &mut api)
            };
            if edits.is_empty() {
                continue;
            }
            let step = edits_to_operation(&edits, &document);
            let (Ok(next), Ok(composed)) = (step.apply(&document), op.compose(&step)) else { continue };
            document = next;
            op = composed;
            shift_pieces(&mut pieces, &edits);
            fired.push((self.pranks[i].name(), edits));
            if self.pranks[i].exclusive() {
                break;
            }
        }
        if fired.is_empty() {
            return;
        }
        if !op.is_noop() {
            if live.submit(op.clone()).is_err() {
                return; // disconnected or read-only: the prank just doesn't happen
            }
            self.shared.after_edit(&op);
            self.shared.shadow = live.text().to_owned();
        }
        for (name, edits) in fired {
            let shown: Vec<String> = edits
                .iter()
                .map(|e| match e {
                    Edit::Insert { text, .. } => format!("+{}", serde_json::to_string(text).unwrap_or_default()),
                    Edit::Delete { len, .. } => format!("-{len}"),
                })
                .collect();
            self.shared.reports.push(Report { prank: name.to_owned(), user: user.clone(), message: shown.join(" ") });
        }
    }

    /// Runs the pranks until `stop` fires or the note goes away (true:
    /// deleted). `report` hears what they did.
    pub async fn run(
        &mut self,
        live: &mut AsyncSession,
        stop: CancellationToken,
        report: &mut dyn FnMut(Report),
    ) -> hedgesync_core::Result<bool> {
        self.shared.shadow = live.text().to_owned();
        for i in 0..self.pranks.len() {
            self.with_api(live, i, |p, api| p.start(api));
        }
        let deleted = loop {
            for r in self.shared.reports.drain(..) {
                report(r);
            }
            let next = self.shared.timers.iter().min_by_key(|t| (t.0, t.1)).map(|t| t.0);
            tokio::select! {
                event = live.next_event() => match event? {
                    Event::Remote { client_id, operation } => self.on_remote(live, client_id, &operation),
                    Event::Resynced(_) | Event::Ready { .. } => self.shared.shadow = live.text().to_owned(),
                    Event::Deleted => break true,
                    Event::Stopped(e) => return Err(e),
                    _ => {}
                },
                Some((i, token, result)) = self.rx.recv() => {
                    self.with_api(live, i, |p, api| p.done(token, result, api));
                }
                _ = async { tokio::time::sleep_until(next.unwrap()).await }, if next.is_some() => {
                    let now = Instant::now();
                    let mut due: Vec<_> = self.shared.timers.iter().filter(|t| t.0 <= now).copied().collect();
                    due.sort_by_key(|t| (t.0, t.1));
                    self.shared.timers.retain(|t| t.0 > now);
                    for (_, _, i, token) in due {
                        self.with_api(live, i, |p, api| p.timer(token, api));
                    }
                }
                _ = stop.cancelled() => break false,
            }
        };
        self.shared.cancel.cancel();
        for r in self.shared.reports.drain(..) {
            report(r);
        }
        let _ = live.set_cursor(None);
        let _ = live.flush(Duration::from_secs(10)).await;
        Ok(deleted)
    }
}

/// deny: whatever the chosen users type is undone at once.
pub struct Deny {
    pub targets: UserMatcher,
}

impl Prank for Deny {
    fn name(&self) -> &'static str {
        "deny"
    }

    fn exclusive(&self) -> bool {
        true
    }

    fn targets(&self, user: Option<&PrankUser>) -> Option<bool> {
        Some(self.targets.matches(user))
    }

    fn react(&mut self, pieces: &[Piece], _ctx: &Ctx, _api: &mut Api) -> Vec<Edit> {
        pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Insert { index, text } => Some(Edit::Delete { index: *index, len: text.len() }),
                Piece::Delete { index, text: Some(text), .. } => {
                    Some(Edit::Insert { index: *index, text: text.clone() })
                }
                Piece::Delete { .. } => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_and_operations() {
        let before = "héllo world";
        let mut op = TextOperation::new();
        op.retain(1).delete(1).insert("é!").retain(9);
        let after = op.apply(before).unwrap();
        assert_eq!(after, "hé!llo world");
        let pieces = edit_pieces(&op, &after, Some(before));
        assert_eq!(
            pieces,
            [Piece::Insert { index: 1, text: "é!".into() }, Piece::Delete { index: 4, len: 2, text: Some("é".into()) }]
        );
        let edits = [Edit::Insert { index: 1, text: "X".into() }, Edit::Delete { index: 1, len: 2 }];
        assert_eq!(edits_to_operation(&edits, before).apply(before).unwrap(), "hXllo world");
    }

    #[test]
    fn user_matching() {
        let m = UserMatcher::new(&["^bob$".into(), "id-7".into()]);
        let user = |id: Option<&str>, name: &str| PrankUser {
            id: None,
            user_id: id.map(str::to_owned),
            name: Some(name.into()),
        };
        assert!(m.matches(Some(&user(None, "Bob"))));
        assert!(!m.matches(Some(&user(None, "Bobby"))));
        assert!(m.matches(Some(&user(Some("id-7"), "x"))));
        assert!(!m.matches(None));
    }

    #[test]
    fn random_numbers_stay_in_range() {
        let mut s = 42u64;
        for _ in 0..1000 {
            let r = next_random(&mut s);
            assert!((0.0..1.0).contains(&r));
        }
    }
}
