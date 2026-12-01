//! Text operations in the ot.js format HedgeDoc 1 uses: a sequence of
//! retain (positive integer), insert (string) and delete (negative integer).
//! Lengths count UTF-16 code units.

use serde_json::Value;

use crate::text::{split_at_utf16, utf16_len};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Retain(usize),
    Insert(String),
    Delete(usize),
}

/// An operation could not be applied, composed or transformed: the inputs
/// don't fit together. Inside a session this means the client and server
/// disagree about the document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OtError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, OtError> {
    Err(OtError(message.into()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextOperation {
    ops: Vec<Op>,
    base_len: usize,
    target_len: usize,
}

impl TextOperation {
    pub fn new() -> Self {
        Self::default()
    }

    /// The identity operation on a document of `len` UTF-16 code units.
    pub fn identity(len: usize) -> Self {
        let mut op = Self::new();
        op.retain(len);
        op
    }

    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// Length (UTF-16 code units) of the document this applies to.
    pub fn base_len(&self) -> usize {
        self.base_len
    }

    /// Length (UTF-16 code units) of the document this produces.
    pub fn target_len(&self) -> usize {
        self.target_len
    }

    pub fn retain(&mut self, n: usize) -> &mut Self {
        if n == 0 {
            return self;
        }
        self.base_len += n;
        self.target_len += n;
        if let Some(Op::Retain(last)) = self.ops.last_mut() {
            *last += n;
        } else {
            self.ops.push(Op::Retain(n));
        }
        self
    }

    pub fn insert(&mut self, s: &str) -> &mut Self {
        if s.is_empty() {
            return self;
        }
        self.target_len += utf16_len(s);
        let n = self.ops.len();
        match self.ops.as_mut_slice() {
            [.., Op::Insert(last)] => last.push_str(s),
            // Keep inserts before deletes so equal operations look equal.
            [.., Op::Insert(prev), Op::Delete(_)] => prev.push_str(s),
            [.., Op::Delete(_)] => self.ops.insert(n - 1, Op::Insert(s.to_owned())),
            _ => self.ops.push(Op::Insert(s.to_owned())),
        }
        self
    }

    pub fn delete(&mut self, n: usize) -> &mut Self {
        if n == 0 {
            return self;
        }
        self.base_len += n;
        if let Some(Op::Delete(last)) = self.ops.last_mut() {
            *last += n;
        } else {
            self.ops.push(Op::Delete(n));
        }
        self
    }

    pub fn is_noop(&self) -> bool {
        matches!(self.ops.as_slice(), [] | [Op::Retain(_)])
    }

    pub fn apply(&self, doc: &str) -> Result<String, OtError> {
        // The length check happens on the way: the retains and deletes must
        // consume exactly the document (one pass over it, not two).
        let mismatch = || {
            err(format!("operation base length {} does not match document length {}", self.base_len, utf16_len(doc)))
        };
        let mut out = String::with_capacity(doc.len() + self.target_len.saturating_sub(self.base_len));
        let mut rest = doc;
        for op in &self.ops {
            match op {
                Op::Retain(n) => {
                    let Some((head, tail)) = split_at_utf16(rest, *n) else {
                        return if utf16_len(doc) != self.base_len {
                            mismatch()
                        } else {
                            err("retain splits a surrogate pair")
                        };
                    };
                    out.push_str(head);
                    rest = tail;
                }
                Op::Insert(s) => out.push_str(s),
                Op::Delete(n) => {
                    let Some((_, tail)) = split_at_utf16(rest, *n) else {
                        return if utf16_len(doc) != self.base_len {
                            mismatch()
                        } else {
                            err("delete splits a surrogate pair")
                        };
                    };
                    rest = tail;
                }
            }
        }
        if !rest.is_empty() {
            return mismatch();
        }
        Ok(out)
    }

    /// The operation that undoes `self` on `doc` (the document before `self`).
    pub fn invert(&self, doc: &str) -> Result<TextOperation, OtError> {
        let mut inverse = TextOperation::new();
        let mut rest = doc;
        for op in &self.ops {
            match op {
                Op::Retain(n) => {
                    inverse.retain(*n);
                    rest = split_at_utf16(rest, *n).ok_or_else(|| OtError("invert: bad retain".into()))?.1;
                }
                Op::Insert(s) => {
                    inverse.delete(utf16_len(s));
                }
                Op::Delete(n) => {
                    let (deleted, tail) =
                        split_at_utf16(rest, *n).ok_or_else(|| OtError("invert: bad delete".into()))?;
                    inverse.insert(deleted);
                    rest = tail;
                }
            }
        }
        Ok(inverse)
    }

    /// `self` followed by `next`, as one operation.
    pub fn compose(&self, next: &TextOperation) -> Result<TextOperation, OtError> {
        if self.target_len != next.base_len {
            return err("compose: the second operation does not start where the first ends");
        }
        let mut out = TextOperation::new();
        let mut a = self.ops.iter().cloned();
        let mut b = next.ops.iter().cloned();
        let mut op1 = a.next();
        let mut op2 = b.next();
        loop {
            match (op1.take(), op2.take()) {
                (None, None) => break,
                (Some(Op::Delete(n)), o2) => {
                    out.delete(n);
                    op1 = a.next();
                    op2 = o2;
                }
                (o1, Some(Op::Insert(s))) => {
                    out.insert(&s);
                    op1 = o1;
                    op2 = b.next();
                }
                (None, _) => return err("compose: first operation is too short"),
                (_, None) => return err("compose: first operation is too long"),
                (Some(Op::Retain(x)), Some(Op::Retain(y))) => {
                    let m = x.min(y);
                    out.retain(m);
                    op1 = if x > m { Some(Op::Retain(x - m)) } else { a.next() };
                    op2 = if y > m { Some(Op::Retain(y - m)) } else { b.next() };
                }
                (Some(Op::Insert(s)), Some(Op::Delete(y))) => {
                    let len = utf16_len(&s);
                    let m = len.min(y);
                    let (_, tail) = split_at_utf16(&s, m).ok_or_else(|| OtError("compose: split pair".into()))?;
                    op1 = if len > m { Some(Op::Insert(tail.to_owned())) } else { a.next() };
                    op2 = if y > m { Some(Op::Delete(y - m)) } else { b.next() };
                }
                (Some(Op::Insert(s)), Some(Op::Retain(y))) => {
                    let len = utf16_len(&s);
                    let m = len.min(y);
                    let (head, tail) = split_at_utf16(&s, m).ok_or_else(|| OtError("compose: split pair".into()))?;
                    out.insert(head);
                    op1 = if len > m { Some(Op::Insert(tail.to_owned())) } else { a.next() };
                    op2 = if y > m { Some(Op::Retain(y - m)) } else { b.next() };
                }
                (Some(Op::Retain(x)), Some(Op::Delete(y))) => {
                    let m = x.min(y);
                    out.delete(m);
                    op1 = if x > m { Some(Op::Retain(x - m)) } else { a.next() };
                    op2 = if y > m { Some(Op::Delete(y - m)) } else { b.next() };
                }
            }
        }
        Ok(out)
    }

    /// Transform concurrent `a` and `b` (same base) into `(a', b')` with
    /// `b' ∘ a == a' ∘ b`. Inserts of `a` go first at equal positions.
    pub fn transform(a: &TextOperation, b: &TextOperation) -> Result<(TextOperation, TextOperation), OtError> {
        if a.base_len != b.base_len {
            return err("transform: both operations need the same base length");
        }
        let mut a_prime = TextOperation::new();
        let mut b_prime = TextOperation::new();
        let mut ia = a.ops.iter().cloned();
        let mut ib = b.ops.iter().cloned();
        let mut op1 = ia.next();
        let mut op2 = ib.next();
        loop {
            match (op1.take(), op2.take()) {
                (None, None) => break,
                (Some(Op::Insert(s)), o2) => {
                    b_prime.retain(utf16_len(&s));
                    a_prime.insert(&s);
                    op1 = ia.next();
                    op2 = o2;
                }
                (o1, Some(Op::Insert(s))) => {
                    a_prime.retain(utf16_len(&s));
                    b_prime.insert(&s);
                    op1 = o1;
                    op2 = ib.next();
                }
                (None, _) => return err("transform: first operation is too short"),
                (_, None) => return err("transform: first operation is too long"),
                (Some(Op::Retain(x)), Some(Op::Retain(y))) => {
                    let m = x.min(y);
                    a_prime.retain(m);
                    b_prime.retain(m);
                    op1 = if x > m { Some(Op::Retain(x - m)) } else { ia.next() };
                    op2 = if y > m { Some(Op::Retain(y - m)) } else { ib.next() };
                }
                (Some(Op::Delete(x)), Some(Op::Delete(y))) => {
                    let m = x.min(y);
                    op1 = if x > m { Some(Op::Delete(x - m)) } else { ia.next() };
                    op2 = if y > m { Some(Op::Delete(y - m)) } else { ib.next() };
                }
                (Some(Op::Delete(x)), Some(Op::Retain(y))) => {
                    let m = x.min(y);
                    a_prime.delete(m);
                    op1 = if x > m { Some(Op::Delete(x - m)) } else { ia.next() };
                    op2 = if y > m { Some(Op::Retain(y - m)) } else { ib.next() };
                }
                (Some(Op::Retain(x)), Some(Op::Delete(y))) => {
                    let m = x.min(y);
                    b_prime.delete(m);
                    op1 = if x > m { Some(Op::Retain(x - m)) } else { ia.next() };
                    op2 = if y > m { Some(Op::Delete(y - m)) } else { ib.next() };
                }
            }
        }
        Ok((a_prime, b_prime))
    }

    /// Where `position` (UTF-16 units) ends up after this operation.
    pub fn transform_position(&self, position: usize, insert_before: bool) -> usize {
        let mut shift: isize = 0;
        let mut index = 0;
        for op in &self.ops {
            match op {
                Op::Retain(n) => index += n,
                Op::Insert(s) => {
                    if index < position || (index == position && insert_before) {
                        shift += utf16_len(s) as isize;
                    }
                }
                Op::Delete(n) => {
                    if index < position {
                        shift -= (*n).min(position - index) as isize;
                    }
                    index += n;
                }
            }
        }
        (position as isize + shift).max(0) as usize
    }

    pub fn to_json(&self) -> Value {
        Value::Array(
            self.ops
                .iter()
                .map(|op| match op {
                    Op::Retain(n) => Value::from(*n as u64),
                    Op::Insert(s) => Value::from(s.as_str()),
                    Op::Delete(n) => Value::from(-(*n as i64)),
                })
                .collect(),
        )
    }

    pub fn from_json(value: &Value) -> Result<TextOperation, OtError> {
        let Some(items) = value.as_array() else {
            return err("operation is not an array");
        };
        let mut op = TextOperation::new();
        for item in items {
            match item {
                Value::String(s) => {
                    op.insert(s);
                }
                Value::Number(n) => match n.as_i64() {
                    Some(n) if n > 0 => {
                        op.retain(n as usize);
                    }
                    Some(n) if n < 0 => {
                        op.delete(n.unsigned_abs() as usize);
                    }
                    _ => return err(format!("unknown operation component {n}")),
                },
                other => return err(format!("unknown operation component {other}")),
            }
        }
        Ok(op)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The best of `runs` timings of `f`.
    fn best(runs: usize, f: impl Fn()) -> std::time::Duration {
        (0..runs)
            .map(|_| {
                let started = std::time::Instant::now();
                f();
                started.elapsed()
            })
            .min()
            .unwrap()
    }

    #[test]
    fn apply_rejects_documents_of_the_wrong_length() {
        let mut op = TextOperation::new();
        op.retain(2).insert("x").retain(1);
        assert_eq!(op.apply("abc").unwrap(), "abxc");
        for doc in ["ab", "abcd", "", "a😀"] {
            let e = op.apply(doc).unwrap_err();
            assert!(e.0.contains("does not match document length") || e.0.contains("surrogate"), "{doc:?}: {e:?}");
        }
        assert!(op.apply("abcd").unwrap_err().0.contains("does not match document length 4"));
        let mut del = TextOperation::new();
        del.delete(1).retain(1);
        assert!(del.apply("😀").unwrap_err().0.contains("surrogate"));
    }

    #[test]
    #[cfg_attr(debug_assertions, ignore = "timing: run with --release (CI does)")]
    fn perf_offsets_and_apply_beat_decoding_chars() {
        // A keystroke in the middle of ~2 MB of multibyte text. Offsets are
        // found by counting bytes, which must stay well ahead of decoding
        // characters (the old way, ~3x slower than this apply in total).
        let doc = "Some text with ümlauts and 😀 emoji.\n".repeat(50_000);
        let len = crate::text::utf16_len(&doc);
        let mut op = TextOperation::new();
        op.retain(len / 2).insert("x").retain(len - len / 2);
        let decode = best(10, || {
            std::hint::black_box(std::hint::black_box(&doc).chars().map(char::len_utf16).sum::<usize>());
        });
        let count = best(10, || {
            std::hint::black_box(crate::text::utf16_len(std::hint::black_box(&doc)));
        });
        let apply = best(10, || {
            std::hint::black_box(op.apply(std::hint::black_box(&doc)).unwrap());
        });
        assert!(count * 2 < decode, "counting {count:?}, decoding {decode:?}");
        assert!(apply < decode, "apply {apply:?}, one decoding pass {decode:?}");
    }

    fn op(v: Value) -> TextOperation {
        TextOperation::from_json(&v).unwrap()
    }

    #[test]
    fn apply_counts_utf16() {
        let o = op(json!([1, "x", -2, 1]));
        assert_eq!(o.apply("a😀b").unwrap(), "axb");
        assert!(op(json!([2, -2])).apply("a😀b").is_err());
    }

    #[test]
    fn insert_goes_before_delete() {
        let mut o = TextOperation::new();
        o.retain(1).delete(2).insert("x");
        assert_eq!(o.to_json(), json!([1, "x", -2]));
    }

    #[test]
    fn transform_converges() {
        let doc = "hello world";
        let a = op(json!([5, " there", 6]));
        let b = op(json!([6, -5, "you"]));
        let (a2, b2) = TextOperation::transform(&a, &b).unwrap();
        let left = b2.apply(&a.apply(doc).unwrap()).unwrap();
        let right = a2.apply(&b.apply(doc).unwrap()).unwrap();
        assert_eq!(left, right);
        assert_eq!(left, "hello there you");
    }

    #[test]
    fn compose_matches_sequential_apply() {
        let doc = "abc";
        let a = op(json!([1, "XY", 2]));
        let b = op(json!([2, -2, "z", 1]));
        let ab = a.compose(&b).unwrap();
        assert_eq!(ab.apply(doc).unwrap(), b.apply(&a.apply(doc).unwrap()).unwrap());
    }

    #[test]
    fn invert_undoes() {
        let doc = "ab😀c";
        let o = op(json!([1, -3, "Z", 1]));
        let after = o.apply(doc).unwrap();
        assert_eq!(o.invert(doc).unwrap().apply(&after).unwrap(), doc);
    }
}
