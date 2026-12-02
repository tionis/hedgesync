//! Keystroke-level sync between a live session and an editor process (the
//! Neovim plugin) that speaks a small line-oriented JSON protocol.
//!
//! The editor and the bridge run in different processes, so a remote edit
//! can be on its way to the editor while the user types. The bridge resolves
//! this with a second, editor-side OT link (Jupiter style; all transforming
//! happens here, the editor never transforms):
//!
//! - The editor counts the changes it sends (E) and remembers the sequence
//!   number of the last remote edit it applied (R). Each change carries
//!   `seen: R`.
//! - Every remote edit sent to the editor carries `seq` and `base`, the
//!   number of editor changes the bridge had processed when it sent it. The
//!   editor applies it only if `base == E` (it typed nothing since) and drops
//!   it otherwise.
//! - When a change arrives, remote edits up to `seen` were applied by the
//!   editor; later ones were (or will be) dropped. The bridge transforms the
//!   change against those, then resends them, transformed past the change,
//!   with fresh sequence numbers and the new base.
//!
//! Positions on the wire are Neovim's: zero-based rows and byte columns, in a
//! model where every line ends with a newline (as `on_bytes` reports them).
//! The note is the buffer's lines joined with "\n". Operations count UTF-16
//! code units, like HedgeDoc.
//!
//! Editor → bridge:
//!   {t:'change', epoch, seen, sr, sc, oer, oec, text, size}
//!   {t:'cursor', epoch, seen, row, col} / {t:'cursor', row: null}
//!   {t:'desync'}   the editor could not apply something; ask for a reset
//!   {t:'close'}
//! Bridge → editor:
//!   {t:'reset', epoch, seq, text}
//!   {t:'edit', seq, base, edits: [{sr, sc, er, ec, text}]}  last range first
//!   {t:'cursors', cursors: [{id, name, color, row?, col?}]}
//!   {t:'ready' | 'status' | 'note' | 'error', ...}  sent by the command

use hedgesync_core::text::{byte_index, utf16_len};
use hedgesync_core::{Cursor, TextOperation};
use serde_json::{json, Value};

/// The editor protocol's version; plugins refuse to run against another.
pub const PROTOCOL: u32 = 1;

/// What the bridge needs from a live session.
pub trait Doc {
    fn text(&self) -> &str;
    fn submit(&mut self, op: TextOperation) -> Result<(), String>;
}

struct Pending {
    seq: u64,
    op: TextOperation,
}

/// What handling editor messages asks of the caller besides sending messages.
#[derive(Default)]
pub struct Effects {
    pub messages: Vec<Value>,
    /// Set the session's cursor (None: the editor lost focus).
    pub cursor: Option<Option<Cursor>>,
    pub submit_errors: Vec<String>,
    pub desyncs: Vec<String>,
}

pub struct EditorBridge {
    /// The text the editor has once it applied every acknowledged remote edit.
    editor_text: String,
    /// Remote edits sent but not acknowledged; each based on the previous
    /// one's result, the first on `editor_text`.
    pending: Vec<Pending>,
    /// `editor_text` with all pending applied: what the editor converges to,
    /// and the session's text.
    view: String,
    seq: u64,
    epoch: u64,
    /// Editor changes processed in this epoch.
    editor_changes: u64,
}

impl EditorBridge {
    /// A bridge on `text`, and the reset that gives the editor its buffer.
    pub fn new(text: &str) -> (Self, Value) {
        let mut b = EditorBridge {
            editor_text: String::new(),
            pending: Vec::new(),
            view: String::new(),
            seq: 0,
            epoch: 0,
            editor_changes: 0,
        };
        let reset = b.reset(text);
        (b, reset)
    }

    /// The text the editor should end up with.
    #[cfg(test)]
    pub fn view(&self) -> &str {
        &self.view
    }

    /// Replace the editor's buffer with `text`; changes it sent before are dropped.
    pub fn reset(&mut self, text: &str) -> Value {
        self.epoch += 1;
        self.editor_changes = 0;
        self.pending.clear();
        self.editor_text = text.to_owned();
        self.view = text.to_owned();
        self.seq += 1;
        json!({ "t": "reset", "epoch": self.epoch, "seq": self.seq, "text": self.view })
    }

    /// Handle messages that arrived together. Rebased remote edits are
    /// resent once at the end, so a burst of changes (a macro, :%s) doesn't
    /// resend everything once per change.
    pub fn handle_batch(&mut self, doc: &mut dyn Doc, messages: &[Value]) -> Effects {
        let mut fx = Effects::default();
        let mut resend = false;
        for m in messages {
            match m["t"].as_str() {
                Some("change") => match self.on_change(doc, m) {
                    Ok(r) => resend |= r,
                    Err(Failure::Desync(reason)) => {
                        fx.desyncs.push(reason);
                        fx.messages.push(self.reset(doc.text()));
                        resend = false;
                    }
                    Err(Failure::Submit(e)) => {
                        fx.submit_errors.push(e);
                        fx.messages.push(self.reset(doc.text()));
                        resend = false;
                    }
                },
                Some("cursor") => {
                    if let Some(c) = self.on_cursor(m) {
                        fx.cursor = Some(c);
                    }
                }
                Some("desync") => {
                    fx.desyncs.push("editor reported a failed edit".into());
                    fx.messages.push(self.reset(doc.text()));
                    resend = false;
                }
                _ => {}
            }
        }
        if resend {
            self.resend_pending(&mut fx.messages);
        }
        fx
    }

    /// A remote edit, against the text before it (the view). The edit for
    /// the editor, if any.
    pub fn on_remote(&mut self, op: TextOperation) -> Option<Value> {
        if op.is_noop() {
            return None;
        }
        let base = std::mem::take(&mut self.view);
        self.view = op.apply(&base).unwrap_or_else(|_| base.clone());
        self.seq += 1;
        let msg = json!({ "t": "edit", "seq": self.seq, "base": self.editor_changes, "edits": wire_edits(&base, &op) });
        self.pending.push(Pending { seq: self.seq, op });
        Some(msg)
    }

    /// The session's text changed some other way (a reconnect that rebased):
    /// send the difference as a remote edit.
    pub fn catch_up(&mut self, doc_text: &str) -> Option<Value> {
        if self.view == doc_text {
            return None;
        }
        self.on_remote(hedgesync_core::diff::diff(&self.view, doc_text))
    }

    /// Everyone else online, placed where their cursor is (in the view).
    pub fn cursors<'a>(&self, others: impl Iterator<Item = &'a hedgesync_core::User>) -> Value {
        let list: Vec<Value> = others
            .map(|u| {
                let mut c = json!({ "id": u.id, "name": u.name.as_deref().unwrap_or("Guest"), "color": u.color.as_deref().unwrap_or("#888888") });
                if let Some(cursor) = u.cursor {
                    let offset = cursor.to_offset(&self.view);
                    let line_start = self.view[..offset].rfind('\n').map_or(0, |i| i + 1);
                    c["row"] = json!(cursor.line.min(self.view[..offset].matches('\n').count() as u32));
                    c["col"] = json!(offset - line_start);
                }
                c
            })
            .collect();
        json!({ "t": "cursors", "cursors": list })
    }

    /// Whether pending remote edits must be resent (the editor drops them now).
    fn on_change(&mut self, doc: &mut dyn Doc, m: &Value) -> Result<bool, Failure> {
        let n = |k: &str| m[k].as_u64();
        if n("epoch") != Some(self.epoch) {
            return Ok(false); // made before a reset the editor had not seen yet
        }
        self.acknowledge(n("seen").unwrap_or(0));
        self.editor_changes += 1;
        let (Some(sr), Some(sc), Some(oer), Some(oec), Some(text), Some(size)) =
            (n("sr"), n("sc"), n("oer"), n("oec"), m["text"].as_str(), n("size"))
        else {
            return Err(Failure::Desync("malformed change".into()));
        };
        let model = format!("{}\n", self.editor_text);
        let start = index_from_pos(&model, sr as usize, sc as usize);
        let end_col = if oer == 0 { sc + oec } else { oec };
        let end = index_from_pos(&model, (sr + oer) as usize, end_col as usize);
        let (Some(start), Some(end)) = (start, end) else {
            return Err(Failure::Desync(format!("change out of range ({sr}:{sc} +{oer}:{oec})")));
        };
        if end < start {
            return Err(Failure::Desync(format!("change out of range ({sr}:{sc} +{oer}:{oec})")));
        }
        let (sb, eb) = (byte_index(&model, start).unwrap(), byte_index(&model, end).unwrap());
        let new_model = format!("{}{text}{}", &model[..sb], &model[eb..]);
        if !new_model.ends_with('\n') || new_model.len() as u64 != size {
            return Err(Failure::Desync(format!("size mismatch (editor {size} bytes, bridge {})", new_model.len())));
        }
        let after = &new_model[..new_model.len() - 1];
        let model_len = utf16_len(&model);
        // The model's final newline is not part of the note.
        let mut op = minimal_operation(&self.editor_text, after, start, (model_len - end).saturating_sub(1));
        self.editor_text = after.to_owned();
        if !op.is_noop() {
            // Bring the change past the remote edits the editor has not applied.
            for p in &mut self.pending {
                let (a, b) = TextOperation::transform(&op, &p.op)
                    .map_err(|e| Failure::Desync(format!("transform failed: {e}")))?;
                op = a;
                p.op = b;
            }
            self.view = op.apply(&self.view).map_err(|e| Failure::Desync(format!("apply failed: {e}")))?;
            doc.submit(op).map_err(Failure::Submit)?;
        }
        // Even a change that altered nothing bumped the editor's count, so
        // the editor will drop what is in flight.
        Ok(!self.pending.is_empty())
    }

    fn resend_pending(&mut self, out: &mut Vec<Value>) {
        let mut text = self.editor_text.clone();
        for p in &mut self.pending {
            self.seq += 1;
            p.seq = self.seq;
            out.push(
                json!({ "t": "edit", "seq": p.seq, "base": self.editor_changes, "edits": wire_edits(&text, &p.op) }),
            );
            text = p.op.apply(&text).unwrap_or(text);
        }
    }

    /// The session cursor for an editor cursor message, if it applies.
    fn on_cursor(&mut self, m: &Value) -> Option<Option<Cursor>> {
        let Some(row) = m["row"].as_u64() else { return Some(None) };
        if m["epoch"].as_u64().is_some_and(|e| e != self.epoch) {
            return None;
        }
        if let Some(seen) = m["seen"].as_u64() {
            self.acknowledge(seen);
        }
        let model = format!("{}\n", self.editor_text);
        let mut index = index_from_pos(&model, row as usize, m["col"].as_u64().unwrap_or(0) as usize)?;
        index = index.min(utf16_len(&self.editor_text));
        for p in &self.pending {
            index = p.op.transform_position(index, false);
        }
        let byte = byte_index(&self.view, index).unwrap_or(self.view.len());
        Some(Some(Cursor::from_offset(&self.view, byte)))
    }

    /// Remote edits up to `seen` were applied by the editor.
    fn acknowledge(&mut self, seen: u64) {
        while self.pending.first().is_some_and(|p| p.seq <= seen) {
            let p = self.pending.remove(0);
            if let Ok(t) = p.op.apply(&self.editor_text) {
                self.editor_text = t;
            }
        }
    }
}

enum Failure {
    Desync(String),
    Submit(String),
}

/// The UTF-16 offset of a row and byte column in `text`, or None if out of
/// range (a column may point at the line's newline).
pub fn index_from_pos(text: &str, row: usize, byte_col: usize) -> Option<usize> {
    let mut line_start = 0;
    for _ in 0..row {
        line_start += text[line_start..].find('\n')? + 1;
    }
    let line_end = text[line_start..].find('\n').map_or(text.len(), |i| line_start + i + 1);
    let at = line_start + byte_col;
    if at > line_end || !text.is_char_boundary(at) {
        return None;
    }
    Some(utf16_len(&text[..at]))
}

/// The row and byte column of a UTF-16 offset in `text`.
pub fn pos_from_index(text: &str, index: usize) -> (usize, usize) {
    let at = byte_index(text, index).unwrap_or(text.len());
    let before = &text[..at];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (before.matches('\n').count(), at - line_start)
}

/// An operation as editor ranges on `base`, last range first.
pub fn wire_edits(base: &str, op: &TextOperation) -> Vec<Value> {
    use hedgesync_core::operation::Op;
    let mut ranges: Vec<(usize, usize, String)> = Vec::new();
    let mut index = 0;
    let mut current: Option<(usize, usize, String)> = None;
    for part in op.ops() {
        match part {
            Op::Retain(n) => {
                ranges.extend(current.take());
                index += n;
            }
            Op::Insert(s) => current.get_or_insert((index, index, String::new())).2.push_str(s),
            Op::Delete(n) => {
                current.get_or_insert((index, index, String::new())).1 += n;
                index += n;
            }
        }
    }
    ranges.extend(current);
    ranges
        .into_iter()
        .rev()
        .map(|(start, end, text)| {
            let (sr, sc) = pos_from_index(base, start);
            let (er, ec) = pos_from_index(base, end);
            json!({ "sr": sr, "sc": sc, "er": er, "ec": ec, "text": text })
        })
        .collect()
}

/// The operation turning `before` into `after`, given that their first
/// `prefix` and last `suffix` UTF-16 units (at most) are known to match.
fn minimal_operation(before: &str, after: &str, prefix: usize, suffix: usize) -> TextOperation {
    let (lb, la) = (utf16_len(before), utf16_len(after));
    let p = prefix.min(lb).min(la);
    let s = suffix.min(lb - p).min(la - p);
    let ins_start = byte_index(after, p).unwrap_or(0);
    let ins_end = byte_index(after, la - s).unwrap_or(after.len());
    let mut op = TextOperation::new();
    op.retain(p).delete(lb - p - s).insert(&after[ins_start..ins_end]).retain(s);
    op
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let text = "aé🙂b\nxy\n";
        assert_eq!(index_from_pos(text, 0, 0), Some(0));
        assert_eq!(index_from_pos(text, 0, 1), Some(1));
        assert_eq!(index_from_pos(text, 0, 3), Some(2));
        assert_eq!(index_from_pos(text, 0, 7), Some(4));
        assert_eq!(index_from_pos(text, 0, 9), Some(6));
        assert_eq!(index_from_pos(text, 0, 10), None);
        assert_eq!(index_from_pos(text, 1, 2), Some(8));
        assert_eq!(index_from_pos(text, 2, 0), Some(9));
        assert_eq!(index_from_pos(text, 3, 0), None);
        assert_eq!(pos_from_index(text, 5), (0, 8));
        assert_eq!(pos_from_index(text, 6), (1, 0));
    }

    fn apply_wire(text: &str, edits: &[Value]) -> String {
        let mut text = text.to_owned();
        for e in edits {
            let model = format!("{text}\n");
            let n = |k: &str| e[k].as_u64().unwrap() as usize;
            let s = byte_index(&model, index_from_pos(&model, n("sr"), n("sc")).unwrap()).unwrap();
            let end = byte_index(&model, index_from_pos(&model, n("er"), n("ec")).unwrap()).unwrap();
            text = format!("{}{}{}", &text[..s], e["text"].as_str().unwrap(), &text[end.min(text.len())..]);
        }
        text
    }

    #[test]
    fn wire_edits_apply_back_to_front() {
        let base = "one\ntwo\nthree";
        let mut op = TextOperation::new();
        op.retain(1).delete(2).insert("NE").retain(5).insert("!").retain(5);
        let edits = wire_edits(base, &op);
        assert_eq!(
            Value::Array(edits.clone()),
            json!([{ "sr": 2, "sc": 0, "er": 2, "ec": 0, "text": "!" }, { "sr": 0, "sc": 1, "er": 0, "ec": 3, "text": "NE" }])
        );
        assert_eq!(apply_wire(base, &edits), op.apply(base).unwrap());
    }

    struct FakeDoc {
        text: String,
    }

    impl Doc for FakeDoc {
        fn text(&self) -> &str {
            &self.text
        }
        fn submit(&mut self, op: TextOperation) -> Result<(), String> {
            self.text = op.apply(&self.text).map_err(|e| e.to_string())?;
            Ok(())
        }
    }

    impl FakeDoc {
        fn remote(&mut self, op: &TextOperation) {
            self.text = op.apply(&self.text).unwrap();
        }
    }

    /// Behaves like the Lua plugin.
    #[derive(Default)]
    struct FakeEditor {
        text: String,
        e: u64,
        r: u64,
        epoch: u64,
        stale: usize,
        out: Vec<Value>,
    }

    impl FakeEditor {
        fn receive(&mut self, m: &Value) {
            match m["t"].as_str() {
                Some("reset") => {
                    self.text = m["text"].as_str().unwrap().to_owned();
                    self.epoch = m["epoch"].as_u64().unwrap();
                    self.e = 0;
                    self.r = m["seq"].as_u64().unwrap();
                }
                Some("edit") => {
                    if m["base"].as_u64() != Some(self.e) {
                        self.stale += 1;
                        return;
                    }
                    self.text = apply_wire(&self.text, m["edits"].as_array().unwrap());
                    self.r = m["seq"].as_u64().unwrap();
                }
                _ => {}
            }
        }

        /// Replace model range [s, e) (UTF-16) with t, reported like on_bytes.
        fn edit(&mut self, s: usize, e: usize, t: &str) {
            let model = format!("{}\n", self.text);
            let (sb, eb) = (byte_index(&model, s).unwrap(), byte_index(&model, e).unwrap());
            let next = format!("{}{t}{}", &model[..sb], &model[eb..]);
            let start = pos_from_index(&model, s);
            let end = pos_from_index(&model, e);
            self.text = next[..next.len() - 1].to_owned();
            self.e += 1;
            self.out.push(json!({
                "t": "change", "epoch": self.epoch, "seen": self.r, "sr": start.0, "sc": start.1,
                "oer": end.0 - start.0, "oec": if end.0 == start.0 { end.1 - start.1 } else { end.1 },
                "text": t, "size": next.len(),
            }));
        }
    }

    /// A small deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() * n as f64) as usize
        }
    }

    const ALPHABET: [&str; 7] = ["a", "b", "é", "中", "\n", "xy", "\n\n"];

    fn random_text(r: &mut Rng) -> String {
        (0..r.below(3)).map(|_| ALPHABET[r.below(ALPHABET.len())]).collect()
    }

    /// Valid UTF-16 boundaries of a string (all are, for BMP-only text).
    fn random_editor_edit(ed: &mut FakeEditor, r: &mut Rng) {
        let model = format!("{}\n", ed.text);
        let len = utf16_len(&model);
        loop {
            let s = r.below(len + 1);
            let e = (s + r.below(5)).min(len);
            let mut t = random_text(r);
            if r.next() < 0.1 {
                t = if r.next() < 0.5 { "line\n".into() } else { String::new() };
            }
            let (sb, eb) = (byte_index(&model, s).unwrap(), byte_index(&model, e).unwrap());
            let next = format!("{}{t}{}", &model[..sb], &model[eb..]);
            if next.ends_with('\n') && (s != e || !t.is_empty()) {
                ed.edit(s, e, &t);
                return;
            }
        }
    }

    fn random_remote(doc: &str, r: &mut Rng) -> TextOperation {
        let len = utf16_len(doc);
        let pos = r.below(len + 1);
        let del = r.below((len - pos + 1).min(4));
        let ins = random_text(r);
        let mut op = TextOperation::new();
        op.retain(pos).delete(del).insert(if ins.is_empty() { "R" } else { &ins }).retain(len - pos - del);
        op
    }

    fn fuzz(seed: u64, steps: usize) {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut doc = FakeDoc { text: "hello\nworld\n".into() };
        let (mut bridge, reset) = EditorBridge::new(&doc.text);
        let mut ed = FakeEditor::default();
        let mut to_editor = std::collections::VecDeque::from([reset]);
        let mut desyncs = Vec::new();
        ed.receive(&to_editor.pop_front().unwrap());
        for _ in 0..steps {
            let roll = r.next();
            if roll < 0.3 {
                random_editor_edit(&mut ed, &mut r);
            } else if roll < 0.5 {
                let n = (1 + r.below(4)).min(ed.out.len());
                let batch: Vec<Value> = ed.out.drain(..n).collect();
                let fx = bridge.handle_batch(&mut doc, &batch);
                desyncs.extend(fx.desyncs);
                assert!(fx.submit_errors.is_empty());
                to_editor.extend(fx.messages);
            } else if roll < 0.7 {
                if let Some(m) = to_editor.pop_front() {
                    ed.receive(&m);
                }
            } else if roll < 0.9 {
                let op = random_remote(&doc.text, &mut r);
                doc.remote(&op);
                to_editor.extend(bridge.on_remote(op));
            } else if roll < 0.95 {
                ed.out.push(json!({ "t": "cursor", "epoch": ed.epoch, "seen": ed.r, "row": 0, "col": 0 }));
            } else {
                for _ in 0..5 {
                    random_editor_edit(&mut ed, &mut r);
                }
            }
            assert_eq!(bridge.view(), doc.text, "seed {seed}: the view left the session's text");
        }
        while !ed.out.is_empty() || !to_editor.is_empty() {
            let batch: Vec<Value> = std::mem::take(&mut ed.out);
            if !batch.is_empty() {
                let fx = bridge.handle_batch(&mut doc, &batch);
                desyncs.extend(fx.desyncs);
                to_editor.extend(fx.messages);
            }
            if let Some(m) = to_editor.pop_front() {
                ed.receive(&m);
            }
        }
        assert!(desyncs.is_empty(), "seed {seed}: {desyncs:?}");
        assert_eq!(ed.text, doc.text, "seed {seed}");
    }

    #[test]
    fn random_sessions_converge() {
        let seeds: u64 = std::env::var("FUZZ_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(50);
        for seed in 1..=seeds {
            fuzz(seed, 300);
        }
    }

    #[test]
    fn stale_remote_edits_are_dropped_and_resent() {
        let mut doc = FakeDoc { text: "abc".into() };
        let (mut bridge, reset) = EditorBridge::new("abc");
        let mut ed = FakeEditor::default();
        ed.receive(&reset);
        let mut op = TextOperation::new();
        op.insert("X").retain(3);
        doc.remote(&op);
        let inflight = bridge.on_remote(op).unwrap();
        ed.edit(3, 3, "Y");
        ed.receive(&inflight);
        assert_eq!(ed.stale, 1);
        let batch: Vec<Value> = std::mem::take(&mut ed.out);
        let fx = bridge.handle_batch(&mut doc, &batch);
        assert_eq!(doc.text, "XabcY");
        ed.receive(&fx.messages[0]);
        assert_eq!(ed.text, "XabcY");
    }

    #[test]
    fn cursors_in_byte_columns() {
        let (bridge, _) = EditorBridge::new("ab\ncdé");
        let user = |id: &str, name: &str, cursor: Option<Cursor>| hedgesync_core::User {
            id: id.into(),
            user_id: None,
            login: false,
            name: Some(name.into()),
            color: Some("#f00".into()),
            photo: None,
            cursor,
            idle: false,
        };
        let users = [user("other", "Ann", Some(Cursor { line: 1, ch: 3 })), user("idle", "Bob", None)];
        assert_eq!(
            bridge.cursors(users.iter()),
            json!({ "t": "cursors", "cursors": [
                { "id": "other", "name": "Ann", "color": "#f00", "row": 1, "col": 4 },
                { "id": "idle", "name": "Bob", "color": "#f00" },
            ] })
        );
    }
}
