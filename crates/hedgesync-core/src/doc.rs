//! The session's document: a rope, so an edit costs O(log n) instead of a
//! copy of the whole text (JavaScript engines get this from their string
//! representation; a Rust `String` would copy on every keystroke). The text
//! as one `&str` is built on demand and cached until the next change.

use std::fmt;
use std::sync::OnceLock;

use ropey::Rope;

use crate::operation::{Op, OtError, TextOperation};
use crate::text::utf16_len;

#[derive(Default)]
pub(crate) struct Doc {
    rope: Rope,
    text: OnceLock<String>,
}

impl Doc {
    #[cfg(test)]
    pub(crate) fn new(text: &str) -> Doc {
        Doc { rope: Rope::from_str(text), text: OnceLock::new() }
    }

    /// The whole text (built once per change, then cached).
    pub(crate) fn as_str(&self) -> &str {
        self.text.get_or_init(|| self.rope.to_string())
    }

    /// Length in UTF-16 code units, in O(1).
    pub(crate) fn len_utf16(&self) -> usize {
        self.rope.len_utf16_cu()
    }

    /// The document after `op`; `self` is untouched (cloning a rope shares
    /// its chunks, so this costs O(log n) per component, not a copy).
    pub(crate) fn applied(&self, op: &TextOperation) -> Result<Doc, OtError> {
        if self.len_utf16() != op.base_len() {
            return Err(OtError(format!(
                "operation base length {} does not match document length {}",
                op.base_len(),
                self.len_utf16()
            )));
        }
        let mut rope = self.rope.clone();
        // Position in the document being built, in UTF-16 units.
        let mut pos = 0;
        for o in op.ops() {
            match o {
                Op::Retain(n) => pos += n,
                Op::Insert(s) => {
                    let at = char_index(&rope, pos, "insert")?;
                    rope.insert(at, s);
                    pos += utf16_len(s);
                }
                Op::Delete(n) => {
                    let start = char_index(&rope, pos, "delete")?;
                    let end = char_index(&rope, pos + n, "delete")?;
                    rope.remove(start..end);
                }
            }
        }
        Ok(Doc { rope, text: OnceLock::new() })
    }
}

/// The char index of a UTF-16 offset; an error inside a surrogate pair.
fn char_index(rope: &Rope, units: usize, what: &str) -> Result<usize, OtError> {
    let c = rope.utf16_cu_to_char(units);
    if rope.char_to_utf16_cu(c) != units {
        return Err(OtError(format!("{what} splits a surrogate pair")));
    }
    Ok(c)
}

impl Clone for Doc {
    /// Shares the rope; the cached string isn't copied.
    fn clone(&self) -> Doc {
        Doc { rope: self.rope.clone(), text: OnceLock::new() }
    }
}

impl PartialEq for Doc {
    fn eq(&self, other: &Doc) -> bool {
        self.rope == other.rope
    }
}

impl PartialEq<str> for Doc {
    fn eq(&self, other: &str) -> bool {
        self.rope == other
    }
}

impl From<String> for Doc {
    fn from(text: String) -> Doc {
        let doc = Doc { rope: Rope::from_str(&text), text: OnceLock::new() };
        let _ = doc.text.set(text);
        doc
    }
}

impl fmt::Debug for Doc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Doc({} UTF-16 units)", self.len_utf16())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(json: serde_json::Value) -> TextOperation {
        TextOperation::from_json(&json).unwrap()
    }

    #[test]
    fn applies_like_strings() {
        let doc = Doc::new("a😀b\nc");
        let cases = [
            serde_json::json!([1, -2, "X", 3]),
            serde_json::json!(["start ", 6]),
            serde_json::json!([6, " end"]),
            serde_json::json!([-6, "all new"]),
            serde_json::json!([3, "😁", -1, 2]),
        ];
        for c in cases {
            let o = op(c.clone());
            let want = o.apply("a😀b\nc").unwrap();
            let got = doc.applied(&o).unwrap();
            assert_eq!(got.as_str(), want, "{c}");
            assert_eq!(got.len_utf16(), utf16_len(&want));
            assert!(got == *want.as_str());
        }
        assert_eq!(doc.as_str(), "a😀b\nc", "the original is untouched");
    }

    #[test]
    fn rejects_what_strings_reject() {
        let doc = Doc::new("a😀b");
        for bad in [
            serde_json::json!([2, "x", 2]),
            serde_json::json!([2, -1, 1]),
            serde_json::json!([5]),
            serde_json::json!([3]),
        ] {
            assert!(doc.applied(&op(bad.clone())).is_err(), "{bad}");
            assert!(op(bad.clone()).apply("a😀b").is_err(), "{bad} (string)");
        }
    }
}
