//! A line diff with unified output, for showing what changed between note
//! revisions (the core's diff is character-based, for edits).

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Same,
    Removed,
    Added,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine<'a> {
    pub kind: Kind,
    pub text: &'a str,
}

/// Above this many cells the LCS table is skipped and the middle is shown
/// as replaced.
const MAX_CELLS: usize = 4_000_000;

pub fn diff_lines<'a>(a: &'a str, b: &'a str) -> Vec<DiffLine<'a>> {
    let x: Vec<&str> = a.split('\n').collect();
    let y: Vec<&str> = b.split('\n').collect();
    let mut start = 0;
    while start < x.len() && start < y.len() && x[start] == y[start] {
        start += 1;
    }
    let (mut end_x, mut end_y) = (x.len(), y.len());
    while end_x > start && end_y > start && x[end_x - 1] == y[end_y - 1] {
        end_x -= 1;
        end_y -= 1;
    }
    let line = |kind, text| DiffLine { kind, text };
    let mut out: Vec<DiffLine> = x[..start].iter().map(|t| line(Kind::Same, *t)).collect();
    let (mx, my) = (&x[start..end_x], &y[start..end_y]);
    let (n, m) = (mx.len(), my.len());
    if n * m > MAX_CELLS {
        out.extend(mx.iter().map(|t| line(Kind::Removed, *t)));
        out.extend(my.iter().map(|t| line(Kind::Added, *t)));
    } else {
        // lcs[i][j]: LCS length of mx[i..] and my[j..], row-major.
        let w = m + 1;
        let mut lcs = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * w + j] = if mx[i] == my[j] {
                    lcs[(i + 1) * w + j + 1] + 1
                } else {
                    lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if mx[i] == my[j] {
                out.push(line(Kind::Same, mx[i]));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
                out.push(line(Kind::Removed, mx[i]));
                i += 1;
            } else {
                out.push(line(Kind::Added, my[j]));
                j += 1;
            }
        }
        out.extend(mx[i..].iter().map(|t| line(Kind::Removed, *t)));
        out.extend(my[j..].iter().map(|t| line(Kind::Added, *t)));
    }
    out.extend(x[end_x..].iter().map(|t| line(Kind::Same, *t)));
    out
}

pub struct Hunk<'a> {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<DiffLine<'a>>,
}

impl Hunk<'_> {
    pub fn header(&self) -> String {
        format!("@@ -{},{} +{},{} @@", self.old_start, self.old_lines, self.new_start, self.new_lines)
    }

    pub fn to_json(&self) -> Value {
        let lines: Vec<Value> =
            self.lines.iter().map(|l| json!({ "type": prefix(l.kind).to_string(), "text": l.text })).collect();
        json!({
            "oldStart": self.old_start, "oldLines": self.old_lines,
            "newStart": self.new_start, "newLines": self.new_lines, "lines": lines,
        })
    }
}

pub fn prefix(kind: Kind) -> char {
    match kind {
        Kind::Same => ' ',
        Kind::Removed => '-',
        Kind::Added => '+',
    }
}

/// Group a diff into hunks with `context` unchanged lines around changes.
pub fn hunks<'a>(diff: &[DiffLine<'a>], context: usize) -> Vec<Hunk<'a>> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (i, _) in diff.iter().enumerate().filter(|(_, d)| d.kind != Kind::Same) {
        let (from, to) = (i.saturating_sub(context), (i + context).min(diff.len() - 1));
        match ranges.last_mut() {
            Some(last) if from <= last.1 + 1 => last.1 = last.1.max(to),
            _ => ranges.push((from, to)),
        }
    }
    // 1-based line numbers before each diff index.
    let (mut old_at, mut new_at) = (Vec::with_capacity(diff.len()), Vec::with_capacity(diff.len()));
    let (mut o, mut n) = (1, 1);
    for d in diff {
        old_at.push(o);
        new_at.push(n);
        if d.kind != Kind::Added {
            o += 1;
        }
        if d.kind != Kind::Removed {
            n += 1;
        }
    }
    ranges
        .into_iter()
        .map(|(from, to)| {
            let lines = diff[from..=to].to_vec();
            Hunk {
                old_start: old_at[from],
                old_lines: lines.iter().filter(|l| l.kind != Kind::Added).count(),
                new_start: new_at[from],
                new_lines: lines.iter().filter(|l| l.kind != Kind::Removed).count(),
                lines,
            }
        })
        .collect()
}

/// Lines added and removed.
pub fn stat(diff: &[DiffLine]) -> (usize, usize) {
    let added = diff.iter().filter(|d| d.kind == Kind::Added).count();
    let removed = diff.iter().filter(|d| d.kind == Kind::Removed).count();
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_hunks() {
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10";
        let b = "1\n2\nthree\n4\n5\n6\n7\n8\n9\n10\n11";
        let d = diff_lines(a, b);
        assert_eq!(stat(&d), (2, 1));
        let h = hunks(&d, 1);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].header(), "@@ -2,3 +2,3 @@");
        let text: Vec<String> = h[0].lines.iter().map(|l| format!("{}{}", prefix(l.kind), l.text)).collect();
        assert_eq!(text, [" 2", "-3", "+three", " 4"]);
        assert_eq!(h[1].header(), "@@ -10,1 +10,2 @@");
        assert!(hunks(&diff_lines("same", "same"), 3).is_empty());
    }
}
