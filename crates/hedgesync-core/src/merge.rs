//! Conditional writes as pure functions. A route knows the text it last
//! synced (the base) and the text it wants now (local); the note has moved
//! on to `current`. These decide what to send without touching a session.

use std::ops::Range;

use crate::diff::diff;
use crate::operation::{Op, OtError, TextOperation};
use crate::text::byte_index;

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
    /// Passages of `base` (byte ranges) that both sides changed: their
    /// changes overlap or touch, including two insertions at one position.
    /// The merge interleaves such edits by character, which suits live
    /// typing; a route that must not write mixed text stops when this is
    /// not empty. Sorted, disjoint.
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
pub fn merge(base: &str, local: &str, current: &str) -> Result<Merge, OtError> {
    let mine = diff(base, local);
    let theirs = diff(base, current);
    let (operation, _) = TextOperation::transform(&mine, &theirs)?;
    let text = operation.apply(current)?;
    let merged_others = text != local;
    let conflicts_utf16 = overlaps(&changed_ranges(&mine), &changed_ranges(&theirs));
    let conflicts = conflicts_utf16.iter().map(|r| to_bytes(base, r.clone())).collect();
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

/// Unions of every pair of ranges, one from each side, that overlap or touch.
fn overlaps(mine: &[Range<usize>], theirs: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut hits: Vec<Range<usize>> = Vec::new();
    for a in mine {
        for b in theirs {
            if a.start <= b.end && b.start <= a.end {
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

    #[test]
    fn strict_refuses_on_divergence() {
        assert!(replace_if_unchanged("a", "b", "a").is_some());
        assert!(replace_if_unchanged("a", "b", "c").is_none());
    }
}
