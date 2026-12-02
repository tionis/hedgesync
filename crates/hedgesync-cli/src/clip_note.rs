//! A note as a clipboard history: entries under `## ` headings, newest first.
//!
//! ```text
//! # Clipboard
//!
//! Newest first. ...
//!
//! ## 2026-11-16 14:02 · laptop
//!
//! ```
//! copied text
//! ```
//! ```
//!
//! Text is stored in a code fence, so it is kept exactly and can be copied
//! from the browser with one click. Entries written by hand (a heading and
//! plain text, typed on a phone) work too.

use regex::Regex;

pub struct ClipEntry {
    pub label: String,
    pub text: String,
    /// Where the entry starts in the note (its heading line).
    pub start: usize,
}

pub const CLIP_TEMPLATE: &str =
    "# Clipboard\n\nNewest first. To add an entry by hand, write a `## ` heading above the others with the text below it.\n";

/// Byte offsets and labels of lines starting with `## ` outside code fences.
fn entry_headings(doc: &str) -> Vec<(usize, String)> {
    let fence_re = Regex::new(r"^\s*(`{3,}|~{3,})").unwrap();
    let mut out = Vec::new();
    let mut fence: Option<String> = None;
    let mut at = 0;
    for line in doc.split('\n') {
        if let Some(f) = fence_re.captures(line) {
            match &fence {
                None => fence = Some(f[1].to_owned()),
                Some(open) => {
                    let t = line.trim();
                    if t.starts_with(open.as_str()) && t.chars().all(|c| c == '`' || c == '~') {
                        fence = None;
                    }
                }
            }
        } else if fence.is_none() && line.starts_with("##") && line[2..].starts_with(char::is_whitespace) {
            out.push((at, line[2..].trim().to_owned()));
        }
        at += line.len() + 1;
    }
    out
}

/// An entry body's text: unwrapped if it is one code fence, else without
/// the blank lines around it.
fn body_text(body: &str) -> String {
    let trimmed = body.trim_matches('\n');
    // Also drop whitespace-only first and last lines.
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let first = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(lines.len());
    let last = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(first, |i| i + 1);
    let trimmed = lines[first..last.max(first)].join("\n");
    let open = trimmed.split('\n').next().unwrap_or("");
    let fence_len = open.chars().take_while(|c| *c == '`').count().max(open.chars().take_while(|c| *c == '~').count());
    if fence_len >= 3 {
        let fence = &open[..fence_len];
        if let Some(rest) = trimmed.split_once('\n').map(|(_, r)| r) {
            let inner_lines: Vec<&str> = rest.split('\n').collect();
            if let Some((closing, inner)) = inner_lines.split_last() {
                if closing.trim_end_matches([' ', '\t']) == fence && !inner.iter().any(|l| l.trim() == fence) {
                    return inner.join("\n");
                }
            }
        }
    }
    trimmed
}

pub fn parse(doc: &str) -> Vec<ClipEntry> {
    let heads = entry_headings(doc);
    heads
        .iter()
        .enumerate()
        .map(|(i, (at, label))| {
            let end = heads.get(i + 1).map_or(doc.len(), |h| h.0);
            let body_start = doc[*at..].find('\n').map_or(end, |n| (at + n + 1).min(end));
            ClipEntry { label: label.clone(), text: body_text(&doc[body_start..end]), start: *at }
        })
        .collect()
}

/// A fence that the text cannot close.
fn fence_for(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    "`".repeat((longest + 1).max(3))
}

fn ensure_blank_line_end(s: &str) -> String {
    format!("{}\n\n", s.trim_end_matches('\n'))
}

/// Add an entry at the top, keeping at most `keep`. `raw` text (an image)
/// is not fenced, so it renders.
pub fn add_entry(doc: &str, text: &str, label: &str, keep: usize, raw: bool) -> String {
    let entry = if raw {
        format!("## {label}\n\n{text}\n\n")
    } else {
        let fence = fence_for(text);
        format!("## {label}\n\n{fence}\n{text}\n{fence}\n\n")
    };
    let entries = parse(doc);
    let keep = keep.max(1);
    let base =
        if entries.len() >= keep { ensure_blank_line_end(&doc[..entries[keep - 1].start]) } else { doc.to_owned() };
    if let Some(first) = parse(&base).first() {
        return format!("{}{entry}{}", &base[..first.start], &base[first.start..]);
    }
    let head = if base.is_empty() { CLIP_TEMPLATE } else { &base };
    format!("{}{}\n", ensure_blank_line_end(head), entry.trim_end_matches('\n'))
}

/// The image (name, URL) if an entry is just an image.
pub fn image(text: &str) -> Option<(String, String)> {
    let re = Regex::new(r#"^!\[([^\]]*)\]\((\S+?)(?:\s+"[^"]*")?\)$"#).unwrap();
    let c = re.captures(text.trim())?;
    Some((c[1].to_owned(), c[2].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(doc: &str) -> Vec<String> {
        parse(doc).into_iter().map(|e| e.text).collect()
    }

    #[test]
    fn first_entry_and_later_ones() {
        let doc = add_entry("", "first", "a", 50, false);
        assert_eq!(doc, format!("{CLIP_TEMPLATE}\n## a\n\n```\nfirst\n```\n"));
        let doc = add_entry(&doc, "second\nline", "b", 50, false);
        let e = parse(&doc);
        assert_eq!((e[0].label.as_str(), e[0].text.as_str()), ("b", "second\nline"));
        assert_eq!((e[1].label.as_str(), e[1].text.as_str()), ("a", "first"));
    }

    #[test]
    fn kept_exactly() {
        let text = "## not a heading\n```js\nx\n```\n";
        let doc = add_entry("", text, "a", 50, false);
        assert_eq!(texts(&doc), [text]);
    }

    #[test]
    fn by_hand() {
        let doc = format!("{CLIP_TEMPLATE}\n## from my phone\n\nhello there\n\n## a\n\n```\nold\n```\n");
        assert_eq!(texts(&doc), ["hello there", "old"]);
    }

    #[test]
    fn keeps_at_most() {
        let mut doc = String::new();
        for i in 1..=5 {
            doc = add_entry(&doc, &format!("t{i}"), &format!("l{i}"), 3, false);
        }
        assert_eq!(texts(&doc), ["t5", "t4", "t3"]);
        assert!(doc.starts_with(CLIP_TEMPLATE));
        assert_eq!(add_entry("# Mine\n", "x", "a", 50, false), "# Mine\n\n## a\n\n```\nx\n```\n");
    }

    #[test]
    fn images() {
        let doc = add_entry("", "![shot](https://md.example.com/uploads/a.png)", "a", 50, true);
        assert!(doc.contains("## a\n\n![shot](https://md.example.com/uploads/a.png)\n"));
        let e = parse(&doc);
        assert_eq!(image(&e[0].text), Some(("shot".into(), "https://md.example.com/uploads/a.png".into())));
        assert_eq!(image("text with ![x](y) inside"), None);
    }
}
