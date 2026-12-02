//! Sections of a Markdown note: a heading and everything up to the next
//! heading of the same or a higher level. Headings in code fences don't count.

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The heading's text, as written.
    pub heading: String,
    pub level: usize,
    /// Where the heading line starts.
    pub start: usize,
    /// Where the content starts (after the heading line).
    pub body_start: usize,
    /// Where the section ends: the next heading of the same or a higher
    /// level, or the end.
    pub end: usize,
}

pub fn sections(doc: &str) -> Vec<Section> {
    let fence_re = Regex::new(r"^\s*(`{3,}|~{3,})").unwrap();
    let heading_re = Regex::new(r"^(#{1,6})\s+(.*?)\s*#*\s*$").unwrap();
    let mut heads: Vec<Section> = Vec::new();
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
        } else if fence.is_none() {
            if let Some(h) = heading_re.captures(line) {
                heads.push(Section {
                    heading: h[2].to_owned(),
                    level: h[1].len(),
                    start: at,
                    body_start: (at + line.len() + 1).min(doc.len()),
                    end: doc.len(),
                });
            }
        }
        at += line.len() + 1;
    }
    for i in 0..heads.len() {
        if let Some(next) = heads[i + 1..].iter().find(|n| n.level <= heads[i].level) {
            heads[i].end = next.start;
        }
    }
    heads
}

/// The first section whose heading matches (case-insensitive, exact text).
pub fn find(doc: &str, heading: &str) -> Option<Section> {
    let wanted = heading.trim().to_lowercase();
    sections(doc).into_iter().find(|s| s.heading.to_lowercase() == wanted)
}

/// Where to append to a section: after its last non-blank content, before
/// the blank lines that separate it from the next heading.
pub fn append_point(doc: &str, s: &Section) -> usize {
    let mut end = s.end;
    while end > s.body_start && doc.as_bytes()[end - 1] == b'\n' {
        end -= 1;
    }
    end
}

/// `doc` with `text` added as new lines at the end of the section.
pub fn append(doc: &str, s: &Section, text: &str) -> String {
    let at = append_point(doc, s);
    // An empty section gets a blank line under its heading.
    let lead = if at == s.body_start {
        if at > 0 && doc.as_bytes()[at - 1] == b'\n' {
            "\n"
        } else {
            "\n\n"
        }
    } else {
        "\n"
    };
    // Keep a newline before a following heading.
    let after = if at < doc.len() && doc.as_bytes()[at] != b'\n' { "\n" } else { "" };
    format!("{}{lead}{}{after}{}", &doc[..at], text.trim_end_matches('\n'), &doc[at..])
}

/// `doc` with the section's content replaced (the heading stays).
pub fn replace(doc: &str, s: &Section, text: &str) -> String {
    let tail = if s.end < doc.len() { "\n\n" } else { "\n" };
    let head = &doc[..s.body_start];
    let nl = if head.ends_with('\n') { "" } else { "\n" };
    format!("{head}{nl}\n{}{tail}{}", text.trim_end_matches('\n'), &doc[s.end..])
}

/// `doc` with `text` as new lines at the start of the section's content.
pub fn prepend(doc: &str, s: &Section, text: &str) -> String {
    format!("{}{}\n{}", &doc[..s.body_start], text.trim_end_matches('\n'), &doc[s.body_start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str =
        "# Ops\n\nintro\n\n## Timeline\n\n- 14:02 alert\n\n## Notes\n\nfree text\n```sh\n# not a heading\n```\n";

    #[test]
    fn headings_and_extent() {
        let all: Vec<(String, usize)> = sections(DOC).into_iter().map(|s| (s.heading, s.level)).collect();
        assert_eq!(all, [("Ops".into(), 1), ("Timeline".into(), 2), ("Notes".into(), 2)]);
        let t = find(DOC, "timeline").unwrap();
        assert_eq!(&DOC[t.body_start..t.end], "\n- 14:02 alert\n\n");
        assert_eq!(find(DOC, "Ops").unwrap().end, DOC.len());
    }

    #[test]
    fn appends() {
        let out = append(DOC, &find(DOC, "Timeline").unwrap(), "- 14:05 alice: looking");
        assert!(out.contains("- 14:02 alert\n- 14:05 alice: looking\n\n## Notes"));
        let d = "# A\n\nx\n";
        assert_eq!(append(d, &find(d, "A").unwrap(), "y"), "# A\n\nx\ny\n");
        let d = "# A\n# B\n";
        assert_eq!(append(d, &find(d, "A").unwrap(), "y"), "# A\n\ny\n# B\n");
        assert_eq!(append("# A", &find("# A", "A").unwrap(), "y"), "# A\n\ny");
    }

    #[test]
    fn replaces() {
        let out = replace(DOC, &find(DOC, "Timeline").unwrap(), "all clear\n");
        assert!(out.contains("## Timeline\n\nall clear\n\n## Notes"));
    }
}
