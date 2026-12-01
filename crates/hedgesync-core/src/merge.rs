//! Conditional writes as pure functions. A route knows the text it last
//! synced (the base) and the text it wants now (local); the note has moved
//! on to `current`. These decide what to send without touching a session.

use crate::diff::diff;
use crate::operation::{OtError, TextOperation};

/// The result of merging a local change into the note's current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    /// The operation to send, against `current`. A no-op when there is nothing to send.
    pub operation: TextOperation,
    /// The note's text once the operation is applied.
    pub text: String,
    /// True when `text` differs from `local`: others' changes since the base
    /// were kept and the caller should take `text` as its new base and file.
    pub merged_others: bool,
}

/// Apply base → local onto `current`, keeping changes others made since the
/// base. Concurrent inserts at one position put the local text first.
pub fn merge(base: &str, local: &str, current: &str) -> Result<Merge, OtError> {
    let mine = diff(base, local);
    let theirs = diff(base, current);
    let (operation, _) = TextOperation::transform(&mine, &theirs)?;
    let text = operation.apply(current)?;
    let merged_others = text != local;
    Ok(Merge { operation, text, merged_others })
}

/// The strict form: the operation turning `current` into `local`, only when
/// nobody changed the note since the base. `None` means a conflict.
pub fn replace_if_unchanged(base: &str, local: &str, current: &str) -> Option<TextOperation> {
    (current == base).then(|| diff(current, local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_sides() {
        let m = merge("one\ntwo\nthree\n", "one\nTWO\nthree\n", "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(m.text, "one\nTWO\nthree\nfour\n");
        assert!(m.merged_others);
        assert_eq!(m.operation.apply("one\ntwo\nthree\nfour\n").unwrap(), m.text);
    }

    #[test]
    fn unchanged_remote_gives_local() {
        let m = merge("abc", "abXc", "abc").unwrap();
        assert_eq!(m.text, "abXc");
        assert!(!m.merged_others);
    }

    #[test]
    fn nothing_to_send() {
        let m = merge("abc", "abc", "abcd").unwrap();
        assert!(m.operation.is_noop());
        assert_eq!(m.text, "abcd");
    }

    #[test]
    fn strict_refuses_on_divergence() {
        assert!(replace_if_unchanged("a", "b", "a").is_some());
        assert!(replace_if_unchanged("a", "b", "c").is_none());
    }
}
