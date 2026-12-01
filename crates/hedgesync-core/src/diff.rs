//! Character diff to a [`TextOperation`]. Works on Unicode scalar values, so
//! it never splits a surrogate pair; lengths in the result are UTF-16 units.
//! Deterministic: the same inputs always give the same operation.

use std::collections::HashMap;

use crate::operation::TextOperation;
use crate::text::utf16_len;

/// Budget on (middle length × edit distance) before falling back to a coarse
/// replace of the changed middle. Same limits as the TypeScript client.
const MAX_WORK: usize = 50_000_000;
const MAX_EDIT_DISTANCE: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Equal,
    Delete,
    Insert,
}

/// An operation turning `a` into `b` that retains unchanged text, so
/// concurrent edits inside it survive a transform.
///
/// Strips the common prefix and suffix, then diffs the middle by lines and
/// refines each changed run of lines by characters. A change within one line
/// is diffed by characters directly. Each Myers pass has a work budget; past
/// it, that part becomes one coarse replace.
pub fn diff(a: &str, b: &str) -> TextOperation {
    let mut op = TextOperation::new();
    if a == b {
        op.retain(utf16_len(a));
        return op;
    }
    // The common prefix and suffix, compared as bytes and moved to character
    // boundaries; only the changed middle is diffed.
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut prefix = ab.iter().zip(bb).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let max_suffix = ab.len().min(bb.len()) - prefix;
    let mut suffix = ab.iter().rev().zip(bb.iter().rev()).take(max_suffix).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(ab.len() - suffix) {
        suffix -= 1;
    }
    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];

    op.retain(utf16_len(&a[..prefix]));
    if mid_a.contains('\n') || mid_b.contains('\n') {
        diff_lines(&mut op, mid_a, mid_b);
    } else {
        diff_chars(&mut op, mid_a, mid_b);
    }
    op.retain(utf16_len(&a[a.len() - suffix..]));
    op
}

/// How far Myers may search: the edit distance limit, and the work budget
/// spread over the text's size (`size`, in characters or bytes), so large
/// texts give up early instead of searching long for a fine-grained diff.
fn max_distance(len: usize, size: usize) -> usize {
    len.min(MAX_EDIT_DISTANCE).min(MAX_WORK / size.max(1))
}

/// Diff whole lines (as numeric IDs, so comparing them is cheap), then
/// refine each run of changed lines by characters.
fn diff_lines(op: &mut TextOperation, a: &str, b: &str) {
    let (la, lb): (Vec<&str>, Vec<&str>) = (a.split_inclusive('\n').collect(), b.split_inclusive('\n').collect());
    let mut ids = HashMap::new();
    let ia = intern(&mut ids, &la);
    let ib = intern(&mut ids, &lb);
    let Some(edits) = myers(&ia, &ib, max_distance(ia.len() + ib.len(), a.len() + b.len())) else {
        return replace(op, a, b);
    };
    // Each run of deleted/inserted lines between equal lines is one hunk; the
    // deleted lines are contiguous in `a`, the inserted ones in `b`.
    let (mut pos_a, mut pos_b) = (0, 0);
    let (mut hunk_a, mut hunk_b) = (0, 0);
    let (mut x, mut y) = (0, 0);
    for e in edits {
        match e {
            Edit::Equal => {
                if hunk_a < pos_a || hunk_b < pos_b {
                    diff_chars(op, &a[hunk_a..pos_a], &b[hunk_b..pos_b]);
                }
                op.retain(utf16_len(la[x]));
                pos_a += la[x].len();
                pos_b += lb[y].len();
                (hunk_a, hunk_b) = (pos_a, pos_b);
                x += 1;
                y += 1;
            }
            Edit::Delete => {
                pos_a += la[x].len();
                x += 1;
            }
            Edit::Insert => {
                pos_b += lb[y].len();
                y += 1;
            }
        }
    }
    if hunk_a < pos_a || hunk_b < pos_b {
        diff_chars(op, &a[hunk_a..pos_a], &b[hunk_b..pos_b]);
    }
}

/// Number each distinct line, so equal lines get equal IDs.
fn intern<'a>(ids: &mut HashMap<&'a str, u32>, lines: &[&'a str]) -> Vec<u32> {
    lines
        .iter()
        .map(|l| {
            let next = ids.len() as u32;
            *ids.entry(l).or_insert(next)
        })
        .collect()
}

fn diff_chars(op: &mut TextOperation, a: &str, b: &str) {
    if a.is_empty() || b.is_empty() {
        return replace(op, a, b);
    }
    let (ca, cb): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let Some(edits) = myers(&ca, &cb, max_distance(ca.len() + cb.len(), ca.len() + cb.len())) else {
        return replace(op, a, b);
    };
    let (mut x, mut y) = (0, 0);
    let mut buf = [0u8; 4];
    for e in edits {
        match e {
            Edit::Equal => {
                op.retain(ca[x].len_utf16());
                x += 1;
                y += 1;
            }
            Edit::Delete => {
                op.delete(ca[x].len_utf16());
                x += 1;
            }
            Edit::Insert => {
                op.insert(cb[y].encode_utf8(&mut buf));
                y += 1;
            }
        }
    }
}

fn replace(op: &mut TextOperation, a: &str, b: &str) {
    op.delete(utf16_len(a));
    op.insert(b);
}

/// Myers O((N+M)·D): the edit script in forward order, or `None` when the
/// edit distance exceeds `max_d`. A first pass without history finds the
/// distance in O(D) memory, so giving up costs no allocation; the second
/// keeps only the live diagonals of each step (O(D²) in total).
fn myers<T: PartialEq>(a: &[T], b: &[T], max_d: usize) -> Option<Vec<Edit>> {
    if a.is_empty() && b.is_empty() {
        return Some(Vec::new());
    }
    if max_d == 0 {
        return None;
    }
    let d_end = search(a, b, max_d, |_, _| {})?;
    let mut trace: Vec<Vec<isize>> = Vec::with_capacity(d_end + 1);
    search(a, b, d_end, |d, v| trace.push(v[(v.len() / 2 - d)..=(v.len() / 2 + d)].to_vec()));
    Some(backtrack(&trace, a.len() as isize, b.len() as isize, d_end as isize))
}

/// The forward search; `record(d, v)` sees the furthest-reaching x per
/// diagonal (indexed from the middle of `v`) before step `d`.
fn search<T: PartialEq>(a: &[T], b: &[T], max_d: usize, mut record: impl FnMut(usize, &[isize])) -> Option<usize> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let offset = max_d as isize + 1;
    let mut v = vec![0isize; 2 * max_d + 3];
    let idx = |k: isize| (offset + k) as usize;
    for d in 0..=max_d as isize {
        record(d as usize, &v);
        let mut k = -d;
        while k <= d {
            let mut x =
                if k == -d || (k != d && v[idx(k - 1)] < v[idx(k + 1)]) { v[idx(k + 1)] } else { v[idx(k - 1)] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx(k)] = x;
            if x >= n && y >= m {
                return Some(d as usize);
            }
            k += 2;
        }
    }
    None
}

/// Walk the recorded steps back from the end; `trace[d][k + d]` is diagonal
/// k's x before step d.
fn backtrack(trace: &[Vec<isize>], n: isize, m: isize, d_end: isize) -> Vec<Edit> {
    let mut edits = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=d_end).rev() {
        let v = &trace[d as usize];
        let at = |k: isize| v[(k + d) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
        let prev_x = if d == 0 { 0 } else { at(prev_k) };
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            edits.push(Edit::Equal);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            edits.push(if x == prev_x { Edit::Insert } else { Edit::Delete });
        }
        x = prev_x;
        y = prev_y;
    }
    edits.reverse();
    edits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(a: &str, b: &str) {
        let op = diff(a, b);
        assert_eq!(op.apply(a).unwrap(), b, "{a:?} -> {b:?}: {:?}", op.ops());
    }

    #[test]
    fn diffs_roundtrip() {
        roundtrip("", "");
        roundtrip("", "abc");
        roundtrip("abc", "");
        roundtrip("hello world", "hello brave new world");
        roundtrip("the quick brown fox", "the slow brown cat");
        roundtrip("a😀b", "a😁b");
        roundtrip("😀😀", "😀x😀");
        roundtrip("line1\nline2\nline3", "line1\nline2 changed\nline3\nline4");
    }

    #[test]
    fn multiline_roundtrip() {
        roundtrip("a\nb\nc\n", "a\nB\nc\nd\n");
        roundtrip("a\nb\nc", "x\na\nc");
        roundtrip("one\ntwo\n", "");
        roundtrip("", "one\ntwo\n");
        roundtrip("keep\nold line\nkeep\n", "keep\nnew line\nkeep\n");
    }

    #[test]
    fn refines_changed_lines_by_characters() {
        let op = diff("keep\nold line\nkeep\n", "keep\nnew line\nkeep\n");
        // Only "old" -> "new" changes; " line" and the newlines are retained.
        assert_eq!(op.apply("keep\nold line\nkeep\n").unwrap(), "keep\nnew line\nkeep\n");
        let deleted: usize =
            op.ops().iter().map(|o| if let crate::operation::Op::Delete(n) = o { *n } else { 0 }).sum();
        assert!(deleted <= 3, "{:?}", op.ops());
    }

    #[test]
    fn large_rewrite_is_fast() {
        // About 1 MB, every line changed: the line pass gives up quickly and
        // falls back to coarse replaces instead of a huge character diff.
        let a: String = (0..40_000).map(|i| format!("line number {i} of the old note\n")).collect();
        let b: String = (0..40_000).map(|i| format!("row {i} in a rewritten note!\n")).collect();
        let started = std::time::Instant::now();
        let op = diff(&a, &b);
        assert_eq!(op.apply(&a).unwrap(), b);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[test]
    fn every_line_changed_gives_up_quickly() {
        // 3000 lines (~170 KB), each changed: the line pass must not search
        // its whole budget (or allocate per step) before replacing.
        let a: String = (0..3000).map(|i| format!("Line {i}: text with ümlauts and 😀, item {}.\n", i * 7)).collect();
        let b = a.replace("item", "entry");
        let started = std::time::Instant::now();
        let op = diff(&a, &b);
        assert_eq!(op.apply(&a).unwrap(), b);
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "{:?}", started.elapsed());
    }

    #[test]
    fn random_edits_roundtrip() {
        // Deterministic pseudo-random texts and edits over an alphabet with
        // multibyte characters and newlines.
        let alphabet: Vec<char> = "ab\n ä€😀\n".chars().collect();
        let mut seed = 0x2545_f491_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..500 {
            let a: String = (0..next(60)).map(|_| alphabet[next(alphabet.len())]).collect();
            let mut b: Vec<char> = a.chars().collect();
            for _ in 0..next(6) {
                let at = next(b.len() + 1);
                match next(3) {
                    0 if at < b.len() => {
                        b.remove(at);
                    }
                    1 if at < b.len() => b[at] = alphabet[next(alphabet.len())],
                    _ => b.insert(at, alphabet[next(alphabet.len())]),
                }
            }
            roundtrip(&a, &b.into_iter().collect::<String>());
        }
    }

    #[test]
    fn multibyte_prefix_and_suffix() {
        // Byte-wise prefix/suffix scans must stop on character boundaries.
        roundtrip("xä", "xö");
        roundtrip("äx", "öx");
        roundtrip("😀a😀", "😁a😁");
        roundtrip("a€b", "a₤b");
        roundtrip("ö\nä\n", "ö\nü\n");
    }

    #[test]
    fn retains_unchanged_text() {
        let op = diff("abcdef", "abXdef");
        assert_eq!(op.to_json(), serde_json::json!([2, "X", -1, 3]));
    }
}
