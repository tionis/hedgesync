//! Links between a note's host form (an Obsidian-style vault: `[[wikilinks]]`,
//! `![[embeds]]`, relative Markdown links) and its HedgeDoc form, where a link
//! to another note is that note's URL.
//!
//! [`Links::render`] turns a host body into what HedgeDoc understands, as a
//! [`Rendering`] that records both forms and where they differ, and
//! [`Links::unrender`] turns text someone changed in HedgeDoc back into host
//! links (see [`crate::translate`] for how the two combine). The rules live
//! here so every host renders a note the same way: two hosts syncing the
//! same notes (Vulcan and the Obsidian plugin) would otherwise rewrite each
//! other's HedgeDoc form. What only the host knows (how a link resolves,
//! which note is bound to which HedgeDoc note, how it writes a new link) it
//! answers through [`LinkHost`].
//!
//! The rules:
//! - a link to a note bound on the server becomes `[label](note URL)`, with
//!   a heading's anchor as HedgeDoc makes it ([`crate::markdown::headings`]);
//!   a block link points at the note, and a note embed becomes a link;
//! - a link to a heading of the note itself becomes `[label](#anchor)`;
//! - a link HedgeDoc cannot follow (no HedgeDoc note, unresolved, ambiguous)
//!   becomes its label, and is reported;
//! - an embedded file HedgeDoc has as an upload becomes `![alt](url =WxH)`,
//!   any other embedded file its name followed by "(in the vault)";
//! - external links stay as they are.
//!
//! Unrendering turns note URLs of the server, own-heading anchors and
//! uploads the host has as files back into host links in the host's style;
//! every other link stays as it is.

use std::ops::Range;

use crate::diff::diff;
use crate::markdown::{heading_id, heading_ids, headings, image, split_image_size, HeaderStyle, ImageSize};
use crate::operation::Op;
use crate::translate::Rendering;

/// How a host writes new links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkStyle {
    /// `[[target]]`, `[[target|label]]`, `![[file]]`.
    #[default]
    Wikilink,
    /// `[label](target.md)`, `![alt](file)`.
    Markdown,
}

/// What rendering needs to know about the host's vault.
pub trait LinkHost {
    /// The vault path the link target `target` (as written, decoded, without
    /// heading) resolves to from the note `source`: a note or another file.
    /// `None` when it resolves to nothing, or to more than one file.
    /// `wiki` tells a wikilink from a Markdown link, which hosts may resolve
    /// differently.
    fn resolve(&self, source: &str, target: &str, wiki: bool) -> Option<String>;
    /// The URL of the HedgeDoc note on the server the vault note `path` is
    /// bound to.
    fn note_url(&self, path: &str) -> Option<String>;
    /// The vault note bound to the server's note `note_id` (its alias or
    /// ID, as a note URL names it).
    fn note_for(&self, note_id: &str) -> Option<String>;
    /// The headings of the vault note `path`, in order, as Markdown text.
    fn heading_texts(&self, path: &str) -> Option<Vec<String>>;
    /// How a new link from `source` names `path`, as a wikilink target
    /// (a note without `.md`, another file with its extension).
    fn link_target(&self, source: &str, path: &str) -> String;
    /// The style new links take.
    fn style(&self) -> LinkStyle;
    /// The upload URL of the vault file `path` as it is now, when HedgeDoc
    /// has it.
    fn upload_url(&self, path: &str) -> Option<String> {
        let _ = path;
        None
    }
    /// The vault file the upload `url` is (for the note `source`), when the
    /// host has it or will.
    fn upload_file(&self, source: &str, url: &str) -> Option<String> {
        let _ = (source, url);
        None
    }
}

/// A link in a note body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Where the whole link sits, in bytes.
    pub range: Range<usize>,
    /// `[[...]]` rather than `[...](...)`.
    pub wiki: bool,
    /// `![[...]]` or `![...](...)`.
    pub embed: bool,
    /// A Markdown link whose destination has a scheme (`https:`, ...).
    pub external: bool,
    /// The target as written, decoded; empty for a link to the note itself.
    pub target: String,
    pub heading: Option<String>,
    pub block: Option<String>,
    /// The alias of a wikilink, the text of a Markdown link (as written).
    pub label: Option<String>,
    /// A Markdown link's destination as written (with a title or HedgeDoc
    /// size, if any); empty for wikilinks.
    pub destination: String,
}

impl Link {
    /// The text of the link.
    pub fn text<'a>(&self, body: &'a str) -> &'a str {
        &body[self.range.clone()]
    }

    /// The URL a Markdown link points at (its destination without title or
    /// size).
    pub fn url(&self) -> &str {
        let (rest, _) = split_image_size(&self.destination);
        let rest = rest.trim();
        match rest.strip_prefix('<').and_then(|r| r.split_once('>')) {
            Some((url, _)) => url,
            None => rest.split_whitespace().next().unwrap_or_default(),
        }
    }
}

/// The links of a Markdown body in order, outside code, comments and math.
pub fn parse_links(body: &str) -> Vec<Link> {
    let skip = skipped_ranges(body);
    let bytes = body.as_bytes();
    let mut links = Vec::new();
    let mut skip_at = 0;
    let mut i = 0;
    while i < bytes.len() {
        while skip_at < skip.len() && skip[skip_at].end <= i {
            skip_at += 1;
        }
        if let Some(range) = skip.get(skip_at) {
            if range.start <= i {
                i = range.end;
                continue;
            }
        }
        let escaped = i > 0 && bytes[i - 1] == b'\\';
        let embed = bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[');
        let open = if embed { i + 1 } else { i };
        if escaped || bytes.get(open) != Some(&b'[') {
            i += 1;
            continue;
        }
        let limit = skip.get(skip_at).map_or(bytes.len(), |range| range.start);
        let found = if bytes.get(open + 1) == Some(&b'[') {
            wikilink(body, i, open, embed, limit)
        } else {
            markdown_link(body, i, open, embed, limit)
        };
        match found {
            Some(link) => {
                i = link.range.end;
                links.push(link);
            }
            None => i = open + 1,
        }
    }
    links
}

/// Byte ranges no link is found in: fenced code, inline code, `%%`
/// comments, HTML comments and `$$` math.
fn skipped_ranges(body: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut line_start = true;
    while i < bytes.len() {
        if line_start {
            let indent = body[i..].len() - body[i..].trim_start_matches(' ').len();
            let at = i + indent;
            let run = |c: u8| bytes[at..].iter().take_while(|&&b| b == c).count();
            let fence = if indent < 4 {
                let open_line_end = body[at..].find('\n').map_or(bytes.len(), |e| at + e);
                let ticks = run(b'`');
                if ticks >= 3 && !body[at + ticks..open_line_end].contains('`') {
                    Some(b'`')
                } else if run(b'~') >= 3 {
                    Some(b'~')
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(c) = fence {
                let n = run(c);
                let mut end = body[at..].find('\n').map_or(bytes.len(), |e| at + e + 1);
                loop {
                    if end >= bytes.len() {
                        end = bytes.len();
                        break;
                    }
                    let line_end = body[end..].find('\n').map_or(bytes.len(), |e| end + e + 1);
                    let line = body[end..line_end].trim_end_matches(['\n', '\r']);
                    let ind = line.len() - line.trim_start_matches(' ').len();
                    let rest = &line[ind..];
                    let closing = rest.bytes().take_while(|&b| b == c).count();
                    if ind < 4 && closing >= n && rest[closing..].trim().is_empty() {
                        end = line_end;
                        break;
                    }
                    end = line_end;
                }
                ranges.push(i..end);
                i = end;
                continue;
            }
        }
        let rest = &body[i..];
        let pair = [("%%", "%%"), ("<!--", "-->"), ("$$", "$$")].into_iter().find(|(open, _)| rest.starts_with(open));
        if let Some((open, close)) = pair {
            let end = rest[open.len()..].find(close).map_or(bytes.len(), |e| i + open.len() + e + close.len());
            ranges.push(i..end);
            line_start = body[..end].ends_with('\n');
            i = end;
            continue;
        }
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'`') {
            i += 2;
            line_start = false;
            continue;
        }
        if bytes[i] == b'`' {
            let n = rest.bytes().take_while(|&b| b == b'`').count();
            // The span ends at the next run of exactly as many backticks,
            // within the paragraph.
            let mut j = i + n;
            let mut end = None;
            while j < bytes.len() {
                if body[j..].starts_with("\n\n") || body[j..].starts_with("\r\n\r\n") {
                    break;
                }
                if bytes[j] == b'`' {
                    let m = body[j..].bytes().take_while(|&b| b == b'`').count();
                    if m == n {
                        end = Some(j + m);
                        break;
                    }
                    j += m;
                    continue;
                }
                j += char_len(body, j);
            }
            match end {
                Some(end) => {
                    ranges.push(i..end);
                    i = end;
                }
                None => i += n,
            }
            line_start = false;
            continue;
        }
        line_start = bytes[i] == b'\n';
        i += char_len(body, i);
    }
    ranges
}

/// The length in bytes of the character at `i`.
fn char_len(text: &str, i: usize) -> usize {
    text[i..].chars().next().map_or(1, char::len_utf8)
}

fn wikilink(body: &str, start: usize, open: usize, embed: bool, limit: usize) -> Option<Link> {
    let inner_start = open + 2;
    let rest = &body[inner_start..limit];
    let close = rest.find("]]")?;
    let inner = &rest[..close];
    if inner.contains('\n') || inner.contains("[[") || inner.trim().is_empty() {
        return None;
    }
    let (destination, label) = match inner.split_once('|') {
        Some((destination, label)) => (destination, Some(label.to_owned())),
        None => (inner, None),
    };
    let (target, heading, block) = split_fragment(destination.trim(), false);
    Some(Link {
        range: start..inner_start + close + 2,
        wiki: true,
        embed,
        external: false,
        target,
        heading,
        block,
        label,
        destination: String::new(),
    })
}

fn markdown_link(body: &str, start: usize, open: usize, embed: bool, limit: usize) -> Option<Link> {
    let bytes = body.as_bytes();
    // The text, with nested brackets balanced and escapes honored.
    let mut depth = 0;
    let mut i = open + 1;
    let close = loop {
        if i >= limit || bytes[i] == b'\n' {
            return None;
        }
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' if depth == 0 => break i,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    };
    if bytes.get(close + 1) != Some(&b'(') {
        return None;
    }
    // The destination: `<...>`, or up to the parenthesis that closes it.
    let dest_start = close + 2;
    let mut i = dest_start;
    let mut depth = 0;
    let mut angle = body[dest_start..].trim_start().starts_with('<');
    let end = loop {
        if i >= limit || bytes[i] == b'\n' {
            return None;
        }
        match bytes[i] {
            b'\\' => i += 1,
            b'>' if angle => angle = false,
            _ if angle => {}
            b'(' => depth += 1,
            b')' if depth == 0 => break i,
            b')' => depth -= 1,
            _ => {}
        }
        i += 1;
    };
    let destination = body[dest_start..end].to_owned();
    let label = body[open + 1..close].to_owned();
    let mut link = Link {
        range: start..end + 1,
        wiki: false,
        embed,
        external: false,
        target: String::new(),
        heading: None,
        block: None,
        label: Some(label),
        destination,
    };
    let url = link.url().to_owned();
    if url.is_empty() {
        return None;
    }
    link.external = has_scheme(&url) || url.starts_with("//");
    if !link.external {
        let (target, heading, block) = split_fragment(&url, true);
        link.target = target;
        link.heading = heading;
        link.block = block;
    }
    Some(link)
}

/// `scheme:` at the start of a URL.
fn has_scheme(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// A target's path, heading and block (`note#heading`, `note#^block`).
fn split_fragment(destination: &str, decode: bool) -> (String, Option<String>, Option<String>) {
    let decode = |text: &str| if decode { percent_decode(text) } else { text.to_owned() };
    let (path, fragment) = match destination.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (destination, None),
    };
    let (heading, block) = match fragment {
        Some(fragment) => match fragment.strip_prefix('^') {
            Some(block) => (None, Some(decode(block))),
            None => (Some(decode(fragment)), None),
        },
        None => (None, None),
    };
    (decode(path.trim()), heading, block)
}

/// Translation between a host's form and HedgeDoc's, for one server.
pub struct Links<'a> {
    pub host: &'a dyn LinkHost,
    /// The server, normalized (no trailing slash).
    pub server_url: &'a str,
    /// How the server makes heading ids.
    pub header_style: HeaderStyle,
}

impl Links<'_> {
    /// The host body `body` of the note `path` as HedgeDoc should hold it,
    /// with warnings about links HedgeDoc cannot follow.
    pub fn render(&self, path: &str, body: &str) -> (Rendering, Vec<String>) {
        let mut rendering = Rendering::new();
        let mut warnings = Vec::new();
        let mut cursor = 0;
        for link in parse_links(body) {
            let Some(remote) = self.render_link(path, body, &link, &mut warnings) else {
                continue;
            };
            rendering.push_same(&body[cursor..link.range.start]);
            rendering.push_span(link.text(body), &remote);
            cursor = link.range.end;
        }
        rendering.push_same(&body[cursor..]);
        (rendering, warnings)
    }

    /// The files other than notes that `body` embeds, as unique vault paths
    /// in order of first appearance.
    pub fn embedded_files(&self, path: &str, body: &str) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        parse_links(body)
            .into_iter()
            .filter(|link| link.embed && !link.external && !link.target.is_empty())
            .filter_map(|link| self.host.resolve(path, &link.target, link.wiki))
            .filter(|target| !is_note(target) && seen.insert(target.clone()))
            .collect()
    }

    fn render_link(&self, path: &str, body: &str, link: &Link, warnings: &mut Vec<String>) -> Option<String> {
        if link.external {
            return None;
        }
        let raw = link.text(body);
        let target = if link.target.is_empty() {
            Some(path.to_owned())
        } else {
            self.host.resolve(path, &link.target, link.wiki)
        };
        if link.embed && target.as_deref().map_or_else(|| is_file(&link.target), |t| !is_note(t)) {
            return Some(self.render_file(target.as_deref(), link));
        }
        let written = link.label.as_deref().filter(|l| !l.trim().is_empty());
        let heading = link.heading.as_deref();
        let format_label = |label: &str, from_written: bool| {
            if from_written && !link.wiki {
                label.to_owned()
            } else {
                escape_label(label)
            }
        };
        let Some(target) = target else {
            let (label, from_written) = match written {
                Some(w) => (w.to_owned(), true),
                None => (default_label(file_stem(&link.target), heading), false),
            };
            warnings.push(format!("`{raw}` does not resolve to one note; HedgeDoc shows its label"));
            return Some(format_label(&label, from_written));
        };
        if target == path {
            let (label, from_written) = match written {
                Some(w) => (w.to_owned(), true),
                None => (heading.unwrap_or(file_stem(path)).to_owned(), false),
            };
            let rendered_label = format_label(&label, from_written);
            return Some(match heading {
                Some(heading) => {
                    format!("[{rendered_label}](#{})", self.anchor(Some(body), &target, heading))
                }
                None => rendered_label,
            });
        }
        let (label, from_written) = match written {
            Some(w) => (w.to_owned(), true),
            None => (default_label(file_stem(&target), heading), false),
        };
        let rendered_label = format_label(&label, from_written);
        let Some(mut url) = self.host.note_url(&target) else {
            warnings.push(format!(
                "`{raw}` links to `{target}`, which has no HedgeDoc note on this server; HedgeDoc shows its label"
            ));
            return Some(rendered_label);
        };
        if let Some(heading) = heading {
            url.push('#');
            url.push_str(&self.anchor(None, &target, heading));
        }
        Some(format!("[{rendered_label}]({url})"))
    }

    /// An embedded file: its upload when HedgeDoc has it, else its label.
    /// An embed without alt text is an image without one, as HedgeDoc
    /// pastes them, so the two forms map onto each other exactly.
    fn render_file(&self, target: Option<&str>, link: &Link) -> String {
        let (alt, size) = match link.label.as_deref() {
            Some(text) if link.wiki => match obsidian_size(text) {
                Some(size) => (String::new(), Some(size)),
                None => match text.rsplit_once('|') {
                    Some((alt, size)) if obsidian_size(size).is_some() => (alt.to_owned(), obsidian_size(size)),
                    _ => (text.to_owned(), None),
                },
            },
            Some(text) => match text.rsplit_once('|') {
                Some((alt, size)) if obsidian_size(size).is_some() => (alt.to_owned(), obsidian_size(size)),
                _ => (text.to_owned(), split_image_size(&link.destination).1),
            },
            None => (String::new(), None),
        };
        if let Some(url) = target.and_then(|target| self.host.upload_url(target)) {
            let alt = if alt.is_empty() || !link.wiki { alt } else { escape_label(&alt) };
            return image(&alt, &url, size);
        }
        let (name, from_written) = if !alt.trim().is_empty() {
            (alt, true)
        } else {
            (file_name(target.unwrap_or(&link.target)).to_owned(), false)
        };
        let label = if from_written && !link.wiki { name } else { escape_label(&name) };
        format!("{label} (in the vault)")
    }

    /// The id HedgeDoc gives the heading of `target` a link names: that of
    /// the heading with this text, else the id of the text itself.
    fn anchor(&self, body: Option<&str>, target: &str, heading: &str) -> String {
        let same = |text: &str| text.trim().eq_ignore_ascii_case(heading.trim());
        let found = match body {
            Some(body) => headings(body, self.header_style).into_iter().find(|h| same(&h.text)).map(|h| h.id),
            None => self.host.heading_texts(target).and_then(|texts| {
                let ids = heading_ids(&texts, self.header_style);
                texts.iter().zip(ids).find(|(text, _)| same(text)).map(|(_, id)| id)
            }),
        };
        found.unwrap_or_else(|| heading_id(heading, self.header_style))
    }

    /// Translate a new remote text back into the host's form using the agreed
    /// `rendering`, skipping changes inside fenced code blocks, comments, and
    /// math spans in `remote`.
    pub fn pull(&self, path: &str, rendering: &Rendering, remote: &str) -> String {
        let skipped = skipped_ranges(remote);
        rendering.to_host_with_range(remote, |text, range| {
            if skipped.iter().any(|s| s.start <= range.start && s.end >= range.end) {
                return text.to_owned();
            }
            // If a skipped block opened before this group and closes inside it,
            // leave the skipped prefix untouched.
            let prefix_skip = skipped
                .iter()
                .filter(|s| s.start < range.start && s.end > range.start)
                .map(|s| (s.end - range.start).min(text.len()))
                .max()
                .unwrap_or(0);
            if prefix_skip == 0 {
                return self.unrender(path, remote, text);
            }
            // Advance to a char boundary if placeholders shifted offsets.
            let mut split = prefix_skip;
            while split < text.len() && !text.is_char_boundary(split) {
                split += 1;
            }
            format!("{}{}", &text[..split], self.unrender(path, remote, &text[split..]))
        })
    }

    /// Text someone changed in HedgeDoc, in host terms: links to notes bound
    /// in the vault, to headings of this note and uploads the host has
    /// become host links; every other link stays as it is. `body` is the
    /// note's whole text in HedgeDoc, for its own headings.
    pub fn unrender(&self, path: &str, body: &str, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for link in parse_links(text) {
            if link.wiki {
                continue;
            }
            let replacement = if link.embed {
                self.host.upload_file(path, link.url()).map(|file| {
                    let size = split_image_size(&link.destination).1;
                    self.host_embed(path, &file, link.label.as_deref().unwrap_or_default(), size)
                })
            } else {
                self.unrender_link(path, body, link.label.as_deref().unwrap_or_default(), link.url())
            };
            let Some(replacement) = replacement else {
                continue;
            };
            out.push_str(&text[cursor..link.range.start]);
            out.push_str(&replacement);
            cursor = link.range.end;
        }
        out.push_str(&text[cursor..]);
        out
    }

    fn unrender_link(&self, path: &str, body: &str, label: &str, destination: &str) -> Option<String> {
        if let Some(anchor) = destination.strip_prefix('#') {
            let heading = heading_for(body, &percent_decode(anchor), self.header_style)?;
            return Some(self.host_link(path, path, Some(&heading), label));
        }
        let rest = destination.strip_prefix(self.server_url.trim_end_matches('/'))?.strip_prefix('/')?;
        let (id, anchor) = rest.split_once('#').map_or((rest, None), |(id, anchor)| (id, Some(anchor)));
        let id = id.split_once('?').map_or(id, |(id, _)| id);
        if id.is_empty() || id.contains('/') {
            return None;
        }
        let target = self.host.note_for(&percent_decode(id))?;
        let heading = match anchor {
            None => None,
            Some(anchor) => {
                let anchor = percent_decode(anchor);
                let found = if target == path {
                    heading_for(body, &anchor, self.header_style)
                } else {
                    self.host.heading_texts(&target).and_then(|texts| {
                        let ids = heading_ids(&texts, self.header_style);
                        texts.into_iter().zip(ids).find(|(_, id)| *id == anchor).map(|(text, _)| text.trim().to_owned())
                    })
                };
                Some(found?)
            }
        };
        Some(self.host_link(path, &target, heading.as_deref(), label))
    }

    /// A new host link from `source` to `target` (and its heading), keeping
    /// `label` (Markdown, as HedgeDoc held it) unless it is the label a
    /// plain link shows anyway.
    fn host_link(&self, source: &str, target: &str, heading: Option<&str>, label: &str) -> String {
        let label_text = unescape_label(label);
        let stem = file_stem(target);
        let own_heading = source == target && heading.is_some();
        let target_text = if own_heading { String::new() } else { self.host.link_target(source, target) };
        // The label the link shows without an alias, as rendering writes it.
        let plain = match heading {
            Some(heading) if own_heading => label_text == heading,
            heading => label_text == default_label(stem, heading),
        };
        let wikilink = self.host.style() == LinkStyle::Wikilink
            && wikilink_safe(&target_text)
            && heading.is_none_or(wikilink_safe)
            && wikilink_safe(&label_text);
        if wikilink {
            let mut inner = target_text;
            if let Some(heading) = heading {
                inner.push('#');
                inner.push_str(heading);
            }
            return if plain && !inner.is_empty() {
                format!("[[{inner}]]")
            } else {
                format!("[[{inner}|{label_text}]]")
            };
        }
        let mut destination =
            if own_heading || is_note(&target_text) { target_text } else { format!("{target_text}.md") };
        if let Some(heading) = heading {
            destination.push('#');
            destination.push_str(heading);
        }
        format!("[{label}]({})", encode_markdown_destination(&destination))
    }

    /// A host embed of the file `file` in the note `source`, with HedgeDoc's
    /// `alt` text (Markdown) and size.
    fn host_embed(&self, source: &str, file: &str, alt: &str, size: Option<ImageSize>) -> String {
        let target = self.host.link_target(source, file);
        let alt_text = unescape_label(alt);
        let named = !alt_text.is_empty();
        let size_text = size.map(obsidian_size_text).filter(|s| !s.is_empty());
        if self.host.style() == LinkStyle::Wikilink && wikilink_safe(&target) && wikilink_safe(&alt_text) {
            let mut inner = target;
            if named {
                inner.push('|');
                inner.push_str(&alt_text);
            }
            if let Some(size_text) = size_text {
                inner.push('|');
                inner.push_str(&size_text);
            }
            return format!("![[{inner}]]");
        }
        let mut label = if named { alt.to_owned() } else { String::new() };
        if let Some(size_text) = size_text {
            label.push('|');
            label.push_str(&size_text);
        }
        format!("![{label}]({})", encode_markdown_destination(&target))
    }
}

fn wikilink_safe(text: &str) -> bool {
    !text.contains('|') && !text.contains("[[") && !text.contains("]]") && !text.contains('\n')
}

fn encode_markdown_destination(dest: &str) -> String {
    let mut out = String::with_capacity(dest.len());
    for c in dest.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            _ => out.push(c),
        }
    }
    out
}

/// Whether a path names a note (`.md`).
fn is_note(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("md"))
}

/// Whether a link target names a file other than a note (by its extension).
fn is_file(target: &str) -> bool {
    let name = file_name(target);
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && !extension.eq_ignore_ascii_case("md")
            && !extension.is_empty()
            && extension.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// Obsidian's size after an embed's `|`: `200`, `200x100`, `0x100`, or `x100`.
pub fn obsidian_size(text: &str) -> Option<ImageSize> {
    ImageSize::parse_obsidian(text)
}

/// Obsidian's form of a size: `200`, `200x100`, or `0x100`.
pub fn obsidian_size_text(size: ImageSize) -> String {
    size.to_obsidian()
}

/// The two forms of an agreed pair, `host` and `remote`, as a [`Rendering`]
/// whose spans are the whole lines where they differ. For when the remote
/// text is not what rendering `host` gives (HedgeDoc kept a different label,
/// or the host does not push): a later remote change elsewhere still maps
/// into the host, and one on those lines is unrendered.
pub fn diff_rendering(host: &str, remote: &str) -> Rendering {
    // Collect unchanged (Retain) slices where `host[h] == remote[r]`, then
    // trim each to complete lines so every gap between them is whole-line
    // aligned on both sides.
    let mut same: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let (mut host_pos, mut remote_pos) = (0, 0);
    for op in diff(host, remote).ops() {
        match op {
            Op::Retain(units) => {
                let end = advance_utf16(host, host_pos, *units);
                let len = end - host_pos;
                if len > 0 {
                    same.push((host_pos..end, remote_pos..remote_pos + len));
                }
                host_pos = end;
                remote_pos += len;
            }
            Op::Insert(text) => remote_pos += text.len(),
            Op::Delete(units) => host_pos = advance_utf16(host, host_pos, *units),
        }
    }
    let at_line_start = |s: &str, p: usize| p == 0 || s.as_bytes().get(p - 1) == Some(&b'\n');
    let mut whole: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for (h, r) in same {
        let slice = &host[h.clone()];
        let lead = if at_line_start(host, h.start) && at_line_start(remote, r.start) {
            0
        } else {
            let Some(nl) = slice.find('\n') else { continue };
            nl + 1
        };
        let slice = &slice[lead..];
        let kept_len = if slice.is_empty() {
            0
        } else if (h.end == host.len() && r.end == remote.len()) || slice.ends_with('\n') {
            slice.len()
        } else {
            slice.rfind('\n').map_or(0, |nl| nl + 1)
        };
        if kept_len == 0 && lead == 0 {
            continue;
        }
        let h_start = h.start + lead;
        let r_start = r.start + lead;
        whole.push((h_start..h_start + kept_len, r_start..r_start + kept_len));
    }
    // Ensure no differing gap is empty on HedgeDoc's side (when `remote` is
    // non-empty) by borrowing one whole line from an adjacent unchanged block.
    if !remote.is_empty() {
        let mut i = 0;
        loop {
            let prev_h = if i == 0 { 0 } else { whole[i - 1].0.end };
            let prev_r = if i == 0 { 0 } else { whole[i - 1].1.end };
            let (next_h, next_r) =
                if i < whole.len() { (whole[i].0.start, whole[i].1.start) } else { (host.len(), remote.len()) };
            if prev_h < next_h && prev_r == next_r {
                if i < whole.len() {
                    // Borrow the first line of `whole[i]` (or remove a 0-length line boundary).
                    let slice = &host[whole[i].0.clone()];
                    if slice.is_empty() {
                        whole.remove(i);
                        continue;
                    }
                    let take = slice.find('\n').map_or(slice.len(), |nl| nl + 1);
                    whole[i].0.start += take;
                    whole[i].1.start += take;
                    if whole[i].0.is_empty() {
                        whole.remove(i);
                        continue;
                    }
                } else if i > 0 {
                    // At the end: borrow the last line of `whole[i - 1]` (or remove a 0-length boundary).
                    let slice = &host[whole[i - 1].0.clone()];
                    if slice.is_empty() {
                        whole.remove(i - 1);
                        i -= 1;
                        continue;
                    }
                    let body = slice.strip_suffix('\n').unwrap_or(slice);
                    let line_start = body.rfind('\n').map_or(0, |nl| nl + 1);
                    let take = slice.len() - line_start;
                    whole[i - 1].0.end -= take;
                    whole[i - 1].1.end -= take;
                    if whole[i - 1].0.is_empty() {
                        whole.remove(i - 1);
                        i -= 1;
                        continue;
                    }
                }
            }
            if i == whole.len() {
                break;
            }
            i += 1;
        }
    }
    let mut rendering = Rendering::new();
    let (mut h_done, mut r_done) = (0, 0);
    for (h, r) in whole {
        if h_done < h.start || r_done < r.start {
            rendering.push_span(&host[h_done..h.start], &remote[r_done..r.start]);
        }
        if !h.is_empty() {
            rendering.push_same(&host[h.clone()]);
        }
        h_done = h.end;
        r_done = r.end;
    }
    if h_done < host.len() || r_done < remote.len() {
        rendering.push_span(&host[h_done..], &remote[r_done..]);
    }
    rendering
}

/// The pair of a host text and HedgeDoc's text agreed on now: the spans
/// rendering `host` gives when that is HedgeDoc's text, else the regions
/// where the two differ.
pub fn agree(rendered: Rendering, host: &str, remote: &str) -> Rendering {
    if rendered.host() == host && rendered.remote() == remote {
        return rendered;
    }
    if host == remote {
        let mut same = Rendering::new();
        same.push_same(host);
        return same;
    }
    diff_rendering(host, remote)
}

/// The byte offset `units` UTF-16 code units after `from`.
fn advance_utf16(text: &str, from: usize, units: usize) -> usize {
    let mut left = units;
    let mut pos = from;
    for character in text[from..].chars() {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(character.len_utf16());
        pos += character.len_utf8();
    }
    pos
}

/// The text of the heading of `body` whose HedgeDoc id is `anchor`.
fn heading_for(body: &str, anchor: &str, style: HeaderStyle) -> Option<String> {
    headings(body, style).into_iter().find(|heading| heading.id == anchor).map(|heading| heading.text.trim().to_owned())
}

/// The label a link without an alias shows.
fn default_label(stem: &str, heading: Option<&str>) -> String {
    match heading {
        Some(heading) if !stem.is_empty() => format!("{stem} > {heading}"),
        Some(heading) => heading.to_owned(),
        None => stem.to_owned(),
    }
}

/// A label as Markdown link text. Never empty: a span HedgeDoc shows as
/// nothing could not be told apart from its neighbours when a line changes.
fn escape_label(label: &str) -> String {
    let label = if label.trim().is_empty() { "link" } else { label };
    let mut escaped = String::with_capacity(label.len());
    for character in label.chars() {
        if matches!(character, '\\' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn unescape_label(label: &str) -> String {
    let mut text = String::with_capacity(label.len());
    let mut characters = label.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if let Some(next) = characters.next() {
                if !matches!(next, '\\' | '[' | ']') {
                    text.push('\\');
                }
                text.push(next);
                continue;
            }
        }
        text.push(character);
    }
    text
}

/// `%XX` escapes decoded; the text as it is when that is not UTF-8.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            let hex = |byte: u8| match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => byte - b'A' + 10,
            };
            out.push(hex(bytes[index + 1]) * 16 + hex(bytes[index + 2]));
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    if is_note(name) {
        &name[..name.len() - 3]
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A vault of notes by path, bound by note ID, resolving by file name.
    struct Vault {
        notes: BTreeMap<&'static str, &'static str>,
        bound: BTreeMap<&'static str, &'static str>,
        uploads: BTreeMap<&'static str, &'static str>,
        style: LinkStyle,
    }

    impl Vault {
        fn new() -> Vault {
            Vault {
                notes: BTreeMap::from([
                    ("Plan.md", "# Plan\n## Next steps\n"),
                    ("Notes.md", "## Next steps\n"),
                    ("Private.md", ""),
                    ("img/photo.png", ""),
                ]),
                bound: BTreeMap::from([("Plan.md", "plan"), ("Notes.md", "notes")]),
                uploads: BTreeMap::from([("img/photo.png", "https://md.example/uploads/abc.png")]),
                style: LinkStyle::Wikilink,
            }
        }
    }

    impl LinkHost for Vault {
        fn resolve(&self, _source: &str, target: &str, _wiki: bool) -> Option<String> {
            let target = target.strip_suffix(".md").unwrap_or(target);
            let found: Vec<_> = self
                .notes
                .keys()
                .filter(|path| {
                    let path = path.strip_suffix(".md").unwrap_or(path);
                    path == target || path.rsplit('/').next() == Some(target)
                })
                .collect();
            (found.len() == 1).then(|| (*found[0]).to_owned())
        }
        fn note_url(&self, path: &str) -> Option<String> {
            self.bound.get(path).map(|id| format!("https://md.example/{id}"))
        }
        fn note_for(&self, note_id: &str) -> Option<String> {
            self.bound.iter().find(|(_, id)| **id == note_id).map(|(path, _)| (*path).to_owned())
        }
        fn heading_texts(&self, path: &str) -> Option<Vec<String>> {
            let body = self.notes.get(path)?;
            Some(headings(body, HeaderStyle::KeepCase).into_iter().map(|h| h.text).collect())
        }
        fn link_target(&self, _source: &str, path: &str) -> String {
            let name = file_name(path);
            name.strip_suffix(".md").unwrap_or(name).to_owned()
        }
        fn style(&self) -> LinkStyle {
            self.style
        }
        fn upload_url(&self, path: &str) -> Option<String> {
            self.uploads.get(path).map(|url| (*url).to_owned())
        }
        fn upload_file(&self, _source: &str, url: &str) -> Option<String> {
            self.uploads.iter().find(|(_, u)| **u == url).map(|(path, _)| (*path).to_owned())
        }
    }

    fn links(vault: &Vault) -> Links<'_> {
        Links { host: vault, server_url: "https://md.example", header_style: HeaderStyle::KeepCase }
    }

    #[test]
    fn links_are_found_outside_code_and_comments() {
        assert_eq!(parse_links("ü `ü` [[ü]] \u{100000}").len(), 1);
        let body = "[[A]] `[[B]]` ![[c.png|200]]\n```\n[[D]]\n```\n%% [[E]] %% [x](F.md#Head%20ing) \\[[G]]\n\
                    <!-- [[H]] --> ![alt](https://x/y.png =200x) [[I#^blk|al]]\n";
        let found = parse_links(body);
        let texts: Vec<_> = found.iter().map(|l| l.text(body)).collect();
        assert_eq!(
            texts,
            ["[[A]]", "![[c.png|200]]", "[x](F.md#Head%20ing)", "![alt](https://x/y.png =200x)", "[[I#^blk|al]]"]
        );
        assert_eq!(found[2].target, "F.md");
        assert_eq!(found[2].heading.as_deref(), Some("Head ing"));
        assert!(found[3].external && found[3].embed);
        assert_eq!(found[3].url(), "https://x/y.png");
        assert_eq!(found[4].block.as_deref(), Some("blk"));
        assert_eq!(found[4].label.as_deref(), Some("al"));
    }

    #[test]
    fn notes_render_as_urls_and_others_as_labels() {
        let vault = Vault::new();
        let body = "See [[Notes#Next steps]], [[Plan|the plan]], [[Private]], [[Nowhere]], \
                    [Up](#Next%20steps), ![[photo.png|200]] and ![[doc.pdf]].\n## Next steps\n";
        let (rendering, warnings) = links(&vault).render("Other.md", body);
        assert_eq!(
            rendering.remote(),
            "See [Notes > Next steps](https://md.example/notes#Next-steps), [the plan](https://md.example/plan), \
             Private, Nowhere, [Up](#Next-steps), ![](https://md.example/uploads/abc.png =200x) and \
             doc.pdf (in the vault).\n## Next steps\n"
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(rendering.host(), body);
    }

    #[test]
    fn remote_links_come_back_in_the_hosts_style() {
        let mut vault = Vault::new();
        let text = "[Notes](https://md.example/notes) [x](https://md.example/plan#Next-steps) \
                    [Notes > Next steps](https://md.example/notes#Next-steps) [web](https://other/) \
                    ![](https://md.example/uploads/abc.png =200x) [Own](#Next-steps)\n";
        let body = "## Next steps\n";
        let unrendered = links(&vault).unrender("Plan.md", body, text);
        assert_eq!(
            unrendered,
            "[[Notes]] [[#Next steps|x]] [[Notes#Next steps]] [web](https://other/) \
             ![[photo.png|200]] [[#Next steps|Own]]\n"
        );
        vault.style = LinkStyle::Markdown;
        assert_eq!(
            links(&vault).unrender(
                "Plan.md",
                body,
                "[Notes](https://md.example/notes) ![a](https://md.example/uploads/abc.png)"
            ),
            "[Notes](Notes.md) ![a](photo.png)"
        );
    }

    #[test]
    fn rendering_round_trips() {
        let vault = Vault::new();
        let body = "A [[Notes]] and ![[photo.png]].\n";
        let (rendering, _) = links(&vault).render("Plan.md", body);
        let unrendered = links(&vault).unrender("Plan.md", rendering.remote(), rendering.remote());
        assert_eq!(unrendered, body);
    }

    #[test]
    fn differing_regions_become_spans_that_translate_back() {
        let host = "One [[Plan]] two ü\nthree [[Notes]]\n";
        let remote = "One [Plan](u/plan) two ü\nthree Notes\n";
        let rendering = diff_rendering(host, remote);
        assert_eq!(rendering.host(), host);
        assert_eq!(rendering.remote(), remote);
        let edited = remote.replace("two", "2");
        assert_eq!(rendering.to_host(&edited, str::to_string), "One [Plan](u/plan) 2 ü\nthree [[Notes]]\n");
        let rendering = diff_rendering("a\nvault only\nb\n", "a\nb\n");
        assert!(rendering.spans().iter().all(|span| !span.remote.is_empty()));
        assert_eq!(rendering.to_host("a\nb\nc\n", str::to_string), "a\nvault only\nb\nc\n");
    }

    #[test]
    fn labels_sizes_and_escapes() {
        assert_eq!(escape_label("a [b] \\ c"), "a \\[b\\] \\\\ c");
        assert_eq!(unescape_label(&escape_label("a [b] \\ c")), "a [b] \\ c");
        assert_eq!(percent_decode("Next%20steps%E2%80%99"), "Next steps\u{2019}");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(obsidian_size_text(obsidian_size("200").unwrap()), "200");
        assert_eq!(obsidian_size_text(obsidian_size("200x100").unwrap()), "200x100");
        assert_eq!(obsidian_size_text(obsidian_size("0x100").unwrap()), "0x100");
        assert_eq!(obsidian_size_text(ImageSize::default()), "");
        assert!(obsidian_size("Caption").is_none());
    }

    #[test]
    fn diff_rendering_handles_utf8_and_asymmetric_hunks() {
        for (host, remote) in [
            ("extra\nü\n", "ü\n"),
            ("x z yyyyyy\n012345\n", "aaaaaaaaaa z b\n012345\n"),
            ("x z yyyyyy\n0123ü\n", "aaaaaaaaaa z b\n0123ü\n"),
            ("extra\nk\n", "kbbbbbbbbb\n"),
            ("x k\nextra\n", "xxxxxxxxxx k\n"),
            ("host only\n", ""),
            ("", "remote only\n"),
        ] {
            let r = diff_rendering(host, remote);
            assert_eq!(r.host(), host, "host mismatch for ({host:?}, {remote:?})");
            assert_eq!(r.remote(), remote, "remote mismatch for ({host:?}, {remote:?})");
            if !remote.is_empty() {
                assert!(r.spans().iter().all(|s| !s.remote.is_empty()), "empty remote span for ({host:?}, {remote:?})");
            }
        }
    }

    #[test]
    fn markdown_escapes_inline_fences_code_blocks_and_embeds() {
        let vault = Vault::new();
        let l = links(&vault);
        // Markdown links are not double-escaped, empty labels fall back, ![]() is left alone.
        let body = "[a \\[b\\]](Notes.md) [](Notes.md) ![]() ![[doc.pdf|My doc|200]]";
        let (r, _) = l.render("Other.md", body);
        assert_eq!(
            r.remote(),
            "[a \\[b\\]](https://md.example/notes) [Notes](https://md.example/notes) ![]() My doc (in the vault)"
        );

        // 3-backtick inline code at line start does not swallow following links; CRLF breaks inline code.
        let body = "```code```\n[[Notes]]\r\n`unclosed\r\n\r\n[[Plan]]\n\\`not code` [[Notes]]";
        let found: Vec<_> = parse_links(body).into_iter().map(|lk| lk.text(body)).collect();
        assert_eq!(found, ["[[Notes]]", "[[Plan]]", "[[Notes]]"]);

        // pull skips edits inside fenced code blocks in HedgeDoc.
        let host = "```md\nhello\n```\n[[Notes]]\n";
        let (rendered, _) = l.render("Plan.md", host);
        let edited = rendered.remote().replace("hello", "[Notes](https://md.example/notes)");
        assert_eq!(l.pull("Plan.md", &rendered, &edited), "```md\n[Notes](https://md.example/notes)\n```\n[[Notes]]\n");

        // Unrecognized #anchor on another bound note is preserved; trailing slash on server_url works.
        let l_slash = Links { host: &vault, server_url: "https://md.example/", header_style: HeaderStyle::KeepCase };
        assert_eq!(
            l_slash.unrender("Plan.md", "", "[x](https://md.example/notes#Missing)"),
            "[x](https://md.example/notes#Missing)"
        );
        assert_eq!(l_slash.unrender("Plan.md", "", "[Notes](https://md.example/notes)"), "[[Notes]]");

        // Unparseable wikilink characters fall back to Markdown with escaped parens.
        assert_eq!(l.unrender("Plan.md", "", "[a \\[\\[b](https://md.example/notes)"), "[a \\[\\[b](Notes.md)");
        let mut md_vault = Vault::new();
        md_vault.style = LinkStyle::Markdown;
        md_vault.notes.insert("Notes.md", "# 1) First\n");
        let l_md = links(&md_vault);
        assert_eq!(
            l_md.unrender("Plan.md", "", "[Notes > 1) First](https://md.example/notes#1-First)"),
            "[Notes > 1) First](Notes.md#1%29%20First)"
        );

        // embedded_files deduplicates and resolves before checking extension.
        assert_eq!(l.embedded_files("Plan.md", "![[photo.png]] ![[photo.png]]"), vec!["img/photo.png"]);
    }
}
