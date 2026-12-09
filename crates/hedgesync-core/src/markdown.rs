//! HedgeDoc 1's own Markdown conventions, for programs that translate
//! between HedgeDoc and another Markdown dialect (a vault): the ids HedgeDoc
//! gives headings (what `#anchor` links point at), its image size syntax,
//! and which URLs are uploads to a server.
//!
//! Heading ids follow HedgeDoc 1.10's renderer (`public/js/extra.js`,
//! markdown-it 13 with `typographer`): the heading is rendered, HTML tags are
//! stripped, whitespace becomes `-`, and ASCII punctuation except `-` and
//! `_` is removed. What rendering changes matters: `"quotes"` and
//! apostrophes become typographic ones (which stay in the id), `--` becomes
//! `–`, `&` becomes `amp` (from `&amp;`), and link targets disappear while
//! their text stays. Emoji shortcodes and math are not rendered here, so a
//! heading containing them may get a different id than in the browser.

/// How a server turns headings into ids: its `linkifyHeaderStyle` setting
/// (see [`crate::api::Api::server_config`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeaderStyle {
    /// HedgeDoc's default: case kept; duplicates get `1`, `2`, ... appended.
    #[default]
    KeepCase,
    /// Lower case; duplicates as with `KeepCase`.
    LowerCase,
    /// Lower case, duplicates get `-1`, `-2`, ... (GitHub's scheme).
    Gfm,
}

impl HeaderStyle {
    /// The style a `linkifyHeaderStyle` value names.
    pub fn parse(value: &str) -> Option<HeaderStyle> {
        match value {
            "keep-case" => Some(HeaderStyle::KeepCase),
            "lower-case" => Some(HeaderStyle::LowerCase),
            "gfm" => Some(HeaderStyle::Gfm),
            _ => None,
        }
    }
}

/// What a server's `/config` ([`crate::api::Api::server_config`]) says
/// about the conventions above.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conventions {
    /// How headings become ids (`keep-case` when the server doesn't say).
    pub header_style: HeaderStyle,
    /// Who may upload: `all`, `registered` or `none` (empty when the
    /// server doesn't say).
    pub uploads: String,
    /// The types uploads may have (by default HedgeDoc's image types).
    pub upload_types: Vec<String>,
}

impl Conventions {
    pub fn from_config(config: &serde_json::Map<String, serde_json::Value>) -> Conventions {
        let text = |k: &str| config.get(k).and_then(|v| v.as_str()).unwrap_or_default();
        Conventions {
            header_style: HeaderStyle::parse(text("linkifyHeaderStyle")).unwrap_or_default(),
            uploads: text("enableUploads").to_owned(),
            upload_types: config
                .get("allowedUploadMimeTypes")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
        }
    }

    /// Whether a signed-in user may upload a file of this type.
    pub fn accepts_upload(&self, content_type: &str) -> bool {
        self.uploads != "none" && self.upload_types.iter().any(|t| t.eq_ignore_ascii_case(content_type))
    }
}

/// A heading of a note, with the id HedgeDoc gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    /// 1 to 6.
    pub level: u8,
    /// The heading's Markdown source, without the `#` markers.
    pub text: String,
    /// The id, unique within the note.
    pub id: String,
    /// Zero-based line of the heading.
    pub line: usize,
}

/// The id HedgeDoc gives a heading with this Markdown text, before making
/// it unique within the note (see [`headings`]).
pub fn heading_id(text: &str, style: HeaderStyle) -> String {
    let html = render_inline(text.trim());
    let mut slug = String::with_capacity(html.len());
    let mut in_space = false;
    for c in html.trim().chars() {
        if c.is_whitespace() {
            if !in_space {
                slug.push('-');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        if !(c.is_ascii_punctuation() && c != '-' && c != '_') {
            slug.push(c);
        }
    }
    match style {
        HeaderStyle::KeepCase => slug,
        HeaderStyle::LowerCase | HeaderStyle::Gfm => slug.to_lowercase(),
    }
}

/// The headings of a note in order, with the ids HedgeDoc gives them once
/// the whole note is rendered (duplicates made unique as `style` does).
/// ATX (`# Title`) and setext (underlined) headings count; those in code
/// blocks and in the YAML block at the top don't.
pub fn headings(doc: &str, style: HeaderStyle) -> Vec<Heading> {
    let mut found = Vec::new();
    let lines: Vec<&str> = doc.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut fence: Option<(char, usize)> = None;
    let mut i = 0;
    // HedgeDoc's YAML metadata block.
    if lines.first().is_some_and(|l| l.trim_end() == "---") {
        if let Some(end) = lines.iter().skip(1).position(|l| matches!(l.trim_end(), "---" | "...")) {
            i = end + 2;
        }
    }
    let mut paragraph: Option<usize> = None;
    while i < lines.len() {
        let line = lines[i];
        let indent = line.len() - line.trim_start_matches(' ').len();
        let body = line.trim_start_matches(' ');
        if let Some((c, n)) = fence {
            let run = body.chars().take_while(|&x| x == c).count();
            if indent < 4 && run >= n && body[run * c.len_utf8()..].trim().is_empty() {
                fence = None;
            }
            i += 1;
            continue;
        }
        if indent < 4 {
            let tick = body.chars().take_while(|&x| x == '`').count();
            let tilde = body.chars().take_while(|&x| x == '~').count();
            if tick >= 3 || tilde >= 3 {
                fence = Some(if tick >= 3 { ('`', tick) } else { ('~', tilde) });
                paragraph = None;
                i += 1;
                continue;
            }
            if let Some((level, text)) = atx(body) {
                found.push((level, text.to_owned(), i));
                paragraph = None;
                i += 1;
                continue;
            }
            if let Some(start) = paragraph {
                let t = body.trim_end();
                let level = if !t.is_empty() && t.chars().all(|c| c == '=') {
                    Some(1)
                } else if !t.is_empty() && t.chars().all(|c| c == '-') {
                    Some(2)
                } else {
                    None
                };
                if let Some(level) = level {
                    let text = lines[start..i].iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ");
                    found.push((level, text, start));
                    paragraph = None;
                    i += 1;
                    continue;
                }
            }
        }
        if body.trim().is_empty() {
            paragraph = None;
        } else if paragraph.is_none() && indent < 4 && starts_paragraph(body) {
            paragraph = Some(i);
        }
        i += 1;
    }
    let mut ids: Vec<String> = found.iter().map(|(_, text, _)| heading_id(text, style)).collect();
    unique_ids(&mut ids, style);
    found.into_iter().zip(ids).map(|((level, text, line), id)| Heading { level, text, id, line }).collect()
}

/// The ids HedgeDoc gives headings with these Markdown texts, in this order
/// in one note (for a host that knows a note's headings but not its text).
pub fn heading_ids(texts: &[String], style: HeaderStyle) -> Vec<String> {
    let mut ids: Vec<String> = texts.iter().map(|text| heading_id(text, style)).collect();
    unique_ids(&mut ids, style);
    ids
}

/// Make ids unique the way HedgeDoc does after rendering a whole note.
fn unique_ids(ids: &mut [String], style: HeaderStyle) {
    if style == HeaderStyle::Gfm {
        let mut taken = std::collections::HashSet::new();
        for id in ids.iter_mut() {
            let base = id.clone();
            let mut n = 1;
            while taken.contains(id.as_str()) {
                *id = format!("{base}-{n}");
                n += 1;
            }
            taken.insert(id.clone());
        }
        return;
    }
    // The legacy pass: each heading in turn renames the others that share
    // its id to id + their position among them.
    for i in 0..ids.len() {
        let id = ids[i].clone();
        if id.is_empty() {
            continue;
        }
        let same: Vec<usize> = (0..ids.len()).filter(|&k| ids[k] == id).collect();
        for (j, k) in same.into_iter().enumerate() {
            if k != i {
                ids[k] = format!("{id}{j}");
            }
        }
    }
}

/// An ATX heading's level and text.
fn atx(body: &str) -> Option<(u8, &str)> {
    let level = body.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &body[level..];
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let mut text = rest.trim();
    // A closing run of #, if separated by a space (or the whole text).
    let without = text.trim_end_matches('#');
    if without.is_empty() || without.ends_with([' ', '\t']) {
        text = without.trim_end();
    }
    Some((level as u8, text))
}

/// Whether a line can start a paragraph (that a setext underline turns
/// into a heading), rather than a list item, quote, table or rule.
fn starts_paragraph(body: &str) -> bool {
    let first = body.chars().next().unwrap_or(' ');
    if matches!(first, '>' | '|' | '<') {
        return false;
    }
    if matches!(first, '-' | '*' | '+') && body[1..].starts_with([' ', '\t']) {
        return false;
    }
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    !(digits > 0 && body[digits..].starts_with(['.', ')']))
}

/// The heading as HedgeDoc's renderer leaves it for the id: the text of the
/// rendered HTML with `&`, `<` and `>` escaped as the browser serializes
/// them, tags removed.
fn render_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::new();
    inline(&chars, &mut plain);
    let typographic = typographer(&plain);
    let mut html = String::with_capacity(typographic.len());
    for c in typographic.chars() {
        match c {
            CODE_START | CODE_END => {}
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '\u{a0}' => html.push_str("&nbsp;"),
            c => html.push(c),
        }
    }
    html
}

/// Marks around code span text, which the typographer leaves alone.
const CODE_START: char = '\u{e000}';
const CODE_END: char = '\u{e001}';

/// Inline Markdown to its visible text: links keep their text, images and
/// HTML tags vanish, code spans keep their content, escapes are resolved,
/// and `_` emphasis markers go.
fn inline(c: &[char], out: &mut String) {
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '\\' if c.get(i + 1).is_some_and(|n| n.is_ascii_punctuation()) => {
                out.push(c[i + 1]);
                i += 2;
            }
            '`' => {
                let run = c[i..].iter().take_while(|&&x| x == '`').count();
                if let Some(end) = find_run(c, i + run, '`', run) {
                    let code: String = c[i + run..end].iter().collect();
                    let code = code.replace('\n', " ");
                    let trimmed = if code.len() > 2 && code.starts_with(' ') && code.ends_with(' ') {
                        &code[1..code.len() - 1]
                    } else {
                        &code
                    };
                    out.push(CODE_START);
                    out.push_str(trimmed);
                    out.push(CODE_END);
                    i = end + run;
                } else {
                    out.extend(&c[i..i + run]);
                    i += run;
                }
            }
            '!' if c.get(i + 1) == Some(&'[') => match link_end(c, i + 1) {
                Some((_, end)) => i = end,
                None => {
                    out.push('!');
                    i += 1;
                }
            },
            '[' => match link_end(c, i) {
                Some((text_end, end)) => {
                    inline(&c[i + 1..text_end], out);
                    i = end;
                }
                None => {
                    out.push('[');
                    i += 1;
                }
            },
            '<' => match tag_end(c, i) {
                Some((end, autolink)) => {
                    if autolink {
                        out.extend(&c[i + 1..end - 1]);
                    }
                    i = end;
                }
                None => {
                    out.push('<');
                    i += 1;
                }
            },
            '_' => {
                let run = c[i..].iter().take_while(|&&x| x == '_').count();
                let before = i.checked_sub(1).map(|k| c[k]);
                let after = c.get(i + run).copied();
                let word = |x: Option<char>| x.is_some_and(char::is_alphanumeric);
                // Inside a word underscores are literal (snake_case).
                if word(before) && word(after) {
                    out.extend(&c[i..i + run]);
                }
                i += run;
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
}

/// The index of the next run of exactly `n` `ch`s from `from`.
fn find_run(c: &[char], from: usize, ch: char, n: usize) -> Option<usize> {
    let mut i = from;
    while i < c.len() {
        if c[i] == ch {
            let run = c[i..].iter().take_while(|&&x| x == ch).count();
            if run == n {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// For `[text](dest)` or `[text][ref]` starting at `open`: where the text
/// ends (its `]`) and where the link ends.
fn link_end(c: &[char], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0;
    let mut i = open;
    let close = loop {
        match c.get(i)? {
            '\\' => i += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    break i;
                }
            }
            _ => {}
        }
        i += 1;
    };
    match c.get(close + 1) {
        Some('(') => {
            let mut depth = 0;
            let mut j = close + 1;
            loop {
                match c.get(j)? {
                    '\\' => j += 1,
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((close, j + 1));
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        Some('[') => {
            let end = c[close + 1..].iter().position(|&x| x == ']')? + close + 1;
            Some((close, end + 1))
        }
        _ => None,
    }
}

/// An HTML tag or autolink at `open`: where it ends, and whether it is an
/// autolink (`<https://...>`, whose URL is its visible text).
fn tag_end(c: &[char], open: usize) -> Option<(usize, bool)> {
    let close = c[open..].iter().position(|&x| x == '>')? + open;
    let inner: String = c[open + 1..close].iter().collect();
    if inner.is_empty() || inner.contains(char::is_whitespace) && !inner.starts_with(|x: char| x.is_ascii_alphabetic())
    {
        return None;
    }
    let scheme = inner.split_once(':').map(|(s, _)| s).unwrap_or("");
    let autolink = !scheme.is_empty()
        && scheme.len() >= 2
        && scheme.chars().all(|x| x.is_ascii_alphanumeric() || "+.-".contains(x))
        && !inner.contains(char::is_whitespace);
    let email = !autolink && inner.contains('@') && !inner.contains(char::is_whitespace) && !inner.contains('/');
    if autolink || email {
        return Some((close + 1, true));
    }
    let name = inner.strip_prefix('/').unwrap_or(&inner);
    let tag = name.starts_with(|x: char| x.is_ascii_alphabetic())
        && name.chars().take_while(|x| !x.is_whitespace() && *x != '/').all(|x| x.is_ascii_alphanumeric() || x == '-');
    let comment = inner.starts_with("!--");
    (tag || comment).then_some((close + 1, false))
}

/// markdown-it's typographer: replacements and smart quotes, outside code.
fn typographer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // Replacements, piece by piece between code spans.
    let mut rest = text;
    while !rest.is_empty() {
        let (prose, code) = match rest.find(CODE_START) {
            Some(start) => {
                let end = rest[start..].find(CODE_END).map_or(rest.len(), |e| start + e + CODE_END.len_utf8());
                (&rest[..start], &rest[start..end])
            }
            None => (rest, ""),
        };
        out.push_str(&replacements(prose));
        out.push_str(code);
        rest = &rest[prose.len() + code.len()..];
    }
    smart_quotes(&out)
}

fn replacements(s: &str) -> String {
    let mut s = s.to_owned();
    for (from, to) in
        [("(c)", "©"), ("(C)", "©"), ("(r)", "®"), ("(R)", "®"), ("(tm)", "™"), ("(TM)", "™"), ("+-", "±")]
    {
        s = s.replace(from, to);
    }
    // Runs of dots become an ellipsis (markdown-it: `?..`/`!..` first).
    let mut dotted = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '.' {
            let run = chars[i..].iter().take_while(|&&c| c == '.').count();
            let after_mark = i > 0 && matches!(chars[i - 1], '?' | '!');
            if run >= 2 {
                dotted.push_str(if after_mark { ".." } else { "…" });
            } else {
                dotted.push('.');
            }
            i += run;
        } else {
            dotted.push(chars[i]);
            i += 1;
        }
    }
    dashes(&dotted)
}

/// `---` → em dash, `--` → en dash, where markdown-it replaces them.
fn dashes(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] != '-' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let run = c[i..].iter().take_while(|&&x| x == '-').count();
        let before = i.checked_sub(1).map(|k| c[k]);
        let after = c.get(i + run).copied();
        let space = |x: Option<char>| x.is_none_or(char::is_whitespace);
        if run == 3 {
            out.push('—');
        } else if run == 2 && (space(before) && space(after) || !space(before) && !space(after)) {
            out.push('–');
        } else {
            out.extend(&c[i..i + run]);
        }
        i += run;
    }
    out
}

/// Straight quotes to typographic ones, as markdown-it's smartquotes: a
/// quote that can open pairs with a later one that can close; an
/// apostrophe inside a word, or an unpaired closing single quote, becomes
/// `’`; other unpaired quotes stay straight.
fn smart_quotes(s: &str) -> String {
    let mut c: Vec<char> = s.chars().collect();
    let punct = |x: char| x.is_ascii_punctuation() || matches!(x, '–' | '—' | '…' | '‘' | '’' | '“' | '”');
    let mut open: Vec<(usize, char)> = Vec::new();
    let mut in_code = false;
    for i in 0..c.len() {
        match c[i] {
            CODE_START => in_code = true,
            CODE_END => in_code = false,
            q @ ('"' | '\'') if !in_code => {
                let before = i.checked_sub(1).map(|k| c[k]).filter(|&x| x != CODE_END);
                let after = c.get(i + 1).copied().filter(|&x| x != CODE_START);
                let space_before = before.is_none_or(char::is_whitespace);
                let space_after = after.is_none_or(char::is_whitespace);
                let punct_before = before.is_some_and(punct);
                let punct_after = after.is_some_and(punct);
                let mut can_open = !space_after && (!punct_after || space_before || punct_before);
                let mut can_close = !space_before && (!punct_before || space_after || punct_after);
                if q == '"' && can_open && can_close {
                    can_open = punct_before;
                    can_close = punct_after;
                }
                if q == '\'' && before.is_some_and(char::is_alphanumeric) && after.is_some_and(char::is_alphanumeric) {
                    c[i] = '’';
                    continue;
                }
                if can_close {
                    if let Some(pos) = open.iter().rposition(|&(_, oq)| oq == q) {
                        let (start, _) = open[pos];
                        open.truncate(pos);
                        let (l, r) = if q == '"' { ('“', '”') } else { ('‘', '’') };
                        c[start] = l;
                        c[i] = r;
                        continue;
                    }
                }
                if can_open {
                    open.push((i, q));
                } else if can_close && q == '\'' {
                    c[i] = '’';
                }
            }
            _ => {}
        }
    }
    c.into_iter().collect()
}

/// A size given to an image: HedgeDoc writes `![alt](url =200x100)`
/// (either number may be left out), Obsidian `![[img.png|200x100]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageSize {
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl ImageSize {
    /// `200`, `200x100` or `x100`, as Obsidian writes a size after `|`.
    pub fn parse_obsidian(s: &str) -> Option<ImageSize> {
        let (w, h) = s.trim().split_once('x').unwrap_or((s.trim(), ""));
        Self::from_parts(w, h)
    }

    /// The Obsidian form: `200`, `200x100`, or `0x100` for a height alone.
    pub fn to_obsidian(&self) -> String {
        match (self.width, self.height) {
            (Some(w), None) => w.to_string(),
            (w, Some(h)) => format!("{}x{h}", w.unwrap_or(0)),
            (None, None) => String::new(),
        }
    }

    /// The HedgeDoc form after `=`: `200x`, `200x100`, `x100`.
    pub fn to_hedgedoc(&self) -> String {
        let n = |v: Option<u32>| v.map(|v| v.to_string()).unwrap_or_default();
        format!("{}x{}", n(self.width), n(self.height))
    }

    fn from_parts(w: &str, h: &str) -> Option<ImageSize> {
        let num = |s: &str| if s.is_empty() { Ok(None) } else { s.parse::<u32>().map(|v| Some(v).filter(|&v| v > 0)) };
        let size = ImageSize { width: num(w).ok()?, height: num(h).ok()? };
        (size.width.is_some() || size.height.is_some()).then_some(size)
    }
}

/// Split HedgeDoc's size off an image destination (the text between the
/// parentheses of `![alt](...)`): `url =200x` gives `url` and the size.
/// A title (`url "title" =200x`) stays with the URL.
pub fn split_image_size(destination: &str) -> (&str, Option<ImageSize>) {
    let trimmed = destination.trim_end();
    if let Some((rest, size)) = trimmed.rsplit_once(" =") {
        if let Some((w, h)) = size.split_once('x') {
            if let Some(size) = ImageSize::from_parts(w, h) {
                return (rest.trim_end(), Some(size));
            }
        }
    }
    (destination, None)
}

/// An image in HedgeDoc's Markdown, with its size if given.
pub fn image(alt: &str, url: &str, size: Option<ImageSize>) -> String {
    match size {
        Some(size) => format!("![{alt}]({url} ={})", size.to_hedgedoc()),
        None => format!("![{alt}]({url})"),
    }
}

/// The file name of an upload to this server, if `url` is one:
/// `https://md.example.com/uploads/abc.png` gives `abc.png`. Uploads only
/// live on the server when it stores them itself (its default); with S3,
/// MinIO, Azure, imgur or lutim they are elsewhere and this gives None.
pub fn upload_name(server_url: &str, url: &str) -> Option<String> {
    let prefix = format!("{}/uploads/", server_url.trim_end_matches('/'));
    let raw = url.strip_prefix(&prefix)?;
    let raw = raw.split(['?', '#']).next().unwrap_or_default();
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    let name = crate::links::percent_decode(raw);
    (!name.is_empty() && !matches!(name.as_str(), "." | "..") && !name.contains(['/', '\\'])).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> String {
        heading_id(text, HeaderStyle::KeepCase)
    }

    #[test]
    fn ids_as_in_hedgedocs_config_example() {
        // From HedgeDoc's lib/config/default.js.
        let h = "3.1. Good Morning my Friend! - Do you have 5$?";
        assert_eq!(heading_id(h, HeaderStyle::KeepCase), "31-Good-Morning-my-Friend---Do-you-have-5");
        assert_eq!(heading_id(h, HeaderStyle::LowerCase), "31-good-morning-my-friend---do-you-have-5");
        assert_eq!(heading_id(h, HeaderStyle::Gfm), "31-good-morning-my-friend---do-you-have-5");
    }

    /// Ids computed by HedgeDoc 1.10.4's renderer (markdown-it 13.0.2 with
    /// its options, xss 1.0.15, the slug function from `extra.js`).
    const REFERENCE: &[(&str, &str)] = &[
        ("3.1. Good Morning my Friend! - Do you have 5$?", "31-Good-Morning-my-Friend---Do-you-have-5"),
        ("Über *uns* & __mehr__", "Über-uns-amp-mehr"),
        ("[Plans](https://md.example.com/abc) for `v2.1`", "Plans-for-v21"),
        ("snake_case and _emphasis_", "snake_case-and-emphasis"),
        ("Tom's \"best\" plan", "Tom’s-“best”-plan"),
        ("A -- B --- C", "A-–-B-—-C"),
        ("Wait... (c) 2026", "Wait…-©-2026"),
        ("<b>Bold</b> ![logo](x.png) <https://x.org>", "Bold-httpsxorg"),
        ("a < b > c", "a-lt-b-gt-c"),
        ("Rock 'n' roll", "Rock-‘n’-roll"),
        ("'single' and \"double\"", "‘single’-and-“double”"),
        ("it's 5 o'clock", "it’s-5-o’clock"),
        ("Q&A: what?", "QampA-what"),
        ("x -- y", "x-–-y"),
        ("a--b", "a–b"),
        ("Hi!.. and ?...", "Hi-and-"),
        ("code `a & b` here", "code-a-amp-b-here"),
        ("https://example.com/x bare", "httpsexamplecomx-bare"),
        ("mail me@example.com", "mail-meexamplecom"),
        ("~~strike~~ ==mark== ++ins++", "strike-mark-ins"),
        ("tabs\tand  spaces", "tabs-and-spaces"),
        ("\"unclosed", "unclosed"),
        ("end'", "end’"),
        ("(tm) (r) +-", "™-®-±"),
    ];

    #[test]
    fn ids_match_hedgedocs_renderer() {
        for (text, expected) in REFERENCE {
            assert_eq!(id(text), *expected, "heading {text:?}");
        }
    }

    #[test]
    fn headings_of_a_note() {
        let doc = "---\ntitle: x\n# not a heading\n---\n# Notes\ntext\n\n```\n# code\n```\n## Notes\nSetext\n======\n- item\n---\n### Notes #\n#nospace\n";
        let all = headings(doc, HeaderStyle::KeepCase);
        let got: Vec<(u8, &str, &str, usize)> =
            all.iter().map(|h| (h.level, h.text.as_str(), h.id.as_str(), h.line)).collect();
        assert_eq!(
            got,
            [
                (1, "Notes", "Notes", 4),
                (2, "Notes", "Notes1", 10),
                (1, "Setext", "Setext", 11),
                (3, "Notes", "Notes2", 15)
            ]
        );
        let gfm: Vec<String> = headings(doc, HeaderStyle::Gfm).into_iter().map(|h| h.id).collect();
        assert_eq!(gfm, ["notes", "notes-1", "setext", "notes-2"]);
    }

    #[test]
    fn legacy_duplicates_can_collide_like_hedgedocs() {
        let ids: Vec<String> = headings("# A\n# A\n# A1\n", HeaderStyle::KeepCase).into_iter().map(|h| h.id).collect();
        assert_eq!(ids, ["A", "A1", "A11"]);
    }

    #[test]
    fn image_sizes() {
        assert_eq!(split_image_size("a.png =200x"), ("a.png", Some(ImageSize { width: Some(200), height: None })));
        assert_eq!(
            split_image_size("a.png \"t\" =x50"),
            ("a.png \"t\"", Some(ImageSize { width: None, height: Some(50) }))
        );
        assert_eq!(split_image_size("a.png"), ("a.png", None));
        assert_eq!(split_image_size("a.png =big"), ("a.png =big", None));
        let size = ImageSize::parse_obsidian("200x100").unwrap();
        assert_eq!((size.to_hedgedoc(), size.to_obsidian()), ("200x100".into(), "200x100".into()));
        assert_eq!(ImageSize::parse_obsidian("200").unwrap().to_hedgedoc(), "200x");
        assert_eq!(ImageSize::parse_obsidian("big"), None);
        assert_eq!(image("logo", "u.png", Some(size)), "![logo](u.png =200x100)");
    }

    #[test]
    fn conventions_from_the_config_script() {
        let script = "window.version = '1.10.4'\nwindow.enableUploads = 'registered'\nwindow.allowedUploadMimeTypes = [\"image/png\",\"image/jpeg\"]\nwindow.linkifyHeaderStyle = 'gfm'\n";
        let c = Conventions::from_config(&crate::api::parse_config_script(script));
        assert_eq!(c.header_style, HeaderStyle::Gfm);
        assert!(c.accepts_upload("image/PNG") && !c.accepts_upload("application/pdf"));
        let old = Conventions::from_config(&crate::api::parse_config_script("window.version = '1.5.0'\n"));
        assert_eq!(old.header_style, HeaderStyle::KeepCase);
        assert!(!old.accepts_upload("image/png"));
    }

    #[test]
    fn uploads() {
        let s = "https://md.example.com/";
        assert_eq!(upload_name(s, "https://md.example.com/uploads/abc.png").as_deref(), Some("abc.png"));
        assert_eq!(upload_name(s, "https://md.example.com/uploads/abc.png?x=1").as_deref(), Some("abc.png"));
        assert_eq!(upload_name(s, "https://md.example.com/uploads/1-a%20b.png").as_deref(), Some("1-a b.png"));
        assert_eq!(upload_name(s, "https://md.example.com/uploads/.."), None);
        assert_eq!(upload_name(s, "https://md.example.com/uploads/%2e%2e"), None);
        assert_eq!(upload_name(s, "https://md.example.com/uploads/a%2fb.png"), None);
        assert_eq!(upload_name(s, "https://md.example.com/abc"), None);
        assert_eq!(upload_name(s, "https://other.example.com/uploads/abc.png"), None);
    }

    #[test]
    fn heading_ids_handles_duplicates_per_style() {
        let texts = vec!["Setup".to_owned(), "Setup".to_owned(), "Setup1".to_owned()];
        assert_eq!(heading_ids(&texts, HeaderStyle::KeepCase), ["Setup", "Setup1", "Setup11"]);
        assert_eq!(heading_ids(&texts, HeaderStyle::LowerCase), ["setup", "setup1", "setup11"]);
        assert_eq!(heading_ids(&texts, HeaderStyle::Gfm), ["setup", "setup-1", "setup1"]);
    }
}
