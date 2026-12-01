//! Who else has the note open, and where their cursors are.
//!
//! HedgeDoc 1 tracks users per connection (socket ID) and exchanges cursors
//! as CodeMirror 5 positions: a zero-based line and a column counted in
//! UTF-16 code units. [`Cursor::from_offset`] and [`Cursor::to_offset`]
//! convert to and from byte offsets in a Rust string.

use serde_json::Value;

/// A cursor position: zero-based line, and column in UTF-16 code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Cursor {
    pub line: u32,
    pub ch: u32,
}

impl Cursor {
    /// The cursor at byte offset `offset` of `text` (clamped to the text, and
    /// moved back to a character boundary).
    pub fn from_offset(text: &str, offset: usize) -> Cursor {
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        Cursor { line: before.matches('\n').count() as u32, ch: crate::text::utf16_len(&before[line_start..]) as u32 }
    }

    /// The byte offset of this cursor in `text`, clamped to existing lines and
    /// line ends; a column inside a surrogate pair goes to the pair's start.
    pub fn to_offset(self, text: &str) -> usize {
        let mut line_start = 0;
        for _ in 0..self.line {
            match text[line_start..].find('\n') {
                Some(i) => line_start += i + 1,
                None => return text.len(),
            }
        }
        let line = &text[line_start..];
        let line = &line[..line.find('\n').unwrap_or(line.len())];
        let mut units = 0;
        for (i, c) in line.char_indices() {
            units += c.len_utf16();
            if units > self.ch as usize {
                return line_start + i;
            }
        }
        line_start + line.len()
    }

    pub(crate) fn from_json(v: &Value) -> Option<Cursor> {
        let n = |k: &str| v[k].as_f64().filter(|x| x.is_finite() && *x >= 0.0).map(|x| x.floor() as u32);
        Some(Cursor { line: n("line")?, ch: n("ch")? })
    }

    pub(crate) fn to_json(self) -> Value {
        serde_json::json!({ "line": self.line, "ch": self.ch })
    }
}

/// Someone connected to the note (one per connection, so a person with two
/// tabs appears twice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The connection's ID.
    pub id: String,
    /// The account ID, for signed-in users.
    pub user_id: Option<String>,
    pub login: bool,
    /// The display name (HedgeDoc names anonymous users "Guest ...").
    pub name: Option<String>,
    /// The color the server gave this connection, as CSS (`#rrggbb`).
    pub color: Option<String>,
    pub photo: Option<String>,
    /// Where the user's cursor is, while their editor has focus.
    pub cursor: Option<Cursor>,
    pub idle: bool,
}

impl User {
    pub(crate) fn from_json(v: &Value) -> Option<User> {
        let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        Some(User {
            id: s("id")?,
            user_id: s("userid"),
            login: v["login"].as_bool().unwrap_or(false),
            name: s("name"),
            color: s("color"),
            photo: s("photo"),
            cursor: Cursor::from_json(&v["cursor"]),
            idle: v["idle"].as_bool().unwrap_or(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_count_utf16_columns() {
        let text = "ab\n😀x\n\nend";
        let c = |line, ch| Cursor { line, ch };
        assert_eq!(Cursor::from_offset(text, 0), c(0, 0));
        assert_eq!(Cursor::from_offset(text, 3), c(1, 0));
        // After the emoji: 4 bytes, 2 UTF-16 units.
        assert_eq!(Cursor::from_offset(text, 7), c(1, 2));
        assert_eq!(Cursor::from_offset(text, 5), c(1, 0), "inside a character goes back to its start");
        assert_eq!(Cursor::from_offset(text, 99), c(3, 3));
        for offset in [0, 2, 3, 7, 8, 9, 10, 13] {
            assert_eq!(Cursor::from_offset(text, offset).to_offset(text), offset);
        }
        assert_eq!(c(0, 99).to_offset(text), 2, "clamped to the line end");
        assert_eq!(c(9, 0).to_offset(text), text.len());
        assert_eq!(c(1, 1).to_offset(text), 3, "inside a surrogate pair");
    }

    #[test]
    fn users_from_hedgedoc() {
        let v = serde_json::json!({ "id": "s1", "login": true, "userid": "u1", "name": "Eric",
            "color": "#123456", "cursor": { "line": 2, "ch": 5 }, "idle": false, "type": "xs" });
        let u = User::from_json(&v).unwrap();
        assert_eq!(
            (u.id.as_str(), u.user_id.as_deref(), u.cursor),
            ("s1", Some("u1"), Some(Cursor { line: 2, ch: 5 }))
        );
        assert_eq!(User::from_json(&serde_json::json!({ "id": "s2", "cursor": null })).unwrap().cursor, None);
        assert!(User::from_json(&serde_json::json!({ "name": "no id" })).is_none());
    }
}
