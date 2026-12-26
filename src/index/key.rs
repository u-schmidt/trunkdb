//! Index keys are byte strings, compared byte by byte (`[u8]`'s `Ord`) —
//! so the B-tree needs to know nothing about documents (SPEC §28.1).
//!
//! - The primary index's key is the 16-byte `DocId`, as it always was.
//! - A secondary index's key is the indexed field's value, encoded so
//!   that byte order matches `Filter`'s order, followed by the `DocId`:
//!   every key is unique even when many documents share a value, and
//!   removing one document's entry names exactly one key.
//! - A compound index's key is several values encoded one after another,
//!   then the `DocId` (SPEC §43). The encoding is prefix-free, so the
//!   keys sort by the first value, then the second, and so on.

use crate::document::{DocId, Document};
use std::borrow::Borrow;

/// Longest key the B-tree accepts. Small enough that any page holds at
/// least four entries, which is what keeps splits safe with keys of
/// different lengths (SPEC §28.2).
pub const MAX_KEY_LEN: usize = 1024;

// Type tags, the first byte of an encoded value. Values of different
// types never compare equal or ordered in `Filter` (`values::compare`), so
// their relative order here is arbitrary; grouping them by tag is what
// matters, so a range stays within one type.
const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_NUMBER: u8 = 2;
const TAG_STRING: u8 = 3;
/// A `DocId`, its 16 bytes after the tag: the order `Filter` compares
/// ids in (SPEC §59.5), which for UUIDv7 is the order they were made in.
/// Since file format 10 (SPEC §62); an index built before holds no entry
/// for an id.
const TAG_ID: u8 = 4;
/// A `DateTime` (SPEC §69): its seconds as a big-endian `i64` with the
/// sign bit flipped, so byte order is numeric order, then its nanoseconds
/// as a big-endian `u32`. After ids, as the sort puts them; since file
/// format 11, the first that can hold one.
const TAG_DATETIME: u8 = 5;
/// Binary data (SPEC §166): its bytes escaped and terminated as a
/// string's are (`encode_escaped`), so byte order is the bytes' order,
/// and cut to the same budget. After date-times, as the sort puts them;
/// since file format 13, the first that can hold one.
const TAG_BINARY: u8 = 6;
/// A `Date` (SPEC §173): its days since 1970-01-01 as a big-endian `i64`
/// with the sign bit flipped. After binary, as the sort puts it; since
/// file format 15, the first that can hold one, so no older key moves.
const TAG_DATE: u8 = 7;
/// A `Time` (SPEC §173): its nanoseconds since midnight as a big-endian
/// `u64`. After dates.
const TAG_TIME: u8 = 8;
/// A value only compound keys hold (SPEC §43.2): arrays, objects, NaN —
/// everything `encode_value` leaves out. Last, as such
/// values sort after everything (§34.1). No bytes after the tag: they're
/// all one value to the index.
const TAG_OTHER: u8 = 0xFF;

/// Most fields a compound index may have: each gets an even share of
/// the key, so strings in an 8-field key keep 123 bytes.
pub const MAX_COMPOUND_FIELDS: usize = 8;

/// How many bytes an escaped string may take in a key of `fields`
/// values, so that each value's tag + string + terminator, and the
/// `DocId`, stay within `MAX_KEY_LEN`.
const fn string_budget(fields: usize) -> usize {
    (MAX_KEY_LEN - 16) / fields - 3
}

pub fn primary(id: DocId) -> Vec<u8> {
    id.0.to_vec()
}

/// The primary index's keys whose id `op`-compares true against `id`
/// (SPEC §96) — exactly them, as every primary key is a whole id: the
/// first key after `id` is `id` with a zero byte added. `None` for `Ne`,
/// `Contains` and `StartsWith`.
pub fn primary_range(op: &crate::query::Op, id: DocId) -> Option<KeyRange> {
    use crate::query::Op;
    let at = primary(id);
    let after = [&at[..], &[0]].concat();
    let (start, end) = match op {
        Op::Eq => (at, Some(after)),
        Op::Gt => (after, None),
        Op::Gte => (at, None),
        Op::Lt => (Vec::new(), Some(at)),
        Op::Lte => (Vec::new(), Some(after)),
        Op::Ne | Op::Contains | Op::StartsWith => return None,
    };
    Some(KeyRange { start, end })
}

// The functions below take keys apart that were read from the file. A
// damaged one gets a cautious answer from them, never a panic (SPEC §55):
// a key too short for its id, a number cut short or a string without its
// terminator. Finding the damage is `Database::check`'s job. A wrong
// answer here mostly changes how much is read; where an entry decides its
// document's match (SPEC §100), a damaged one can change what matches,
// until `check` finds it.

/// The document id a key ends with — the whole key for the primary
/// index, the last 16 bytes for a secondary one. A damaged key shorter
/// than an id is zero-padded in front.
pub fn doc_id(key: &[u8]) -> DocId {
    let tail = &key[key.len().saturating_sub(16)..];
    let mut id = [0u8; 16];
    id[16 - tail.len()..].copy_from_slice(tail);
    DocId(id)
}

/// A secondary key without its trailing `DocId`: the encoded value.
pub fn value_part(key: &[u8]) -> &[u8] {
    &key[..key.len().saturating_sub(16)]
}

/// Whether every value encoded as `value_part` is equal to every other
/// (as `Filter` compares). Almost always: only numbers beyond 2^53 (where
/// different `Int`s round to one `f64`) and strings cut to the key budget
/// can share an encoding without being equal (SPEC §28.1). Errs towards
/// `false` — a string exactly as long as the budget counts as cut.
#[cfg(test)]
pub fn is_exact(value_part: &[u8]) -> bool {
    part_is_exact(value_part, 1)
}

/// `is_exact` for one value of a key of `fields` values (`parts`).
pub fn part_is_exact(part: &[u8], fields: usize) -> bool {
    let value_part = part;
    let Some(&tag) = value_part.first() else {
        return false;
    };
    match tag {
        TAG_NUMBER => {
            let Some(Ok(bytes)) = value_part.get(1..9).map(<[u8; 8]>::try_from) else {
                return false;
            };
            let sortable = u64::from_be_bytes(bytes);
            // `encode_number` backwards.
            let bits = if sortable >> 63 == 1 {
                sortable & !(1 << 63)
            } else {
                !sortable
            };
            f64::from_bits(bits).abs() < (1u64 << 53) as f64
        }
        // Tag, escaped bytes, two-byte terminator: a cut string used at
        // least `string_budget - 1` bytes, since the next byte (up to two
        // escaped) didn't fit. Binary is cut the same way.
        TAG_STRING | TAG_BINARY => value_part
            .len()
            .checked_sub(3)
            .is_some_and(|len| len < string_budget(fields) - 1),
        TAG_OTHER => false,
        _ => true,
    }
}

/// The value one part of a key of `fields` values stands for, where it
/// stands for exactly one (`part_is_exact`): what an index entry tells
/// of its document without reading it (SPEC §100). A number comes back
/// as a `Float`, which below 2^53 is its exact value, so `Filter`
/// compares it as it would the stored `Int`. `None` for a part that
/// stands for several values, and for a damaged one.
#[cfg(test)]
pub fn decode_part(part: &[u8], fields: usize) -> Option<Document> {
    let mut value = Document::Null;
    decode_part_into(part, fields, &mut value)?;
    Some(value)
}

/// `decode_part` into `value`, reusing the string it holds, if any:
/// deciding entry after entry allocates nothing for a string field.
pub fn decode_part_into(part: &[u8], fields: usize, value: &mut Document) -> Option<()> {
    if !part_is_exact(part, fields) {
        return None;
    }
    let (&tag, rest) = part.split_first()?;
    *value = match (tag, rest) {
        (TAG_NULL, []) => Document::Null,
        (TAG_BOOL, [0]) => Document::Bool(false),
        (TAG_BOOL, [1]) => Document::Bool(true),
        (TAG_NUMBER, rest) => {
            let sortable = u64::from_be_bytes(rest.try_into().ok()?);
            // `encode_number` backwards.
            let bits = match sortable >> 63 {
                1 => sortable & !(1 << 63),
                _ => !sortable,
            };
            Document::Float(f64::from_bits(bits))
        }
        (TAG_STRING, rest) => {
            let escaped = rest.strip_suffix(&[0, 0])?;
            let mut text = match std::mem::replace(value, Document::Null) {
                Document::String(mut text) => {
                    text.clear();
                    text
                }
                _ => String::new(),
            };
            if !escaped.contains(&0) {
                text.push_str(std::str::from_utf8(escaped).ok()?);
            } else {
                text.push_str(std::str::from_utf8(&unescape(escaped)?).ok()?);
            }
            Document::String(text)
        }
        (TAG_BINARY, rest) => Document::Binary(unescape(rest.strip_suffix(&[0, 0])?)?),
        (TAG_ID, rest) => Document::Id(DocId(rest.try_into().ok()?)),
        (TAG_DATETIME, rest) if rest.len() == 12 => {
            let seconds = u64::from_be_bytes(rest[..8].try_into().ok()?) ^ (1 << 63);
            let nanos = u32::from_be_bytes(rest[8..].try_into().ok()?);
            Document::DateTime(crate::DateTime::from_unix(seconds as i64, nanos)?)
        }
        (TAG_DATE, rest) => {
            let days = u64::from_be_bytes(rest.try_into().ok()?) ^ (1 << 63);
            Document::Date(crate::Date::from_days_since_epoch(days as i64)?)
        }
        (TAG_TIME, rest) => {
            let nanos = u64::from_be_bytes(rest.try_into().ok()?);
            Document::Time(crate::Time::from_nanos_since_midnight(nanos)?)
        }
        _ => return None,
    };
    Some(())
}

/// `encode_escaped`'s bytes back, without the terminator: `0x00 0xFF`
/// is a zero. `None` for a `0x00` followed by anything else, a
/// terminator inside: damage.
fn unescape(escaped: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(escaped.len());
    let mut at = 0;
    while let Some(&b) = escaped.get(at) {
        match b {
            0 if escaped.get(at + 1) == Some(&0xFF) => at += 2,
            0 => return None,
            _ => at += 1,
        }
        bytes.push(b);
    }
    Some(bytes)
}

/// Whether one value of a compound key is `TAG_OTHER`: a value that
/// sorts after everything, whichever the direction (§34.1).
pub fn is_other(part: &[u8]) -> bool {
    part.first() == Some(&TAG_OTHER)
}

/// `value`, encoded as one of `fields` values of a key encodes it, to
/// compare parts with (`compare_part`) — `None` for what no key holds
/// (arrays, objects, NaN).
pub fn encode_for(value: &Document, fields: usize) -> Option<Vec<u8>> {
    encode_value_in(value, fields)
}

/// How the value a key's `part` stands for compares with the one
/// `encoded` encodes (`encode_for`, with the key's `fields`), as
/// `values::compare` would compare them — from the bytes alone (SPEC
/// §104.1). The encoding orders values of one type, not strictly:
/// `a < b` implies `enc(a) <= enc(b)`. So encodings that differ order
/// their values as the bytes do, exact or not; equal ones mean equal
/// values only where the part is exact.
///
/// `Some(None)`: they don't compare — different types, or a value no
/// key encodes (`TAG_OTHER`, or `encoded` `None`), which compares with
/// nothing. `None`: the bytes can't tell, equal but not exact; or a
/// damaged, empty part.
pub fn compare_part(
    part: &[u8],
    encoded: Option<&[u8]>,
    fields: usize,
) -> Option<Option<std::cmp::Ordering>> {
    let &tag = part.first()?;
    let Some(encoded) = encoded else {
        return Some(None);
    };
    if tag == TAG_OTHER || encoded.first() != Some(&tag) {
        return Some(None);
    }
    match part.cmp(encoded) {
        std::cmp::Ordering::Equal => {
            part_is_exact(part, fields).then_some(Some(std::cmp::Ordering::Equal))
        }
        ord => Some(Some(ord)),
    }
}

/// Whether `part` encodes a string, which `Op::Contains` needs.
pub fn is_string(part: &[u8]) -> bool {
    part.first() == Some(&TAG_STRING)
}

/// A compound key's value part, split into its values' encodings. In a
/// damaged key, whatever is left when a value runs past the end is one
/// last part.
pub fn parts(value_part: &[u8]) -> Vec<&[u8]> {
    each_part(value_part).collect()
}

/// `parts`, one at a time, without collecting them.
pub fn each_part(value_part: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = value_part;
    std::iter::from_fn(move || {
        let &tag = rest.first()?;
        let len = match tag {
            TAG_NULL | TAG_OTHER => 1,
            TAG_BOOL => 2,
            TAG_NUMBER | TAG_DATE | TAG_TIME => 9,
            TAG_ID => 17,
            TAG_DATETIME => 13,
            _ => string_len(rest).unwrap_or(rest.len()),
        };
        let (part, after) = rest.split_at(len.min(rest.len()));
        rest = after;
        Some(part)
    })
}

/// An encoded string's length, tag through the `0x00 0x00` terminator (an
/// escaped zero is `0x00 0xFF`); `None` if the terminator is missing.
fn string_len(encoded: &[u8]) -> Option<usize> {
    let mut at = 1;
    loop {
        match (*encoded.get(at)?, *encoded.get(at + 1)?) {
            (0, 0) => return Some(at + 2),
            (0, _) => at += 2,
            _ => at += 1,
        }
    }
}

/// A compound index's key for a document with these values in its
/// fields, in order (SPEC §43.2).
pub fn compound<V: Borrow<Document>>(values: &[V], id: DocId) -> Vec<u8> {
    let mut key = encode_values(values);
    key.extend_from_slice(&id.0);
    key
}

/// A compound key's value part: each value as `encode_value` encodes it,
/// strings cut to an even share of the key (`string_budget`), and a value
/// it leaves out as `TAG_OTHER`. A compound index holds every document:
/// an `Eq` on its first field must find them all, whatever the others
/// hold.
pub fn encode_values<V: Borrow<Document>>(values: &[V]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in values {
        out.extend(
            encode_value_in(value.borrow(), values.len()).unwrap_or_else(|| vec![TAG_OTHER]),
        );
    }
    out
}

/// The secondary-index key for a document whose field holds `value`, or
/// `None` if that value isn't indexed (see `encode_value`).
pub fn secondary(value: &Document, id: DocId) -> Option<Vec<u8>> {
    let mut key = encode_value(value)?;
    key.extend_from_slice(&id.0);
    Some(key)
}

/// Encodes a field value so that byte order agrees with `Filter`'s
/// comparisons: `a < b` in `Filter` implies `encode(a) <= encode(b)`.
/// Not strictly: some different values encode the same (large `Int`s
/// that round to one `f64`, strings or binary that share their first
/// ~1000 bytes).
/// That's fine, since every document an index returns is checked against
/// the full filter again (SPEC §28.3). Only the types a comparison can
/// match are indexed — `Null` (which also stands for a missing field,
/// SPEC §32), `Bool`, `Int`/`Float`, `String`, ids (SPEC §62),
/// date-times (SPEC §69), binary (SPEC §166), dates and times (§173).
/// Anything else (arrays, objects, `NaN`) is `None`: no
/// `Eq`/`Lt`/`Lte`/`Gt`/`Gte` condition can match it, so leaving it out
/// of the index loses nothing.
///
/// The encoding is prefix-free — no encoded value is a proper prefix of
/// another — so the `DocId` appended after it can't change the order
/// between two different values.
pub fn encode_value(value: &Document) -> Option<Vec<u8>> {
    encode_value_in(value, 1)
}

/// `encode_value` for one of `fields` values in a key.
fn encode_value_in(value: &Document, fields: usize) -> Option<Vec<u8>> {
    match value {
        Document::Null => Some(vec![TAG_NULL]),
        Document::Bool(b) => Some(vec![TAG_BOOL, *b as u8]),
        // `as f64`, like `values::compare` does for `Int` vs. `Float`.
        Document::Int(n) => encode_number(*n as f64),
        Document::Float(f) => encode_number(*f),
        Document::String(s) => Some(encode_escaped(
            TAG_STRING,
            s.as_bytes(),
            string_budget(fields),
        )),
        Document::Binary(bytes) => Some(encode_escaped(TAG_BINARY, bytes, string_budget(fields))),
        Document::Id(id) => Some([&[TAG_ID][..], &id.0].concat()),
        Document::DateTime(time) => {
            let mut out = vec![TAG_DATETIME];
            out.extend_from_slice(&((time.unix_seconds() as u64) ^ (1 << 63)).to_be_bytes());
            out.extend_from_slice(&time.subsec_nanos().to_be_bytes());
            Some(out)
        }
        Document::Date(day) => {
            let mut out = vec![TAG_DATE];
            out.extend_from_slice(&((day.days_since_epoch() as u64) ^ (1 << 63)).to_be_bytes());
            Some(out)
        }
        Document::Time(time) => {
            let mut out = vec![TAG_TIME];
            out.extend_from_slice(&time.nanos_since_midnight().to_be_bytes());
            Some(out)
        }
        _ => None,
    }
}

/// Big-endian IEEE 754 bits, with the sign bit flipped for positives and
/// all bits flipped for negatives — the standard trick that makes byte
/// order equal numeric order.
fn encode_number(f: f64) -> Option<Vec<u8>> {
    if f.is_nan() {
        return None;
    }
    let f = if f == 0.0 { 0.0 } else { f }; // -0.0 == 0.0 in `Filter`
    let bits = f.to_bits();
    let sortable = if bits >> 63 == 1 {
        !bits
    } else {
        bits | (1 << 63)
    };
    let mut out = vec![TAG_NUMBER];
    out.extend_from_slice(&sortable.to_be_bytes());
    Some(out)
}

/// The string's bytes with `0x00` escaped as `0x00 0xFF`, then a
/// `0x00 0x00` terminator: sorts like the plain bytes, and the
/// terminator makes it prefix-free ("ab" < "abc" still holds with a
/// `DocId` after each). Cut off after `budget` escaped bytes —
/// always at the same point for two strings that agree up to it, so the
/// cut keeps the order (non-strictly). After `tag`: a string's bytes, or
/// binary data's (SPEC §166), which sort the same way.
fn encode_escaped(tag: u8, bytes: &[u8], budget: usize) -> Vec<u8> {
    let mut out = vec![tag];
    let mut used = 0;
    for &b in bytes {
        let width = if b == 0 { 2 } else { 1 };
        if used + width > budget {
            break;
        }
        used += width;
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// A half-open range of keys, `start <= key < end` (`end: None` =
/// unbounded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    pub start: Vec<u8>,
    pub end: Option<Vec<u8>>,
}

impl KeyRange {
    /// Every key.
    pub fn everything() -> Self {
        KeyRange {
            start: Vec::new(),
            end: None,
        }
    }

    /// Every key that begins with `prefix`.
    pub fn prefixed(prefix: &[u8]) -> Self {
        KeyRange {
            start: prefix.to_vec(),
            end: prefix_end(prefix),
        }
    }

    /// Keys in both ranges.
    pub fn intersect(self, other: KeyRange) -> KeyRange {
        let start = self.start.max(other.start);
        let end = match (self.end, other.end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        KeyRange { start, end }
    }

    #[cfg(test)]
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.start.as_slice() && self.end.as_deref().is_none_or(|end| key < end)
    }

    /// This range among the keys that begin with `prefix`: in a compound
    /// index, a range on one field after equal values in the fields
    /// before it (SPEC §43.3).
    pub fn under(self, prefix: &[u8]) -> KeyRange {
        KeyRange {
            start: [prefix, &self.start].concat(),
            end: match self.end {
                Some(end) => Some([prefix, &end].concat()),
                None => prefix_end(prefix),
            },
        }
    }
}

/// The first key after every key that begins with `prefix`: the prefix
/// with its last non-`0xFF` byte incremented and anything after dropped.
/// `None` if there's no such key (the prefix is all `0xFF`).
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// Every key a document can have if its field `op`-compares true against
/// `value`, or a superset of them — `None` if no range describes it
/// (`Ne`, `Contains`) or `value` isn't an indexed type; for
/// `StartsWith`, the strings (or binary values, SPEC §166) that begin
/// with `value`'s bytes. Bounds are
/// inclusive of `value`'s own encoding even for `Lt`/`Gt`: different
/// values can share an encoding, and the recheck sorts them out.
pub fn range_for(op: &crate::query::Op, value: &Document) -> Option<KeyRange> {
    range_for_in(op, value, 1)
}

/// `range_for` on one of a compound key's `fields` values, relative to
/// where that value starts: strings are cut as the keys cut them.
pub fn range_for_in(op: &crate::query::Op, value: &Document, fields: usize) -> Option<KeyRange> {
    use crate::query::Op;
    let encoded = encode_value_in(value, fields)?;
    let same_type = KeyRange::prefixed(&encoded[..1]);
    let this_value = KeyRange::prefixed(&encoded);
    match op {
        Op::Eq => Some(this_value),
        Op::Gt | Op::Gte => Some(KeyRange {
            start: encoded,
            end: same_type.end,
        }),
        Op::Lt | Op::Lte => Some(KeyRange {
            start: same_type.start,
            end: this_value.end,
        }),
        // A string's key is its escaped bytes, cut where the key's
        // budget ends, then a terminator (`encode_escaped`): every string
        // beginning with the prefix has a key beginning with the
        // prefix's escaped bytes, or with as many of them as the budget
        // keeps (SPEC §158.2).
        // Binary's key is built the same way (SPEC §166).
        Op::StartsWith => match value {
            Document::String(_) | Document::Binary(_) => {
                Some(KeyRange::prefixed(&encoded[..encoded.len() - 2]))
            }
            _ => None,
        },
        Op::Ne | Op::Contains => None,
    }
}

/// Whether the string a key's `part` stands for begins with `prefix`, from
/// the bytes alone (SPEC §158.2), or the binary value, for a binary
/// `prefix` (SPEC §166): `Some(false)` for a value of another type. A part that begins with the prefix's escaped bytes is a string
/// that does, cut or not: an escaped `0x00` is `0x00 0xFF`, so the escaped
/// prefix never runs into the `0x00 0x00` terminator. One that doesn't is
/// a string that doesn't, unless it was cut before the prefix ended:
/// `None` then, and the document decides.
pub fn part_starts_with(part: &[u8], prefix: &Document, fields: usize) -> Option<bool> {
    let (tag, prefix) = match prefix {
        Document::String(text) => (TAG_STRING, text.as_bytes()),
        Document::Binary(bytes) => (TAG_BINARY, bytes.as_slice()),
        _ => return Some(false),
    };
    if part.first() != Some(&tag) {
        return Some(false);
    }
    let mut body = part[1..].iter();
    for &b in prefix {
        let same = match b {
            0 => body.next() == Some(&0) && body.next() == Some(&0xFF),
            b => body.next() == Some(&b),
        };
        if !same {
            return match part_is_exact(part, fields) {
                true => Some(false),
                false => None,
            };
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Op;

    fn key(value: Document) -> Vec<u8> {
        encode_value(&value).unwrap()
    }

    #[test]
    fn numbers_sort_numerically_across_int_and_float() {
        let values = [
            Document::Float(f64::NEG_INFINITY),
            Document::Int(-1_000_000),
            Document::Float(-2.5),
            Document::Int(-1),
            Document::Float(-0.0),
            Document::Int(0),
            Document::Float(0.5),
            Document::Int(1),
            Document::Float(1e300),
            Document::Float(f64::INFINITY),
        ];
        for pair in values.windows(2) {
            assert!(
                key(pair[0].clone()) <= key(pair[1].clone()),
                "{:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(key(Document::Float(-0.0)), key(Document::Int(0)));
        assert_eq!(key(Document::Float(3.0)), key(Document::Int(3)));
        assert_eq!(encode_value(&Document::Float(f64::NAN)), None);
    }

    #[test]
    fn strings_sort_bytewise_and_are_prefix_free() {
        let values = ["", "\0", "\0\0", "a", "a\0", "a\0b", "ab", "abc", "b", "ß"];
        for pair in values.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert!(a < b);
            // With ids that would reverse the order if the encoding
            // weren't prefix-free.
            let ka = secondary(&Document::String(a.into()), DocId([0xFF; 16])).unwrap();
            let kb = secondary(&Document::String(b.into()), DocId([0; 16])).unwrap();
            assert!(ka < kb, "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn long_strings_are_cut_but_keep_their_order() {
        let long = |tail: &str| Document::String("x".repeat(5000) + tail);
        let (a, b) = (key(long("a")), key(long("b")));
        assert_eq!(a, b, "they differ only past the cut");
        assert!(a.len() + 16 <= MAX_KEY_LEN);
        assert!(key(long("")) <= key(Document::String("y".into())));
        // Zero bytes take two bytes each; the budget still holds.
        let zeros = key(Document::String("\0".repeat(5000)));
        assert!(zeros.len() + 16 <= MAX_KEY_LEN);
    }

    /// Compound keys sort by the first value, then the second — whatever
    /// the ids after them — and split back into their values.
    #[test]
    fn compound_keys_sort_field_by_field_and_split_back() {
        let s = |v: &str| Document::String(v.into());
        let tuples = [
            (Document::Null, s("z")),
            (Document::Int(1), Document::Null),
            (Document::Int(1), Document::Int(-3)),
            (Document::Int(1), s("")),
            (Document::Int(1), s("a")),
            (Document::Int(1), Document::Array(vec![])),
            (Document::Int(2), Document::Bool(false)),
            (s("a"), Document::Int(0)),
            (s("a\0"), Document::Int(0)),
            (Document::Float(f64::NAN), Document::Int(0)),
        ];
        let key = |(a, b): &(Document, Document), id| compound(&[a, b], DocId([id; 16]));
        for pair in tuples.windows(2) {
            // With ids that would reverse the order if they mattered.
            assert!(key(&pair[0], 0xFF) < key(&pair[1], 0), "{pair:?}");
        }
        for tuple in &tuples {
            let k = key(tuple, 7);
            let parts = parts(value_part(&k));
            assert_eq!(parts.len(), 2, "{tuple:?}");
            assert_eq!(parts.concat(), value_part(&k));
        }
        // Values no single-field index holds sort last, and are one value.
        let array = key(&(Document::Array(vec![1.into()]), Document::Null), 0);
        let object = key(&(Document::Object(Default::default()), Document::Null), 0);
        assert_eq!(value_part(&array), value_part(&object));
        assert!(is_other(parts(value_part(&array))[0]));
        assert!(!part_is_exact(parts(value_part(&array))[0], 2));
    }

    /// Each value of an n-field key gets an even share of it: the longest
    /// key still fits, and a string cut to its share is not exact.
    #[test]
    fn compound_keys_share_the_budget() {
        for fields in 1..=MAX_COMPOUND_FIELDS {
            let long = Document::String("\0".repeat(3000));
            let values = vec![&long; fields];
            let k = compound(&values, DocId([1; 16]));
            assert!(k.len() <= MAX_KEY_LEN, "{fields} fields: {}", k.len());
            let parts = parts(value_part(&k));
            assert_eq!(parts.len(), fields);
            assert!(parts.iter().all(|p| !part_is_exact(p, fields)));
        }
        let short = Document::String("x".repeat(100));
        let k = compound(&[&short, &short], DocId([1; 16]));
        assert!(parts(value_part(&k)).iter().all(|p| part_is_exact(p, 2)));
    }

    #[test]
    fn a_range_under_a_prefix_stays_within_it() {
        let prefix = encode_values(&[&Document::Int(1)]);
        let five = range_for(&Op::Gt, &Document::Int(5))
            .unwrap()
            .under(&prefix);
        let k = |a: i64, b: i64| compound(&[&a.into(), &b.into()], DocId([0; 16]));
        assert!(five.contains(&k(1, 6)) && five.contains(&k(1, 5)));
        assert!(!five.contains(&k(1, 4)) && !five.contains(&k(2, 6)) && !five.contains(&k(0, 9)));
        let everything = KeyRange::prefixed(&prefix);
        assert!(everything.contains(&k(1, i64::MIN)) && !everything.contains(&k(2, 0)));
    }

    #[test]
    fn only_comparable_types_are_indexed() {
        assert!(encode_value(&Document::Bool(true)).is_some());
        assert_eq!(key(Document::Null), [TAG_NULL]);
        for value in [
            Document::Array(vec![]),
            Document::Object(Default::default()),
        ] {
            assert_eq!(encode_value(&value), None, "{value:?}");
        }
    }

    fn binary(bytes: &[u8]) -> Document {
        Document::Binary(bytes.to_vec())
    }

    /// SPEC §166: binary is keyed in the order of its bytes, whatever the
    /// ids after them, after every date-time and before "other"; exact
    /// and read back whole up to the cut, cut as a string is, and split
    /// off whole from a compound key.
    #[test]
    fn binary_is_keyed_in_the_order_of_its_bytes() {
        let values = [
            binary(&[]),
            binary(&[0]),
            binary(&[0, 0]),
            binary(&[0, 1]),
            binary(&[0, 0xFF]),
            binary(&[1]),
            binary(&[1, 0]),
            binary(&[0xFF]),
            binary(&[0xFF, 0xFF]),
        ];
        for pair in values.windows(2) {
            let a = secondary(&pair[0], DocId([0xFF; 16])).unwrap();
            let b = secondary(&pair[1], DocId([0; 16])).unwrap();
            assert!(a < b, "{:?} vs {:?}", pair[0], pair[1]);
        }
        for value in &values {
            let part = key(value.clone());
            assert_eq!(part[0], TAG_BINARY);
            assert!(part_is_exact(&part, 1), "{value:?}");
            assert_eq!(decode_part(&part, 1).as_ref(), Some(value));
            assert_eq!(parts(&part), [&part[..]]);
        }
        let latest = crate::DateTime::from_unix(4_102_444_800, 999_999_999).unwrap();
        assert!(key(Document::DateTime(latest)) < key(binary(&[])));
        let other = encode_values(&[&Document::Array(vec![])]);
        assert!(encode_values(&[&binary(&[0xFF; 50])]) < other);
        assert_ne!(key("a".into()), key(binary(b"a")), "text and bytes differ");

        // Cut as a string is: equal keys, inexact, not read back.
        let long = |tail: u8| binary(&[vec![0; 5000], vec![tail]].concat());
        let (a, b) = (key(long(1)), key(long(2)));
        assert_eq!(a, b, "they differ only past the cut");
        assert!(a.len() + 16 <= MAX_KEY_LEN);
        assert!(!part_is_exact(&a, 1));
        assert_eq!(decode_part(&a, 1), None);

        let k = compound(&[&binary(&[0, 0, 1]), &Document::Int(3)], DocId([7; 16]));
        let split = parts(value_part(&k));
        assert_eq!(split.len(), 2);
        assert_eq!(decode_part(split[0], 2), Some(binary(&[0, 0, 1])));
        assert_eq!(decode_part(split[1], 2), Some(Document::Float(3.0)));
        // A terminator inside is damage, not a value.
        assert_eq!(decode_part(&[TAG_BINARY, 0, 1, 0, 0], 1), None);
    }

    /// SPEC §166: a binary prefix's range holds exactly the binary values
    /// beginning with its bytes, and no string; an entry decides it from
    /// its bytes, as `part_starts_with` does for strings (§158.2).
    #[test]
    fn a_binary_prefix_reads_the_values_beginning_with_its_bytes() {
        let mut values = vec![
            binary(&[]),
            binary(&[0]),
            binary(&[0, 0]),
            binary(&[0, 1]),
            binary(&[0, 0xFF]),
            binary(&[1]),
            binary(&[1, 0]),
            binary(&[0xFF]),
        ];
        for n in [122, 123, 1005, 1100] {
            values.extend([binary(&vec![7; n]), binary(&[vec![7; n], vec![0]].concat())]);
        }
        let bytes = |value: &Document| match value {
            Document::Binary(bytes) => bytes.clone(),
            _ => unreachable!(),
        };
        let id = [0xAB; 16];
        for fields in [1, 8] {
            for prefix in &values {
                let range = range_for_in(&Op::StartsWith, prefix, fields).unwrap();
                for value in &values {
                    let part = encode_value_in(value, fields).unwrap();
                    let starts = bytes(value).starts_with(&bytes(prefix));
                    let in_range = range.contains(&[&part[..], &id].concat());
                    if starts {
                        assert!(in_range, "{fields}: {value:?} starts with {prefix:?}");
                    }
                    match part_starts_with(&part, prefix, fields) {
                        Some(decided) => assert_eq!(decided, starts, "{value:?} {prefix:?}"),
                        None => assert!(!part_is_exact(&part, fields)),
                    }
                    // In the range but not beginning with it: only where
                    // the cut hides the difference.
                    if in_range && !starts {
                        assert!(!part_is_exact(&part, fields), "{value:?} {prefix:?}");
                    }
                }
                for text in ["", "\0", "\u{7}"] {
                    let part = encode_value_in(&text.into(), fields).unwrap();
                    assert!(!range.contains(&[&part[..], &id].concat()), "{text:?}");
                    assert_eq!(part_starts_with(&part, prefix, fields), Some(false));
                }
            }
        }
        let part = key(binary(b"ab"));
        assert_eq!(part_starts_with(&part, &"a".into(), 1), Some(false));
    }

    /// SPEC §69: date-times are keyed in time order, before 1970 and to
    /// the nanosecond, after every id; a compound key's parts split them.
    #[test]
    fn datetimes_are_keyed_in_time_order() {
        let at = |secs, nanos| Document::DateTime(crate::DateTime::from_unix(secs, nanos).unwrap());
        let times = [
            at(i64::MIN / 4, 0),
            at(-86_400, 0),
            at(-1, 0),
            at(-1, 999_999_999),
            at(0, 0),
            at(0, 1),
            at(0, 256),
            at(0, 65_536),
            at(1, 0),
            at(1_790_000_000, 5),
            at(i64::MAX / 4, 999_999_999),
        ];
        let keys: Vec<_> = times.iter().map(|t| key(t.clone())).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{keys:?}");
        assert!(keys.iter().all(|k| k.len() == 13 && k[0] == TAG_DATETIME));
        assert!(key(Document::Id(DocId([0xFF; 16]))) < keys[0]);
        assert!(*keys.last().unwrap() < [TAG_OTHER].to_vec());

        let two = encode_values(&[&times[4], &Document::String("x".into())]);
        let parts = parts(&two);
        assert_eq!(
            parts,
            [&keys[4][..], &key(Document::String("x".into()))[..]]
        );
        assert!(part_is_exact(parts[0], 2));
    }

    /// SPEC §173: dates in calendar order, before 1970 too, and times of
    /// day in the day's, each after the kinds before them, read back
    /// whole; a compound key's parts split them.
    #[test]
    fn dates_and_times_are_keyed_in_their_order() {
        let date = |days| Document::Date(crate::Date::from_days_since_epoch(days).unwrap());
        let time = |nanos| Document::Time(crate::Time::from_nanos_since_midnight(nanos).unwrap());
        let first = crate::DateTime::EARLIEST.date().days_since_epoch();
        let last = crate::DateTime::from_unix(i64::MAX, 0)
            .unwrap()
            .date()
            .days_since_epoch();
        let values = [
            date(first),
            date(-256),
            date(-1),
            date(0),
            date(1),
            date(256),
            date(65_536),
            date(last),
            time(0),
            time(1),
            time(256),
            time(1 << 32),
            time(86_400_000_000_000 - 1),
        ];
        let keys: Vec<_> = values.iter().map(|v| key(v.clone())).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{keys:?}");
        for (value, key) in values.iter().zip(&keys) {
            assert_eq!(key.len(), 9);
            assert!(part_is_exact(key, 1));
            assert_eq!(decode_part(key, 1).as_ref(), Some(value));
        }
        let binary = Document::Binary(vec![0xFF; 50]);
        assert!(key(binary) < keys[0], "after binary, as the sort puts them");
        assert!(*keys.last().unwrap() < [TAG_OTHER].to_vec());

        let two = encode_values(&[&values[3], &values[9], &Document::String("x".into())]);
        assert_eq!(
            parts(&two),
            [
                &keys[3][..],
                &keys[9][..],
                &key(Document::String("x".into()))[..]
            ]
        );
        // A key past the range is damage: read back as nothing.
        let mut past = keys[12].clone();
        past[1..].copy_from_slice(&86_400_000_000_000u64.to_be_bytes());
        assert_eq!(decode_part(&past, 1), None);
        let mut past = keys[7].clone();
        past[1..].copy_from_slice(&(((last + 1) as u64) ^ (1 << 63)).to_be_bytes());
        assert_eq!(decode_part(&past, 1), None);
    }

    /// SPEC §96: an id comparison as a range of the primary index holds
    /// exactly the ids it holds for — the boundary in or out as the
    /// comparison says.
    #[test]
    fn id_comparisons_are_exact_ranges_of_the_primary_index() {
        use crate::query::Op;
        let ids = [[0u8; 16], [5; 16], [5; 16], [6; 16], [0xFF; 16]].map(DocId);
        let mut ids = ids.to_vec();
        ids[2].0[15] = 6; // just after [5; 16]
        let at = DocId([5; 16]);
        let held = |op: Op| -> Vec<DocId> {
            let range = primary_range(&op, at).unwrap();
            ids.iter()
                .copied()
                .filter(|id| range.contains(&primary(*id)))
                .collect()
        };
        let [zero, five, after_five, six, last] = ids[..] else {
            unreachable!()
        };
        assert_eq!(held(Op::Eq), [five]);
        assert_eq!(held(Op::Gt), [after_five, six, last]);
        assert_eq!(held(Op::Gte), [five, after_five, six, last]);
        assert_eq!(held(Op::Lt), [zero]);
        assert_eq!(held(Op::Lte), [zero, five]);
        assert!(primary_range(&Op::Ne, at).is_none());
        assert!(primary_range(&Op::Contains, at).is_none());
    }

    /// A prefix's range holds the key of every string that begins with
    /// it, and where neither the string nor the prefix was cut, only
    /// those; an entry decides a prefix on its bytes wherever the key is
    /// exact (SPEC §158.2). Keys of one field, whose strings are cut at
    /// 1,005 bytes, and of eight, cut at 123.
    #[test]
    fn a_prefix_range_holds_the_strings_that_begin_with_it() {
        use crate::query::Op;
        let x = |n: usize| "x".repeat(n);
        let mut strings: Vec<String> = [
            "", "\0", "\0a", "a", "a\0", "a\0b", "a\u{1}", "ab", "abc", "ab\u{ff}", "b", "ß", "ßa",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for n in [122, 123, 124, 1004, 1005, 1006, 1100] {
            strings.extend([x(n), x(n) + "a", x(n) + "b", x(n - 1) + "\0"]);
        }
        let others = [
            Document::Null,
            Document::Bool(false),
            Document::Int(5),
            Document::Id(DocId([1; 16])),
        ];
        let id = [0xAB; 16];
        for fields in [1, 8] {
            let budget = string_budget(fields);
            for prefix in &strings {
                let range =
                    range_for_in(&Op::StartsWith, &Document::String(prefix.clone()), fields)
                        .unwrap();
                let prefix_cut = escaped_len(prefix.as_bytes()) > budget;
                for s in &strings {
                    let part = encode_value_in(&Document::String(s.clone()), fields).unwrap();
                    let key = [&part[..], &id].concat();
                    let starts = s.starts_with(prefix.as_str());
                    let exact = part_is_exact(&part, fields);
                    if starts {
                        assert!(
                            range.contains(&key),
                            "{fields}: {s:?} begins with {prefix:?}"
                        );
                    } else if exact && !prefix_cut {
                        assert!(!range.contains(&key), "{fields}: {s:?}, {prefix:?}");
                    }
                    let decided = part_starts_with(&part, &Document::String(prefix.into()), fields);
                    match exact {
                        true => assert_eq!(decided, Some(starts), "{fields}: {s:?}, {prefix:?}"),
                        false => assert!(
                            decided.is_none_or(|d| d == starts),
                            "{fields}: {s:?}, {prefix:?}"
                        ),
                    }
                    // Cut, but beginning with the whole prefix: decided.
                    if !exact && starts && !prefix_cut {
                        assert_eq!(decided, Some(true), "{fields}: {s:?}, {prefix:?}");
                    }
                }
                for other in &others {
                    let part = encode_value_in(other, fields).unwrap();
                    assert!(!range.contains(&[&part[..], &id].concat()));
                    assert_eq!(
                        part_starts_with(&part, &Document::String(prefix.into()), fields),
                        Some(false)
                    );
                }
            }
        }
        assert!(range_for(&Op::StartsWith, &Document::Int(1)).is_none());
        assert!(primary_range(&Op::StartsWith, DocId([1; 16])).is_none());
    }

    /// How many bytes `bytes` take escaped, as `encode_escaped` writes them.
    fn escaped_len(bytes: &[u8]) -> usize {
        bytes.iter().map(|&b| if b == 0 { 2 } else { 1 }).sum()
    }

    /// Ids have a key since format 10 (SPEC §62): 16 bytes after their
    /// tag, after every string and before what compound keys can't
    /// order, in the order ids compare; a compound key's parts split them.
    #[test]
    fn ids_are_keyed_in_the_order_they_compare() {
        let (a, b) = (DocId([1; 16]), DocId([2; 16]));
        let (ka, kb) = (key(Document::Id(a)), key(Document::Id(b)));
        assert_eq!((ka[0], &ka[1..]), (TAG_ID, &a.0[..]));
        assert!(key(Document::String("\u{10FFFF}".repeat(9))) < ka && ka < kb);
        assert!(kb < [TAG_OTHER].to_vec());

        let two = encode_values(&[&Document::Id(a), &Document::Int(7)]);
        let parts = parts(&two);
        assert_eq!(parts, [&ka[..], &key(Document::Int(7))[..]]);
        assert!(part_is_exact(parts[0], 2));

        let x = DocId([9; 16]);
        let eq = range_for(&crate::query::Op::Eq, &Document::Id(a)).unwrap();
        assert!(eq.contains(&secondary(&Document::Id(a), x).unwrap()));
        assert!(!eq.contains(&secondary(&Document::Id(b), x).unwrap()));
        let before = range_for(&crate::query::Op::Lt, &Document::Id(b)).unwrap();
        assert!(before.contains(&secondary(&Document::Id(a), x).unwrap()));
        let text = Document::String("a".into());
        assert!(!before.contains(&secondary(&text, x).unwrap()));
    }

    #[test]
    fn ranges_cover_what_the_filter_would_match() {
        let id = DocId([7; 16]);
        let k = |n: i64| secondary(&Document::Int(n), id).unwrap();
        let five = Document::Int(5);

        let eq = range_for(&Op::Eq, &five).unwrap();
        assert!(eq.contains(&k(5)) && !eq.contains(&k(4)) && !eq.contains(&k(6)));
        let gt = range_for(&Op::Gt, &five).unwrap();
        assert!(gt.contains(&k(6)) && gt.contains(&k(5)) && !gt.contains(&k(4)));
        let lt = range_for(&Op::Lt, &five).unwrap();
        assert!(lt.contains(&k(4)) && lt.contains(&k(5)) && !lt.contains(&k(6)));

        // A range stays within its type.
        let string = secondary(&Document::String("a".into()), id).unwrap();
        let boolean = secondary(&Document::Bool(true), id).unwrap();
        assert!(!gt.contains(&string) && !lt.contains(&boolean));

        assert_eq!(range_for(&Op::Ne, &five), None);
        assert_eq!(
            range_for(&Op::Contains, &Document::String("a".into())),
            None
        );

        // Null is a type of its own, with one value.
        let null = secondary(&Document::Null, id).unwrap();
        let eq_null = range_for(&Op::Eq, &Document::Null).unwrap();
        assert!(eq_null.contains(&null) && !eq_null.contains(&boolean));
        assert!(!lt.contains(&null) && !gt.contains(&null));
    }

    #[test]
    fn only_big_numbers_and_cut_strings_are_inexact() {
        let exact = |value: Document| is_exact(&key(value));
        let big = 1i64 << 53;
        for value in [
            Document::Null,
            Document::Bool(true),
            Document::Int(0),
            Document::Int(big - 1),
            Document::Int(-(big - 1)),
            Document::Float(-0.5),
            Document::Float(1e15),
            Document::String("x".repeat(string_budget(1) - 2)),
            Document::String("\0".repeat(string_budget(1) / 2 - 1)),
        ] {
            assert!(exact(value.clone()), "{value:?}");
        }
        for value in [
            Document::Int(big),
            Document::Int(-big),
            Document::Int(i64::MAX),
            Document::Float(1e300),
            Document::Float(f64::NEG_INFINITY),
            Document::String("x".repeat(string_budget(1) - 1)),
            Document::String("x".repeat(5000)),
            Document::String("\0".repeat(5000)),
        ] {
            assert!(!exact(value.clone()), "{value:?}");
        }
        // And a cut string does share its key with a different one.
        let cut = |tail: &str| key(Document::String("x".repeat(string_budget(1)) + tail));
        assert_eq!(cut("a"), cut("b"));
    }

    /// SPEC §100: an exact part decodes back to a value `Filter` finds
    /// equal to the one encoded — the same encoding, the same answer to
    /// every comparison — alone and in a compound key; an inexact or
    /// damaged one to nothing.
    #[test]
    fn exact_parts_decode_back_to_their_values() {
        let at = |secs, nanos| Document::DateTime(crate::DateTime::from_unix(secs, nanos).unwrap());
        let values = [
            Document::Null,
            Document::Bool(false),
            Document::Bool(true),
            Document::Int(-7),
            Document::Int((1 << 53) - 1),
            Document::Float(-0.0),
            Document::Float(2.5),
            Document::String(String::new()),
            Document::String("a\0b\u{FF}ß".into()),
            Document::String("\0".repeat(string_budget(2) / 2 - 1)),
            Document::Id(DocId([0; 16])),
            Document::Id(DocId([0xFF; 16])),
            at(-1, 999_999_999),
            at(1_700_000_000, 5),
        ];
        let probes = [Document::Int(-7), Document::Float(2.5), Document::Null];
        for value in &values {
            for fields in [1, 2] {
                let encoded = encode_value_in(value, fields).unwrap();
                let decoded = decode_part(&encoded, fields).unwrap_or_else(|| panic!("{value:?}"));
                assert_eq!(encode_value_in(&decoded, fields).unwrap(), encoded);
                assert!(crate::values::equal(&decoded, value), "{value:?}");
                for probe in probes.iter().chain(&values) {
                    assert_eq!(
                        crate::values::compare(&decoded, probe),
                        crate::values::compare(value, probe),
                        "{value:?} against {probe:?}"
                    );
                }
            }
        }
        for inexact in [
            Document::Int(1 << 53),
            Document::Float(f64::INFINITY),
            Document::String("x".repeat(5000)),
        ] {
            assert_eq!(decode_part(&key(inexact), 1), None);
        }
        let other = encode_values(&[&Document::Array(vec![]), &Document::Null]);
        assert_eq!(decode_part(parts(&other)[0], 2), None);
        // Damage: a bad bool, a short number, a string without its end or
        // with a zero unescaped, an invalid UTF-8 one, nanoseconds past a
        // second.
        for damaged in [
            &[TAG_BOOL, 2][..],
            &[TAG_NUMBER, 1, 2],
            &[TAG_STRING, b'a', 0],
            &[TAG_STRING, 0, 1, 0, 0],
            &[TAG_STRING, 0xC3, 0, 0],
            &[TAG_NULL, 0],
            &[TAG_ID, 1],
        ] {
            assert_eq!(decode_part(damaged, 1), None, "{damaged:?}");
        }
        let mut time = key(at(0, 0));
        time[9..].copy_from_slice(&2_000_000_000u32.to_be_bytes());
        assert_eq!(decode_part(&time, 1), None);
    }

    #[test]
    fn intersect_narrows_to_both() {
        let r = range_for(&Op::Gte, &Document::Int(10))
            .unwrap()
            .intersect(range_for(&Op::Lte, &Document::Int(20)).unwrap());
        let k = |n: i64| secondary(&Document::Int(n), DocId([0; 16])).unwrap();
        assert!(r.contains(&k(10)) && r.contains(&k(15)) && r.contains(&k(20)));
        assert!(!r.contains(&k(9)) && !r.contains(&k(21)));
    }

    #[test]
    fn prefix_end_skips_trailing_ff() {
        assert_eq!(prefix_end(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_end(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xFF, 0xFF]), None);
    }

    /// Found by fuzzing (SPEC §55): a key cut short anywhere, or shorter
    /// than an id, gets an answer from every helper, not a panic; a cut
    /// value is never called exact.
    #[test]
    fn damaged_keys_get_cautious_answers() {
        let values = [
            Document::String("with\0zero".into()),
            Document::Int(42),
            Document::Null,
            Document::Bool(true),
            Document::Array(vec![]),
        ];
        let refs: Vec<&Document> = values.iter().collect();
        let key = compound(&refs, DocId([7; 16]));
        let whole = value_part(&key);
        assert_eq!(parts(whole).len(), values.len());
        assert_eq!(doc_id(&key), DocId([7; 16]));
        for len in 0..key.len() {
            let cut = &key[..len];
            let _ = doc_id(cut);
            let value = value_part(cut);
            let split = parts(value);
            assert_eq!(split.concat(), value, "{len}: parts cover the bytes");
            for part in &split {
                let _ = is_other(part);
                let _ = part_is_exact(part, values.len());
            }
        }
        assert_eq!(
            doc_id(&[1, 2]),
            DocId([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2])
        );
        assert_eq!(value_part(&[1, 2]), &[] as &[u8]);
        assert!(!part_is_exact(&[], 1));
        assert!(!part_is_exact(&[TAG_NUMBER, 1, 2], 1), "a number cut short");
        assert!(
            !part_is_exact(&[TAG_STRING, b'a'], 1),
            "a string without its end"
        );
        assert!(!is_other(&[]));
        assert_eq!(parts(&[TAG_STRING, b'a', 0]), [&[TAG_STRING, b'a', 0][..]]);
    }
}
