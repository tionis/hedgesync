//! Which note a link points to.
//!
//! Two parsers with different jobs:
//! - [`resolve_binding`] and [`split_frontmatter`] read a vault note's
//!   binding exactly as the Obsidian plugin (obsidian-hedgesync,
//!   `src/frontmatter.ts` and `src/markdown.ts`) does, so Vulcan, the plugin
//!   and the CLI agree on which note a vault file is bound to. Checked
//!   against fixtures generated from the plugin's TypeScript code before it
//!   moved onto this crate (`tests/fixtures/bindings.json`).
//! - [`parse_note_url`] reads a URL a person pasted, like the hedgesync CLI.
//!
//! Both understand published links (`/s/<id>`, `/p/<id>`) and action
//! suffixes (`/<id>/publish`, ...).
//!
//! Both are syntax only. Two references to one note under different names
//! (an alias and the long ID) compare unequal here.

use serde_json::Value;
use url::Url;

/// A note on a server. `server_url` is origin plus path, no trailing slash.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NoteRef {
    pub server_url: String,
    pub note_id: String,
}

impl NoteRef {
    /// The note's URL: server, then the ID as one encoded path segment.
    pub fn url(&self) -> String {
        format!("{}/{}", self.server_url, encode_uri_component(&self.note_id))
    }
}

/// Why a binding could not be read. The codes match the plugin's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindingError {
    /// No value, `null`, or a blank string: the note is not bound.
    #[error("the link property is missing or empty")]
    Missing,
    /// A value that names no note (plugin code `invalid-link-value`).
    #[error("{0}")]
    Invalid(String),
}

impl BindingError {
    /// The plugin's error code.
    pub fn code(&self) -> &'static str {
        match self {
            BindingError::Missing => "missing-link-property",
            BindingError::Invalid(_) => "invalid-link-value",
        }
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T, BindingError> {
    Err(BindingError::Invalid(message.into()))
}

/// The note a binding property's value points to, as the plugin reads it.
///
/// `value` is the frontmatter property, parsed from YAML into JSON (`None`
/// when the property is absent). Accepted forms:
/// - a string: a full `http(s)://` URL (server = everything before the last
///   path segment, note ID = the last segment, decoded), or a note ID on
///   `default_server`;
/// - an object with `url`, `href` or `link` (a URL, first non-blank wins), or
///   with `noteId` or `id` plus optional `serverUrl` or `server` (falling
///   back to `default_server`). Fields that aren't strings are ignored.
///
/// A URL is read like [`parse_note_url`] reads one: action suffixes
/// (`/abc/publish`) and the `/s/`, `/p/` prefixes of published links are
/// dropped.
pub fn resolve_binding(value: Option<&Value>, default_server: &str) -> Result<NoteRef, BindingError> {
    match value {
        None | Some(Value::Null) => Err(BindingError::Missing),
        Some(Value::String(s)) if js_trim(s).is_empty() => Err(BindingError::Missing),
        Some(Value::String(s)) => {
            let s = js_trim(s);
            if is_http_url(s) {
                reference_from_url(s)
            } else {
                build_reference(default_server, s)
            }
        }
        Some(Value::Object(map)) => {
            let field = |k: &str| map.get(k).and_then(Value::as_str).map(js_trim).filter(|s| !s.is_empty());
            if let Some(url) = field("url").or_else(|| field("href")).or_else(|| field("link")) {
                return reference_from_url(url);
            }
            let Some(note_id) = field("noteId").or_else(|| field("id")) else {
                return invalid("Frontmatter link object must contain either a url or noteId/id field.");
            };
            let server = field("serverUrl").or_else(|| field("server")).unwrap_or(default_server);
            build_reference(server, note_id)
        }
        Some(_) => invalid("Frontmatter link value must be a string URL, note ID, or object with url/noteId."),
    }
}

fn reference_from_url(raw: &str) -> Result<NoteRef, BindingError> {
    let Ok(url) = Url::parse(raw) else {
        return invalid(format!("Invalid HedgeDoc URL: {raw}"));
    };
    let mut segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 && NOTE_ACTIONS.contains(segments.last().unwrap()) {
        segments.pop();
    }
    let Some(last) = segments.pop() else {
        return invalid(format!("Could not determine note ID from URL: {raw}"));
    };
    let Some(note_id) = decode_uri_component(last) else {
        return invalid(format!("Invalid HedgeDoc URL: {raw}"));
    };
    if matches!(segments.last(), Some(&"s" | &"p")) {
        segments.pop();
    }
    let origin = url.origin().ascii_serialization();
    let server = if segments.is_empty() { origin } else { format!("{origin}/{}", segments.join("/")) };
    let server_url = normalize_server_url(&server)?;
    Ok(NoteRef { server_url, note_id })
}

fn build_reference(server: &str, note_id: &str) -> Result<NoteRef, BindingError> {
    let note_id = js_trim(note_id).trim_start_matches('/').trim_end_matches('/');
    if note_id.is_empty() {
        return invalid("HedgeDoc note ID is empty.");
    }
    Ok(NoteRef { server_url: normalize_server_url(server)?, note_id: note_id.to_owned() })
}

/// A server URL as origin plus path, without a trailing slash, query or
/// fragment (the plugin's normalization).
pub fn normalize_server_url(server: &str) -> Result<String, BindingError> {
    let server = js_trim(server);
    if server.is_empty() {
        return invalid(
            "Missing HedgeDoc server URL. Set a default server URL in plugin settings or use a full document URL in frontmatter.",
        );
    }
    let Ok(url) = Url::parse(server) else {
        return invalid(format!("Invalid HedgeDoc server URL: {server}"));
    };
    if !matches!(url.scheme(), "http" | "https") {
        return invalid(format!("HedgeDoc server URLs must start with http:// or https://: {server}"));
    }
    Ok(format!("{}{}", url.origin().ascii_serialization(), url.path().trim_end_matches('/')))
}

/// Split a note into its frontmatter block (opening `---` line through the
/// closing `---` line and its newline) and the body, the part that syncs.
/// Same rules as the plugin: the block must start the file (no BOM), and
/// the closing line may end the file.
pub fn split_frontmatter(markdown: &str) -> (Option<&str>, &str) {
    let Some(end) = frontmatter_end(markdown) else {
        return (None, markdown);
    };
    let (block, body) = markdown.split_at(end);
    (Some(block), body)
}

/// `/^---[ \t]*\r?\n(?:[\s\S]*?\r?\n)?---[ \t]*(?:\r?\n|$)/`, by hand.
fn frontmatter_end(s: &str) -> Option<usize> {
    let after_open = line_end(s, 0)?;
    // The closing line starts right after the opening line or after any
    // later newline; the first one that matches wins (lazy match).
    let starts =
        std::iter::once(after_open).chain(s[after_open..].match_indices('\n').map(|(i, _)| after_open + i + 1));
    starts.into_iter().find_map(|start| line_end(s, start).or_else(|| dashes_to_eof(s, start)))
}

/// If a `---[ \t]*\r?\n` line starts at `at`, the index after its newline.
fn line_end(s: &str, at: usize) -> Option<usize> {
    let rest = s.get(at..)?.strip_prefix("---")?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    Some(s.len() - rest.len())
}

/// If `---[ \t]*` runs from `at` to the end of the text, the text's length.
fn dashes_to_eof(s: &str, at: usize) -> Option<usize> {
    let rest = s.get(at..)?.strip_prefix("---")?;
    rest.trim_start_matches([' ', '\t']).is_empty().then_some(s.len())
}

/// A note URL as a person pastes it, the hedgesync CLI's way: the last path
/// segment is the note ID after dropping an action suffix (`publish`,
/// `slide`, `download`, `info`, `revision`, `pdf`, `gist`) and the `s`/`p`
/// prefix of published links; query and fragment are ignored.
pub fn parse_note_url(raw: &str) -> Result<NoteRef, BindingError> {
    let Ok(url) = Url::parse(raw.trim()) else {
        return invalid(format!("Invalid URL: {raw}"));
    };
    let mut parts: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 && NOTE_ACTIONS.contains(parts.last().unwrap()) {
        parts.pop();
    }
    let Some(last) = parts.pop() else {
        return invalid(format!("URL does not contain a note ID: {raw}"));
    };
    let Some(note_id) = decode_uri_component(last) else {
        return invalid(format!("Invalid URL: {raw}"));
    };
    if matches!(parts.last(), Some(&"s" | &"p")) {
        parts.pop();
    }
    let base = if parts.is_empty() { String::new() } else { format!("/{}", parts.join("/")) };
    let host = url.host_str().unwrap_or_default();
    let host = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    Ok(NoteRef { server_url: format!("{}://{host}{base}", url.scheme()), note_id })
}

/// Action routes HedgeDoc 1 serves under a note (`/{id}/publish`).
const NOTE_ACTIONS: [&str; 7] = ["publish", "slide", "download", "info", "revision", "pdf", "gist"];

fn is_http_url(s: &str) -> bool {
    let lower = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// JavaScript's `String.prototype.trim`: Unicode white space plus the BOM.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// JavaScript's `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// JavaScript's `decodeURIComponent`; `None` where it would throw.
pub fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pasted_urls() {
        let r = |u: &str| parse_note_url(u).unwrap();
        assert_eq!(r("https://md.example/abc").url(), "https://md.example/abc");
        assert_eq!(
            r("https://md.example/pad/abc/publish?x#y"),
            NoteRef { server_url: "https://md.example/pad".into(), note_id: "abc".into() }
        );
        assert_eq!(r("https://md.example/s/short").server_url, "https://md.example");
        assert_eq!(r("http://localhost:3000/my%20note").note_id, "my note");
        assert!(parse_note_url("https://md.example/").is_err());
    }
}
