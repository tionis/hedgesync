//! Filters and transforms for one-way mirrors: derive a note for another
//! audience by removing marked parts (a GM's secrets, internal remarks).
//!
//! ```text
//! <!-- gm -->           block: removed with its marker lines
//! secret
//! <!-- /gm -->
//! Visible ::gm hidden:: text.      inline span: removed
//! ```
//!
//! They fail closed, since keeping things secret is the point: a block that
//! is not closed (yet) hides everything after it, and so does any HTML
//! comment still being typed (`<!-- g`). An unclosed inline span hides the
//! rest of its line.

use regex::Regex;

use crate::error::{CliError, Result};
use crate::jsregex;

pub type Filter = Box<dyn Fn(&str) -> Result<String> + Send + Sync>;

fn check_name(name: &str) -> Result<()> {
    if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
        Ok(())
    } else {
        Err(CliError::new(format!("Invalid marker name \"{name}\" (letters, digits, _ and - only)")))
    }
}

/// Cut the text at the first HTML comment without its `-->`.
fn cut_unterminated_comment(text: &str) -> &str {
    let mut at = 0;
    loop {
        let Some(open) = text[at..].find("<!--").map(|i| i + at) else { return text };
        match text[open + 4..].find("-->") {
            None => return text[..open].trim_end_matches([' ', '\t']),
            Some(close) => at = open + 4 + close + 3,
        }
    }
}

struct Block {
    start: usize,
    content_start: usize,
    content_end: usize,
    end: usize,
}

/// `<!-- name -->` ... `<!-- /name -->` blocks (outermost; nesting counted).
fn find_blocks(text: &str, name: &str) -> Vec<Block> {
    let re = Regex::new(&format!(r"<!--\s*(/?){}\s*-->", regex::escape(name))).unwrap();
    let mut blocks = Vec::new();
    let mut depth = 0;
    let (mut start, mut content_start) = (0, 0);
    for m in re.captures_iter(text) {
        let whole = m.get(0).unwrap();
        let closing = &m[1] == "/";
        let line_start = text[..whole.start()].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[whole.end()..].find('\n').map_or(text.len(), |i| i + whole.end());
        let alone = text[line_start..whole.start()].trim().is_empty() && text[whole.end()..line_end].trim().is_empty();
        if !closing {
            if depth == 0 {
                start = if alone { line_start } else { whole.start() };
                content_start = if alone { (line_end + 1).min(text.len()) } else { whole.end() };
            }
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
            if depth == 0 {
                blocks.push(Block {
                    start,
                    content_start,
                    content_end: if alone { line_start } else { whole.start() },
                    end: if alone { (line_end + 1).min(text.len()) } else { whole.end() },
                });
            }
        }
    }
    if depth > 0 {
        blocks.push(Block { start, content_start, content_end: text.len(), end: text.len() });
    }
    blocks
}

/// Remove `::name ...::` spans (an unclosed one up to the end of its line),
/// with one space or tab before each.
fn strip_spans(text: &str, name: &str) -> String {
    let marker = format!("::{name}");
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(i) = text[at..].find(&marker).map(|i| i + at) {
        let after = i + marker.len();
        let next = text[after..].chars().next();
        if !next.is_some_and(|c| c.is_whitespace() || c == ':') {
            out.push_str(&text[at..after]);
            at = after;
            continue;
        }
        let mut cut = i;
        if cut > at && matches!(text.as_bytes()[cut - 1], b' ' | b'\t') {
            cut -= 1;
        }
        out.push_str(&text[at..cut]);
        let line_end = text[after..].find('\n').map_or(text.len(), |n| n + after);
        at = match text[after..line_end].find("::") {
            Some(close) => after + close + 2,
            None => line_end,
        };
    }
    out.push_str(&text[at..]);
    out
}

/// Remove `<!-- name -->` blocks and `::name ...::` spans.
pub fn strip_marked(text: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for b in find_blocks(text, name) {
        out.push_str(&text[at..b.start]);
        at = b.end;
    }
    out.push_str(&text[at..]);
    cut_unterminated_comment(&strip_spans(&out, name)).to_owned()
}

/// Keep only the content of `<!-- name -->` blocks and `::name ...::`
/// spans, separated by blank lines.
pub fn only_marked(text: &str, name: &str) -> String {
    let mut kept: Vec<String> = find_blocks(text, name)
        .iter()
        .map(|b| cut_unterminated_comment(&text[b.content_start..b.content_end]).trim_end_matches('\n').to_owned())
        .collect();
    let span = Regex::new(&format!(r"::{}\s+([^\n]*?)::", regex::escape(name))).unwrap();
    kept.extend(span.captures_iter(text).map(|c| c[1].to_owned()));
    kept.retain(|p| !p.trim().is_empty());
    if kept.is_empty() {
        String::new()
    } else {
        kept.join("\n\n") + "\n"
    }
}

/// Remove sections whose heading matches, up to the next heading of the
/// same or a higher level. Code fences are skipped.
pub fn strip_sections(text: &str, heading: &Regex) -> String {
    let fence_re = Regex::new(r"^\s*(`{3,}|~{3,})").unwrap();
    let heading_re = Regex::new(r"^(#{1,6})\s+(.*?)\s*#*\s*$").unwrap();
    let mut out = Vec::new();
    let mut fence: Option<String> = None;
    let mut skipping = 0;
    for line in text.split('\n') {
        let f = fence_re.captures(line);
        if let Some(f) = &f {
            match &fence {
                None => fence = Some(f[1][..1].repeat(f[1].len())),
                Some(open) if line.trim().starts_with(open.as_str()) => fence = None,
                _ => {}
            }
        }
        if fence.is_none() && f.is_none() {
            if let Some(h) = heading_re.captures(line) {
                let level = h[1].len();
                if skipping > 0 && level <= skipping {
                    skipping = 0;
                }
                if skipping == 0 && heading.is_match(&h[2]) {
                    skipping = level;
                }
            }
        }
        if skipping == 0 {
            out.push(line);
        }
    }
    out.join("\n")
}

/// `/pattern/flags=replacement` (the replacement may use $1, $&).
pub fn parse_replace(spec: &str) -> Result<Filter> {
    let bad = || CliError::new(format!("Invalid --replace \"{spec}\" (expected /pattern/flags=replacement)"));
    let rest = spec.strip_prefix('/').ok_or_else(bad)?;
    let mut end = None;
    let mut escaped = false;
    for (i, c) in rest.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '/' => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let end = end.filter(|e| *e > 0).ok_or_else(bad)?;
    let (pattern, tail) = (&rest[..end], &rest[end + 1..]);
    let (flags, replacement) = tail.split_once('=').ok_or_else(bad)?;
    if !flags.chars().all(|c| c.is_ascii_lowercase()) {
        return Err(bad());
    }
    let (re, _) = jsregex::build(pattern, flags)
        .map_err(|e| CliError::new(format!("Invalid --replace pattern: {}", e.message)))?;
    let replacement = jsregex::js_replacement(replacement);
    Ok(Box::new(move |t| Ok(re.replace_all(t, replacement.as_str()).into_owned())))
}

/// A shell command with the text on stdin; its stdout is the result. Fails
/// (so nothing is written) when the command does.
pub fn command_filter(command: &str, timeout: std::time::Duration) -> Filter {
    let command = command.to_owned();
    Box::new(move |text| {
        crate::shell::pipe(&command, text, timeout).map_err(|e| CliError::new(format!("--filter {e}")))
    })
}

#[derive(Default)]
pub struct FilterOptions<'a> {
    pub only: &'a [String],
    pub strip: &'a [String],
    pub strip_heading: &'a [String],
    pub replace: &'a [String],
    pub filter: &'a [String],
}

/// The filters in a fixed order: only, strip, strip-heading, replace, then
/// commands. None if there are none.
pub fn create(o: &FilterOptions) -> Result<Option<Filter>> {
    let mut steps: Vec<Filter> = Vec::new();
    for name in o.only {
        check_name(name)?;
        let name = name.clone();
        steps.push(Box::new(move |t| Ok(only_marked(t, &name))));
    }
    for name in o.strip {
        check_name(name)?;
        let name = name.clone();
        steps.push(Box::new(move |t| Ok(strip_marked(t, &name))));
    }
    for h in o.strip_heading {
        let re = regex::RegexBuilder::new(h)
            .case_insensitive(true)
            .build()
            .map_err(|e| CliError::new(format!("Invalid --strip-heading pattern: {e}")))?;
        steps.push(Box::new(move |t| Ok(strip_sections(t, &re))));
    }
    for r in o.replace {
        steps.push(parse_replace(r)?);
    }
    for c in o.filter {
        steps.push(command_filter(c, std::time::Duration::from_secs(10)));
    }
    if steps.is_empty() {
        return Ok(None);
    }
    Ok(Some(Box::new(move |t| steps.iter().try_fold(t.to_owned(), |acc, step| step(&acc)))))
}

#[derive(Default)]
pub struct Layout {
    /// Shift heading levels (positive demotes).
    pub heading_shift: i32,
    pub wrap_prefix: String,
    pub wrap_suffix: String,
    pub prepend: String,
    pub append: String,
}

impl Layout {
    pub fn is_identity(&self) -> bool {
        self.heading_shift == 0
            && self.wrap_prefix.is_empty()
            && self.wrap_suffix.is_empty()
            && self.prepend.is_empty()
            && self.append.is_empty()
    }

    pub fn apply(&self, content: &str) -> String {
        let mut result = content.to_owned();
        if self.heading_shift != 0 {
            let re = Regex::new(r"(?m)^(#{1,6})(\s)").unwrap();
            result = re
                .replace_all(&result, |c: &regex::Captures| {
                    let n = (c[1].len() as i32 + self.heading_shift).clamp(1, 6) as usize;
                    format!("{}{}", "#".repeat(n), &c[2])
                })
                .into_owned();
        }
        if !self.wrap_prefix.is_empty() || !self.wrap_suffix.is_empty() {
            let numbered = Regex::new(r"^[0-9]+\.").unwrap();
            result = result
                .split('\n')
                .map(|line| {
                    let plain = !line.trim().is_empty()
                        && !line.starts_with(['#', '-', '*', '+', '>', '|', '`'])
                        && !numbered.is_match(line);
                    if plain {
                        format!("{}{line}{}", self.wrap_prefix, self.wrap_suffix)
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        format!("{}{result}{}", self.prepend, self.append)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_blocks_and_spans() {
        let gm = "The party reaches the mill.\n\n<!-- gm -->\nThe miller is the cult leader.\n<!-- /gm -->\n\nThe door is locked. ::gm A key is under the mat.::\nEnd.\n";
        assert_eq!(strip_marked(gm, "gm"), "The party reaches the mill.\n\n\nThe door is locked.\nEnd.\n");
        assert_eq!(strip_marked("a <!-- gm -->b<!-- /gm --> c", "gm"), "a  c");
        assert_eq!(strip_marked("x\n<!-- gm -->\n1\n<!-- gm -->\n2\n<!-- /gm -->\n3\n<!-- /gm -->\ny", "gm"), "x\ny");
        assert_eq!(strip_marked("a <!-- note --> b ::other x:: c", "gm"), "a <!-- note --> b ::other x:: c");
        assert_eq!(strip_marked("use ::gmail:: here", "gm"), "use ::gmail:: here");
    }

    #[test]
    fn fails_closed() {
        assert_eq!(strip_marked("public\n<!-- gm -->\nsecret\nmore secret\n", "gm"), "public\n");
        assert_eq!(strip_marked("public\n<!-- g\nsecret\n", "gm"), "public\n");
        assert_eq!(strip_marked("public <!-- gm", "gm"), "public");
        assert_eq!(strip_marked("a ::gm secret\nb", "gm"), "a\nb");
    }

    #[test]
    fn keeps_only_marked() {
        assert_eq!(
            only_marked("x\n<!-- dec -->\nShip Friday\n<!-- /dec -->\ny ::dec Use Bun:: z\n", "dec"),
            "Ship Friday\n\nUse Bun\n"
        );
        assert_eq!(only_marked("nothing", "dec"), "");
    }

    #[test]
    fn strips_sections() {
        let text =
            "# Plan\nintro\n## Internal\nsecret\n### Deeper\nalso\n## Public\nok\n```sh\n# Internal comment\n```\n";
        let re = regex::RegexBuilder::new("^internal$").case_insensitive(true).build().unwrap();
        assert_eq!(strip_sections(text, &re), "# Plan\nintro\n## Public\nok\n```sh\n# Internal comment\n```\n");
    }

    #[test]
    fn replaces() {
        assert_eq!(parse_replace("/alice|bob/i=someone").unwrap()("Alice met bob").unwrap(), "someone met someone");
        assert_eq!(parse_replace(r"/(\d+) €/=EUR $1").unwrap()("5 € and 7 €").unwrap(), "EUR 5 and EUR 7");
        assert!(parse_replace("nope").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn command_filters() {
        let f = command_filter("tr a-z A-Z", std::time::Duration::from_secs(5));
        assert_eq!(f("abc").unwrap(), "ABC");
        let f = command_filter("exit 3", std::time::Duration::from_secs(5));
        assert!(f("abc").unwrap_err().message.contains("exited with 3"));
    }

    #[test]
    fn composes() {
        assert!(create(&FilterOptions::default()).unwrap().is_none());
        let strip = ["gm".to_owned()];
        let replace = ["/Bob/=B.".to_owned()];
        let f = create(&FilterOptions { strip: &strip, replace: &replace, ..Default::default() }).unwrap().unwrap();
        assert_eq!(f("Bob ::gm is a spy:: waves.").unwrap(), "B. waves.");
        let bad = ["bad name".to_owned()];
        assert!(create(&FilterOptions { strip: &bad, ..Default::default() }).is_err());
    }

    #[test]
    fn layout() {
        let l = Layout { heading_shift: 1, prepend: "> ".into(), ..Default::default() };
        assert_eq!(l.apply("# A\ntext\n###### B"), "> ## A\ntext\n###### B");
        let w = Layout { wrap_prefix: "[".into(), wrap_suffix: "]".into(), ..Default::default() };
        assert_eq!(w.apply("# h\npara\n- item\n\n1. x"), "# h\n[para]\n- item\n\n1. x");
    }
}
