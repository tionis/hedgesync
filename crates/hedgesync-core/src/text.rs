//! UTF-16 helpers. HedgeDoc (CodeMirror, JavaScript strings) counts text in
//! UTF-16 code units, so every offset and length on the wire is one. The API
//! takes and returns Rust strings; these helpers translate.

// Both helpers work on bytes, not chars: in UTF-8 every byte that isn't a
// continuation byte (0b10xxxxxx) starts a character, which is one UTF-16
// unit, or two when it starts a 4-byte sequence (>= 0xF0). Counting that per
// byte has no branches, so the compiler vectorizes it; decoding chars is
// several times slower on large notes.

/// Bytes skipped at once by [`byte_index`] while the offset lies further on.
const SKIP: usize = 256;

#[cfg(target_arch = "wasm32")]
fn units_of(bytes: &[u8]) -> usize {
    units_by_word(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
fn units_of(bytes: &[u8]) -> usize {
    let mut total = 0;
    // At most 510 units per 255 bytes: a 16-bit accumulator keeps the vector
    // lanes narrow (measured 3x faster than `chars().count()`).
    for chunk in bytes.chunks(255) {
        let mut units = 0u16;
        for &b in chunk {
            units += ((b & 0xC0) != 0x80) as u16 + (b >= 0xF0) as u16;
        }
        total += units as usize;
    }
    total
}

/// WASM: the loop above doesn't vectorize there (not even with simd128), so
/// count 8 bytes at a time in a word; `i64.popcnt` is one instruction.
/// Measured 4x faster than the loop in WASM.
#[cfg(any(target_arch = "wasm32", test))]
fn units_by_word(bytes: &[u8]) -> usize {
    const LOW: u64 = 0x0101_0101_0101_0101;
    let (words, rest) = bytes.as_chunks::<8>();
    let rest: usize = rest.iter().map(|&b| ((b & 0xC0) != 0x80) as usize + (b >= 0xF0) as usize).sum();
    let mut total = 0;
    for word in words {
        let w = u64::from_le_bytes(*word);
        let continuation = (w >> 7) & !(w >> 6) & LOW;
        let four_byte_lead = (w >> 7) & (w >> 6) & (w >> 5) & (w >> 4) & LOW;
        total += 8 - continuation.count_ones() as usize + four_byte_lead.count_ones() as usize;
    }
    total + rest
}

/// Length of `s` in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    units_of(s.as_bytes())
}

/// Byte index in `s` of the UTF-16 offset `units`, or `None` when `units`
/// is past the end or falls between the two halves of a surrogate pair.
pub fn byte_index(s: &str, units: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut counted = 0;
    let mut i = 0;
    // Skip whole chunks while the offset lies past them. A chunk's count
    // includes characters that start in it and end in the next one, so the
    // offset (always at a character start) is never inside a skipped chunk.
    while i + SKIP <= bytes.len() {
        let next = counted + units_of(&bytes[i..i + SKIP]);
        if next > units {
            break;
        }
        counted = next;
        i += SKIP;
    }
    while i < bytes.len() {
        let b = bytes[i];
        if (b & 0xC0) != 0x80 {
            if counted == units {
                return Some(i);
            }
            counted += 1 + (b >= 0xF0) as usize;
            if counted > units {
                return None;
            }
        }
        i += 1;
    }
    (counted == units).then_some(bytes.len())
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

    #[test]
    fn agrees_with_chars_across_chunk_boundaries() {
        // Every offset of a text mixing 1- to 4-byte characters, long enough
        // to cross several chunks, against the obvious char-based version.
        let text: String = "aä€😀\nb".repeat(200);
        let mut expected = vec![Some(0)];
        let mut counted = 0;
        for (i, c) in text.char_indices() {
            if c.len_utf16() == 2 {
                expected.push(None);
            }
            counted += c.len_utf16();
            expected.push(Some(i + c.len_utf8()));
        }
        assert_eq!(utf16_len(&text), counted);
        for (units, want) in expected.iter().enumerate() {
            assert_eq!(byte_index(&text, units), *want, "offset {units}");
        }
        assert_eq!(byte_index(&text, counted + 1), None);
        assert_eq!(utf16_len(""), 0);
        // The WASM counter agrees on every length and alignment.
        for start in 0..8 {
            for end in start..text.len().min(start + 80) {
                let bytes = &text.as_bytes()[start..end];
                assert_eq!(units_by_word(bytes), units_of(bytes), "{start}..{end}");
            }
        }
        assert_eq!(units_by_word(text.as_bytes()), counted);
        assert_eq!(byte_index("", 0), Some(0));
    }
}
