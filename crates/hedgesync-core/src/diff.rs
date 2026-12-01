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
    let edits = if !mid_a.is_empty() && !mid_b.is_empty() { myers(mid_a, mid_b) } else { None };
    match edits {
        Some(edits) => {
            let (mut ia, mut ib) = (0, 0);
            let mut buf = [0u8; 4];
            for e in edits {
                match e {
                    Edit::Equal => {
                        op.retain(mid_a[ia].len_utf16());
                        ia += 1;
                        ib += 1;
                    }
                    Edit::Delete => {
                        op.delete(mid_a[ia].len_utf16());
                        ia += 1;
                    }
                    Edit::Insert => {
                        op.insert(mid_b[ib].encode_utf8(&mut buf));
                        ib += 1;
                    }
                }
            }
        }
        None => {
            op.delete(units(mid_a));
            op.insert(&mid_b.iter().collect::<String>());
        }
    }
    op.retain(units(&a[a.len() - suffix..]));
    op
}

fn units(chars: &[char]) -> usize {
    chars.iter().map(|c| c.len_utf16()).sum()
}

/// Myers O((N+M)·D). The edit script in forward order, or `None` past budget.
fn myers(a: &[char], b: &[char]) -> Option<Vec<Edit>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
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
    fn retains_unchanged_text() {
        let op = diff("abcdef", "abXdef");
        assert_eq!(op.to_json(), serde_json::json!([2, "X", -1, 3]));
    }
}
