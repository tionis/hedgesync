//! Keeping two forms of one text in step: a host's (a vault note with
//! `[[wikilinks]]`) and HedgeDoc's (the same note with those links
//! rendered as URLs).
//!
//! The host renders its text into a [`Rendering`]: both forms, and for
//! every piece written differently (a *span*, usually a link) where it sits
//! in each. Outside spans the two forms are the same text. When the remote
//! form changes, [`Rendering::to_host`] works out what that means in the
//! host's form: text nobody touched comes back exactly as the host wrote
//! it, spans included, and only what changed goes through the host's
//! `unrender` (turning remote links back into host links).
//!
//! The host keeps the `Rendering` of the text both sides last agreed on and
//! merges the result with its own changes (see [`crate::merge`]). Pushing
//! is the host's part: render the new host text and send the difference.
//!
//! Offsets are byte offsets into the Rust strings.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::diff::diff;
use crate::operation::Op;

/// A piece written differently in the two forms: where it sits in each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub host: Range<usize>,
    pub remote: Range<usize>,
}

/// A text in both forms, with the spans where they differ.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rendering {
    host: String,
    remote: String,
    spans: Vec<Span>,
}

impl Rendering {
    pub fn new() -> Rendering {
        Rendering::default()
    }

    /// Text written the same in both forms.
    pub fn push_same(&mut self, text: &str) -> &mut Self {
        self.host.push_str(text);
        self.remote.push_str(text);
        self
    }

    /// A piece written `host` in the host's form and `remote` in HedgeDoc's.
    pub fn push_span(&mut self, host: &str, remote: &str) -> &mut Self {
        let span = Span {
            host: self.host.len()..self.host.len() + host.len(),
            remote: self.remote.len()..self.remote.len() + remote.len(),
        };
        self.host.push_str(host);
        self.remote.push_str(remote);
        self.spans.push(span);
        self
    }

    /// A rendering from its parts, checked: spans in order, not
    /// overlapping, on character boundaries, and the text between them the
    /// same in both forms.
    pub fn from_parts(host: String, remote: String, spans: Vec<Span>) -> Result<Rendering, String> {
        let (mut h, mut r) = (0, 0);
        for (i, s) in spans.iter().enumerate() {
            let bounds = s.host.start >= h
                && s.remote.start >= r
                && s.host.start <= s.host.end
                && s.remote.start <= s.remote.end
                && s.host.end <= host.len()
                && s.remote.end <= remote.len();
            let chars = [s.host.start, s.host.end].iter().all(|&p| host.is_char_boundary(p))
                && [s.remote.start, s.remote.end].iter().all(|&p| remote.is_char_boundary(p));
            if !bounds || !chars {
                return Err(format!("span {i} is out of order or out of bounds"));
            }
            if host[h..s.host.start] != remote[r..s.remote.start] {
                return Err(format!("the text before span {i} differs between the forms"));
            }
            (h, r) = (s.host.end, s.remote.end);
        }
        if host[h..] != remote[r..] {
            return Err("the text after the last span differs between the forms".into());
        }
        Ok(Rendering { host, remote, spans })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn remote(&self) -> &str {
        &self.remote
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// The host's form of `remote`, a later version of [`Rendering::remote`].
    ///
    /// Remote changes are taken line by line: each changed line (with the
    /// rest of any span it touches) is handed to `unrender`, which turns
    /// HedgeDoc's form into the host's, typically converting links. Spans on
    /// those lines that the change didn't touch reach `unrender` as single
    /// characters from Unicode's Supplementary Private Use Area-B, which it
    /// must leave as they are; they are replaced by the span's host form
    /// afterwards, so they come back exactly as the host wrote them. (If the
    /// remote text itself contains such characters, spans on changed lines
    /// are unrendered instead.) Everything outside changed lines is kept.
    ///
    /// An unchanged remote text gives back [`Rendering::host`].
    pub fn to_host(&self, remote: &str, mut unrender: impl FnMut(&str) -> String) -> String {
        self.to_host_with_range(remote, |text, _| unrender(text))
    }

    /// Like [`Rendering::to_host`], also passing each changed group's byte
    /// range in the new `remote` text so `unrender` can check surrounding
    /// context (such as fenced code blocks).
    pub fn to_host_with_range(&self, remote: &str, mut unrender: impl FnMut(&str, Range<usize>) -> String) -> String {
        let changes = changes(&self.remote, remote);
        if changes.is_empty() {
            return self.host.clone();
        }
        let protect = !remote.chars().chain(self.remote.chars()).any(|c| c >= PLACEHOLDERS);
        let groups = self.groups(changes);
        let mut out = String::with_capacity(self.host.len() + remote.len() / 8);
        let mut host_done = 0;
        let mut delta: isize = 0;
        for group in groups {
            let host_range = self.host_pos(group.range.start)..self.host_pos(group.range.end);
            out.push_str(&self.host[host_done..host_range.start]);
            let remote_start = (group.range.start as isize + delta) as usize;
            // The group's new remote text, with untouched spans replaced
            // by placeholders.
            let mut text = String::new();
            let mut kept: Vec<usize> = Vec::new();
            let mut at = group.range.start;
            for change in &group.changes {
                self.base_piece(at..change.range.start, protect, &mut text, &mut kept);
                text.push_str(&change.text);
                delta += change.text.len() as isize - change.range.len() as isize;
                at = change.range.end;
            }
            self.base_piece(at..group.range.end, protect, &mut text, &mut kept);
            let remote_end = (group.range.end as isize + delta) as usize;
            let unrendered = unrender(&text, remote_start..remote_end);
            for c in unrendered.chars() {
                match placeholder_index(c).and_then(|i| kept.get(i)) {
                    Some(&span) => out.push_str(&self.host[self.spans[span].host.clone()]),
                    None => out.push(c),
                }
            }
            host_done = host_range.end;
        }
        out.push_str(&self.host[host_done..]);
        out
    }

    /// Unchanged base remote text for `to_host`, its spans replaced by
    /// placeholders (recorded in `kept`) when `protect`.
    fn base_piece(&self, range: Range<usize>, protect: bool, text: &mut String, kept: &mut Vec<usize>) {
        let mut pos = range.start;
        if protect {
            for (i, span) in self.spans.iter().enumerate() {
                if span.remote.is_empty() || span.remote.start < range.start || span.remote.end > range.end {
                    continue;
                }
                text.push_str(&self.remote[pos..span.remote.start]);
                text.push(placeholder(kept.len()));
                kept.push(i);
                pos = span.remote.end;
            }
        }
        text.push_str(&self.remote[pos..range.end]);
    }

    /// Where a remote position outside spans (or at a span's edge) is in
    /// the host's form.
    fn host_pos(&self, remote_pos: usize) -> usize {
        match self.spans.iter().rev().find(|s| s.remote.end <= remote_pos) {
            Some(s) => remote_pos - s.remote.end + s.host.end,
            None => remote_pos,
        }
    }

    /// Changes widened to whole lines and whole spans, merged where they
    /// meet, in order.
    fn groups(&self, changes: Vec<Change>) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for change in changes {
            let mut range = change.range.clone();
            loop {
                let before = range.clone();
                range.start = line_start(&self.remote, range.start);
                range.end = line_end(&self.remote, range.end);
                for s in &self.spans {
                    if s.remote.start < range.end && range.start < s.remote.end {
                        range.start = range.start.min(s.remote.start);
                        range.end = range.end.max(s.remote.end);
                    }
                }
                if range == before {
                    break;
                }
            }
            match groups.last_mut() {
                Some(last) if range.start <= last.range.end => {
                    last.range.end = last.range.end.max(range.end);
                    last.changes.push(change);
                }
                _ => groups.push(Group { range, changes: vec![change] }),
            }
        }
        groups
    }
}

/// A run of the base remote text replaced by new text.
#[derive(Debug)]
struct Change {
    range: Range<usize>,
    text: String,
}

/// Changes that are unrendered together, and the base text they cover.
#[derive(Debug)]
struct Group {
    range: Range<usize>,
    changes: Vec<Change>,
}

/// The changes turning `base` into `new`, as byte ranges of `base`.
fn changes(base: &str, new: &str) -> Vec<Change> {
    let op = diff(base, new);
    let mut out: Vec<Change> = Vec::new();
    let mut pos = 0;
    let push = |range: Range<usize>, text: &str, out: &mut Vec<Change>| match out.last_mut() {
        Some(last) if last.range.end == range.start => {
            last.range.end = range.end;
            last.text.push_str(text);
        }
        _ => out.push(Change { range, text: text.to_owned() }),
    };
    for op in op.ops() {
        match op {
            Op::Retain(n) => pos = advance_utf16(base, pos, *n),
            Op::Insert(s) => push(pos..pos, s, &mut out),
            Op::Delete(n) => {
                let end = advance_utf16(base, pos, *n);
                push(pos..end, "", &mut out);
                pos = end;
            }
        }
    }
    out
}

/// The byte offset `units` UTF-16 code units after `from`.
fn advance_utf16(s: &str, from: usize, units: usize) -> usize {
    let mut left = units;
    let mut pos = from;
    for c in s[from..].chars() {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(c.len_utf16());
        pos += c.len_utf8();
    }
    pos
}

fn line_start(s: &str, pos: usize) -> usize {
    s[..pos].rfind('\n').map_or(0, |i| i + 1)
}

/// The end of the line `pos` is on (its `\n` included). A position just
/// after a `\n` is the start of the next line, unless it is where a change
/// starts or ends exactly at a line boundary.
fn line_end(s: &str, pos: usize) -> usize {
    if pos > 0 && s.as_bytes()[pos - 1] == b'\n' {
        return pos;
    }
    s[pos..].find('\n').map_or(s.len(), |i| pos + i + 1)
}

/// The first placeholder character (Supplementary Private Use Area-B).
const PLACEHOLDERS: char = '\u{100000}';

fn placeholder(index: usize) -> char {
    char::from_u32(PLACEHOLDERS as u32 + index as u32).unwrap_or('\u{10FFFD}')
}

fn placeholder_index(c: char) -> Option<usize> {
    (c >= PLACEHOLDERS).then(|| (c as u32 - PLACEHOLDERS as u32) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny host: `[[Name]]` and `[[Name|label]]` render as
    /// `[label](https://md/name)`; unrendering turns such links back into
    /// `[[Name]]` (the host's default form for new links).
    fn render(host: &str) -> Rendering {
        let mut r = Rendering::new();
        let mut rest = host;
        while let Some(start) = rest.find("[[") {
            let Some(len) = rest[start..].find("]]") else { break };
            r.push_same(&rest[..start]);
            let link = &rest[start..start + len + 2];
            let inner = &link[2..link.len() - 2];
            let (name, label) = inner.split_once('|').unwrap_or((inner, inner));
            r.push_span(link, &format!("[{label}](https://md/{})", name.to_lowercase()));
            rest = &rest[start + len + 2..];
        }
        r.push_same(rest);
        r
    }

    /// `[label](https://md/name)` → `[[Name]]` (or `[[Name|label]]`).
    fn unrender(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find('[') {
            let tail = &rest[start..];
            let parsed = tail.find("](https://md/").and_then(|mid| {
                let end = tail[mid..].find(')')? + mid;
                Some((&tail[1..mid], &tail[mid + 13..end], end))
            });
            match parsed {
                Some((label, name, end)) => {
                    out.push_str(&rest[..start]);
                    let mut chars = name.chars();
                    let name: String =
                        chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default();
                    if label == name {
                        out.push_str(&format!("[[{name}]]"));
                    } else {
                        out.push_str(&format!("[[{name}|{label}]]"));
                    }
                    rest = &rest[start + end + 1..];
                }
                None => {
                    out.push_str(&rest[..start + 1]);
                    rest = &rest[start + 1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    const NOTE: &str = "# Plans\nSee [[Plans|the plan]] and [[Ideas]].\n\nMore text\nlast line [[Ideas]]\n";

    #[test]
    fn renders_and_checks_parts() {
        let r = render(NOTE);
        assert_eq!(
            r.remote(),
            "# Plans\nSee [the plan](https://md/plans) and [Ideas](https://md/ideas).\n\nMore text\nlast line [Ideas](https://md/ideas)\n"
        );
        assert_eq!(r.spans().len(), 3);
        let again = Rendering::from_parts(r.host().into(), r.remote().into(), r.spans().to_vec()).unwrap();
        assert_eq!(again, r);
        let mut bad = r.spans().to_vec();
        bad.swap(0, 1);
        assert!(Rendering::from_parts(r.host().into(), r.remote().into(), bad).is_err());
        assert!(Rendering::from_parts("a".into(), "b".into(), vec![]).is_err());
    }

    #[test]
    fn unchanged_remote_gives_the_host_text() {
        let r = render(NOTE);
        assert_eq!(r.to_host(r.remote(), |_| panic!("nothing to unrender")), NOTE);
    }

    #[test]
    fn edits_beside_links_keep_them_as_written() {
        let r = render(NOTE);
        // A word changed on a line with two links: both stay as written,
        // alias included.
        let remote = r.remote().replace("See ", "Look at ");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("See ", "Look at "));
        // Typing right after a link.
        let remote = r.remote().replace("(https://md/ideas).", "(https://md/ideas)s.");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("[[Ideas]].", "[[Ideas]]s."));
        // A line elsewhere: unrender sees only that line.
        let mut seen = Vec::new();
        let remote = r.remote().replace("More text", "More words");
        let host = r.to_host(&remote, |t| {
            seen.push(t.to_owned());
            unrender(t)
        });
        assert_eq!(host, NOTE.replace("More text", "More words"));
        assert_eq!(seen, ["More words\n"]);
    }

    #[test]
    fn new_and_changed_links_are_unrendered() {
        let r = render(NOTE);
        // A new link typed in HedgeDoc, which the diff splits in two.
        let remote = r.remote().replace("More text", "More [text](https://md/text)");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("More text", "More [[Text|text]]"));
        // A rendered link edited: its label changed.
        let remote = r.remote().replace("[the plan]", "[our plan]");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("[[Plans|the plan]]", "[[Plans|our plan]]"));
        // A rendered link deleted.
        let remote = r.remote().replace(" and [Ideas](https://md/ideas)", "");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace(" and [[Ideas]]", ""));
    }

    #[test]
    fn lines_added_and_removed() {
        let r = render(NOTE);
        let remote = r.remote().replace("\nMore text\n", "\nNew line\nMore text\n");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("\nMore text\n", "\nNew line\nMore text\n"));
        let remote = r.remote().replace("More text\n", "");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("More text\n", ""));
        // The last line, with a link, removed; and text appended at the end.
        let remote = r.remote().replace("last line [Ideas](https://md/ideas)\n", "");
        assert_eq!(r.to_host(&remote, unrender), NOTE.replace("last line [[Ideas]]\n", ""));
        let remote = format!("{}appended\n", r.remote());
        assert_eq!(r.to_host(&remote, unrender), format!("{NOTE}appended\n"));
        // Everything replaced.
        assert_eq!(r.to_host("fresh [x](https://md/x)", unrender), "fresh [[X|x]]");
        assert_eq!(r.to_host("", unrender), "");
    }

    #[test]
    fn non_ascii_text_and_offsets() {
        let host = "Ünïcödé 🎉 [[Plans]] — ok\nzweite Zeile ✓\n";
        let r = render(host);
        let remote = r.remote().replace("zweite", "dritte");
        assert_eq!(r.to_host(&remote, unrender), host.replace("zweite", "dritte"));
        let remote = r.remote().replace("🎉", "🎈🎈");
        assert_eq!(r.to_host(&remote, unrender), host.replace("🎉", "🎈🎈"));
    }

    #[test]
    fn placeholder_characters_in_the_text_are_not_mistaken() {
        let host = "a \u{100000} [[Plans]]\n";
        let r = render(host);
        let remote = r.remote().replace("a ", "b ");
        // Without placeholders the span is unrendered, which here gives it back.
        assert_eq!(r.to_host(&remote, unrender), host.replace("a ", "b "));
    }

    #[test]
    fn round_trips_any_edit_outside_links() {
        // Every single-character deletion and insertion outside spans comes
        // back as exactly that edit.
        let r = render(NOTE);
        let remote = r.remote();
        let inside = |p: usize| r.spans().iter().any(|s| s.remote.start < p && p < s.remote.end);
        let host_at = |p: usize| r.host_pos(p);
        for (p, c) in remote.char_indices() {
            if inside(p) || inside(p + c.len_utf8()) || r.spans().iter().any(|s| s.remote.contains(&p)) {
                continue;
            }
            let deleted = format!("{}{}", &remote[..p], &remote[p + c.len_utf8()..]);
            let h = host_at(p);
            let expected = format!("{}{}", &NOTE[..h], &NOTE[h + c.len_utf8()..]);
            assert_eq!(r.to_host(&deleted, unrender), expected, "deleting at {p}");
            let inserted = format!("{}x{}", &remote[..p], &remote[p..]);
            let expected = format!("{}x{}", &NOTE[..h], &NOTE[h..]);
            assert_eq!(r.to_host(&inserted, unrender), expected, "inserting at {p}");
        }
    }
}
