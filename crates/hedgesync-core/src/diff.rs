//! Character diff to a [`TextOperation`]. Works on Unicode scalar values, so
//! it never splits a surrogate pair; lengths in the result are UTF-16 units.
//! Deterministic: the same inputs always give the same operation.

use crate::operation::TextOperation;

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
        op.retain(crate::text::utf16_len(a));
        return op;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let max_suffix = a.len().min(b.len()) - prefix;
    let suffix = a.iter().rev().zip(b.iter().rev()).take(max_suffix).take_while(|(x, y)| x == y).count();
    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];

    op.retain(units(&a[..prefix]));
    if mid_a.contains(&'\n') || mid_b.contains(&'\n') {
        diff_lines(&mut op, mid_a, mid_b);
    } else {
        diff_chars(&mut op, mid_a, mid_b);
    }
    op.retain(units(&a[a.len() - suffix..]));
    op
}

/// Lines with their terminating newline.
fn lines(text: &[char]) -> Vec<&[char]> {
    text.split_inclusive(|c| *c == '\n').collect()
}

fn diff_lines(op: &mut TextOperation, a: &[char], b: &[char]) {
    let (la, lb) = (lines(a), lines(b));
    let Some(edits) = myers(&la, &lb) else {
        return replace(op, a, b);
    };
    // Walk the line script; each run of deleted/inserted lines between equal
    // lines is one hunk, refined by characters.
    let (mut ia, mut ib) = (0, 0);
    let (mut hunk_a, mut hunk_b): (Vec<char>, Vec<char>) = (Vec::new(), Vec::new());
    let flush = |op: &mut TextOperation, ha: &mut Vec<char>, hb: &mut Vec<char>| {
        if !ha.is_empty() || !hb.is_empty() {
            diff_chars(op, ha, hb);
            ha.clear();
            hb.clear();
        }
    };
    for e in edits {
        match e {
            Edit::Equal => {
                flush(op, &mut hunk_a, &mut hunk_b);
                op.retain(units(la[ia]));
                ia += 1;
                ib += 1;
            }
            Edit::Delete => {
                hunk_a.extend_from_slice(la[ia]);
                ia += 1;
            }
            Edit::Insert => {
                hunk_b.extend_from_slice(lb[ib]);
                ib += 1;
            }
        }
    }
    flush(op, &mut hunk_a, &mut hunk_b);
}

fn diff_chars(op: &mut TextOperation, a: &[char], b: &[char]) {
    let edits = if !a.is_empty() && !b.is_empty() { myers(a, b) } else { None };
    let Some(edits) = edits else {
        return replace(op, a, b);
    };
    let (mut ia, mut ib) = (0, 0);
    let mut buf = [0u8; 4];
    for e in edits {
        match e {
            Edit::Equal => {
                op.retain(a[ia].len_utf16());
                ia += 1;
                ib += 1;
            }
            Edit::Delete => {
                op.delete(a[ia].len_utf16());
                ia += 1;
            }
            Edit::Insert => {
                op.insert(b[ib].encode_utf8(&mut buf));
                ib += 1;
            }
        }
    }
}

fn replace(op: &mut TextOperation, a: &[char], b: &[char]) {
    op.delete(units(a));
    op.insert(&b.iter().collect::<String>());
}

fn units(chars: &[char]) -> usize {
    chars.iter().map(|c| c.len_utf16()).sum()
}

/// Myers O((N+M)·D). The edit script in forward order, or `None` past budget.
fn myers<T: PartialEq>(a: &[T], b: &[T]) -> Option<Vec<Edit>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n + m == 0 {
        return Some(Vec::new());
    }
    let max_d = (a.len() + b.len()).min(MAX_EDIT_DISTANCE).min(MAX_WORK / (a.len() + b.len())) as isize;
    if max_d < 1 {
        return None;
    }
    let offset = max_d + 1;
    let mut v = vec![0isize; (2 * max_d + 3) as usize];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max_d {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = |k: isize| (offset + k) as usize;
            let mut x = if k == -d || (k != d && v[idx(k - 1)] < v[idx(k + 1)]) {
                v[idx(k + 1)]
            } else {
                v[idx(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx(k)] = x;
            if x >= n && y >= m {
                return Some(backtrack(&trace, offset, n, m, d));
            }
            k += 2;
        }
    }
    None
}

fn backtrack(trace: &[Vec<isize>], offset: isize, n: isize, m: isize, d_end: isize) -> Vec<Edit> {
    let mut edits = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=d_end).rev() {
        let v = &trace[d as usize];
        let idx = |k: isize| (offset + k) as usize;
        let k = x - y;
        let prev_k = if k == -d || (k != d && v[idx(k - 1)] < v[idx(k + 1)]) { k + 1 } else { k - 1 };
        let prev_x = v[idx(prev_k)];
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
        let deleted: usize = op.ops().iter().map(|o| if let crate::operation::Op::Delete(n) = o { *n } else { 0 }).sum();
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
    fn retains_unchanged_text() {
        let op = diff("abcdef", "abXdef");
        assert_eq!(op.to_json(), serde_json::json!([2, "X", -1, 3]));
    }
}
