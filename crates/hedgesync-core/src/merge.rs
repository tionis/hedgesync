//! Conditional writes as pure functions. A route knows the text it last
//! synced (the base) and the text it wants now (local); the note has moved
//! on to `current`. These decide what to send without touching a session.

use std::ops::Range;

use crate::diff::diff;
use crate::operation::{Op, OtError, TextOperation};
use crate::text::{byte_index, utf16_len};

/// The unit in which [`merge_with`] decides that both sides changed the same
/// passage. The merged text is the same for every unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Granularity {
    /// Changes conflict when they overlap or touch. Suits live editing.
    #[default]
    Char,
    /// Each change widens to the words it touches; a word is a run of
    /// alphanumeric characters or `_` (`char::is_alphanumeric`, not the
    /// Unicode word-boundary rules). Widened changes conflict when they
    /// overlap or touch.
    Word,
    /// Each change widens to whole lines, newline included, and changes
    /// conflict when they share a line, as in Git. An insertion at a line
    /// start belongs to that line only; one at the very end of the text to
    /// the last line. Changes on adjacent lines don't conflict.
    Line,
}

/// The result of merging a local change into the note's current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    /// The operation to send, against `current`. A no-op when there is nothing to send.
    pub operation: TextOperation,
    /// The note's text once the operation is applied.
    pub text: String,
    /// True when `text` differs from `local`: others' changes since the base
    /// were kept and the caller should take `text` as its new base and file.
    pub merged_others: bool,
    /// Passages of `base` (byte ranges) that both sides changed, judged in
    /// the [`Granularity`] given to [`merge_with`] ([`Granularity::Char`] for
    /// [`merge`]): each range is the union of a local and a remote change,
    /// widened to that unit, that collide. The merge still interleaves such
    /// edits; a route that must not write mixed text stops when this is not
    /// empty. Sorted, disjoint.
    pub conflicts: Vec<Range<usize>>,
    conflicts_utf16: Vec<Range<usize>>,
}

impl Merge {
    /// [`Merge::conflicts`] in UTF-16 code units, for JavaScript hosts.
    pub fn conflict_ranges_utf16(&self) -> Vec<Range<usize>> {
        self.conflicts_utf16.clone()
    }
}

/// Apply base → local onto `current`, keeping changes others made since the
/// base. Concurrent inserts at one position put the local text first.
/// Conflicts are judged by character; see [`merge_with`].
pub fn merge(base: &str, local: &str, current: &str) -> Result<Merge, OtError> {
    merge_with(base, local, current, Granularity::Char)
}

/// [`merge`], with conflicts judged in the given unit.
pub fn merge_with(base: &str, local: &str, current: &str, unit: Granularity) -> Result<Merge, OtError> {
    let mine = diff(base, local);
    let theirs = diff(base, current);
    let (operation, _) = TextOperation::transform(&mine, &theirs)?;
    let text = operation.apply(current)?;
    let merged_others = text != local;
    let side = |op: &TextOperation| -> Vec<Range<usize>> {
        changed_ranges(op).into_iter().map(|r| widen(base, to_bytes(base, r), unit)).collect()
    };
    let conflicts = overlaps(&side(&mine), &side(&theirs), unit);
    let conflicts_utf16 =
        conflicts.iter().map(|r| utf16_len(&base[..r.start])..utf16_len(&base[..r.end])).collect();
    Ok(Merge { operation, text, merged_others, conflicts, conflicts_utf16 })
}

/// The base ranges (UTF-16 units) an operation changes: deletions as their
/// span, insertions as an empty range at their position. Touching changes
/// are joined.
fn changed_ranges(op: &TextOperation) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut pos = 0;
    for o in op.ops() {
        let r = match o {
            Op::Retain(n) => {
                pos += n;
                continue;
            }
            Op::Insert(_) => pos..pos,
            Op::Delete(n) => {
                pos += n;
                pos - n..pos
            }
        };
        match ranges.last_mut() {
            Some(last) if last.end >= r.start => last.end = last.end.max(r.end),
            _ => ranges.push(r),
        }
    }
    ranges
}

/// A byte range of `base` widened to the unit's boundaries.
fn widen(base: &str, r: Range<usize>, unit: Granularity) -> Range<usize> {
    match unit {
        Granularity::Char => r,
        Granularity::Word => {
            let is_word = |c: char| c.is_alphanumeric() || c == '_';
            let start = base[..r.start]
                .char_indices()
                .rev()
                .take_while(|(_, c)| is_word(*c))
                .last()
                .map_or(r.start, |(i, _)| i);
            let end = r.end
                + base[r.end..].chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum::<usize>();
            start..end
        }
        Granularity::Line => {
            let line_start = |p: usize| base[..p].rfind('\n').map_or(0, |i| i + 1);
            let line_end = |p: usize| base[p..].find('\n').map_or(base.len(), |i| p + i + 1);
            if base.is_empty() {
                return 0..0;
            }
            // The byte of base the change sits on: for an insertion, the
            // line it starts (the last line at the very end); for a
            // deletion, its first and last bytes.
            let (first, last) = if r.start == r.end {
                let p = if r.start == base.len() { r.start - 1 } else { r.start };
                (p, p)
            } else {
                (r.start, r.end - 1)
            };
            line_start(first)..line_end(last)
        }
    }
}

/// Unions of every pair of changes, one from each side, that collide:
/// overlap or touch, or for lines, share a line.
fn overlaps(mine: &[Range<usize>], theirs: &[Range<usize>], unit: Granularity) -> Vec<Range<usize>> {
    let collide = |a: &Range<usize>, b: &Range<usize>| match unit {
        Granularity::Line => (a.start < b.end && b.start < a.end) || a == b,
        _ => a.start <= b.end && b.start <= a.end,
    };
    let mut hits: Vec<Range<usize>> = Vec::new();
    for a in mine {
        for b in theirs {
            if collide(a, b) {
                hits.push(a.start.min(b.start)..a.end.max(b.end));
            }
        }
    }
    hits.sort_by_key(|r| (r.start, r.end));
    let mut joined: Vec<Range<usize>> = Vec::new();
    for r in hits {
        match joined.last_mut() {
            Some(last) if last.end >= r.start => last.end = last.end.max(r.end),
            _ => joined.push(r),
        }
    }
    joined
}

fn to_bytes(base: &str, r: Range<usize>) -> Range<usize> {
    // Diff ranges never split a surrogate pair, so these always resolve.
    let start = byte_index(base, r.start).unwrap_or(base.len());
    let end = byte_index(base, r.end).unwrap_or(base.len());
    start..end
}

/// The strict form: the operation turning `current` into `local`, only when
/// nobody changed the note since the base. `None` means a conflict.
pub fn replace_if_unchanged(base: &str, local: &str, current: &str) -> Option<TextOperation> {
    (current == base).then(|| diff(current, local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_sides() {
        let m = merge("one\ntwo\nthree\n", "one\nTWO\nthree\n", "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(m.text, "one\nTWO\nthree\nfour\n");
        assert!(m.merged_others);
        assert_eq!(m.operation.apply("one\ntwo\nthree\nfour\n").unwrap(), m.text);
    }

    #[test]
    fn unchanged_remote_gives_local() {
        let m = merge("abc", "abXc", "abc").unwrap();
        assert_eq!(m.text, "abXc");
        assert!(!m.merged_others);
    }

    #[test]
    fn nothing_to_send() {
        let m = merge("abc", "abc", "abcd").unwrap();
        assert!(m.operation.is_noop());
        assert_eq!(m.text, "abcd");
    }

    #[test]
    fn disjoint_edits_do_not_conflict() {
        let m = merge("one\ntwo\nthree\n", "one\nTWO\nthree\n", "one\ntwo\nthree\nfour\n").unwrap();
        assert!(m.conflicts.is_empty(), "{:?}", m.conflicts);
        let m = merge("alpha beta gamma", "ALPHA beta gamma", "alpha beta GAMMA").unwrap();
        assert!(m.conflicts.is_empty(), "{:?}", m.conflicts);
    }

    #[test]
    fn same_word_edits_conflict() {
        let base = "one two three";
        let m = merge(base, "one TWO three", "one 2 three").unwrap();
        assert_eq!(m.conflicts.len(), 1);
        assert_eq!(&base[m.conflicts[0].clone()], "two");
    }

    #[test]
    fn inserts_at_one_position_conflict() {
        let base = "ab";
        let m = merge(base, "aXb", "aYb").unwrap();
        assert_eq!(m.conflicts, vec![1..1]);
        assert_eq!(m.text, "aXYb");
    }

    #[test]
    fn delete_spanning_the_other_edit_conflicts() {
        let base = "keep this sentence here";
        let m = merge(base, "keep here", "keep this long sentence here").unwrap();
        assert_eq!(m.conflicts.len(), 1);
        assert!(base[m.conflicts[0].clone()].contains("this"), "{:?}", m.conflicts);
    }

    #[test]
    fn conflict_ranges_are_byte_offsets() {
        let base = "😀 two";
        let m = merge(base, "😀 TWO", "😀 2").unwrap();
        assert_eq!(&base[m.conflicts[0].clone()], "two");
    }

    fn conflicts(base: &str, local: &str, current: &str, unit: Granularity) -> Vec<String> {
        let m = merge_with(base, local, current, unit).unwrap();
        // The merge itself never depends on the unit.
        assert_eq!(m.text, merge(base, local, current).unwrap().text);
        m.conflicts.iter().map(|r| base[r.clone()].to_owned()).collect()
    }

    #[test]
    fn same_word_different_letters() {
        let base = "one two three\n";
        let (local, current) = ("one Two three\n", "one twO three\n");
        assert!(conflicts(base, local, current, Granularity::Char).is_empty());
        assert_eq!(conflicts(base, local, current, Granularity::Word), ["two"]);
        assert_eq!(conflicts(base, local, current, Granularity::Line), ["one two three\n"]);
    }

    #[test]
    fn adjacent_lines_do_not_conflict_by_line() {
        let base = "a\nb\nc\n";
        assert!(conflicts(base, "A\nb\nc\n", "a\nB\nc\n", Granularity::Line).is_empty());
        assert!(conflicts(base, "a\nb\nC\n", "a\nB\nc\n", Granularity::Line).is_empty());
    }

    #[test]
    fn insertion_between_lines_the_other_side_changed() {
        let base = "a\nb\n";
        let local = "a\nX\nb\n"; // inserted at the start of line "b"
        let current = "A\nB\n";
        // The insertion collides with the change to "b"; the change to "a" is separate.
        assert_eq!(conflicts(base, local, current, Granularity::Line), ["b\n"]);
        // Only the line it starts counts: changing "a" alone doesn't collide.
        assert!(conflicts(base, local, "A\nb\n", Granularity::Line).is_empty());
    }

    #[test]
    fn insertion_at_the_end_touches_the_last_line() {
        let base = "a\nlast";
        assert_eq!(conflicts(base, "a\nlast!", "a\nLAST", Granularity::Line), ["last"]);
        let base = "a\nlast\n";
        assert_eq!(conflicts(base, "a\nlast\nmore\n", "a\nLAST\n", Granularity::Line), ["last\n"]);
    }

    #[test]
    fn empty_base_conflicts_by_line_when_both_write() {
        assert_eq!(conflicts("", "x", "y", Granularity::Line), [""]);
    }

    #[test]
    fn strict_refuses_on_divergence() {
        assert!(replace_if_unchanged("a", "b", "a").is_some());
        assert!(replace_if_unchanged("a", "b", "c").is_none());
    }
}
