//! Pranks on single keystrokes: each looks at characters as they are typed.

use std::collections::HashMap;

use super::{Api, Ctx, Edit, Piece, Prank, PrankUser};

/// Inserts longer than this many characters count as pastes and are left
/// alone. Keystrokes typed while the server is busy reach us composed into
/// one insert, so this is more than 1.
pub const MAX_TYPED: usize = 10;

struct Typed {
    /// Byte offset of the character.
    index: usize,
    ch: char,
}

/// The typed (not pasted) characters of an edit.
fn typed_chars(pieces: &[Piece]) -> Vec<Typed> {
    let mut out = Vec::new();
    for p in pieces {
        let Piece::Insert { index, text } = p else { continue };
        if text.chars().count() > MAX_TYPED {
            continue;
        }
        out.extend(text.char_indices().map(|(i, ch)| Typed { index: index + i, ch }));
    }
    out
}

fn replace_char(t: &Typed, text: String) -> [Edit; 2] {
    [Edit::Insert { index: t.index, text }, Edit::Delete { index: t.index, len: t.ch.len_utf8() }]
}

fn single_case(s: impl Iterator<Item = char>) -> Option<char> {
    let v: Vec<char> = s.collect();
    (v.len() == 1).then(|| v[0])
}

/// Every typed character has a chance of appearing twice.
pub struct Stutter {
    pub probability: f64,
    /// Backspaces may take their left neighbour with them.
    pub deletes: bool,
}

impl Prank for Stutter {
    fn name(&self) -> &'static str {
        "stutter"
    }

    fn react(&mut self, pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let mut edits = Vec::new();
        for t in typed_chars(pieces) {
            if api.random() < self.probability {
                edits.push(Edit::Insert { index: t.index + t.ch.len_utf8(), text: t.ch.to_string() });
            }
        }
        if self.deletes {
            for p in pieces {
                let Piece::Delete { index, .. } = p else { continue };
                if *index == 0 || api.random() >= self.probability {
                    continue;
                }
                // One more character to the left, as if backspace was pressed twice.
                if let Some(prev) = ctx.document[..*index].chars().next_back() {
                    edits.push(Edit::Delete { index: index - prev.len_utf8(), len: prev.len_utf8() });
                }
            }
        }
        edits
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Layout {
    Qwerty,
    Qwertz,
}

impl Layout {
    pub const NAMES: [&'static str; 2] = ["qwerty", "qwertz"];

    pub fn parse(name: &str) -> Option<Layout> {
        match name {
            "qwerty" => Some(Layout::Qwerty),
            "qwertz" => Some(Layout::Qwertz),
            _ => None,
        }
    }

    fn rows(self) -> [&'static str; 4] {
        match self {
            Layout::Qwerty => ["1234567890", "qwertyuiop", "asdfghjkl", "zxcvbnm"],
            Layout::Qwertz => ["1234567890", "qwertzuiopü", "asdfghjklöä", "yxcvbnm"],
        }
    }
}

/// Keys next to each key (same row and the rows above and below, staggered).
pub fn key_neighbours(layout: Layout) -> HashMap<char, Vec<char>> {
    let rows: Vec<Vec<char>> = layout.rows().iter().map(|r| r.chars().collect()).collect();
    let mut map = HashMap::new();
    for (r, row) in rows.iter().enumerate() {
        for (i, &key) in row.iter().enumerate() {
            let mut near = Vec::new();
            let mut add = |rr: isize, ii: isize| {
                if rr < 0 || ii < 0 {
                    return;
                }
                if let Some(&k) = rows.get(rr as usize).and_then(|row| row.get(ii as usize)) {
                    if k != key && !near.contains(&k) {
                        near.push(k);
                    }
                }
            };
            let (r, i) = (r as isize, i as isize);
            add(r, i - 1);
            add(r, i + 1);
            // Each row sits about half a key to the right of the one above.
            add(r - 1, i);
            add(r - 1, i + 1);
            add(r + 1, i - 1);
            add(r + 1, i);
            map.insert(key, near);
        }
    }
    map
}

/// Typed letters and digits sometimes hit a neighbouring key instead.
pub struct FatFingers {
    pub probability: f64,
    neighbours: HashMap<char, Vec<char>>,
}

impl FatFingers {
    pub fn new(probability: f64, layout: Layout) -> FatFingers {
        FatFingers { probability, neighbours: key_neighbours(layout) }
    }
}

impl Prank for FatFingers {
    fn name(&self) -> &'static str {
        "fat-fingers"
    }

    fn react(&mut self, pieces: &[Piece], _ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let mut edits = Vec::new();
        for t in typed_chars(pieces) {
            let Some(lower) = single_case(t.ch.to_lowercase()) else { continue };
            let Some(near) = self.neighbours.get(&lower).filter(|n| !n.is_empty()) else { continue };
            if api.random() >= self.probability {
                continue;
            }
            let hit = near[((api.random() * near.len() as f64) as usize).min(near.len() - 1)];
            let text = if t.ch == lower { hit.to_string() } else { hit.to_uppercase().collect() };
            edits.extend(replace_char(&t, text));
        }
        edits
    }
}

/// A typed letter sometimes swaps places with the letter before it ("teh").
pub struct Transposer {
    pub probability: f64,
}

impl Prank for Transposer {
    fn name(&self) -> &'static str {
        "transpose"
    }

    fn react(&mut self, pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let mut edits = Vec::new();
        let mut free = 0; // edits must not overlap
        for t in typed_chars(pieces) {
            let Some(prev) = ctx.document.get(..t.index).and_then(|d| d.chars().next_back()) else { continue };
            let start = t.index - prev.len_utf8();
            if start < free || !t.ch.is_alphabetic() || !prev.is_alphabetic() {
                continue;
            }
            if api.random() >= self.probability {
                continue;
            }
            let len = prev.len_utf8() + t.ch.len_utf8();
            edits.push(Edit::Insert { index: start, text: format!("{}{prev}", t.ch) });
            edits.push(Edit::Delete { index: start, len });
            free = start + len;
        }
        edits
    }
}

struct CapsRun {
    left: u32,
    caps: bool,
    upper: bool,
}

/// Every so often the shift key sticks: a run of CAPS or aLtErNaTiNg letters.
pub struct StickyCaps {
    pub probability: f64,
    runs: HashMap<String, CapsRun>,
}

impl StickyCaps {
    pub fn new(probability: f64) -> StickyCaps {
        StickyCaps { probability, runs: HashMap::new() }
    }
}

impl Prank for StickyCaps {
    fn name(&self) -> &'static str {
        "sticky-caps"
    }

    fn react(&mut self, pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let (min, max) = (3u32, 12u32);
        let mut edits = Vec::new();
        let who = PrankUser::key(ctx.user);
        for t in typed_chars(pieces) {
            if !t.ch.is_alphabetic() {
                continue;
            }
            if !self.runs.contains_key(&who) && api.random() < self.probability {
                let left = min + (api.random() * f64::from(max - min + 1)) as u32;
                let caps = api.random() < 0.5;
                self.runs.insert(who.clone(), CapsRun { left, caps, upper: true });
            }
            let Some(run) = self.runs.get_mut(&who) else { continue };
            let want =
                if run.caps || run.upper { single_case(t.ch.to_uppercase()) } else { single_case(t.ch.to_lowercase()) };
            run.upper = !run.upper;
            run.left -= 1;
            if run.left == 0 {
                self.runs.remove(&who);
            }
            if let Some(w) = want.filter(|w| *w != t.ch) {
                edits.extend(replace_char(&t, w.to_string()));
            }
        }
        edits
    }
}

/// A finished word is sometimes repeated ("the the").
pub struct Echo {
    pub probability: f64,
}

impl Prank for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn react(&mut self, pieces: &[Piece], ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let mut edits = Vec::new();
        for t in typed_chars(pieces) {
            if t.ch != ' ' {
                continue;
            }
            let Some(before) = ctx.document.get(..t.index) else { continue };
            let line = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
            let word_start = line
                .char_indices()
                .rev()
                .take_while(|(_, c)| c.is_alphanumeric() || "'’-".contains(*c))
                .last()
                .map(|(i, _)| i);
            let Some(word) = word_start.map(|i| &line[i..]).filter(|w| !w.is_empty()) else { continue };
            if api.random() >= self.probability {
                continue;
            }
            edits.push(Edit::Insert { index: t.index + 1, text: format!("{word} ") });
        }
        edits
    }
}

/// Latin letters and their Cyrillic (or Greek) twins.
pub const HOMOGLYPHS: &[(char, char)] = &[
    ('a', 'а'),
    ('c', 'с'),
    ('e', 'е'),
    ('i', 'і'),
    ('j', 'ј'),
    ('o', 'о'),
    ('p', 'р'),
    ('s', 'ѕ'),
    ('x', 'х'),
    ('y', 'у'),
    ('A', 'А'),
    ('B', 'В'),
    ('C', 'С'),
    ('E', 'Е'),
    ('H', 'Н'),
    ('I', 'І'),
    ('J', 'Ј'),
    ('K', 'К'),
    ('M', 'М'),
    ('N', 'Ν'),
    ('O', 'О'),
    ('P', 'Р'),
    ('S', 'Ѕ'),
    ('T', 'Т'),
    ('X', 'Х'),
    ('Y', 'У'),
    ('Z', 'Ζ'),
];

/// Typed letters are sometimes swapped for identical-looking ones from another script.
pub struct Homoglyphs {
    pub probability: f64,
}

impl Prank for Homoglyphs {
    fn name(&self) -> &'static str {
        "homoglyphs"
    }

    fn react(&mut self, pieces: &[Piece], _ctx: &Ctx, api: &mut Api) -> Vec<Edit> {
        let mut edits = Vec::new();
        for t in typed_chars(pieces) {
            let Some(&(_, twin)) = HOMOGLYPHS.iter().find(|(c, _)| *c == t.ch) else { continue };
            if api.random() < self.probability {
                edits.extend(replace_char(&t, twin.to_string()));
            }
        }
        edits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours() {
        let n = key_neighbours(Layout::Qwerty);
        let mut g = n[&'g'].clone();
        g.sort();
        assert_eq!(g, ['b', 'f', 'h', 't', 'v', 'y']);
        assert!(key_neighbours(Layout::Qwertz)[&'z'].contains(&'t'));
    }

    #[test]
    fn typed_skips_pastes() {
        let pieces = [
            Piece::Insert { index: 2, text: "hé".into() },
            Piece::Insert { index: 10, text: "a long paste here".into() },
        ];
        let t = typed_chars(&pieces);
        assert_eq!(t.iter().map(|t| (t.index, t.ch)).collect::<Vec<_>>(), [(2, 'h'), (3, 'é')]);
    }
}
