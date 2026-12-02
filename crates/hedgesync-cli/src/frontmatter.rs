//! Reading and editing a note's YAML front matter, where HedgeDoc 1 keeps
//! per-note settings (title, tags, description, type: slide, slideOptions,
//! lang, dir, breaks, robots, GA, disqus, opengraph).
//!
//! Deliberately not a YAML library: it understands top-level keys, scalars
//! and simple lists, which covers HedgeDoc's settings. Nested values
//! (slideOptions, opengraph) are kept and reported verbatim, and edits only
//! touch the lines of the key being changed, so formatting and comments
//! elsewhere survive.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaValue {
    Text(String),
    List(Vec<String>),
}

impl MetaValue {
    pub fn to_json(&self) -> Value {
        match self {
            MetaValue::Text(s) => Value::from(s.as_str()),
            MetaValue::List(l) => Value::from(l.clone()),
        }
    }

    /// One line: list items joined with commas.
    pub fn display(&self) -> String {
        match self {
            MetaValue::Text(s) => s.clone(),
            MetaValue::List(l) => l.join(", "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaEntry {
    pub key: String,
    /// The parsed value; for a nested mapping the raw YAML of the block.
    pub value: MetaValue,
    pub nested: bool,
}

struct Block {
    /// Byte offset just past the closing delimiter line.
    end: usize,
    lines: Vec<String>,
    newline: &'static str,
}

fn is_close(line: &str) -> bool {
    let t = line.trim_end_matches([' ', '\t']);
    t == "---" || t == "..."
}

fn find_block(doc: &str) -> Option<Block> {
    let first_nl = doc.find('\n')?;
    let first = doc[..first_nl].strip_suffix('\r').unwrap_or(&doc[..first_nl]);
    if first.trim_end_matches([' ', '\t']) != "---" {
        return None;
    }
    let newline = if doc[..first_nl].ends_with('\r') { "\r\n" } else { "\n" };
    let mut lines = Vec::new();
    let mut pos = first_nl + 1;
    while pos <= doc.len() {
        let nl = doc[pos..].find('\n').map(|i| i + pos);
        let line_end = nl.unwrap_or(doc.len());
        let line = doc[pos..line_end].strip_suffix('\r').unwrap_or(&doc[pos..line_end]);
        if is_close(line) {
            return Some(Block { end: nl.map_or(doc.len(), |n| n + 1), lines, newline });
        }
        lines.push(line.to_owned());
        match nl {
            Some(n) => pos = n + 1,
            None => break,
        }
    }
    None
}

fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `key: rest` at column 0 (the colon followed by whitespace or the end).
fn key_line(line: &str) -> Option<(&str, &str)> {
    let colon = line.find(':')?;
    let key = line[..colon].trim_end_matches([' ', '\t']);
    if !valid_key(key) {
        return None;
    }
    let rest = &line[colon + 1..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, rest.trim_start_matches([' ', '\t'])))
}

struct KeySpan {
    key: String,
    first: usize,
    last: usize,
}

fn split_keys(lines: &[String]) -> Vec<KeySpan> {
    let mut keys: Vec<KeySpan> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some((key, _)) = key_line(line) {
            keys.push(KeySpan { key: key.to_owned(), first: i, last: i });
        } else if line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
            // Indented lines continue the previous key.
            if let Some(k) = keys.last_mut() {
                k.last = i;
            }
        }
    }
    keys
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_owned());
    }
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return t[1..t.len() - 1].replace("''", "'");
    }
    // A comment: whitespace then #.
    let mut end = t.len();
    for (i, _) in t.match_indices('#') {
        if i > 0 && t[..i].ends_with(char::is_whitespace) {
            end = i;
            break;
        }
    }
    t[..end].trim_end().to_owned()
}

fn split_flow(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            None if ch == ',' => items.push(std::mem::take(&mut current)),
            None => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        items.push(current);
    }
    items.iter().map(|s| unquote(s)).filter(|s| !s.is_empty()).collect()
}

fn parse_entry(lines: &[String], first: usize, last: usize) -> MetaEntry {
    let (key, inline) = key_line(&lines[first]).expect("a key line");
    let key = key.to_owned();
    let inline = inline.trim();
    let block = &lines[first + 1..=last];
    let rest: Vec<&String> =
        block.iter().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')).collect();
    let text = |s: String| MetaEntry { key: key.clone(), value: MetaValue::Text(s), nested: false };
    if inline.starts_with('[') && inline.ends_with(']') {
        return MetaEntry { key, value: MetaValue::List(split_flow(&inline[1..inline.len() - 1])), nested: false };
    }
    let block_scalar = inline.starts_with(['|', '>']);
    if !inline.is_empty() && !block_scalar {
        return text(unquote(inline));
    }
    let is_item = |l: &str| {
        let t = l.trim_start();
        t == "-" || t.starts_with("- ") || t.starts_with("-\t")
    };
    if !rest.is_empty() && rest.iter().all(|l| is_item(l)) {
        let items = rest
            .iter()
            .map(|l| unquote(l.trim_start()[1..].strip_prefix(' ').unwrap_or(&l.trim_start()[1..])))
            .collect();
        return MetaEntry { key, value: MetaValue::List(items), nested: false };
    }
    if block_scalar {
        let indent = rest.iter().map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
        let joined: Vec<&str> = rest.iter().map(|l| &l[indent.min(l.len())..]).collect();
        return text(joined.join(if inline.starts_with('>') { " " } else { "\n" }));
    }
    MetaEntry { key, value: MetaValue::Text(block.join("\n")), nested: !rest.is_empty() }
}

/// All top-level front matter entries, in document order.
pub fn read(doc: &str) -> Vec<MetaEntry> {
    let Some(block) = find_block(doc) else { return Vec::new() };
    split_keys(&block.lines).iter().map(|k| parse_entry(&block.lines, k.first, k.last)).collect()
}

pub fn get(doc: &str, key: &str) -> Option<MetaEntry> {
    read(doc).into_iter().find(|e| e.key == key)
}

/// Tags as HedgeDoc reads them: a list, or a comma-separated string.
pub fn tags(doc: &str) -> Vec<String> {
    let list = match get(doc, "tags").map(|e| e.value) {
        None => return Vec::new(),
        Some(MetaValue::List(l)) => l,
        Some(MetaValue::Text(s)) => s.split(',').map(str::to_owned).collect(),
    };
    list.iter().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect()
}

fn plain(value: &str) -> bool {
    let Some(first) = value.chars().next() else { return false };
    !first.is_whitespace()
        && !"-?:,[]{}#&*!|>'\"%@`".contains(first)
        && !value.contains('#')
        && !value.contains(": ")
        && !value.contains(":\t")
        && !value.ends_with(char::is_whitespace)
        && !value.ends_with(':')
}

fn scalar(value: &str) -> String {
    if value.is_empty() {
        "''".to_owned()
    } else if plain(value) {
        value.to_owned()
    } else {
        Value::from(value).to_string()
    }
}

fn serialize(key: &str, value: &MetaValue) -> String {
    match value {
        MetaValue::Text(s) => format!("{key}: {}", scalar(s)),
        MetaValue::List(l) => format!("{key}: [{}]", l.iter().map(|s| scalar(s)).collect::<Vec<_>>().join(", ")),
    }
}

/// `doc` with `key` set to `value`, or removed when `value` is `None`.
/// Creates the front matter if needed and removes it when it becomes empty.
pub fn set(doc: &str, key: &str, value: Option<&MetaValue>) -> Result<String, String> {
    if !valid_key(key) {
        return Err(format!("Invalid front matter key: {key}"));
    }
    let Some(block) = find_block(doc) else {
        return Ok(match value {
            None => doc.to_owned(),
            Some(v) => format!("---\n{}\n---\n{doc}", serialize(key, v)),
        });
    };
    let mut lines = block.lines.clone();
    let existing = split_keys(&lines).into_iter().find(|k| k.key == key);
    match (existing, value) {
        (Some(k), v) => {
            let replacement: Vec<String> = v.map(|v| serialize(key, v)).into_iter().collect();
            lines.splice(k.first..=k.last, replacement);
        }
        (None, Some(v)) => {
            // After the last non-blank line, keeping trailing blank lines.
            let mut at = lines.len();
            while at > 0 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, serialize(key, v));
        }
        (None, None) => return Ok(doc.to_owned()),
    }
    let rest = &doc[block.end..];
    if lines.iter().all(|l| l.trim().is_empty()) {
        return Ok(rest.to_owned());
    }
    let nl = block.newline;
    let body: String = lines.iter().map(|l| format!("{l}{nl}")).collect();
    Ok(format!("---{nl}{body}---{nl}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "---\ntitle: \"Weekly: sync\"\ntags: [a, 'b c']\nslideOptions:\n  theme: white\n  transition: fade\nlist:\n  - x\n  - y # note\ndesc: >\n  one\n  two\n---\n# Body\n";

    #[test]
    fn reads_scalars_lists_and_nested_blocks() {
        let e = read(DOC);
        let keys: Vec<&str> = e.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["title", "tags", "slideOptions", "list", "desc"]);
        assert_eq!(e[0].value, MetaValue::Text("Weekly: sync".into()));
        assert_eq!(e[1].value, MetaValue::List(vec!["a".into(), "b c".into()]));
        assert!(e[2].nested);
        assert_eq!(e[2].value, MetaValue::Text("  theme: white\n  transition: fade".into()));
        assert_eq!(e[3].value, MetaValue::List(vec!["x".into(), "y".into()]));
        assert_eq!(e[4].value, MetaValue::Text("one two".into()));
        assert_eq!(tags(DOC), ["a", "b c"]);
        assert_eq!(tags("---\ntags: x, y\n---\n"), ["x", "y"]);
        assert!(read("no front matter\n").is_empty());
        assert!(read("---\nunclosed: yes\n").is_empty());
    }

    #[test]
    fn edits_only_the_key() {
        let doc = set(DOC, "title", Some(&MetaValue::Text("Plain".into()))).unwrap();
        assert!(doc.starts_with("---\ntitle: Plain\ntags: [a, 'b c']\nslideOptions:\n  theme: white\n"));
        let doc = set(&doc, "slideOptions", None).unwrap();
        assert!(!doc.contains("theme"));
        let doc = set(&doc, "lang", Some(&MetaValue::Text("en-us".into()))).unwrap();
        assert!(doc.contains("desc: >\n  one\n  two\nlang: en-us\n---\n# Body\n"), "{doc}");
        assert_eq!(set(&doc, "x y", None), Err("Invalid front matter key: x y".into()));
    }

    #[test]
    fn creates_and_removes_the_block() {
        let doc = set("# Hi\n", "tags", Some(&MetaValue::List(vec!["a b".into(), "c:".into()]))).unwrap();
        assert_eq!(doc, "---\ntags: [a b, \"c:\"]\n---\n# Hi\n");
        assert_eq!(tags(&doc), ["a b", "c:"]);
        assert_eq!(set(&doc, "tags", None).unwrap(), "# Hi\n");
        assert_eq!(set("# Hi\n", "tags", None).unwrap(), "# Hi\n");
        let crlf = set("---\r\na: 1\r\n---\r\nx", "b", Some(&MetaValue::Text("2".into()))).unwrap();
        assert_eq!(crlf, "---\r\na: 1\r\nb: 2\r\n---\r\nx");
    }
}
