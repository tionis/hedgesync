//! UTF-16 helpers. HedgeDoc (CodeMirror, JavaScript strings) counts text in
//! UTF-16 code units, so every offset and length on the wire is one. The API
//! takes and returns Rust strings; these helpers translate.

/// Length of `s` in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Byte index in `s` of the UTF-16 offset `units`, or `None` when `units`
/// is past the end or falls between the two halves of a surrogate pair.
pub fn byte_index(s: &str, units: usize) -> Option<usize> {
    if units == 0 {
        return Some(0);
    }
    let mut counted = 0;
    for (byte, ch) in s.char_indices() {
        if counted == units {
            return Some(byte);
        }
        counted += ch.len_utf16();
        if counted > units {
            return None;
        }
    }
    (counted == units).then_some(s.len())
}

/// Split `s` after `units` UTF-16 code units.
pub fn split_at_utf16(s: &str, units: usize) -> Option<(&str, &str)> {
    byte_index(s, units).map(|i| s.split_at(i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_surrogate_pairs_as_two() {
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(byte_index("a😀b", 1), Some(1));
        assert_eq!(byte_index("a😀b", 2), None);
        assert_eq!(byte_index("a😀b", 3), Some(5));
        assert_eq!(byte_index("a😀b", 4), Some(6));
        assert_eq!(byte_index("a😀b", 5), None);
        assert_eq!(split_at_utf16("äb", 1), Some(("ä", "b")));
    }
}
