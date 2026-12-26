//! Filters: conditions, sorts, `skip`, `limit` and `select`, built in
//! code or read from text (SPEC §111), and the plans `explain` reports.

pub use crate::aggregate::{Aggregate, UnnamedColumn};
use crate::catalog::IndexMeta;
use crate::document::{DocId, Document, ID_FIELD};
pub use crate::explain::{Alternative, EntryCount, ExecutionStats, Explained, IndexRead, SortWork};
use crate::fold::{Field, FieldRef, Fold};
use crate::index::{KeyRange, key};
use crate::map::Map;
use crate::path::Path;
#[cfg(feature = "regex")]
pub use crate::pattern::{Regex, RegexError};
pub use crate::query_text::{BindError, Params, ParseFilterError, ParseParamsError, Template};
use crate::select::Selection;
pub use crate::trunc::Trunc;
pub use crate::update::{ParseUpdateError, Update};
use crate::values::{Plain, any_matches, holds, is_whole, plain, sort_order, value_matches};
use std::borrow::Cow;
use std::sync::Arc;

/// How far from the clock's time a `Condition::AgainstNow` compares
/// (SPEC §203): `now - 10m` is `Offset::before(ten_minutes)`, `now`
/// alone `Offset::NONE`. Past the earliest or the latest date-time there
/// is, the time stops there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offset {
    later: bool,
    by: std::time::Duration,
}

impl Offset {
    /// `now` itself.
    pub const NONE: Offset = Offset {
        later: false,
        by: std::time::Duration::ZERO,
    };

    /// `now - by`.
    pub fn before(by: std::time::Duration) -> Self {
        Offset { later: false, by }
    }

    /// `now + by`; `now` itself where `by` is zero, as `before`.
    pub fn after(by: std::time::Duration) -> Self {
        Offset {
            later: !by.is_zero(),
            by,
        }
    }

    /// Whether it is after `now`.
    pub fn is_after(&self) -> bool {
        self.later
    }

    /// How far from `now` it is, before or after.
    pub fn duration(&self) -> std::time::Duration {
        self.by
    }

    /// The time it stands for, `now` being `now`.
    pub fn from(self, now: crate::DateTime) -> crate::DateTime {
        match self.later {
            true => now.forward(self.by),
            false => now.back(self.by),
        }
    }
}

/// `#[non_exhaustive]`: a `match` on it outside this crate needs a `_`
/// arm, so a new operator isn't a breaking change (SPEC §45.4).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Op {
    /// Equal: single values as `compare` has them (SPEC §32, §34.1) —
    /// `5` equals `5.0`, a string never a number, NaN nothing — and
    /// arrays, objects and binary by their contents (SPEC §124): arrays
    /// element by element, objects field by field in any order.
    Eq,
    /// Not `Eq`: also where the field is missing or null, or holds a
    /// value of another kind.
    Ne,
    /// `Lt` to `Gte` hold between values of one kind that have an order
    /// (SPEC §34.1): never for arrays, objects or NaN. Binary by its
    /// bytes (SPEC §166).
    Lt,
    /// Less than or equal, as `Lt`.
    Lte,
    /// Greater than, as `Lt`.
    Gt,
    /// Greater than or equal, as `Lt`.
    Gte,
    /// The field is a string containing the condition's string value,
    /// ignoring case — like LiteDB, whose string comparisons ignore case
    /// by default. "Ignoring case" is Unicode lowercasing plus `ß` = `ss`
    /// (see `fold_case`). Anything that isn't a string on either side
    /// doesn't match. Substring only, not a pattern: for one,
    /// `Filter::regex` (SPEC §169).
    Contains,
    /// The field is a string beginning with the condition's string value
    /// (SPEC §158), byte for byte, so case counts, as it does for `<`:
    /// `"Fix login"` starts with `"Fix"`, not with `"fix"`. Every string
    /// starts with `""`. Anything that isn't a string on either side
    /// doesn't match. An index on the field serves it as the range of
    /// keys that begin with the prefix.
    StartsWith,
}

/// A kind of value, for `Condition::IsKind` (SPEC §159): `hours is
/// string`. The names are the ones `trunkdb fields` prints, plus
/// `Number`, either kind of number. There is no null kind: `is null`
/// finds null and missing fields alike (SPEC §32), and `exists(x) and x
/// is null` a stored null. `#[non_exhaustive]`, so a kind added later,
/// like `Date` and `Time` were (SPEC §173), isn't a breaking change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
    /// `true` or `false`: `Document::Bool`.
    Bool,
    /// A whole number, `Document::Int`. `5.0` is a `Float`, though it
    /// equals `5`.
    Int,
    /// A floating-point number, `Document::Float`, NaN and the
    /// infinities included.
    Float,
    /// Either kind of number, `Int` or `Float`: what compares with a
    /// number.
    Number,
    /// Text, `Document::String`.
    String,
    /// Bytes, `Document::Binary`.
    Binary,
    /// An array, `Document::Array`.
    Array,
    /// An object, `Document::Object`.
    Object,
    /// A document id, `Document::Id`.
    Id,
    /// A date-time, `Document::DateTime`: `datetime` in a filter's text
    /// (SPEC §173; `date` before it, §161.1).
    DateTime,
    /// A day without a time, `Document::Date`: `date` in a filter's text.
    Date,
    /// A time of day, `Document::Time`: `time` in a filter's text.
    Time,
}

impl Kind {
    /// Every kind, in the order `trunkdb fields` prints them, `Number`
    /// after `Float`. A slice, not an array, so a kind added later
    /// doesn't change its type (SPEC §161.1).
    pub const ALL: &'static [Kind] = &[
        Kind::Bool,
        Kind::Int,
        Kind::Float,
        Kind::Number,
        Kind::String,
        Kind::Binary,
        Kind::Array,
        Kind::Object,
        Kind::Id,
        Kind::DateTime,
        Kind::Date,
        Kind::Time,
    ];

    /// Its name in a filter's text: `bool`, `int`, `float`, `number`,
    /// `string`, `binary`, `array`, `object`, `id`, `datetime`, `date` or
    /// `time`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Bool => "bool",
            Kind::Int => "int",
            Kind::Float => "float",
            Kind::Number => "number",
            Kind::String => "string",
            Kind::Binary => "binary",
            Kind::Array => "array",
            Kind::Object => "object",
            Kind::Id => "id",
            Kind::DateTime => "datetime",
            Kind::Date => "date",
            Kind::Time => "time",
        }
    }

    /// Whether `value` is of this kind. Null is of none.
    pub fn of(self, value: &Document) -> bool {
        matches!(
            (self, value),
            (Kind::Bool, Document::Bool(_))
                | (Kind::Int | Kind::Number, Document::Int(_))
                | (Kind::Float | Kind::Number, Document::Float(_))
                | (Kind::String, Document::String(_))
                | (Kind::Binary, Document::Binary(_))
                | (Kind::Array, Document::Array(_))
                | (Kind::Object, Document::Object(_))
                | (Kind::Id, Document::Id(_))
                | (Kind::DateTime, Document::DateTime(_))
                | (Kind::Date, Document::Date(_))
                | (Kind::Time, Document::Time(_))
        )
    }
}

/// What a document must satisfy (SPEC §36): a comparison of one field,
/// a test of its shape — there at all, an array of some size (§45) — or
/// several conditions combined, nested as deep as needed.
/// `#[non_exhaustive]`, like `Op`, and so is each variant with named
/// fields (SPEC §117): outside trunkdb they're built with `Condition`'s
/// methods, and matched with `..`, so a field can be added to one
/// without breaking a program —
/// `Condition::Compare { field, op, value, .. }`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Condition {
    /// `field op value`.
    #[non_exhaustive]
    Compare {
        /// The field, a path (SPEC §31).
        field: String,
        /// How it compares.
        op: Op,
        /// What it's compared to.
        value: Document,
    },
    /// `field op value` with both looked at through a fold (SPEC §214):
    /// `nocase(name) = "ada"`, built by the comparisons given a
    /// `trunkdb::nocase` or `noaccent` field. Strings only: any other
    /// value compares as without it.
    #[non_exhaustive]
    Folded {
        /// The field, a path (SPEC §31).
        field: String,
        /// What is left out of account.
        fold: Fold,
        /// How it compares.
        op: Op,
        /// What it's compared to, as given, not folded.
        value: Document,
    },
    /// `field op now`, the time moved by `offset` (SPEC §203): built by
    /// `Condition::older_than`, `newer_than` and `against_now`, and read
    /// from `last_seen < now - 10m`. The clock is read once per read, and
    /// the condition is then `field op <that date-time>`; it compares
    /// with date-times alone, as `Document::DateTime` does. `<`, `<=`,
    /// `>` and `>=` only: a read refuses any other.
    #[non_exhaustive]
    AgainstNow {
        /// The field, a path (SPEC §31).
        field: String,
        /// How it compares.
        op: Op,
        /// How far from the time read the time compared is.
        offset: Offset,
    },
    /// The field is there — even if it holds null, unlike `is_not_null`
    /// (SPEC §45.1). On a path with `[*]`: some element has it.
    #[non_exhaustive]
    Exists {
        /// The field, a path (SPEC §31).
        field: String,
    },
    /// The field is an array whose length `op`-compares true against
    /// `size` (SPEC §45.2) — `Op::Eq` and 0 for an empty one. `Ne` is
    /// `Eq` negated, so it also holds where there's no array at all.
    #[non_exhaustive]
    Size {
        /// The field, a path (SPEC §31).
        field: String,
        /// How the length compares.
        op: Op,
        /// The length it's compared to.
        size: usize,
    },
    /// Some element of the array at `field` meets `condition` on its own
    /// (SPEC §46): `items` has an item with `sku == "A1"` *and* `qty >
    /// 2`, where `items[*].sku == "A1" AND items[*].qty > 2` may be met
    /// by two different items. Paths in `condition` start at the
    /// element; `""` is the element itself.
    #[non_exhaustive]
    ElemMatch {
        /// The array's field, a path.
        field: String,
        /// What one element must meet, with paths starting at the element.
        condition: Box<Condition>,
    },
    /// Every one of them holds (AND) — true if there are none.
    All(Vec<Condition>),
    /// At least one of them holds (OR) — false if there are none.
    Any(Vec<Condition>),
    /// It doesn't hold (NOT). Plain two-valued logic: `not(x == 5)` is
    /// true where `x` is missing, like `x != 5` (SPEC §32).
    Not(Box<Condition>),
    /// A test of the application's own, a closure (SPEC §136): built by
    /// `Condition::custom`.
    Custom(Custom),
    /// The field holds a value of `kind` (SPEC §159): `hours is string`.
    /// A missing field holds none, nor does null. On a path with `[*]`:
    /// some element is of it; without, the value itself, so an array is
    /// `Kind::Array` whatever its elements are.
    #[non_exhaustive]
    IsKind {
        /// The field, a path (SPEC §31).
        field: String,
        /// The kind it holds.
        kind: Kind,
    },
    /// The field is a string the regex matches somewhere in (SPEC §169):
    /// `notes matches "time-?out"`. Anything that isn't a string doesn't
    /// match. On a path with `[*]`: some element is one it matches. An
    /// index on the field serves a pattern that begins `^` and fixed
    /// text, `^Fix`, as the range `starts with` reads; any other is
    /// checked document by document, as `contains` is. With the `regex`
    /// feature, on by default.
    #[cfg(feature = "regex")]
    #[non_exhaustive]
    Regex {
        /// The field, a path (SPEC §31).
        field: String,
        /// The pattern, compiled.
        regex: Regex,
    },
}

/// A condition of the application's own (SPEC §136): the paths it reads
/// and the closure that tests them, from `Condition::custom`.
///
/// Cloned, it shares the closure. Equal only to itself and its clones:
/// two closures can't be compared, even ones written the same.
#[derive(Clone)]
pub struct Custom {
    fields: Vec<String>,
    test: Arc<dyn Fn(&Document) -> bool + Send + Sync>,
}

impl Custom {
    /// The paths it reads, as given.
    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// The top-level fields the closure gets (SPEC §136.1): the first
    /// step of each path. `None` if a path starts at the document itself
    /// (empty, or `[*]` first), which hands it all of it.
    pub(crate) fn names(&self) -> Option<Vec<&str>> {
        top_names(&self.fields)
    }
}

/// The top-level fields a closure given `fields` gets (SPEC §136.1): the
/// first step of each path. `None` if a path starts at the document
/// itself (empty, or `[*]` first), which hands it all of it.
fn top_names(fields: &[String]) -> Option<Vec<&str>> {
    let mut names: Vec<&str> = Vec::new();
    for path in fields {
        let first = path.split(['.', '[']).next().unwrap_or_default();
        if first.is_empty() {
            return None;
        }
        if !names.contains(&first) {
            names.push(first);
        }
    }
    Some(names)
}

/// A sort by a key of the application's own (SPEC §154): the paths it
/// reads, the closure that turns a match into its key, and which way,
/// from `Filter::sort_by_key` and `sort_by_key_desc`. Cloned, it shares
/// the closure.
#[derive(Clone)]
pub(crate) struct KeySort {
    fields: Vec<String>,
    key: Arc<KeyFn>,
    order: SortOrder,
}

/// A sort key's closure (SPEC §154).
type KeyFn = dyn Fn(&Document) -> Option<f64> + Send + Sync;

impl KeySort {
    pub(crate) fn fields(&self) -> &[String] {
        &self.fields
    }

    pub(crate) fn order(&self) -> SortOrder {
        self.order
    }
}

/// `key(["lat", "lon"]) Asc`: the closure can't be shown.
impl std::fmt::Debug for KeySort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "key({:?}) {:?}", self.fields, self.order)
    }
}

/// As for `Custom` (SPEC §136.3): a `Filter` stays `UnwindSafe`.
impl std::panic::UnwindSafe for KeySort {}
impl std::panic::RefUnwindSafe for KeySort {}

/// How a sort by a key of the application's orders matches (SPEC §154):
/// by the key, then by the sort fields after it. Equal in all, the
/// caller keeps them in id order, as a sort by fields does. Without a
/// key, by the sort fields alone: a sort by fields whose limit keeps
/// only the best as they are read (SPEC §176).
pub(crate) struct Ranking<'f> {
    by_key: Option<&'f KeySort>,
    /// The top-level fields the key's closure gets (SPEC §136.1).
    names: Option<Vec<&'f str>>,
    then: &'f [Sort],
    paths: Vec<Path<'f>>,
}

/// A match's place in a key sort: its key, never NaN, and its values of
/// the sort fields after it. Without a key, 0 for every match.
#[derive(Debug, Clone)]
pub(crate) struct Rank {
    key: f64,
    then: Vec<Document>,
}

impl Rank {
    /// The key, and the sort fields' values after it, as the values a
    /// sorted live query keeps of its members (SPEC §145).
    pub(crate) fn into_values(self) -> Vec<Document> {
        let mut values = Vec::with_capacity(1 + self.then.len());
        values.push(Document::Float(self.key));
        values.extend(self.then);
        values
    }
}

impl Ranking<'_> {
    /// `doc`'s rank: the key's closure called on the fields it names, its
    /// panic caught. `None` where it gives `None` or NaN, which leaves
    /// `doc` out.
    pub(crate) fn rank(&self, doc: &Document) -> Result<Option<Rank>, Panicked> {
        let key = match self.by_key {
            Some(by_key) => run_cut(self.names.as_deref(), doc, |doc| (by_key.key)(doc))?,
            None => Some(0.0),
        };
        let Some(key) = key.filter(|key| !key.is_nan()) else {
            return Ok(None);
        };
        let then = (self.then.iter().zip(&self.paths))
            .map(|(key, path)| key.value(path, doc).into_owned())
            .collect();
        Ok(Some(Rank { key, then }))
    }

    /// `a` before `b`, or after, by the key, then by the fields after it:
    /// `Equal` leaves them to the id.
    pub(crate) fn compare(&self, a: &Rank, b: &Rank) -> std::cmp::Ordering {
        // Never NaN; -0.0 and 0.0 are equal.
        let by_key = a.key.partial_cmp(&b.key).expect("a key isn't NaN");
        let by_key = match self.by_key.map(|by_key| by_key.order) {
            Some(SortOrder::Desc) => by_key.reverse(),
            _ => by_key,
        };
        by_key.then_with(|| {
            (self.then.iter().zip(a.then.iter().zip(&b.then)))
                .map(|(key, (a, b))| sort_order(a, b, key.order))
                .find(|ord| ord.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    }
}

/// `custom(["start", "end"])`: the closure can't be shown.
impl std::fmt::Debug for Custom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "custom({:?})", self.fields)
    }
}

/// A `Filter` stays `UnwindSafe`, as it was before it could hold a
/// closure (SPEC §136.3): not having it would be a break. These markers
/// only warn; trunkdb looks at nothing a panicking closure left behind,
/// and the closure's own state is the application's.
impl std::panic::UnwindSafe for Custom {}
impl std::panic::RefUnwindSafe for Custom {}

impl PartialEq for Custom {
    fn eq(&self, other: &Custom) -> bool {
        Arc::ptr_eq(&self.test, &other.test) && self.fields == other.fields
    }
}

/// A closure of the application's that panicked, caught: of
/// `Condition::custom` (SPEC §136.2), or `update_many`'s (§137).
/// `Error::ClosurePanicked` from a read or a write, the panic itself again
/// from a check in memory.
pub(crate) struct Panicked(Box<dyn std::any::Any + Send>);

/// `run`, code of the application's, with its panic caught (SPEC §137):
/// `Error::ClosurePanicked`, which fails the batch it runs in as any
/// error does, the writer's lock let go, not poisoned.
pub(crate) fn caught<R>(run: impl FnOnce() -> R) -> crate::Result<R> {
    // Unwind safe: after a panic the batch fails, and nothing it held is
    // looked at again.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .map_err(|panic| Panicked(panic).into())
}

impl Panicked {
    /// What the panic said, as `std`'s hook prints it.
    pub(crate) fn message(&self) -> String {
        match self.0.downcast_ref::<&str>() {
            Some(text) => text.to_string(),
            None => match self.0.downcast_ref::<String>() {
                Some(text) => text.clone(),
                None => "a panic without a message".to_string(),
            },
        }
    }

    /// The panic, raised again: for a check in memory, where no state of
    /// trunkdb's is at stake.
    pub(crate) fn resume(self) -> ! {
        std::panic::resume_unwind(self.0)
    }
}

impl From<Panicked> for crate::Error {
    fn from(panicked: Panicked) -> Self {
        crate::Error::ClosurePanicked {
            message: panicked.message(),
        }
    }
}

/// Building conditions, for `Filter::and` and `Filter::any_of` (SPEC
/// §36.2). Values convert as in `Filter`'s builder. `|`, `&` and `!`
/// combine them: `Condition::eq("a", 1) | !Condition::eq("b", 2)`.
impl Condition {
    /// `field op value`. Here and in the comparisons below, `field` is a
    /// path, or one in a fold, `nocase("name")` or `noaccent("name")`
    /// (SPEC §214).
    pub fn compare(field: impl Into<Field>, op: Op, value: impl Into<Document>) -> Self {
        let (Field { path, fold }, value) = (field.into(), value.into());
        match fold {
            None => Condition::Compare {
                field: path,
                op,
                value,
            },
            Some(fold) => Condition::Folded {
                field: path,
                fold,
                op,
                value,
            },
        }
    }

    /// `field == value`. Against null, also true for a missing field
    /// (SPEC §32).
    pub fn eq(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Eq, value)
    }

    /// The document's id is `id`: `eq("_id", id)`, without spelling the
    /// field (SPEC §63). An OR of them fetches several documents by id,
    /// each a lookup in the primary index (SPEC §61).
    pub fn id(id: DocId) -> Self {
        Self::eq(ID_FIELD, id)
    }

    /// `field != value` — true for a null or missing field unless `value`
    /// is null (SPEC §32).
    pub fn ne(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Ne, value)
    }

    /// `field < value`, between values of one kind that have an order
    /// (SPEC §34.1): never for arrays, objects or NaN. Binary by its
    /// bytes (SPEC §166).
    pub fn lt(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Lt, value)
    }

    /// `field <= value`, as `lt`.
    pub fn lte(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Lte, value)
    }

    /// `field > value`, as `lt`.
    pub fn gt(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Gt, value)
    }

    /// `field >= value`, as `lt`.
    pub fn gte(field: impl Into<Field>, value: impl Into<Document>) -> Self {
        Self::compare(field, Op::Gte, value)
    }

    /// The field is a string containing `needle`, ignoring case (see
    /// `Op::Contains`).
    pub fn contains(field: impl Into<Field>, needle: impl Into<String>) -> Self {
        Self::compare(field, Op::Contains, needle.into())
    }

    /// The field is a string beginning with `prefix`, case counting (see
    /// `Op::StartsWith`).
    pub fn starts_with(field: impl Into<Field>, prefix: impl Into<String>) -> Self {
        Self::compare(field, Op::StartsWith, prefix.into())
    }

    /// `field op now`, the time moved by `offset` (SPEC §203): a read
    /// takes the time once, and compares with it as with any date-time.
    /// `Op::Lt`, `Lte`, `Gt` and `Gte` only: a read refuses any other
    /// with an `InvalidInput` error, as a time held for a nanosecond at
    /// most is never what is meant.
    pub fn against_now(field: impl Into<String>, op: Op, offset: Offset) -> Self {
        Condition::AgainstNow {
            field: field.into(),
            op,
            offset,
        }
    }

    /// `field < now - age` (SPEC §203): a date-time more than `age` ago,
    /// `last_seen < now - 10m`. With `newer_than` of the same age, every
    /// date-time is in exactly one of the two.
    pub fn older_than(field: impl Into<String>, age: std::time::Duration) -> Self {
        Self::against_now(field, Op::Lt, Offset::before(age))
    }

    /// `field >= now - age` (SPEC §203): a date-time at most `age` ago,
    /// or after now, `at >= now - 5m`.
    pub fn newer_than(field: impl Into<String>, age: std::time::Duration) -> Self {
        Self::against_now(field, Op::Gte, Offset::before(age))
    }

    /// Whether it compares with the clock anywhere, `now` in the text
    /// (SPEC §203).
    pub(crate) fn has_now(&self) -> bool {
        match self {
            Condition::AgainstNow { .. } => true,
            Condition::ElemMatch { condition, .. } | Condition::Not(condition) => {
                condition.has_now()
            }
            Condition::All(conditions) | Condition::Any(conditions) => {
                conditions.iter().any(Condition::has_now)
            }
            _ => false,
        }
    }

    /// Its comparison with the clock that a read refuses, if one is: any
    /// but `<`, `<=`, `>` and `>=` (SPEC §203).
    pub(crate) fn refused_against_now(&self) -> Option<&Op> {
        match self {
            Condition::AgainstNow { op, .. } => {
                (!matches!(op, Op::Lt | Op::Lte | Op::Gt | Op::Gte)).then_some(op)
            }
            Condition::ElemMatch { condition, .. } | Condition::Not(condition) => {
                condition.refused_against_now()
            }
            Condition::All(conditions) | Condition::Any(conditions) => {
                conditions.iter().find_map(Condition::refused_against_now)
            }
            _ => None,
        }
    }

    /// Where it compares with the clock, the edges a live query finds
    /// its next moment by (SPEC §204): one for each comparison of a
    /// document's own path, inside a NOT, an AND or an OR as well;
    /// `Edge::Unbounded` for one inside `has`, whose path starts at an
    /// element.
    pub(crate) fn edges<'c>(&'c self, edges: &mut Vec<Edge<'c>>) {
        match self {
            Condition::AgainstNow { field, op, offset } => edges.push(Edge::Seek {
                field,
                op,
                offset: *offset,
            }),
            Condition::ElemMatch { condition, .. } => {
                if condition.has_now() {
                    edges.push(Edge::Unbounded);
                }
            }
            Condition::Not(condition) => condition.edges(edges),
            Condition::All(conditions) | Condition::Any(conditions) => {
                conditions.iter().for_each(|c| c.edges(edges))
            }
            _ => {}
        }
    }

    /// The condition with every comparison against the clock made one
    /// against `now` (SPEC §203).
    pub(crate) fn now_is(&self, now: crate::DateTime) -> Condition {
        match self {
            Condition::AgainstNow { field, op, offset } => Condition::Compare {
                field: field.clone(),
                op: op.clone(),
                value: Document::DateTime(offset.from(now)),
            },
            Condition::ElemMatch { field, condition } => Condition::ElemMatch {
                field: field.clone(),
                condition: Box::new(condition.now_is(now)),
            },
            Condition::Not(condition) => Condition::Not(Box::new(condition.now_is(now))),
            Condition::All(conditions) => {
                Condition::All(conditions.iter().map(|c| c.now_is(now)).collect())
            }
            Condition::Any(conditions) => {
                Condition::Any(conditions.iter().map(|c| c.now_is(now)).collect())
            }
            other => other.clone(),
        }
    }

    /// The field is a string `regex` matches somewhere in (SPEC §169).
    #[cfg(feature = "regex")]
    pub fn regex(field: impl Into<String>, regex: Regex) -> Self {
        Condition::Regex {
            field: field.into(),
            regex,
        }
    }

    /// The field is null or missing (SPEC §32): `eq(field, Document::Null)`.
    pub fn is_null(field: impl Into<String>) -> Self {
        Self::compare(field, Op::Eq, Document::Null)
    }

    /// The field holds one of `values`, SQL's `IN` (SPEC §115): an OR of
    /// an `eq` per value, so an index on the field reads one point per
    /// value (§36.3), and on `_id` each is a lookup by id (§61). No
    /// values: nothing matches. `!Condition::is_in(..)` is `NOT IN`.
    ///
    /// ```
    /// use trunkdb::query::Condition;
    ///
    /// let waiting = Condition::is_in("status", ["open", "blocked"]);
    /// # let _ = waiting;
    /// ```
    pub fn is_in<V: Into<Document>>(
        field: impl Into<Field>,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        let field = field.into();
        Condition::Any(
            values
                .into_iter()
                .map(|value| Self::eq(field.clone(), value))
                .collect(),
        )
    }

    /// The field is there and not null: `ne(field, Document::Null)`.
    pub fn is_not_null(field: impl Into<String>) -> Self {
        Self::compare(field, Op::Ne, Document::Null)
    }

    /// The field is there, null or not (SPEC §45.1).
    pub fn exists(field: impl Into<String>) -> Self {
        Condition::Exists {
            field: field.into(),
        }
    }

    /// The field holds a value of `kind` (SPEC §159): `is_kind("hours",
    /// Kind::String)`, the documents whose `hours` is a string, where
    /// the others hold numbers.
    pub fn is_kind(field: impl Into<String>, kind: Kind) -> Self {
        Condition::IsKind {
            field: field.into(),
            kind,
        }
    }

    /// The field isn't there: `!Condition::exists(field)`.
    pub fn missing(field: impl Into<String>) -> Self {
        !Self::exists(field)
    }

    /// The field is an array whose length `op`-compares true against
    /// `size` (SPEC §45.2).
    pub fn size(field: impl Into<String>, op: Op, size: usize) -> Self {
        Condition::Size {
            field: field.into(),
            op,
            size,
        }
    }

    /// Some element of the array at `field` meets `condition`, with
    /// paths relative to the element — `""` for the element itself
    /// (SPEC §46):
    ///
    /// ```
    /// use trunkdb::query::Condition;
    ///
    /// let big_a1 = Condition::elem_match(
    ///     "items",
    ///     Condition::eq("sku", "A1") & Condition::gt("qty", 2),
    /// );
    /// let in_80s = Condition::elem_match(
    ///     "scores",
    ///     Condition::gte("", 80) & Condition::lt("", 90),
    /// );
    /// # let _ = (big_a1, in_80s);
    /// ```
    pub fn elem_match(field: impl Into<String>, condition: Condition) -> Self {
        Condition::ElemMatch {
            field: field.into(),
            condition: Box::new(condition),
        }
    }

    /// AND.
    pub fn all(conditions: impl IntoIterator<Item = Condition>) -> Self {
        Condition::All(conditions.into_iter().collect())
    }

    /// OR.
    pub fn any(conditions: impl IntoIterator<Item = Condition>) -> Self {
        Condition::Any(conditions.into_iter().collect())
    }

    /// A test of the application's own (SPEC §136): `test` decides,
    /// given a document of the top-level fields `fields` start in, and
    /// no others. For whatever no operator covers: a point within an
    /// area, a comparison of two fields, a rule of the application's.
    ///
    /// ```
    /// use trunkdb::Document;
    /// use trunkdb::query::{Condition, Filter};
    ///
    /// let late = Condition::custom(["start", "end"], |doc| {
    ///     let hours = |field| doc.get(field).and_then(Document::as_f64);
    ///     matches!((hours("start"), hours("end")), (Some(start), Some(end)) if end - start > 8.0)
    /// });
    /// let shift: Document = r#"{"who": "kim", "start": 6, "end": 17.5}"#.parse()?;
    /// assert!(Filter::new().and(late).matches(&shift));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// It never bounds an index read: ANDed with conditions that do, it
    /// is called only on the documents they leave. It has no text form
    /// (SPEC §111). A panic in `test` fails the call that ran it with
    /// `Error::ClosurePanicked`, a write with nothing written, and the
    /// database goes on as before; a check in memory (`matches`) panics
    /// on.
    ///
    /// `test` mustn't use the database. It may run inside a write, or as
    /// a live query is checked, with the writer's lock held: a write
    /// from it waits for that lock for ever. A read from it can wait for
    /// ever too, behind a `compact` waiting for the read that called it.
    /// What it needs beside the document it gets it takes in beforehand,
    /// as `move` captures. To react to what matches by reading or
    /// writing, `Collection::watch` hands the documents to a thread of
    /// the application's, where it may (SPEC §136.7).
    pub fn custom<F>(fields: impl IntoIterator<Item = impl Into<String>>, test: F) -> Self
    where
        F: Fn(&Document) -> bool + Send + Sync + 'static,
    {
        Condition::Custom(Custom {
            fields: fields.into_iter().map(Into::into).collect(),
            test: Arc::new(test),
        })
    }

    /// Whether `doc` meets the condition, checked in memory as `find`
    /// checks a document. A `custom` condition's panic goes on here.
    pub fn matches(&self, doc: &Document) -> bool {
        // One time for every comparison with the clock in it (SPEC §203.2).
        let resolved;
        let this = match self.has_now() {
            true => {
                resolved = self.now_is(crate::DateTime::now());
                &resolved
            }
            false => self,
        };
        Matcher::of(this)
            .matches(doc)
            .unwrap_or_else(|panicked| panicked.resume())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Which way a sort key runs, as `sort_asc` and `sort_desc` choose it.
pub enum SortOrder {
    /// Smallest first.
    Asc,
    /// Largest first.
    Desc,
}

/// One key of a sort: a field, and which way. Internal since SPEC §60: a
/// filter gets its sort keys from `sort_asc`, `then_desc` and the like.
#[derive(Debug, Clone)]
pub(crate) struct Sort {
    pub(crate) field: String,
    /// What the order leaves out of account in a string (SPEC §214).
    pub(crate) fold: Option<Fold>,
    pub(crate) order: SortOrder,
}

impl Sort {
    /// The field, and the fold it's sorted in.
    fn by(&self) -> FieldRef<'_> {
        FieldRef {
            path: &self.field,
            fold: self.fold,
        }
    }

    /// `doc`'s value at `path`, this key's, as it sorts: folded, where
    /// the key has a fold.
    fn value<'a>(&self, path: &Path, doc: &'a Document) -> Cow<'a, Document> {
        let value = path.value_or_null(doc);
        match self.fold {
            None => Cow::Borrowed(value),
            Some(fold) => fold.value(value),
        }
    }

    /// `value`, its path parsed for this one document.
    pub(crate) fn value_in(&self, doc: &Document) -> Document {
        self.value(&Path::new(&self.field), doc).into_owned()
    }

    #[cfg(test)]
    pub(crate) fn asc(field: impl Into<String>) -> Self {
        Sort {
            field: field.into(),
            fold: None,
            order: SortOrder::Asc,
        }
    }

    #[cfg(test)]
    pub(crate) fn desc(field: impl Into<String>) -> Self {
        Sort {
            field: field.into(),
            fold: None,
            order: SortOrder::Desc,
        }
    }
}

/// A query: conditions that must all hold (each may nest ORs, ANDs and
/// NOTs, SPEC §36), plus an optional sort, skip and limit. Evaluated by
/// scanning, or over index ranges when the conditions allow it
/// (`index_ranges`, SPEC §28.4, §36.3), or by reading an index in sort
/// order (`index_order`, SPEC §34.2, §47; the primary index for `_id`,
/// §96).
///
/// Built only through its methods (SPEC §60), so how it holds its parts
/// isn't part of the API:
///
/// ```
/// use trunkdb::query::Filter;
///
/// let newest_queued = Filter::new().eq("status", "Queued").sort_desc("created").limit(20);
/// let third_page = Filter::new().sort_asc("name").skip(40).limit(20);
/// let all = Filter::new().limit(None); // `limit` takes an `Option` too
/// # let _ = (newest_queued, third_page, all);
/// ```
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub(crate) conditions: Vec<Condition>,
    /// Sort keys, most significant first (SPEC §47): by the first field,
    /// documents equal in it by the second, and so on; equal in all of
    /// them, by id. Empty: no sort.
    pub(crate) sort: Vec<Sort>,
    /// A sort by a key of the application's own (SPEC §154), before
    /// `sort`, whose keys then order the matches it finds equal. `None`:
    /// none.
    pub(crate) by_key: Option<KeySort>,
    /// How many matches to pass over, after the sort and before the
    /// limit (SPEC §72). 0: none.
    pub(crate) skip: usize,
    pub(crate) limit: Option<usize>,
    /// The paths a read hands out, besides `_id` (SPEC §106); `None`:
    /// whole documents.
    pub(crate) select: Option<Vec<String>>,
    /// The paths taken out of what a read hands out (SPEC §143); empty:
    /// none.
    pub(crate) except: Vec<String>,
    /// Which index to read, where the planner's rules would choose
    /// another (SPEC §132); `None`: the rules choose.
    pub(crate) hint: Option<Hint>,
}

/// A filter's hint (SPEC §132): `Filter::use_index`, `Filter::no_index`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Hint {
    /// The index on these fields, as `ensure_index` takes them; `["_id"]`
    /// for the primary index.
    Index(Vec<Field>),
    /// No index: every document is read.
    NoIndex,
}

/// Building a filter one call at a time (SPEC §35) — every condition is
/// ANDed to the ones before:
///
/// ```
/// use trunkdb::query::Filter;
///
/// let newest_complete = Filter::new()
///     .eq("status", "Complete")
///     .gte("seen", 10)
///     .sort_desc("started_at")
///     .limit(1);
/// # let _ = newest_complete;
/// ```
///
/// Values are anything that converts into a `Document` — `bool`, the
/// integer and float types that fit, `&str`/`String`, `DocId`, an
/// `Option` of those (`None` is null) — or a `Document` itself. Fields
/// can be dotted paths (`"address.city"`, SPEC §31).
impl Filter {
    /// Matches every document: no conditions, no sort, no skip, no limit.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a condition: the field `op`-compares true against `value`.
    pub fn condition(self, field: impl Into<Field>, op: Op, value: impl Into<Document>) -> Self {
        self.and(Condition::compare(field, op, value))
    }

    /// Adds any `Condition` — an OR, a NOT, a nested group (SPEC §36).
    pub fn and(mut self, condition: Condition) -> Self {
        self.conditions.push(condition);
        self
    }

    /// Adds an OR: at least one of `conditions` holds.
    pub fn any_of(self, conditions: impl IntoIterator<Item = Condition>) -> Self {
        self.and(Condition::any(conditions))
    }

    /// The document's id is `id` (SPEC §63): `eq("_id", id)`, a lookup
    /// in the primary index (SPEC §61). Filters see a field by its stored
    /// name, so on a struct's `#[serde(rename = "_id")] id` field,
    /// `eq("id", ...)` would find nothing; this can't be misspelled.
    /// Several ids: `is_in("_id", ids)` (SPEC §115).
    pub fn id(self, id: DocId) -> Self {
        self.and(Condition::id(id))
    }

    /// `field == value`. Against null, also true for a missing field
    /// (SPEC §32).
    pub fn eq(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Eq, value)
    }

    /// `field != value` — true for a null or missing field unless `value`
    /// is null (SPEC §32).
    pub fn ne(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Ne, value)
    }

    /// `field < value` — see `Condition::lt`.
    pub fn lt(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Lt, value)
    }

    /// `field <= value`, as `lt`.
    pub fn lte(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Lte, value)
    }

    /// `field > value`, as `lt`.
    pub fn gt(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Gt, value)
    }

    /// `field >= value`, as `lt`.
    pub fn gte(self, field: impl Into<Field>, value: impl Into<Document>) -> Self {
        self.condition(field, Op::Gte, value)
    }

    /// The field is a string containing `needle`, ignoring case (see
    /// `Op::Contains`).
    pub fn contains(self, field: impl Into<Field>, needle: impl Into<String>) -> Self {
        self.condition(field, Op::Contains, needle.into())
    }

    /// The field is a string beginning with `prefix`, case counting (see
    /// `Op::StartsWith`): `starts_with("title", "Fix")`. An index on the
    /// field reads only the strings that begin with it.
    pub fn starts_with(self, field: impl Into<Field>, prefix: impl Into<String>) -> Self {
        self.condition(field, Op::StartsWith, prefix.into())
    }

    /// Adds `field < now - age`: see `Condition::older_than` (SPEC §203).
    pub fn older_than(self, field: impl Into<String>, age: std::time::Duration) -> Self {
        self.and(Condition::older_than(field, age))
    }

    /// Adds `field >= now - age`: see `Condition::newer_than` (SPEC §203).
    pub fn newer_than(self, field: impl Into<String>, age: std::time::Duration) -> Self {
        self.and(Condition::newer_than(field, age))
    }

    /// The filter as it reads at the time `now` (SPEC §203): every
    /// comparison against the clock made one against `now`, as a read
    /// makes it with the time it takes. A program that wants an answer
    /// it can repeat, or a test, says the time itself.
    ///
    /// ```
    /// use std::time::Duration;
    /// use trunkdb::{DateTime, query::Filter};
    ///
    /// let silent = Filter::new().older_than("last_seen", Duration::from_secs(600));
    /// let noon: DateTime = "2026-11-16T12:00:00Z".parse()?;
    /// assert_eq!(
    ///     silent.now_is(noon).to_string(),
    ///     r#"last_seen < datetime("2026-11-16T11:50:00Z")"#
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn now_is(mut self, now: crate::DateTime) -> Self {
        if self.has_now() {
            self.conditions = self.conditions.iter().map(|c| c.now_is(now)).collect();
        }
        self
    }

    /// Whether a condition compares with the clock (SPEC §203).
    pub(crate) fn has_now(&self) -> bool {
        self.conditions.iter().any(Condition::has_now)
    }

    /// Its comparisons with the clock, as edges (SPEC §204).
    pub(crate) fn edges(&self) -> Vec<Edge<'_>> {
        let mut edges = Vec::new();
        self.conditions.iter().for_each(|c| c.edges(&mut edges));
        edges
    }

    /// `resolved`, for a filter the read owns: no copy where it has no
    /// comparison with the clock; with the time read where it has.
    pub(crate) fn resolved_owned(self) -> crate::Result<(Filter, Option<crate::DateTime>)> {
        if !self.has_now() {
            return Ok((self, None));
        }
        refuse_against_now(&self.conditions)?;
        let now = crate::DateTime::now();
        Ok((self.now_is(now), Some(now)))
    }

    /// The filter a read runs (SPEC §203): with the clock read once, and
    /// every comparison against it made one against that time; itself
    /// where it has none, which is most filters, at no cost. Refused
    /// where it compares with the clock by an operator other than `<`,
    /// `<=`, `>` or `>=`.
    pub(crate) fn resolved(&self) -> crate::Result<std::borrow::Cow<'_, Filter>> {
        if !self.has_now() {
            return Ok(std::borrow::Cow::Borrowed(self));
        }
        refuse_against_now(&self.conditions)?;
        Ok(std::borrow::Cow::Owned(
            self.clone().now_is(crate::DateTime::now()),
        ))
    }

    /// The field is a string `regex` matches somewhere in (SPEC §169):
    /// `regex("notes", Regex::new("time-?out")?)`, `(?i)` in the pattern
    /// to ignore case. An index on the field reads only the strings a
    /// pattern like `^Fix` can match: those beginning with its fixed
    /// text.
    #[cfg(feature = "regex")]
    pub fn regex(self, field: impl Into<String>, regex: Regex) -> Self {
        self.and(Condition::regex(field, regex))
    }

    /// The field is null or missing (SPEC §32).
    pub fn is_null(self, field: impl Into<String>) -> Self {
        self.condition(field, Op::Eq, Document::Null)
    }

    /// The field holds one of `values` (SPEC §115): `Condition::is_in`.
    pub fn is_in<V: Into<Document>>(
        self,
        field: impl Into<Field>,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        self.and(Condition::is_in(field, values))
    }

    /// The field is there and not null.
    pub fn is_not_null(self, field: impl Into<String>) -> Self {
        self.condition(field, Op::Ne, Document::Null)
    }

    /// The field is there, null or not — where `is_null` can't tell a
    /// stored null from a missing field (SPEC §45.1).
    pub fn exists(self, field: impl Into<String>) -> Self {
        self.and(Condition::exists(field))
    }

    /// The field holds a value of `kind` (SPEC §159): `hours is
    /// string` in the text. With `!` for the documents whose field
    /// isn't of it, missing ones included:
    /// `.and(!Condition::is_kind("hours", Kind::Number))`.
    pub fn is_kind(self, field: impl Into<String>, kind: Kind) -> Self {
        self.and(Condition::is_kind(field, kind))
    }

    /// The field isn't there at all; a stored null doesn't count.
    pub fn missing(self, field: impl Into<String>) -> Self {
        self.and(Condition::missing(field))
    }

    /// The field is an array whose length `op`-compares true against
    /// `size`: `.size("tags", Op::Eq, 0)` for no tags, `.size("tags",
    /// Op::Gte, 3)` for three or more (SPEC §45.2). Not an array — or
    /// missing — matches only `Ne`.
    pub fn size(self, field: impl Into<String>, op: Op, size: usize) -> Self {
        self.and(Condition::size(field, op, size))
    }

    /// Some element of the array at `field` meets `condition` on its own
    /// — see `Condition::elem_match` (SPEC §46).
    pub fn elem_match(self, field: impl Into<String>, condition: Condition) -> Self {
        self.and(Condition::elem_match(field, condition))
    }

    /// Sorts by `field`, smallest first — replacing any earlier sort.
    pub fn sort_asc(self, field: impl Into<Field>) -> Self {
        self.sort_by(field, SortOrder::Asc)
    }

    /// Sorts by `field`, largest first — replacing any earlier sort.
    pub fn sort_desc(self, field: impl Into<Field>) -> Self {
        self.sort_by(field, SortOrder::Desc)
    }

    /// Sorts by `field` — replacing any earlier sort.
    pub fn sort_by(mut self, field: impl Into<Field>, order: SortOrder) -> Self {
        self.sort = Vec::new();
        self.by_key = None;
        self.then_by(field, order)
    }

    /// Sorts by a key of the application's own, smallest first,
    /// replacing any earlier sort (SPEC §154): `key` is given each match
    /// with the fields it names, never more, as `Condition::custom`'s
    /// closure is, and returns the number to sort it by, or `None` to
    /// leave it out. `_id` too: it gets it only if named, unlike what
    /// `select` hands out. "The ten restaurants nearest to this point":
    ///
    /// ```
    /// use trunkdb::Document;
    /// use trunkdb::query::Filter;
    ///
    /// let (lat, lon) = (52.52, 13.40);
    /// let nearest = Filter::new()
    ///     .gte("lat", lat - 0.1) // a band an index on `lat` reads
    ///     .lte("lat", lat + 0.1)
    ///     .sort_by_key(["lat", "lon"], move |doc| {
    ///         let a = doc.get("lat")?.as_f64()?;
    ///         let b = doc.get("lon")?.as_f64()?;
    ///         Some((a - lat).hypot((b - lon) * lat.to_radians().cos()))
    ///     })
    ///     .limit(10);
    /// # let _ = nearest;
    /// ```
    ///
    /// - **With a limit,** only the best `skip + limit` are kept as the
    ///   matches are read, so memory stays at about that many, however
    ///   many match. Without one, every match is kept, as for any sort.
    /// - **Equal keys** go by the `then_asc` and `then_desc` fields after
    ///   it, then by id, as a sort by fields orders equal ones.
    /// - **`None`, or NaN,** leaves the match out: `find`, `count` and the
    ///   rest act as if it didn't match.
    /// - **It never comes from an index:** every match is read, and its
    ///   key computed; conditions an index bounds narrow what is read.
    /// - **A panic** in `key` fails the read with `Error::ClosurePanicked`,
    ///   a write with nothing written, as for `Condition::custom`; in
    ///   memory (`Filter::apply`) it panics on. `key` mustn't use the
    ///   database (SPEC §136.7).
    /// - **No text form:** written as `key(lat, lon)`, which the parser
    ///   refuses.
    pub fn sort_by_key<F>(self, fields: impl IntoIterator<Item = impl Into<String>>, key: F) -> Self
    where
        F: Fn(&Document) -> Option<f64> + Send + Sync + 'static,
    {
        self.keyed(fields, key, SortOrder::Asc)
    }

    /// `sort_by_key`, largest first: the best scores (SPEC §154).
    pub fn sort_by_key_desc<F>(
        self,
        fields: impl IntoIterator<Item = impl Into<String>>,
        key: F,
    ) -> Self
    where
        F: Fn(&Document) -> Option<f64> + Send + Sync + 'static,
    {
        self.keyed(fields, key, SortOrder::Desc)
    }

    fn keyed<F>(
        mut self,
        fields: impl IntoIterator<Item = impl Into<String>>,
        key: F,
        order: SortOrder,
    ) -> Self
    where
        F: Fn(&Document) -> Option<f64> + Send + Sync + 'static,
    {
        self.sort = Vec::new();
        self.by_key = Some(KeySort {
            fields: fields.into_iter().map(Into::into).collect(),
            key: Arc::new(key),
            order,
        });
        self
    }

    /// Then by `field`, smallest first, for documents the sort so far
    /// finds equal (SPEC §47): `.sort_asc("status").then_desc("created")`
    /// — by status, and within a status newest first. After
    /// `sort_by_key`, for equal keys (§154).
    pub fn then_asc(self, field: impl Into<Field>) -> Self {
        self.then_by(field, SortOrder::Asc)
    }

    /// Then by `field`, largest first.
    pub fn then_desc(self, field: impl Into<Field>) -> Self {
        self.then_by(field, SortOrder::Desc)
    }

    /// Adds a sort key after the ones before — the first one if there
    /// are none.
    pub fn then_by(mut self, field: impl Into<Field>, order: SortOrder) -> Self {
        let Field { path, fold } = field.into();
        self.sort.push(Sort {
            field: path,
            fold,
            order,
        });
        self
    }

    /// At most `n` documents: `limit(20)`, or `limit(None)` for no limit,
    /// so an `Option<usize>` can be passed through as it is. Replaces any
    /// earlier limit.
    pub fn limit(mut self, n: impl Into<Option<usize>>) -> Self {
        self.limit = n.into();
        self
    }

    /// Passes over the first `n` matches, in `sort` order, before `limit`
    /// counts (SPEC §72): page `p` (from 0) of `size` is
    /// `.skip(p * size).limit(size)`. Replaces any earlier skip; `skip(0)`
    /// is none. Without a sort the order is unspecified, so the pages of
    /// an unsorted filter may overlap.
    ///
    /// The skipped documents are still read: a deep page costs as much
    /// as all the pages before it, as SQL's `OFFSET` does. To page
    /// through many, start each page after the last value of the one
    /// before, `gt(field, last).sort_asc(field).limit(size)`, which an
    /// index on `field` reads from there.
    pub fn skip(mut self, n: usize) -> Self {
        self.skip = n;
        self
    }

    /// Hands out only these fields of each match, and its `_id` (SPEC
    /// §106), as a SQL column list does:
    ///
    /// ```
    /// use trunkdb::query::Filter;
    ///
    /// let names = Filter::new().eq("team", "core").select(["name", "address.city"]);
    /// // [{"_id": ..., "name": "Ada", "address": {"city": "London"}}, ...]
    /// # let _ = names;
    /// ```
    ///
    /// - `_id` always comes first, selected or not.
    /// - The paths follow in the order first selected, nested as stored:
    ///   `address.city` and `address.zip` give one `address` with both.
    /// - A missing field is left out; a stored `null` is handed out.
    /// - A path doesn't walk into arrays, as conditions don't (SPEC §31):
    ///   if `address` isn't an object, `address.city` selects nothing. A
    ///   step ending in `[*]` selects its array whole: `items[*].sku`
    ///   gives `items`.
    /// - A path inside one selected whole adds nothing; the empty path
    ///   selects the whole document.
    /// - `select([] as [&str; 0])` hands out `_id` alone.
    ///
    /// A second call adds to the first. Conditions and sort keys see the
    /// whole document: a field they name needn't be selected. A typed
    /// read deserializes `T` from the selection, so a field of `T`
    /// outside it is missing to `T`.
    ///
    /// Only what reads hand out changes: `find`, `find_one`, `cursor`,
    /// and `explain_run`'s counts. `count` and the writes ignore it —
    /// `update_many` too, which writes back what its closure is given and
    /// so is given the whole document.
    ///
    /// It saves decoding: the fields not selected are skipped, not built.
    /// Where an index's entries decide the filter (SPEC §100) and hold
    /// every selected field, a match is handed out from its entry without
    /// reading its document — for booleans, strings that fit the key, ids
    /// and date-times; a number or a null is read from the document,
    /// whose type and presence the key doesn't keep (§106.5).
    pub fn select<S: Into<String>>(mut self, paths: impl IntoIterator<Item = S>) -> Self {
        let select = self.select.get_or_insert_with(Vec::new);
        select.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Every field a read would hand out but `paths` (SPEC §143): SQL's
    /// `SELECT * EXCEPT (…)`, as BigQuery has it, MongoDB's exclusion
    /// projection. For a large field a list doesn't show:
    ///
    /// ```
    /// use trunkdb::query::Filter;
    ///
    /// let list = Filter::new().eq("team", "core").except(["body", "meta.raw"]);
    /// // [{"_id": ..., "title": "Plan", "meta": {"author": "Ada"}}, ...]
    /// # let _ = list;
    /// ```
    ///
    /// - The paths are named as `select`'s: a path doesn't walk into
    ///   arrays, a step ending in `[*]` names its array whole, and the
    ///   empty path the whole document, so `except([""])` hands out `_id`
    ///   alone.
    /// - `_id` is handed out anyway: excepting it changes nothing.
    /// - What's left keeps its order, the stored order without a
    ///   `select`; an object emptied by it stays, as `{}`. A missing
    ///   field is no change.
    /// - With a `select`, it takes out of what the selection hands out:
    ///   `select(["address"]).except(["address.zip"])`.
    ///
    /// A second call adds to the first. Like `select`, it changes only
    /// what reads hand out, and saves decoding: the fields taken out are
    /// skipped, not built. Without a `select`, no index entry answers a
    /// read (§106.5): an entry doesn't hold every field.
    pub fn except<S: Into<String>>(mut self, paths: impl IntoIterator<Item = S>) -> Self {
        self.except.extend(paths.into_iter().map(Into::into));
        self
    }

    /// The selection, parsed (SPEC §106.4), with what `except` takes out
    /// (§143); `None` where a read hands out the whole document.
    pub(crate) fn selection(&self) -> Option<Selection> {
        let selection = match &self.select {
            Some(paths) => Selection::new(paths.iter().map(String::as_str)),
            None => Selection::everything(),
        };
        let selection = selection.excepting(self.except.iter().map(String::as_str));
        (!selection.is_whole()).then_some(selection)
    }

    /// Reads the index on `fields`, where the planner's rules would read
    /// another or none (SPEC §132): SQL Server's `WITH (INDEX(...))`.
    /// `fields` as `ensure_index` takes them, `"status"` or `["status",
    /// "created"]`; `"_id"` for the primary index, which lookups by id
    /// and a sort by `_id` read.
    ///
    /// ```
    /// use trunkdb::query::Filter;
    ///
    /// // 99% of the documents are "done": the few since yesterday are
    /// // fewer, but the rules take the `Eq` (SPEC §28.4).
    /// # let yesterday = 0;
    /// let recent = Filter::new()
    ///     .eq("status", "done")
    ///     .gt("created", yesterday)
    ///     .use_index("created");
    /// # let _ = recent;
    /// ```
    ///
    /// The plan is still the rules' among that one index: the same
    /// ranges, the same walk in sort order (§34.2), only no other index.
    /// What the rules would do with no index at all, they never do:
    /// where that index can't be read for the filter — no index on
    /// `fields`, no condition it can bound, no sort with a limit it can
    /// give the order of — every read with this filter fails with
    /// `Error::Hint`, and reads nothing. A hint is never quietly
    /// dropped.
    ///
    /// The results are the same with any hint, or none: a hint chooses
    /// how they are found, not which. Replaces an earlier hint.
    pub fn use_index(mut self, fields: impl crate::IndexFields) -> Self {
        self.hint = Some(Hint::Index(fields.into_fields()));
        self
    }

    /// Reads every document and reads no index for the filter (SPEC
    /// §132): not a secondary index, and not the primary index by id —
    /// a lookup by `_id` is scanned too. Where a range or a walk in sort
    /// order would read most of the collection, a scan costs less. Never
    /// fails. Replaces an earlier hint.
    pub fn no_index(mut self) -> Self {
        self.hint = Some(Hint::NoIndex);
        self
    }

    /// The indexes the planner may choose among, as the hint leaves them
    /// (SPEC §132.2): every one without a hint, the hinted one alone, or
    /// none. A slice of `indexes`, so narrowing twice is narrowing once.
    pub(crate) fn offered<'a>(&self, indexes: &'a [IndexMeta]) -> &'a [IndexMeta] {
        match &self.hint {
            None => indexes,
            Some(Hint::NoIndex) => &[],
            Some(Hint::Index(fields)) => match indexes.iter().position(|i| i.fields == *fields) {
                Some(at) => &indexes[at..=at],
                None => &[],
            },
        }
    }

    /// Whether the planner may read the primary index for the filter,
    /// to look up ids or walk in `_id` order: without a hint, or hinted
    /// to it (SPEC §132.2). A scan reads it whatever the hint.
    fn primary_offered(&self) -> bool {
        match &self.hint {
            None => true,
            Some(Hint::NoIndex) => false,
            Some(Hint::Index(fields)) => fields.len() == 1 && fields[0] == *ID_FIELD,
        }
    }

    /// The index the hint names, as `Collection::indexes` names it —
    /// `None` without one, or for `no_index`.
    pub(crate) fn hinted_index(&self) -> Option<String> {
        match &self.hint {
            Some(Hint::Index(fields)) => Some(crate::fold::names(fields)),
            _ => None,
        }
    }
}

impl Filter {
    /// Whether `doc` meets every condition of the filter, checked in
    /// memory as `find` checks a document; sort, skip, limit and select play
    /// no part.
    pub fn matches(&self, doc: &Document) -> bool {
        self.at_now()
            .matcher()
            .matches(doc)
            .unwrap_or_else(|panicked| panicked.resume())
    }

    /// The filter with one time for every comparison with the clock in
    /// it, read now (SPEC §203.2), for a check in memory; itself where it
    /// has none. Not refused, as `resolved` refuses: a check in memory
    /// can't fail, and compares as the operator says.
    fn at_now(&self) -> std::borrow::Cow<'_, Filter> {
        match self.has_now() {
            true => std::borrow::Cow::Owned(self.clone().now_is(crate::DateTime::now())),
            false => std::borrow::Cow::Borrowed(self),
        }
    }

    /// The conditions with their paths parsed, to check document after
    /// document (SPEC §102.2).
    pub(crate) fn matcher(&self) -> Matcher<'_> {
        Matcher::All(self.conditions.iter().map(Matcher::of).collect())
    }

    /// The top-level fields whose values decide whether a document
    /// matches and where it sorts (SPEC §99.2): the first step of every
    /// path in the conditions — through `All`, `Any` and `Not`; of an
    /// `elem_match` its array's path, as the paths inside start at the
    /// element — and in the sort keys. A document cut down to these
    /// fields matches and sorts as the whole one does. `None` if a path
    /// starts at the document itself (empty, or `[*]` first), which needs
    /// all of it.
    pub(crate) fn fields(&self) -> Option<Vec<&str>> {
        self.fields_with(true)
    }

    /// `fields`, the sort keys' only with `sort`: a walk that gets its
    /// whole order from an index doesn't look at them (SPEC §99.2).
    pub(crate) fn fields_with(&self, sort: bool) -> Option<Vec<&str>> {
        fn add<'a>(path: &'a str, names: &mut Vec<&'a str>) -> Option<()> {
            let first = path.split(['.', '[']).next().unwrap_or_default();
            if first.is_empty() {
                return None;
            }
            if !names.contains(&first) {
                names.push(first);
            }
            Some(())
        }
        fn of<'a>(condition: &'a Condition, names: &mut Vec<&'a str>) -> Option<()> {
            match condition {
                Condition::Compare { field, .. }
                | Condition::Folded { field, .. }
                | Condition::AgainstNow { field, .. }
                | Condition::Exists { field }
                | Condition::IsKind { field, .. }
                | Condition::Size { field, .. }
                | Condition::ElemMatch { field, .. } => add(field, names),
                #[cfg(feature = "regex")]
                Condition::Regex { field, .. } => add(field, names),
                Condition::All(conditions) | Condition::Any(conditions) => {
                    conditions.iter().try_for_each(|c| of(c, names))
                }
                Condition::Not(condition) => of(condition, names),
                Condition::Custom(custom) => custom.fields.iter().try_for_each(|f| add(f, names)),
            }
        }
        let mut names = Vec::new();
        for condition in &self.conditions {
            of(condition, &mut names)?;
        }
        if sort {
            if let Some(by_key) = &self.by_key {
                by_key.fields.iter().try_for_each(|f| add(f, &mut names))?;
            }
            for key in &self.sort {
                add(&key.field, &mut names)?;
            }
        }
        Some(names)
    }

    /// Whether the matches come in an order: by fields, or by a key of
    /// the application's (SPEC §154).
    pub(crate) fn sorted(&self) -> bool {
        !self.sort.is_empty() || self.by_key.is_some()
    }

    /// How a sort by a key of the application's orders the matches (SPEC
    /// §154); `None` without one.
    pub(crate) fn ranking(&self) -> Option<Ranking<'_>> {
        let by_key = self.by_key.as_ref()?;
        Some(Ranking {
            by_key: Some(by_key),
            names: top_names(&by_key.fields),
            then: &self.sort,
            paths: self.sort.iter().map(|key| Path::new(&key.field)).collect(),
        })
    }

    /// For a sort by fields with a limit, read in memory, the order that
    /// keeps only the best `skip + limit` as the matches are read (SPEC
    /// §176), as a key sort's does; `None` without a sort by fields
    /// alone, or without a limit, which keeps every match anyway.
    pub(crate) fn kept_sort(&self) -> Option<Ranking<'_>> {
        if self.by_key.is_some() || self.sort.is_empty() || self.limit.is_none() {
            return None;
        }
        Some(Ranking {
            by_key: None,
            names: None,
            then: &self.sort,
            paths: self.sort.iter().map(|key| Path::new(&key.field)).collect(),
        })
    }

    /// Whether the entries of an index on `fields` — of the primary index
    /// for none — decide this filter, and with `sort` its order too (SPEC
    /// §100.1): every path its conditions name, and with `sort` every
    /// sort key, is one of `fields` or `_id`, which every key ends with;
    /// the conditions are comparisons, every `Op`, through `All`, `Any`
    /// and `Not`. Not `Exists`, which tells a missing field from a null
    /// one where a key doesn't (§32), nor `Size` or `ElemMatch`, which
    /// look into arrays. Then `Some`: which of `fields` it names, whose
    /// values must be exact for an entry to decide. A filter without
    /// conditions (or sort) names none.
    ///
    /// A field in a fold is told by the index's field in the same fold, or
    /// by its plain one, whose value folds as a document's does (§214.7);
    /// a plain field never by one in a fold, which lost the value (SPEC
    /// §215.3). At most one of `fields` is named for each path, since the
    /// document made of an entry has one place for it: `None` where one
    /// can't tell all that is asked of the path.
    pub(crate) fn covered_by(&self, fields: &[Field], sort: bool) -> Option<Vec<bool>> {
        // A key of the application's is computed from a document, never
        // from an entry (SPEC §154): the entries may still reject.
        if sort && self.by_key.is_some() {
            return None;
        }
        let asked = self.asked(fields, sort)?;
        let mut named = vec![false; fields.len()];
        for one in &asked {
            // The field in the fold, if that is all that's asked of the
            // path; else the plain one, which tells everything.
            let alone = (asked.iter()).all(|other| other.path != one.path || other == one);
            let at = (fields.iter().position(|field| alone && *field == *one))
                .or_else(|| fields.iter().position(|field| *field == *one.path))?;
            named[at] = true;
        }
        Some(named)
    }

    /// Each field, in its fold, that the filter asks an entry for, once,
    /// however many conditions name it: an `in` of 10,000 values names one
    /// 10,000 times, and `covered_by` compares these with each other.
    /// Without `_id`, which every entry has. `None` where one isn't in the
    /// index, or a condition isn't decided on an entry.
    fn asked(&self, fields: &[Field], sort: bool) -> Option<Vec<FieldRef<'_>>> {
        let mut asked: Vec<FieldRef> = Vec::new();
        fn ask<'c>(
            field: FieldRef<'c>,
            fields: &[Field],
            asked: &mut Vec<FieldRef<'c>>,
        ) -> Option<()> {
            if field.path != ID_FIELD && !asked.contains(&field) {
                fields.iter().find(|f| f.path == field.path)?;
                asked.push(field);
            }
            Some(())
        }
        fn of<'c>(
            condition: &'c Condition,
            fields: &[Field],
            asked: &mut Vec<FieldRef<'c>>,
        ) -> Option<()> {
            match condition {
                Condition::Compare { field, .. } => ask(
                    FieldRef {
                        path: field,
                        fold: None,
                    },
                    fields,
                    asked,
                )?,
                Condition::Folded { field, fold, .. } => ask(
                    FieldRef {
                        path: field,
                        fold: Some(*fold),
                    },
                    fields,
                    asked,
                )?,
                Condition::All(conditions) | Condition::Any(conditions) => {
                    conditions.iter().try_for_each(|c| of(c, fields, asked))?
                }
                Condition::Not(condition) => of(condition, fields, asked)?,
                // A closure is called on a document, never on an entry
                // (SPEC §136.4). A kind isn't decided on one (§159.2), nor
                // a regex (§169.3).
                #[cfg(feature = "regex")]
                Condition::Regex { .. } => return None,
                // A read compares with the time it took (SPEC §203); one
                // that didn't take it decides on documents.
                Condition::AgainstNow { .. }
                | Condition::Exists { .. }
                | Condition::IsKind { .. }
                | Condition::Size { .. }
                | Condition::ElemMatch { .. }
                | Condition::Custom(_) => return None,
            }
            Some(())
        }
        for condition in &self.conditions {
            of(condition, fields, &mut asked)?;
        }
        if sort {
            for key in &self.sort {
                ask(key.by(), fields, &mut asked)?;
            }
        }
        Some(asked)
    }

    /// Applies conditions, then sort, then skip, then limit — in that
    /// order, matching SQL's `WHERE` -> `ORDER BY` -> `OFFSET` -> `LIMIT`
    /// (sorting an already-filtered set is both correct and cheaper than
    /// sorting everything first). Then cuts each result down to the
    /// selection (`select`, SPEC §106).
    pub fn apply(&self, docs: impl IntoIterator<Item = Document>) -> Vec<Document> {
        let found = self.apply_to(docs, |doc| doc);
        match self.selection() {
            Some(selection) => found
                .into_iter()
                .map(|doc| selection.project(doc))
                .collect(),
            None => found,
        }
    }

    /// `apply` for items that carry a document rather than being one —
    /// e.g. `(DocId, Document)` pairs, so `delete_many` keeps each id
    /// with its document through filtering, sorting and limiting. The
    /// items come back as they were: a selection isn't applied.
    pub(crate) fn apply_to<T>(
        &self,
        items: impl IntoIterator<Item = T>,
        doc_of: impl Fn(&T) -> &Document,
    ) -> Vec<T> {
        let resolved = self.at_now();
        let matcher = resolved.matcher();
        let results: Vec<T> = items
            .into_iter()
            .filter(|item| {
                (matcher.matches(doc_of(item))).unwrap_or_else(|panicked| panicked.resume())
            })
            .collect();
        self.arrange(results, doc_of)
            .unwrap_or_else(|panicked| panicked.resume())
    }

    /// `apply_to` for matches already checked: sort, then skip, then
    /// limit.
    pub(crate) fn arrange<T>(
        &self,
        mut results: Vec<T>,
        doc_of: impl Fn(&T) -> &Document,
    ) -> Result<Vec<T>, Panicked> {
        if let Some(ranking) = self.ranking() {
            let mut ranked = Vec::new();
            for item in results {
                if let Some(rank) = ranking.rank(doc_of(&item))? {
                    ranked.push((rank, item));
                }
            }
            // Stable: equal, they keep the order they came in.
            ranked.sort_by(|(a, _), (b, _)| ranking.compare(a, b));
            let end = self
                .limit
                .map_or(usize::MAX, |limit| self.skip.saturating_add(limit));
            let wanted = ranked.into_iter().take(end).skip(self.skip);
            return Ok(wanted.map(|(_rank, item)| item).collect());
        }
        if self.sort.is_empty() {
            results.drain(..self.skip.min(results.len()));
            if let Some(limit) = self.limit {
                results.truncate(limit);
            }
            return Ok(results);
        }
        // Each item's sort values looked up once, not on every comparison
        // (SPEC §102.5): `k` per item, side by side.
        let paths: Vec<Path> = self.sort.iter().map(|key| Path::new(&key.field)).collect();
        let k = paths.len();
        let mut order: Vec<usize> = (0..results.len()).collect();
        {
            let keys = || self.sort.iter().zip(&paths);
            let values: Vec<Cow<Document>> = (results.iter())
                .flat_map(|item| keys().map(|(key, path)| key.value(path, doc_of(item))))
                .collect();
            let of = |i: usize| &values[i * k..(i + 1) * k];
            // Stable: equal in every key, they keep the order they came in.
            order.sort_by(|&a, &b| compare_values(&self.sort, of(a), of(b)));
        }
        let end = match self.limit {
            Some(limit) => self.skip.saturating_add(limit),
            None => order.len(),
        };
        let wanted = &order[self.skip.min(order.len())..end.min(order.len())];
        let mut items: Vec<Option<T>> = results.into_iter().map(Some).collect();
        Ok(wanted
            .iter()
            .map(|&i| items[i].take().expect("each item once"))
            .collect())
    }
}

/// `a | b`: OR. Extends `a` if it's an OR already, so `a | b | c` is one
/// OR of three.
impl std::ops::BitOr for Condition {
    type Output = Condition;

    fn bitor(self, other: Condition) -> Condition {
        match self {
            Condition::Any(mut branches) => {
                branches.push(other);
                Condition::Any(branches)
            }
            first => Condition::Any(vec![first, other]),
        }
    }
}

/// `a & b`: AND, extending `a` if it's an AND already.
impl std::ops::BitAnd for Condition {
    type Output = Condition;

    fn bitand(self, other: Condition) -> Condition {
        match self {
            Condition::All(mut conditions) => {
                conditions.push(other);
                Condition::All(conditions)
            }
            first => Condition::All(vec![first, other]),
        }
    }
}

/// `!a`: NOT.
impl std::ops::Not for Condition {
    type Output = Condition;

    fn not(self) -> Condition {
        Condition::Not(Box::new(self))
    }
}

/// How `Collection::find` runs a filter — see `Collection::explain`.
/// The variants with named fields are `#[non_exhaustive]` (SPEC §117):
/// matched with `..`, `QueryPlan::Index { field, .. }`, so a field can be
/// added to one without breaking a program.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum QueryPlan {
    /// Every document of the collection is read and checked.
    Scan,
    /// Only the documents in a range of the index on `field` are read,
    /// then checked against the whole filter.
    #[non_exhaustive]
    Index {
        /// The index, as `Collection::indexes` names it: `(status,
        /// created)` for a compound one.
        field: String,
    },
    /// The index on the sort field `field` is read in sort order, and
    /// documents are checked one by one until `limit` of them match; the
    /// rest are never read (SPEC §34.2). For `_id`, the primary index
    /// (SPEC §96).
    #[non_exhaustive]
    IndexOrder {
        /// The index read, named as for `Index`: `_id` for the primary
        /// index.
        field: String,
    },
    /// Several index ranges are read — one per branch of an OR, on the
    /// indexes on `fields` — each document once, then checked against
    /// the whole filter (SPEC §36.3).
    #[non_exhaustive]
    IndexUnion {
        /// The indexes read, one per branch, named as for `Index`.
        fields: Vec<String>,
        /// Whether the ranges are read in `_id` order side by side, and
        /// merged by id until `limit` documents match, for a sort by
        /// `_id` (SPEC §167): each is fixed whole by `Eq`s, so its keys
        /// are in id order. Otherwise every document in them is read
        /// and the matches sorted in memory.
        in_order: bool,
    },
    /// The filter names its documents by id — `eq("_id", id)`, or an OR
    /// of such — and they are looked up in the primary index, as `get`
    /// does, then checked against the whole filter (SPEC §61).
    ById,
}

/// The ids `conditions`, all holding, name their documents by: the
/// fewest any of them names (`ids_for`). `None` if none names any.
fn ids_for_all(conditions: &[Condition]) -> Option<Vec<DocId>> {
    conditions
        .iter()
        .filter_map(ids_for)
        .min_by_key(|ids| ids.len())
}

/// The ids a document must have one of to meet `condition` (SPEC §61):
/// an `Eq` on `_id` with an id names one, an `All` what its conditions
/// name, an `Any` its branches' ids together if every branch names some.
/// Anything else names none.
fn ids_for(condition: &Condition) -> Option<Vec<DocId>> {
    match condition {
        Condition::Compare {
            field,
            op: Op::Eq,
            value: Document::Id(id),
        } if field == ID_FIELD => Some(vec![*id]),
        Condition::All(conditions) => ids_for_all(conditions),
        Condition::Any(branches) => branches
            .iter()
            .map(ids_for)
            .collect::<Option<Vec<_>>>()
            .map(|ids| ids.concat()),
        _ => None,
    }
}

/// Index ranges whose union holds every document a condition can match
/// (SPEC §36.3), and how good a choice that is: `ByValue` (one `Eq`) beats
/// `Union` (an OR) beats `ByRange`; among equal kinds, bounds on more
/// fields beat fewer — a compound index narrowed by two conditions
/// beats one index narrowed by one (SPEC §43.3).
struct Bounds<'a> {
    ranges: Vec<IndexRange<'a>>,
    /// Ids looked up in the primary index beside the ranges: an OR's
    /// branches that name ids (SPEC §164).
    ids: Vec<DocId>,
    kind: BoundKind,
    fields: usize,
}

impl Bounds<'_> {
    fn beats(&self, other: &Bounds) -> bool {
        (self.kind, std::cmp::Reverse(self.fields)) < (other.kind, std::cmp::Reverse(other.fields))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BoundKind {
    ByValue,
    Union,
    ByRange,
}

/// The best bounds for conditions that must all hold — `None` if no index
/// can bound any of them. The comparisons on one indexed field are
/// intersected, so `a >= 10 AND a <= 20` reads just that stretch (on a
/// path with `[*]` only one of them counts, SPEC §42.3); a
/// nested group is bounded on its own; a compound index by `Eq` on its
/// first fields and a range on the next (`compound_bounds`); the best of
/// all that wins, the first among equals. `Ne` and `Contains` never use
/// an index, nor does a `Not`. A sparse index (SPEC §44) has no entry for
/// a null: it bounds only by comparisons that null fails
/// (`rules_out_null`), and a compound one only if such a comparison is on
/// one of its fields.
///
/// `ids`: whether an OR's branch that names ids may be looked up in the
/// primary index (SPEC §164), as it may unless a hint offers another.
fn bounds_for_all<'a>(
    conditions: &[Condition],
    indexes: &'a [IndexMeta],
    ids: bool,
) -> Option<Bounds<'a>> {
    let mut best: Option<Bounds<'a>> = None;
    let mut consider = |candidate: Bounds<'a>| {
        if best.as_ref().is_none_or(|b| candidate.beats(b)) {
            best = Some(candidate);
        }
    };
    for (i, condition) in conditions.iter().enumerate() {
        match comparison(condition) {
            Some((field, ..)) => {
                let Some(index) =
                    (indexes.iter()).find(|i| i.single().is_some_and(|f| *f == field))
                else {
                    continue;
                };
                // Each field once, at its first comparison.
                let seen = conditions[..i]
                    .iter()
                    .any(|c| comparison(c).is_some_and(|(f, ..)| f == field));
                if seen {
                    continue;
                }
                // Each comparison that bounds the index: whether it's an
                // `Eq`, its range, and itself, for `explain_run` (§94.2).
                let mut on_field: Vec<(bool, KeyRange, &Condition)> = conditions
                    .iter()
                    .filter_map(|c| {
                        let (f, op, value) = comparison(c)?;
                        if f != field || (index.sparse && !rules_out_null(op, &value)) {
                            return None;
                        }
                        Some((matches!(op, Op::Eq), key::range_for(op, &value)?, c))
                    })
                    .collect();
                let by_value = on_field.iter().any(|(eq, ..)| *eq);
                if is_multi(field.path) && !on_field.is_empty() {
                    // Different elements may meet different comparisons —
                    // `tags[*] > 5 AND tags[*] < 3` holds for `[1, 10]` —
                    // so their ranges can't be intersected (SPEC §42.3).
                    // One of them bounds the documents: an `Eq`'s if any.
                    let one = on_field.iter().position(|(eq, ..)| *eq).unwrap_or(0);
                    on_field = vec![on_field.swap_remove(one)];
                }
                let by: Vec<Condition> = on_field.iter().map(|(.., c)| (*c).clone()).collect();
                let range = on_field
                    .into_iter()
                    .map(|(_, range, _)| range)
                    .reduce(KeyRange::intersect);
                if let Some(range) = range {
                    let kind = match by_value {
                        true => BoundKind::ByValue,
                        false => BoundKind::ByRange,
                    };
                    consider(Bounds {
                        ranges: vec![IndexRange { index, range, by }],
                        ids: Vec::new(),
                        kind,
                        fields: 1,
                    });
                }
            }
            None => {
                if let Some(bounds) = bounds_for(condition, indexes, ids) {
                    consider(bounds);
                }
            }
        }
    }
    for index in indexes.iter().filter(|index| index.is_compound()) {
        if index.sparse && !excludes_null(index, conditions) {
            continue;
        }
        if let Some(bounds) = compound_bounds(index, conditions) {
            consider(bounds);
        }
    }
    best
}

/// Bounds for one condition: an `All` like the filter's own list, an
/// `Any` only if every branch can be bounded (the union of theirs), a
/// `Not` never — nor `Exists` or `Size`, which no index can tell
/// (SPEC §45.3). An `ElemMatch` like its condition moved out to the
/// array's elements (`within`, SPEC §46.3).
fn bounds_for<'a>(
    condition: &Condition,
    indexes: &'a [IndexMeta],
    ids: bool,
) -> Option<Bounds<'a>> {
    match condition {
        Condition::Compare { .. } | Condition::Folded { .. } => {
            bounds_for_all(std::slice::from_ref(condition), indexes, ids)
        }
        // As the `starts with` of its fixed text, if it has one (§169.3):
        // then `bounds_for_all` reads it as a comparison, never back here.
        #[cfg(feature = "regex")]
        Condition::Regex { .. } => match comparison(condition) {
            Some(_) => bounds_for_all(std::slice::from_ref(condition), indexes, ids),
            None => None,
        },
        Condition::All(conditions) => bounds_for_all(conditions, indexes, ids),
        Condition::Any(branches) => {
            let (mut ranges, mut found) = (Vec::new(), Vec::new());
            for branch in branches {
                // A branch that names ids is looked up, even where an
                // index bounds it too: a few ids beat any index (§164.1).
                match ids_for(branch).filter(|_| ids) {
                    Some(named) => found.extend(named),
                    None => {
                        let bounds = bounds_for(branch, indexes, ids)?;
                        ranges.extend(bounds.ranges);
                        found.extend(bounds.ids);
                    }
                }
            }
            Some(Bounds {
                ranges,
                ids: found,
                kind: BoundKind::Union,
                fields: 1,
            })
        }
        Condition::ElemMatch { field, condition } => {
            bounds_for(&within(field, condition), indexes, ids)
        }
        // Nothing tells what a closure lets through (SPEC §136.4). A
        // comparison with the clock bounds a read once it took the time
        // (SPEC §203), as a comparison with a date-time.
        Condition::Not(_)
        | Condition::AgainstNow { .. }
        | Condition::Exists { .. }
        | Condition::IsKind { .. }
        | Condition::Size { .. }
        | Condition::Custom(_) => None,
    }
}

/// `condition` about an element of the array at `field`, rewritten as a
/// condition about the whole document: every path gets `field[*]` in
/// front — `sku` becomes `items[*].sku`, `""` becomes `items[*]` (SPEC
/// §46.3). Where an element meets `condition`, the document meets what
/// comes out for every comparison that can bound an index: an `Eq` or a
/// range holds for that element, so for some element (§42.1). What it
/// doesn't imply — a `Ne` (no element equal), anything under a `Not` —
/// never bounds one, so only bounds are taken from it, never matches.
fn within(field: &str, condition: &Condition) -> Condition {
    let path = |inner: &str| match inner.is_empty() || inner.starts_with("[*]") {
        true => format!("{field}[*]{inner}"),
        false => format!("{field}[*].{inner}"),
    };
    let all = |conditions: &[Condition]| conditions.iter().map(|c| within(field, c)).collect();
    match condition {
        Condition::Compare {
            field: inner,
            op,
            value,
        } => Condition::Compare {
            field: path(inner),
            op: op.clone(),
            value: value.clone(),
        },
        Condition::Folded {
            field: inner,
            fold,
            op,
            value,
        } => Condition::Folded {
            field: path(inner),
            fold: *fold,
            op: op.clone(),
            value: value.clone(),
        },
        Condition::AgainstNow {
            field: inner,
            op,
            offset,
        } => Condition::AgainstNow {
            field: path(inner),
            op: op.clone(),
            offset: *offset,
        },
        Condition::Exists { field: inner } => Condition::Exists { field: path(inner) },
        Condition::IsKind { field: inner, kind } => Condition::IsKind {
            field: path(inner),
            kind: *kind,
        },
        Condition::Size {
            field: inner,
            op,
            size,
        } => Condition::Size {
            field: path(inner),
            op: op.clone(),
            size: *size,
        },
        Condition::ElemMatch {
            field: inner,
            condition,
        } => Condition::ElemMatch {
            field: path(inner),
            condition: condition.clone(),
        },
        #[cfg(feature = "regex")]
        Condition::Regex {
            field: inner,
            regex,
        } => Condition::Regex {
            field: path(inner),
            regex: regex.clone(),
        },
        Condition::All(conditions) => Condition::All(all(conditions)),
        Condition::Any(branches) => Condition::Any(all(branches)),
        Condition::Not(condition) => Condition::Not(Box::new(within(field, condition))),
        // Its paths stay the element's: it bounds nothing anyway.
        Condition::Custom(custom) => Condition::Custom(custom.clone()),
    }
}

/// Whether `field op value` fails for a null or missing field — so a
/// document it holds for has an entry in a sparse index (SPEC §44). On a
/// path with `[*]`, for an element: the one that meets it isn't null.
fn rules_out_null(op: &Op, value: &Document) -> bool {
    !value_matches(op, &Document::Null, value)
}

/// `condition` as a comparison an index can read, its field, its `Op`
/// and its value: a `Compare` as it is, one in a fold with the value in
/// that fold, as the index's keys have it (SPEC §215.3), and a regex with
/// a fixed prefix as the `starts with` it implies (SPEC §169.3), which
/// every string it matches meets. The range read holds what the regex can match; the
/// regex itself is still checked on every document found. `None` for
/// anything else.
fn comparison(condition: &Condition) -> Option<(FieldRef<'_>, &Op, Cow<'_, Document>)> {
    match condition {
        Condition::Compare { field, op, value } => Some((
            FieldRef {
                path: field,
                fold: None,
            },
            op,
            Cow::Borrowed(value),
        )),
        Condition::Folded {
            field,
            fold,
            op,
            value,
        } => {
            let field = FieldRef {
                path: field,
                fold: Some(*fold),
            };
            Some((field, op, fold.value(value)))
        }
        #[cfg(feature = "regex")]
        Condition::Regex { field, regex } => {
            let prefix = Document::String(regex.prefix()?.to_string());
            Some((
                FieldRef {
                    path: field,
                    fold: None,
                },
                &Op::StartsWith,
                Cow::Owned(prefix),
            ))
        }
        _ => None,
    }
}

/// The field and the value of an `Eq`, as `comparison` gives them.
fn equality(condition: &Condition) -> Option<(FieldRef<'_>, Cow<'_, Document>)> {
    match comparison(condition)? {
        (field, Op::Eq, value) => Some((field, value)),
        _ => None,
    }
}

/// Whether `conditions`, all holding, keep out every document a sparse
/// `index` has no entry for: one of them compares one of its fields in a
/// way null fails. On one field without `[*]`, that makes its value not
/// null; on several, not null in all of them. In a fold or not: a fold
/// leaves null null, and nothing else becomes it. An AND inside them holds
/// whole, so its conditions count as theirs; an OR rules it out where
/// every branch does, so an OR of one branch as that branch. So a filter
/// and its text, read back flat, are offered the same indexes.
fn excludes_null(index: &IndexMeta, conditions: &[Condition]) -> bool {
    conditions.iter().any(|c| match (c, comparison(c)) {
        (Condition::All(inner), _) => excludes_null(index, inner),
        // An empty OR holds for nothing, so it keeps out every document.
        (Condition::Any(branches), _) => {
            (branches.iter()).all(|b| excludes_null(index, std::slice::from_ref(b)))
        }
        (_, Some((field, op, value))) => {
            index.fields.iter().any(|f| f.path == field.path) && rules_out_null(op, &value)
        }
        _ => false,
    })
}

/// How a compound index bounds conditions that must all hold (SPEC
/// §43.3). Its keys sort by the first field, then the second, ...: an
/// `Eq` on each of its first fields narrows to the keys that begin with
/// those values, and range comparisons on the field after them narrow
/// further. Nothing on its first field, no bounds.
fn compound_bounds<'a>(index: &'a IndexMeta, conditions: &[Condition]) -> Option<Bounds<'a>> {
    let (prefix, equal, mut by) = equal_prefix(index, conditions, index.fields.len());
    if let Some(bounds) = in_bounds(index, conditions, equal, &prefix, &by) {
        return Some(bounds);
    }
    let range = index
        .fields
        .get(equal)
        .and_then(|next| field_range(index, conditions, next));
    let fields = equal + range.is_some() as usize;
    let range = match range {
        Some((range, on_next)) => {
            by.extend(on_next);
            range.under(&prefix)
        }
        None if equal > 0 => KeyRange::prefixed(&prefix),
        None => return None,
    };
    let kind = match equal > 0 {
        true => BoundKind::ByValue,
        false => BoundKind::ByRange,
    };
    Some(Bounds {
        ranges: vec![IndexRange { index, range, by }],
        ids: Vec::new(),
        kind,
        fields,
    })
}

/// An `in` on `index`'s field `at`, the one after the `Eq`s that fix
/// the fields before it (`prefix`, by `by`), as one range per value
/// (SPEC §160): `status in ("open", "late") and due < 50` on `(status,
/// due)` as the keys of "open" before 50 and those of "late", as `=`
/// would read each, where the OR alone bounds only `status`. The `Eq`s
/// on the fields after it, and a range on the one after those, narrow
/// every value's range alike. Bounds by value, as `=`'s are: each range
/// holds one value of the field. `None` where it would bound one field
/// alone, an `in` on the first field and nothing after it, which the
/// OR's own bounds read as well (`bounds_for`), or where a value has no
/// key.
fn in_bounds<'a>(
    index: &'a IndexMeta,
    conditions: &[Condition],
    at: usize,
    prefix: &[u8],
    by: &[Condition],
) -> Option<Bounds<'a>> {
    let field = index.fields.get(at)?;
    let values = conditions
        .iter()
        .find_map(|c| in_values(c, field, index.fields.len()))?;
    let (after, more, after_by) = equal_prefix_from(index, conditions, at + 1, index.fields.len());
    let next =
        (index.fields.get(at + 1 + more)).and_then(|next| field_range(index, conditions, next));
    let fields = at + 1 + more + next.is_some() as usize;
    if fields < 2 {
        return None;
    }
    let ranges = values
        .into_iter()
        .map(|(encoded, eq)| {
            let key = [prefix, &encoded, &after].concat();
            let mut by = by.to_vec();
            by.push(eq.clone());
            by.extend(after_by.iter().cloned());
            let range = match &next {
                Some((range, on_next)) => {
                    by.extend(on_next.iter().cloned());
                    range.clone().under(&key)
                }
                None => KeyRange::prefixed(&key),
            };
            IndexRange { index, range, by }
        })
        .collect();
    Some(Bounds {
        ranges,
        ids: Vec::new(),
        kind: BoundKind::ByValue,
        fields,
    })
}

/// The values of an `in` on `field`, an OR of one or more `Eq`s of it
/// (SPEC §115), each encoded as a key of `fields` values holds it, with
/// its `Eq`. `None` for anything else, or if a value has no key.
fn in_values<'c>(
    condition: &'c Condition,
    field: &Field,
    fields: usize,
) -> Option<Vec<(Vec<u8>, &'c Condition)>> {
    let Condition::Any(branches) = condition else {
        return None;
    };
    if branches.is_empty() {
        return None;
    }
    (branches.iter())
        .map(|branch| {
            let (_, value) = equality(branch).filter(|(f, _)| *field == *f)?;
            Some((key::range_for_in(&Op::Eq, &value, fields)?.start, branch))
        })
        .collect()
}

/// How many of `index`'s first fields, up to `max`, an `Eq` among
/// `conditions` fixes — and those values encoded one after another, as
/// its keys begin, and the `Eq`s that fix them.
fn equal_prefix(
    index: &IndexMeta,
    conditions: &[Condition],
    max: usize,
) -> (Vec<u8>, usize, Vec<Condition>) {
    equal_prefix_from(index, conditions, 0, max)
}

/// `equal_prefix` from the field `from` on: how many fields after it, up
/// to the field `max`, an `Eq` fixes.
fn equal_prefix_from(
    index: &IndexMeta,
    conditions: &[Condition],
    from: usize,
    max: usize,
) -> (Vec<u8>, usize, Vec<Condition>) {
    let mut prefix = Vec::new();
    let mut by = Vec::new();
    let mut fixed = 0;
    for field in index.fields.iter().take(max).skip(from) {
        let equal = conditions.iter().find_map(|c| {
            let (_, value) = equality(c).filter(|(f, _)| *field == *f)?;
            Some((key::range_for_in(&Op::Eq, &value, index.fields.len())?, c))
        });
        match equal {
            Some((range, condition)) => {
                prefix.extend(range.start);
                by.push(condition.clone());
                fixed += 1;
            }
            None => break,
        }
    }
    (prefix, fixed, by)
}

/// The comparisons on `field` as one range of `index`'s values for it —
/// relative to where that value starts in a key — and the comparisons.
fn field_range(
    index: &IndexMeta,
    conditions: &[Condition],
    field: &Field,
) -> Option<(KeyRange, Vec<Condition>)> {
    let (ranges, by): (Vec<KeyRange>, Vec<Condition>) = conditions
        .iter()
        .filter_map(|c| {
            let (f, op, value) = comparison(c)?;
            let range = key::range_for_in(op, &value, index.fields.len());
            (*field == f).then(|| Some((range?, c.clone())))?
        })
        .unzip();
    Some((ranges.into_iter().reduce(KeyRange::intersect)?, by))
}

impl Filter {
    /// The ids of the only documents that can match, in id order, each
    /// once — `None` unless the conditions name documents by id
    /// (`ids_for`). Then `find` looks them up in the primary index and
    /// needs no other index (SPEC §61); each is still checked against
    /// the whole filter, so an id that doesn't exist, or whose document
    /// fails another condition, is no match.
    pub(crate) fn ids(&self) -> Option<Vec<DocId>> {
        if !self.primary_offered() {
            return None; // hinted elsewhere (SPEC §132.2)
        }
        let mut ids = ids_for_all(&self.conditions)?;
        ids.sort_unstable();
        ids.dedup();
        Some(ids)
    }

    /// The index ranges `find` reads, among `indexes` — `None` for a full
    /// scan. Rule-based, not cost-based (SPEC §28.4, §36.3): an `Eq` on an
    /// indexed field, else an OR whose every branch an index can bound,
    /// else a range on an indexed field. The ranges may hold documents
    /// the filter rejects, never the other way around; the same document
    /// may be in several.
    ///
    /// `None` too where the reads would look up ids beside the ranges
    /// (SPEC §164): `index_reads` has those.
    pub(crate) fn index_ranges<'a>(&self, indexes: &'a [IndexMeta]) -> Option<Vec<IndexRange<'a>>> {
        let reads = self.index_reads(indexes)?;
        reads.ids.is_empty().then_some(reads.ranges)
    }

    /// `index_ranges`, and the ids an OR's branches name, looked up in
    /// the primary index beside them (SPEC §164): the ids sorted, each
    /// once, empty unless some branch of an OR the reads come from names
    /// ids and the others are bounded by indexes.
    pub(crate) fn index_reads<'a>(&self, indexes: &'a [IndexMeta]) -> Option<IndexReads<'a>> {
        let indexes = self.offered(indexes);
        if indexes.is_empty() {
            // Not even an OR of no branches, which no index bounds as
            // well as any: with none to read, a scan (SPEC §132.2).
            return None;
        }
        let bounds = bounds_for_all(&self.conditions, indexes, self.primary_offered())?;
        let mut ids = bounds.ids;
        ids.sort_unstable();
        ids.dedup();
        Some(IndexReads {
            ids,
            ranges: bounds.ranges,
        })
    }

    /// The index `find` reads in sort order (SPEC §34.2) — for a filter
    /// with a `sort` and a `limit`, that doesn't name its documents by id
    /// (`ids`) — and how: see `OrderedRead`. An index
    /// on the first sort field, unless the conditions
    /// find documents by value some other way: an `Eq` on another indexed
    /// field, or an OR of indexed branches (a few documents found by value
    /// beat walking in order). Or a compound index with the sort field
    /// after fields every one of which an `Eq` fixes: `status ==
    /// "Queued"`, sorted by `created`, on `(status, created)` — found by
    /// value and in order at once (SPEC §43.3). The more fields fixed, the
    /// better; the first among equals. The sort field's own range
    /// comparisons narrow the range. A sparse index only where the
    /// conditions keep out the documents it lacks (SPEC §44).
    ///
    /// With several sort keys (SPEC §47), the index gives the order of
    /// as many as its next fields are, in the same direction as the
    /// first; among indexes fixing as many fields, the one that serves
    /// more keys wins. The rest are sorted in memory, among documents
    /// equal in the served ones.
    ///
    /// A sort by `_id` walks the primary index (SPEC §96): see
    /// `id_order`.
    pub(crate) fn index_order<'a>(&self, indexes: &'a [IndexMeta]) -> Option<OrderedRead<'a>> {
        // No index holds a key of the application's (SPEC §154).
        if self.by_key.is_some() {
            return None;
        }
        let indexes = self.offered(indexes);
        let sort = self.sort.first()?;
        self.limit?;
        if self.ids().is_some() {
            return None; // a few documents by id beat any walk (SPEC §61)
        }
        if sort.field == ID_FIELD && sort.fold.is_none() {
            return self.id_order(indexes);
        }
        let mut best: Option<Walk> = None;
        for index in indexes {
            // A multikey index holds a document once per element, in
            // element order: no order of documents (SPEC §42.3).
            if index.single().is_some_and(|f| is_multi(&f.path)) {
                continue;
            }
            if index.sparse && !excludes_null(index, &self.conditions) {
                continue;
            }
            let Some(at) = index.fields.iter().position(|f| *f == sort.by()) else {
                continue;
            };
            let (prefix, equal, fixing) = equal_prefix(index, &self.conditions, at);
            if equal != at {
                continue;
            }
            let served = self
                .sort
                .iter()
                .zip(&index.fields[at..])
                .take_while(|(key, field)| **field == key.by() && key.order == sort.order)
                .count();
            let better =
                |(.., fixed, most): &(_, _, _, usize, usize)| (at, served) > (*fixed, *most);
            if best.as_ref().is_none_or(better) {
                best = Some((index, prefix, fixing, at, served));
            }
        }
        let (index, prefix, mut by, fixed, served) = best?;
        if fixed == 0 && self.found_by_value(sort.by(), indexes) {
            return None;
        }
        let range =
            field_range(index, &self.conditions, &index.fields[fixed]).map(|(range, on_sort)| {
                by.extend(on_sort);
                range
            });
        let range = match fixed {
            0 => range,
            _ => Some(range.map_or_else(|| KeyRange::prefixed(&prefix), |r| r.under(&prefix))),
        };
        Some(OrderedRead {
            index: Some(index),
            range,
            by,
            fixed,
            served,
            by_id: false,
        })
    }

    /// `index_order` for a sort whose first key is `_id` (SPEC §96): the
    /// primary index, which holds every document in `_id` order — its
    /// key is the id, and every document an object carrying it as `_id`
    /// (§95). Ids are unique, so it serves every sort key: no two
    /// documents tie in the first. The `_id` comparisons with an id
    /// narrow the walk, exactly; any other condition is only checked.
    ///
    /// Where the conditions find documents by value, the range they find
    /// them by is walked instead, if `Eq`s fix every field of its index
    /// (SPEC §103): its keys then differ only in the id they end with, so
    /// they're in id order too. The `_id` comparisons narrow it the same
    /// way, under the fixed values. Several ranges, an OR's, are merged
    /// instead (`merged_by_id`, SPEC §167). Otherwise no walk, as for any
    /// sort.
    fn id_order<'a>(&self, indexes: &'a [IndexMeta]) -> Option<OrderedRead<'a>> {
        let (on_id, mut by) = self.on_id();
        let by_id = FieldRef {
            path: ID_FIELD,
            fold: None,
        };
        if !self.found_by_value(by_id, indexes) {
            if !self.primary_offered() {
                return None; // hinted to an index it can't walk (SPEC §132.2)
            }
            return Some(OrderedRead {
                index: None,
                range: on_id,
                by,
                fixed: 0,
                served: self.sort.len(),
                by_id: true,
            });
        }
        let index = self.fixed_whole(indexes)?;
        let (prefix, _, mut fixing) = equal_prefix(index, &self.conditions, index.fields.len());
        fixing.append(&mut by);
        let range = on_id.map_or_else(|| KeyRange::prefixed(&prefix), |r| r.under(&prefix));
        Some(OrderedRead {
            index: Some(index),
            range: Some(range),
            by: fixing,
            fixed: index.fields.len(),
            served: self.sort.len(),
            by_id: true,
        })
    }

    /// The `_id` comparisons with an id, as one range of the primary
    /// index (`key::primary_range`, exact for whole ids, SPEC §96.2),
    /// and the comparisons: what narrows a walk by id.
    fn on_id(&self) -> (Option<KeyRange>, Vec<Condition>) {
        let (ranges, by): (Vec<KeyRange>, Vec<Condition>) = self
            .conditions
            .iter()
            .filter_map(|c| match c {
                Condition::Compare {
                    field,
                    op,
                    value: Document::Id(id),
                } if field == ID_FIELD => Some((key::primary_range(op, *id)?, c.clone())),
                _ => None,
            })
            .unzip();
        (ranges.into_iter().reduce(KeyRange::intersect), by)
    }

    /// The ranges a sort by `_id` merges (SPEC §167): where the range
    /// read takes several, an OR's or an `in`'s, and `Eq`s fix every
    /// field of each one's index. Each then holds its keys in id order
    /// (§103.1), so they're walked side by side and merged by id, and
    /// the walk stops at the limit. The `_id` comparisons with an id
    /// narrow each under its fixed values (§103.3), and join its `by`.
    ///
    /// `None` where `index_order` walks, where the reads look up ids
    /// beside the ranges (§164), or where any range is fixed only in
    /// part: its keys are then in the order of the fields after, not of
    /// the ids.
    pub(crate) fn merged_by_id<'a>(&self, indexes: &'a [IndexMeta]) -> Option<Vec<IndexRange<'a>>> {
        if self.by_key.is_some() || self.limit.is_none() || self.ids().is_some() {
            return None;
        }
        let first = self.sort.first()?;
        if first.field != ID_FIELD || first.fold.is_some() {
            return None;
        }
        let ranges = self.index_ranges(indexes)?;
        if ranges.len() < 2 {
            return None; // one range: `index_order` walks it, or nothing
        }
        let (on_id, by_id) = self.on_id();
        ranges
            .into_iter()
            .map(|read| {
                let fields = read.index.fields.len();
                // A range's `by` is what it comes from: where its `Eq`s
                // fix every field, every key in it starts with `prefix`.
                let (prefix, equal, _) = equal_prefix(read.index, &read.by, fields);
                if equal != fields {
                    return None;
                }
                let range = match &on_id {
                    Some(on_id) => read.range.intersect(on_id.clone().under(&prefix)),
                    None => read.range,
                };
                let mut by = read.by;
                by.extend(by_id.iter().cloned());
                Some(IndexRange {
                    index: read.index,
                    range,
                    by,
                })
            })
            .collect()
    }

    /// The index the range read takes (`index_ranges`), if that is one
    /// range and an `Eq` fixes each of the index's fields (SPEC §103.2):
    /// walked, it reads what the range read would, in id order. Never
    /// another index, which might hold many more documents.
    fn fixed_whole<'a>(&self, indexes: &'a [IndexMeta]) -> Option<&'a IndexMeta> {
        let ranges = self.index_ranges(indexes)?;
        let [read] = &ranges[..] else {
            return None; // an OR: several ranges, merged (`merged_by_id`)
        };
        // A sparse one only where the conditions keep its nulls out
        // (§44): `index_ranges` checked.
        let index = read.index;
        let (_, equal, _) = equal_prefix(index, &self.conditions, index.fields.len());
        (equal == index.fields.len()).then_some(index)
    }

    /// Whether the conditions on fields other than `sort_field` find
    /// documents by value — an `Eq` on an indexed field, or an OR of
    /// indexed branches: a few documents found so beat a walk in sort
    /// order (§34.2).
    fn found_by_value(&self, sort_field: FieldRef, indexes: &[IndexMeta]) -> bool {
        let others: Vec<Condition> = self
            .conditions
            .iter()
            .filter(|c| match c {
                Condition::Compare { .. } | Condition::Folded { .. } => {
                    comparison(c).is_none_or(|(field, ..)| field != sort_field)
                }
                _ => true,
            })
            .cloned()
            .collect();
        bounds_for_all(&others, indexes, self.primary_offered())
            .is_some_and(|b| b.kind != BoundKind::ByRange)
    }
}

/// An index `index_order` could walk: it, the prefix its fixed fields
/// encode to, the `Eq`s that fix them, how many, and how many sort keys
/// it serves.
type Walk<'a> = (&'a IndexMeta, Vec<u8>, Vec<Condition>, usize, usize);

/// What `find` reads where index ranges bound the filter
/// (`Filter::index_reads`): the ranges, and ids looked up beside them
/// (SPEC §164).
#[derive(Debug)]
pub(crate) struct IndexReads<'a> {
    pub ids: Vec<DocId>,
    pub ranges: Vec<IndexRange<'a>>,
}

/// A range of an index `find` reads (`Filter::index_ranges`).
#[derive(Debug)]
pub(crate) struct IndexRange<'a> {
    pub index: &'a IndexMeta,
    pub range: KeyRange,
    /// The conditions the range comes from, as the index sees them
    /// (SPEC §94.2): what `explain_run` reports as its bounds.
    pub by: Vec<Condition>,
}

/// How `find` reads an index in sort order (`Filter::index_order`).
#[derive(Debug)]
pub(crate) struct OrderedRead<'a> {
    /// `None` for the primary index, in `_id` order (SPEC §96).
    pub index: Option<&'a IndexMeta>,
    /// The part of it to read — `None` for all of it.
    pub range: Option<KeyRange>,
    /// The conditions `range` comes from (§94.2): the `Eq`s that fix
    /// its first fields, the comparisons on the sort field.
    pub by: Vec<Condition>,
    /// How many of its first fields an `Eq` fixes: the first sort
    /// field is the one after them.
    pub fixed: usize,
    /// How many sort keys, from the first, its fields give the order of
    /// (SPEC §47) — at least one.
    pub served: usize,
    /// Whether it's walked in id order, each key one document's (SPEC
    /// §96, §103): the primary index, or a range of one whose `Eq`s
    /// fix every field.
    pub by_id: bool,
}

impl OrderedRead<'_> {
    /// The index's name, as `explain` gives it: `_id` for the primary
    /// index.
    pub fn name(&self) -> String {
        self.index
            .map_or_else(|| ID_FIELD.to_string(), IndexMeta::name)
    }
}

/// A read whose index entries decide a filter (SPEC §100): each entry,
/// where its values are exact, gives a document of the fields the
/// filter names and `_id`, which matches and sorts as the whole one
/// does.
pub(crate) struct Covering<'a> {
    /// The index's fields — none for the primary index.
    fields: &'a [Field],
    /// Which of them the filter names (`Filter::covered_by`).
    named: Vec<bool>,
    /// Whether it names `_id`: without, the entry's document goes
    /// without, and a filter that names nothing decides with no work.
    id: bool,
    /// The named fields' paths, parsed (SPEC §102.4); `None` for the
    /// others.
    paths: Vec<Option<Path<'a>>>,
}

impl<'a> Covering<'a> {
    /// For a read of `index` (`None`: the primary index), if its entries
    /// decide `filter` — and with `sort`, its order. Never a multikey
    /// index: an entry is one element, not the array (§42). Nor where
    /// one named field is inside another, `a` and `a.b`: one document
    /// can't hold both values as the key has them (§31).
    pub fn new(filter: &Filter, index: Option<&'a IndexMeta>, sort: bool) -> Option<Self> {
        let fields: &[Field] = index.map_or(&[], |index| &index.fields);
        if fields.iter().any(|field| is_multi(&field.path)) {
            return None;
        }
        let named = filter.covered_by(fields, sort)?;
        let paths: Vec<&str> = (fields.iter().zip(&named))
            .filter_map(|(field, named)| named.then_some(field.path.as_str()))
            .collect();
        let inside = |outer: &str, inner: &str| {
            inner.len() > outer.len()
                && inner.starts_with(outer)
                && inner.as_bytes()[outer.len()] == b'.'
        };
        if paths.iter().any(|a| paths.iter().any(|b| inside(a, b))) {
            return None;
        }
        let mut id = filter.conditions.iter().any(names_id);
        if sort {
            id |= filter.sort.iter().any(|key| key.field == ID_FIELD);
        }
        Some(Covering::naming(fields, named, id))
    }

    fn naming(fields: &'a [Field], named: Vec<bool>, id: bool) -> Self {
        let paths = (fields.iter().zip(&named))
            .map(|(field, named)| named.then(|| Path::new(&field.path)))
            .collect();
        Covering {
            fields,
            named,
            id,
            paths,
        }
    }

    /// The same read, its entries' documents holding only what `filter`'s
    /// sort names (SPEC §102.4): for matches the entries decided already,
    /// kept for a sort in memory, which reads nothing else.
    pub fn for_sort(self, filter: &Filter) -> Self {
        let sorts_by = |field: &str| filter.sort.iter().any(|key| key.field == field);
        // Those named already, one for a path (`covered_by`).
        let named = (self.fields.iter().zip(&self.named))
            .map(|(field, named)| *named && sorts_by(&field.path))
            .collect();
        Covering::naming(self.fields, named, sorts_by(ID_FIELD))
    }

    /// The document `key` tells of: the named fields' values at their
    /// paths, those of a field in a fold in that fold, which folding again
    /// leaves as they are, and `_id` if named. `None` if a named value isn't exact
    /// (`key::decode_part`) — the document must be read — or the key is
    /// damaged.
    pub fn entry(&self, key: &[u8]) -> Option<Document> {
        let mut doc = Document::Object(Map::new());
        self.fill(key, &mut doc)?;
        Some(doc)
    }

    /// Whether the document `key` tells of matches the filter `matcher`
    /// was compiled from — `None` where the entry can't tell (`entry`).
    /// `scratch` is filled in place, so deciding entry after entry
    /// allocates next to nothing.
    pub fn decide(&self, key: &[u8], matcher: &Matcher, scratch: &mut Document) -> Option<bool> {
        self.fill(key, scratch)?;
        // `covered_by` keeps a closure out of a covering (SPEC §136.4).
        // Were one to panic here anyway, the entry would be undecided:
        // read and checked again, where its panic fails the call.
        matcher.matches(scratch).ok()
    }

    /// `entry` into `doc`, an object, its slots reused.
    fn fill(&self, key: &[u8], doc: &mut Document) -> Option<()> {
        let Document::Object(map) = doc else {
            *doc = Document::Object(Map::new());
            return self.fill(key, doc);
        };
        if self.id {
            *crate::path::get_or_insert(map, ID_FIELD) = Document::Id(key::doc_id(key));
        }
        if !self.named.contains(&true) {
            return Some(());
        }
        let mut parts = key::each_part(key::value_part(key));
        for path in &self.paths {
            let part = parts.next()?;
            if let Some(path) = path {
                key::decode_part_into(part, self.fields.len(), path.slot(map))?;
            }
        }
        // A damaged key with more values than the index has fields.
        parts.next().is_none().then_some(())
    }
}

impl<'a> Covering<'a> {
    /// The bytes of `key` that decide (SPEC §101.2): its values up to the
    /// end of the last one the filter names. Two keys that agree on them
    /// tell of documents the filter can't tell apart. `None` where the
    /// filter names `_id`, which every key holds a different one of, and
    /// for a damaged key with fewer values than that.
    fn deciding_len(&self, key: &[u8]) -> Option<usize> {
        if self.id {
            return None;
        }
        let Some(last) = self.named.iter().rposition(|named| *named) else {
            return Some(0); // nothing named: every key decides alike
        };
        let mut parts = key::each_part(key::value_part(key));
        (0..=last).try_fold(0, |len, _| Some(len + parts.next()?.len()))
    }

    /// Entry after entry with `filter` (SPEC §101.2), on the bytes of
    /// its entries where they tell (§104).
    pub fn decider(self, filter: &'a Filter) -> Decider<'a> {
        let on_bytes = EntryMatcher::new(filter, self.fields, &self.named);
        Decider {
            covering: self,
            matcher: filter.matcher(),
            on_bytes,
            scratch: Document::Null,
            last: Vec::new(),
            decided: None,
        }
    }
}

/// A `Covering` deciding the entries of a walk, one after another (SPEC
/// §101.2): an entry whose deciding bytes agree with the last decided
/// one's takes its decision, without a value decoded or a condition
/// checked. For `tenant == x` that's one decision for the whole range.
pub(crate) struct Decider<'a> {
    covering: Covering<'a>,
    matcher: Matcher<'a>,
    /// The filter on the entries' bytes (SPEC §104), tried before
    /// `matcher` on the entry's values.
    on_bytes: EntryMatcher<'a>,
    scratch: Document,
    /// The deciding bytes of the last entry decided, and how — `None`
    /// where it couldn't be, or its bytes don't count (`deciding_len`).
    last: Vec<u8>,
    decided: Option<bool>,
}

/// The last decision a `Decider` takes again (§101.2), kept apart: a
/// merge of several ranges decides each range's entries with one decider
/// and keeps one of these per range, swapped in while its entry is
/// decided (SPEC §167), since the ranges' entries interleave.
#[derive(Default)]
pub(crate) struct LastDecision {
    key: Vec<u8>,
    decided: Option<bool>,
}

impl Decider<'_> {
    /// Swaps the last decision this decider takes again with `other`.
    pub fn swap_last(&mut self, other: &mut LastDecision) {
        std::mem::swap(&mut self.last, &mut other.key);
        std::mem::swap(&mut self.decided, &mut other.decided);
    }

    /// `Covering::decide` on `key`, or the last decision where `key`
    /// agrees with it.
    pub fn decide(&mut self, key: &[u8]) -> Option<bool> {
        let len = self.covering.deciding_len(key);
        if let (Some(len), Some(decided)) = (len, self.decided)
            && key[..len] == self.last[..]
        {
            return Some(decided);
        }
        #[cfg(test)]
        DECISIONS.with(|n| n.set(n.get() + 1));
        let decided = self.on_bytes.matches(key).or_else(|| {
            #[cfg(test)]
            FILLS.with(|n| n.set(n.get() + 1));
            self.covering.decide(key, &self.matcher, &mut self.scratch)
        });
        self.decided = len.and(decided);
        if let (Some(len), Some(_)) = (len, self.decided) {
            self.last.clear();
            self.last.extend_from_slice(&key[..len]);
        }
        decided
    }

    /// One decision for every key from `lowest` to `highest`, a leaf's
    /// ends (SPEC §101.3) — `None` unless they agree on their deciding
    /// bytes. Keys are in order and every value's encoding ends where it
    /// ends, whatever follows (§28.1): every key between two that share
    /// those bytes shares them too, and so the decision.
    ///
    /// Or, for a filter that accepts one interval of keys, true where
    /// both ends match on their bytes (SPEC §104.4): every key between
    /// them does.
    pub fn decide_all(&mut self, lowest: &[u8], highest: &[u8]) -> Option<bool> {
        let len = self.covering.deciding_len(lowest);
        if let Some(len) = len
            && highest.get(..len) == Some(&lowest[..len])
        {
            return self.decide(lowest);
        }
        if !self.on_bytes.interval {
            return None;
        }
        let on_bytes = |key: &[u8]| {
            #[cfg(test)]
            DECISIONS.with(|n| n.set(n.get() + 1));
            self.on_bytes.matches(key)
        };
        (on_bytes(lowest) == Some(true) && on_bytes(highest) == Some(true)).then_some(true)
    }
}

/// A filter compiled against an index's fields, deciding an entry on its
/// key's bytes (SPEC §104.2): each comparison with its value encoded as
/// the key encodes it (`key::compare_part`). `None` where the bytes
/// can't tell — `contains` on a string, an inexact part equal to the
/// value — and the entry's values decide instead.
pub(crate) struct EntryMatcher<'f> {
    /// The filter's conditions, all holding; `None` if one isn't
    /// a comparison, an AND, an OR or a NOT.
    all: Option<Vec<OnBytes<'f>>>,
    fields: usize,
    /// Whether the filter accepts one interval of keys (SPEC §104.4):
    /// comparisons, nested in ANDs only, other than `ne` and
    /// `contains`, on the index's fields, each after fields an `eq`
    /// among them fixes.
    pub interval: bool,
}

/// One condition of an `EntryMatcher`.
enum OnBytes<'f> {
    /// `op` with `value`, encoded (`None` where no key holds it), on
    /// the key's part `at` — `None` for the id at its end.
    Compare {
        at: Option<usize>,
        op: &'f Op,
        value: Cow<'f, Document>,
        encoded: Option<Vec<u8>>,
    },
    All(Vec<OnBytes<'f>>),
    Any(Vec<OnBytes<'f>>),
    /// An OR of `IN_SET_FROM` or more `Eq`s on the key's part `at`, as a
    /// set of their values' encodings (SPEC §213.4).
    KeyIn {
        at: usize,
        keys: std::collections::HashSet<Vec<u8>>,
    },
    /// The same on the id at the key's end: the ids among the values.
    IdIn(std::collections::HashSet<DocId>),
    Not(Box<OnBytes<'f>>),
}

/// The fields of an index the bytes of an entry are read by: those
/// `Covering` names. A decision is taken again where the bytes of the
/// named ones agree (`deciding_len`), so no other may have a part in it.
#[derive(Clone, Copy)]
struct Named<'i> {
    fields: &'i [Field],
    named: &'i [bool],
}

impl Named<'_> {
    /// Where the value of `field` is, its fold applied. `None` for one in
    /// a fold that a plain field tells (§214.7): its text has to be
    /// folded, so its bytes don't.
    fn at(&self, field: FieldRef) -> Option<usize> {
        (self.fields.iter().zip(self.named)).position(|(f, named)| *named && *f == field)
    }
}

impl<'f> EntryMatcher<'f> {
    pub fn new(filter: &'f Filter, fields: &[Field], named: &[bool]) -> Self {
        let n = fields.len();
        let fields = Named { fields, named };
        fn of<'f>(c: &'f Condition, fields: Named) -> Option<OnBytes<'f>> {
            let all =
                |cs: &'f [Condition]| cs.iter().map(|c| of(c, fields)).collect::<Option<Vec<_>>>();
            Some(match c {
                Condition::Compare { .. } | Condition::Folded { .. } => {
                    let (field, op, value) = comparison(c)?;
                    let at = match field.path == ID_FIELD {
                        true => None,
                        false => Some(fields.at(field)?),
                    };
                    let encoded = match at {
                        Some(_) => key::encode_for(&value, fields.fields.len()),
                        None => None,
                    };
                    OnBytes::Compare {
                        at,
                        op,
                        value,
                        encoded,
                    }
                }
                Condition::All(cs) => OnBytes::All(all(cs)?),
                Condition::Any(cs) => match in_on_bytes(cs, fields) {
                    Some(set) => set,
                    None => OnBytes::Any(all(cs)?),
                },
                Condition::Not(c) => OnBytes::Not(Box::new(of(c, fields)?)),
                // The regex needs the whole string (SPEC §169.3).
                #[cfg(feature = "regex")]
                Condition::Regex { .. } => return None,
                Condition::AgainstNow { .. }
                | Condition::Exists { .. }
                | Condition::IsKind { .. }
                | Condition::Size { .. }
                | Condition::ElemMatch { .. }
                | Condition::Custom(_) => {
                    return None;
                }
            })
        }
        let all: Option<Vec<OnBytes>> = filter.conditions.iter().map(|c| of(c, fields)).collect();
        let interval = all.as_deref().is_some_and(is_interval);
        EntryMatcher {
            all,
            fields: n,
            interval,
        }
    }

    /// Whether the entry `key` stands for matches, as far as its bytes
    /// tell (SPEC §104.2).
    pub fn matches(&self, key: &[u8]) -> Option<bool> {
        let all = self.all.as_ref()?;
        let mut parts: [&[u8]; key::MAX_COMPOUND_FIELDS] = [&[]; key::MAX_COMPOUND_FIELDS];
        let mut each = key::each_part(key::value_part(key));
        for part in parts.iter_mut().take(self.fields) {
            *part = each.next()?;
        }
        if each.next().is_some() {
            return None; // damaged: more values than fields
        }
        let entry = Entry {
            parts: &parts[..self.fields],
            key,
            fields: self.fields,
        };
        all_of(all, &entry)
    }
}

/// An entry's key, taken apart.
struct Entry<'k> {
    parts: &'k [&'k [u8]],
    key: &'k [u8],
    fields: usize,
}

impl OnBytes<'_> {
    fn matches(&self, entry: &Entry) -> Option<bool> {
        match self {
            OnBytes::Compare {
                at,
                op,
                value,
                encoded,
            } => {
                let Some(at) = at else {
                    let ord = match &**value {
                        Document::Id(id) => Some(key::doc_id(entry.key).cmp(id)),
                        _ => None,
                    };
                    return Some(!matches!(op, Op::Contains | Op::StartsWith) && holds(op, ord));
                };
                let part = entry.parts[*at];
                // An array or object value in a compound key is
                // its tag alone (SPEC §43): equal to one asked for or
                // not, only the document tells (§124.3).
                if matches!(op, Op::Eq | Op::Ne) && key::is_other(part) && is_whole(value) {
                    return None;
                }
                if let Op::Contains = op {
                    // Case folding needs the text (SPEC §25).
                    return match (key::is_string(part), &**value) {
                        (true, Document::String(_)) => None,
                        _ => Some(false),
                    };
                }
                if let Op::StartsWith = op {
                    // The key holds the string's first bytes (SPEC §158.2),
                    // or the binary value's (SPEC §166).
                    return key::part_starts_with(part, value, entry.fields);
                }
                let ord = key::compare_part(part, encoded.as_deref(), entry.fields)?;
                Some(holds(op, ord))
            }
            OnBytes::All(all) => all_of(all, entry),
            OnBytes::Any(any) => {
                let mut undecided = false;
                for c in any {
                    match c.matches(entry) {
                        Some(true) => return Some(true),
                        None => undecided = true,
                        Some(false) => {}
                    }
                }
                (!undecided).then_some(false)
            }
            // As the `Eq`s would decide, one by one (SPEC §213.4): one
            // whose encoding the part's bytes are holds, unless the key
            // holds only part of the value; any other doesn't.
            OnBytes::KeyIn { at, keys } => {
                let part = entry.parts[*at];
                if part.is_empty() {
                    return None;
                }
                if !keys.contains(part) || key::is_other(part) {
                    return Some(false);
                }
                key::part_is_exact(part, entry.fields).then_some(true)
            }
            OnBytes::IdIn(ids) => Some(ids.contains(&key::doc_id(entry.key))),
            OnBytes::Not(c) => c.matches(entry).map(|m| !m),
        }
    }
}

/// An OR of `IN_SET_FROM` or more `Eq`s, all on one field of the index
/// (`fields`) or all on the id, each value a scalar, as one `OnBytes`
/// set (SPEC §213.4). `None` for anything else, checked branch by branch.
fn in_on_bytes<'f>(branches: &'f [Condition], fields: Named) -> Option<OnBytes<'f>> {
    if branches.len() < IN_SET_FROM {
        return None;
    }
    let (field, _) = equality(branches.first()?)?;
    let values = (branches.iter())
        .map(|branch| {
            let (f, value) = equality(branch)?;
            (f == field && !is_whole(&value)).then_some(value)
        })
        .collect::<Option<Vec<_>>>()?;
    if field.path == ID_FIELD {
        // A value that isn't an id orders against none (`ord` is `None`).
        return Some(OnBytes::IdIn(
            values.iter().filter_map(|value| value.as_id()).collect(),
        ));
    }
    let at = fields.at(field)?;
    // A value with no key equals no key's part.
    let keys = (values.into_iter())
        .filter_map(|value| key::encode_for(&value, fields.fields.len()))
        .collect();
    Some(OnBytes::KeyIn { at, keys })
}

/// Every one of `all` holds, three-valued: a false one decides, else an
/// undecided one leaves it undecided.
fn all_of(all: &[OnBytes], entry: &Entry) -> Option<bool> {
    let mut undecided = false;
    for c in all {
        match c.matches(entry) {
            Some(false) => return Some(false),
            None => undecided = true,
            Some(true) => {}
        }
    }
    (!undecided).then_some(true)
}

/// Whether `all`, all holding, accept one interval of keys (SPEC §104.4):
/// a key between two that match on their bytes matches too.
fn is_interval(all: &[OnBytes]) -> bool {
    let mut compares = Vec::new();
    fn flat<'f>(all: &[OnBytes<'f>], out: &mut Vec<(usize, &'f Op)>) -> bool {
        all.iter().all(|c| match c {
            OnBytes::Compare {
                at: Some(at), op, ..
            } if matches!(op, Op::Eq | Op::Lt | Op::Lte | Op::Gt | Op::Gte) => {
                out.push((*at, *op));
                true
            }
            OnBytes::All(inner) => flat(inner, out),
            _ => false,
        })
    }
    flat(all, &mut compares)
        && compares.iter().all(|(at, _)| {
            (0..*at).all(|before| {
                compares
                    .iter()
                    .any(|(i, op)| *i == before && **op == Op::Eq)
            })
        })
}

#[cfg(test)]
thread_local! {
    /// Entries a `Decider` decided on their values, rather than by the
    /// last decision (SPEC §101.2), for tests.
    pub(crate) static DECISIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Entries the bytes didn't decide, their values put into a document
    /// to be checked (SPEC §104.3), for tests.
    pub(crate) static FILLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Where a condition compares with the clock (SPEC §204): what a live
/// query's next moment is found from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Edge<'c> {
    /// `field op now ± offset`, on a document's own path.
    Seek {
        field: &'c str,
        op: &'c Op,
        offset: Offset,
    },
    /// One whose moments a seek can't find: inside `has`, or in
    /// `having`, on an aggregate's rows.
    Unbounded,
}

impl Edge<'_> {
    /// For `Seek`, the condition that finds, as of `now`, the date-times
    /// the edge hasn't passed yet, the soonest first; and, of one found,
    /// the moment the edge passes it. Both edges move forward with the
    /// clock, so a date-time it has passed stays passed: `<` and `>=`
    /// change for `p` once `now ± offset` is after it, `<=` and `>` once
    /// it is at it.
    pub(crate) fn ahead(&self, now: crate::DateTime) -> Option<Condition> {
        let Edge::Seek { field, op, offset } = self else {
            return None;
        };
        let at = Document::DateTime(offset.from(now));
        Some(match op {
            Op::Lte | Op::Gt => Condition::gt(*field, at),
            _ => Condition::gte(*field, at),
        })
    }

    /// The moment the edge passes `p`, a date-time `ahead` found.
    pub(crate) fn passes(&self, p: crate::DateTime) -> crate::DateTime {
        let Edge::Seek { op, offset, .. } = self else {
            unreachable!("only a seek finds a date-time");
        };
        let at = match offset.is_after() {
            true => p.back(offset.duration()),
            false => p.forward(offset.duration()),
        };
        match op {
            Op::Lte | Op::Gt => at,
            _ => at.forward(std::time::Duration::from_nanos(1)),
        }
    }
}

/// An `InvalidInput` error where one of `conditions` compares with the
/// clock by an operator a read refuses (SPEC §203).
pub(crate) fn refuse_against_now(conditions: &[Condition]) -> crate::Result<()> {
    match conditions.iter().find_map(Condition::refused_against_now) {
        None => Ok(()),
        Some(op) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "`{}` against `now` holds for a nanosecond at most: compare with <, <=, > or >=",
                crate::query_text::op_text(op)
            ),
        )
        .into()),
    }
}

/// Whether `condition` names `_id` anywhere.
fn names_id(condition: &Condition) -> bool {
    match condition {
        Condition::Compare { field, .. } | Condition::Folded { field, .. } => field == ID_FIELD,
        Condition::All(conditions) | Condition::Any(conditions) => conditions.iter().any(names_id),
        Condition::Not(condition) => names_id(condition),
        _ => false,
    }
}

/// The value at `path` in `doc` (SPEC §31): a field name, or several
/// joined by dots — `address.city` is the `city` field of the object in
/// the `address` field. `None` if a step is missing or isn't an object;
/// arrays aren't walked into. A dot always separates, so a key that
/// itself contains a dot can't be reached by a path. The empty path is
/// `doc` itself — an element, in `Condition::elem_match` (SPEC §46.1).
pub(crate) fn field_value<'a>(doc: &'a Document, path: &str) -> Option<&'a Document> {
    Path::new(path).field_value(doc)
}

/// The value a condition or sort sees at `path`: a missing field reads
/// as `Null` (SPEC §32), so `x == null` finds documents without `x`, and
/// every condition treats "missing" and "null" alike.
pub(crate) fn value_or_null<'a>(doc: &'a Document, path: &str) -> &'a Document {
    field_value(doc, path).unwrap_or(&Document::Null)
}

/// Whether `path` has an `[*]` step (SPEC §42): it reaches each element
/// of an array, so it reaches any number of values, not one.
pub(crate) fn is_multi(path: &str) -> bool {
    path.contains("[*]")
}

/// Every value at `path` in `doc` (SPEC §42). A step is a field name
/// followed by any number of `[*]`, each of which goes on with every
/// element of the array there. The rules:
/// - a missing field is null, as everywhere (§32) — so an element
///   without the field gives a null;
/// - `[*]` on anything but an array gives nothing: a missing, null or
///   scalar `tags` has no elements;
/// - a path without `[*]` gives exactly `value_or_null`;
/// - a path that is empty or starts with `[*]` starts at `doc` itself,
///   for an element in `Condition::elem_match` (SPEC §46.1).
pub(crate) fn values_at<'a>(doc: &'a Document, path: &str) -> Vec<&'a Document> {
    Path::new(path).values(doc)
}

/// A filter's conditions with their paths parsed once (SPEC §102.2):
/// built when a read starts (`Filter::matcher`), then asked about every
/// document, as `Condition::matches` would be.
pub(crate) enum Matcher<'f> {
    /// A comparison on a path with `[*]` holds if it holds for any value
    /// there (SPEC §42.1) — except `Ne`, which stays what it is
    /// everywhere: `Eq` negated. So `tags[*] != "x"` means no tag is
    /// `"x"`. `needle`: a `Contains` string's value, case-folded once.
    Compare {
        path: Path<'f>,
        op: &'f Op,
        value: &'f Document,
        needle: Option<Cow<'f, str>>,
    },
    /// A comparison through a fold (SPEC §214.3), held as `Compare`
    /// holds: `value` folded once, each document's as it is checked.
    Folded {
        path: Path<'f>,
        fold: Fold,
        op: &'f Op,
        value: Cow<'f, Document>,
    },
    /// `In`, through a fold: the strings folded.
    FoldedIn {
        path: Path<'f>,
        fold: Fold,
        values: std::collections::HashSet<Cow<'f, str>>,
    },
    /// A comparison with the clock that a read didn't resolve (SPEC
    /// §203): `value` the time it stands for when the matcher was made,
    /// compared as `Compare` compares.
    AgainstNow {
        path: Path<'f>,
        op: &'f Op,
        value: Document,
    },
    Exists(Path<'f>),
    IsKind {
        path: Path<'f>,
        kind: Kind,
    },
    Size {
        path: Path<'f>,
        op: &'f Op,
        size: Document,
    },
    ElemMatch {
        path: Path<'f>,
        condition: Box<Matcher<'f>>,
    },
    All(Vec<Matcher<'f>>),
    Any(Vec<Matcher<'f>>),
    /// An OR of `IN_SET_FROM` or more `Eq`s on one path, as a set of
    /// their values (SPEC §213): one lookup, not one check a branch.
    /// `lengths`: those of its strings and binary values, in bytes.
    In {
        path: Path<'f>,
        values: std::collections::HashSet<Plain<'f>>,
        lengths: std::collections::HashSet<usize>,
    },
    Not(Box<Matcher<'f>>),
    /// `names`: `Custom::names`, the fields the closure gets.
    Custom {
        custom: &'f Custom,
        names: Option<Vec<&'f str>>,
    },
    #[cfg(feature = "regex")]
    Regex {
        path: Path<'f>,
        regex: &'f Regex,
    },
}

impl<'f> Matcher<'f> {
    pub fn of(condition: &'f Condition) -> Self {
        match condition {
            Condition::Compare { field, op, value } => Matcher::Compare {
                path: Path::new(field),
                op,
                value,
                needle: match (op, value) {
                    (Op::Contains, Document::String(needle)) => Some(Fold::Case.apply(needle)),
                    _ => None,
                },
            },
            Condition::Folded {
                field,
                fold,
                op,
                value,
            } => Matcher::Folded {
                path: Path::new(field),
                fold: *fold,
                op,
                value: fold.value(value),
            },
            // Every read and every check in memory resolves first, with
            // one time for the whole of it (SPEC §203.2); this is the
            // last resort of one that didn't, its own time per condition.
            Condition::AgainstNow { field, op, offset } => Matcher::AgainstNow {
                path: Path::new(field),
                op,
                value: Document::DateTime(offset.from(crate::DateTime::now())),
            },
            Condition::Exists { field } => Matcher::Exists(Path::new(field)),
            Condition::IsKind { field, kind } => Matcher::IsKind {
                path: Path::new(field),
                kind: *kind,
            },
            Condition::Size { field, op, size } => Matcher::Size {
                path: Path::new(field),
                op,
                size: Document::Int(*size as i64),
            },
            Condition::ElemMatch { field, condition } => Matcher::ElemMatch {
                path: Path::new(field),
                condition: Box::new(Matcher::of(condition)),
            },
            Condition::All(conditions) => {
                Matcher::All(conditions.iter().map(Matcher::of).collect())
            }
            Condition::Any(conditions) => match in_set(conditions) {
                Some((field, values)) => Matcher::In {
                    path: Path::new(field),
                    lengths: (values.iter())
                        .filter_map(|value| match value {
                            Plain::String(s) => Some(s.len()),
                            Plain::Binary(b) => Some(b.len()),
                            _ => None,
                        })
                        .collect(),
                    values,
                },
                None => match folded_in_set(conditions) {
                    Some((field, fold, values)) => Matcher::FoldedIn {
                        path: Path::new(field),
                        fold,
                        values,
                    },
                    None => Matcher::Any(conditions.iter().map(Matcher::of).collect()),
                },
            },
            Condition::Not(condition) => Matcher::Not(Box::new(Matcher::of(condition))),
            Condition::Custom(custom) => Matcher::Custom {
                custom,
                names: custom.names(),
            },
            #[cfg(feature = "regex")]
            Condition::Regex { field, regex } => Matcher::Regex {
                path: Path::new(field),
                regex,
            },
        }
    }

    /// Whether `doc` matches. `Err` if a `custom` condition's closure
    /// panicked (SPEC §136.2): the read or write that asked fails, and
    /// what it found so far is dropped.
    pub fn matches(&self, doc: &Document) -> Result<bool, Panicked> {
        Ok(match self {
            Matcher::Compare {
                path,
                op,
                value,
                needle,
            } => {
                let holds = |v: &Document| match (op, needle) {
                    (Op::Contains, Some(needle)) => {
                        matches!(v, Document::String(haystack) if Fold::Case.apply(haystack).contains(needle.as_ref()))
                    }
                    _ => value_matches(op, v, value),
                };
                match (path.is_multi(), op) {
                    (false, _) => holds(path.value_or_null(doc)),
                    (true, Op::Ne) => {
                        !(path.values(doc).into_iter()).any(|v| value_matches(&Op::Eq, v, value))
                    }
                    (true, _) => path.values(doc).into_iter().any(holds),
                }
            }
            Matcher::Folded {
                path,
                fold,
                op,
                value,
            } => {
                let holds = |op: &Op, v: &Document| match (op, v, value.as_ref()) {
                    // Both folded already, by a fold that leaves nothing
                    // for `contains`' own to do.
                    (Op::Contains, Document::String(text), Document::String(needle)) => {
                        fold.apply(text).contains(needle.as_str())
                    }
                    (_, v, value) => value_matches(op, &fold.value(v), value),
                };
                match (path.is_multi(), op) {
                    (false, _) => holds(op, path.value_or_null(doc)),
                    (true, Op::Ne) => !path.values(doc).into_iter().any(|v| holds(&Op::Eq, v)),
                    (true, _) => path.values(doc).into_iter().any(|v| holds(op, v)),
                }
            }
            Matcher::FoldedIn { path, fold, values } => {
                let holds = |v: &Document| matches!(v, Document::String(s) if values.contains(&fold.apply(s)));
                match path.is_multi() {
                    false => holds(path.value_or_null(doc)),
                    true => path.values(doc).into_iter().any(holds),
                }
            }
            // A string it matches; on a path with `[*]`, any element one.
            #[cfg(feature = "regex")]
            Matcher::Regex { path, regex } => {
                let holds = |v: &Document| matches!(v, Document::String(s) if regex.is_match(s));
                match path.is_multi() {
                    false => holds(path.value_or_null(doc)),
                    true => path.values(doc).into_iter().any(holds),
                }
            }
            Matcher::AgainstNow { path, op, value } => match path.is_multi() {
                false => value_matches(op, path.value_or_null(doc), value),
                true => any_matches(op, value, path.values(doc)),
            },
            Matcher::Exists(path) => !path.present(doc).is_empty(),
            Matcher::IsKind { path, kind } => path.present(doc).into_iter().any(|v| kind.of(v)),
            // The lengths of the arrays at the path — none if it isn't
            // one; with `[*]`, one per element that is one (SPEC §45.2).
            Matcher::Size { path, op, size } => {
                let lengths: Vec<Document> = (path.values(doc).into_iter())
                    .filter_map(|value| match value {
                        Document::Array(elements) => Some(Document::Int(elements.len() as i64)),
                        _ => None,
                    })
                    .collect();
                any_matches(op, size, &lengths)
            }
            Matcher::ElemMatch { path, condition } => {
                for value in path.values(doc) {
                    if let Document::Array(elements) = value {
                        for element in elements {
                            if condition.matches(element)? {
                                return Ok(true);
                            }
                        }
                    }
                }
                false
            }
            Matcher::All(matchers) => {
                for matcher in matchers {
                    if !matcher.matches(doc)? {
                        return Ok(false);
                    }
                }
                true
            }
            Matcher::Any(matchers) => {
                for matcher in matchers {
                    if matcher.matches(doc)? {
                        return Ok(true);
                    }
                }
                false
            }
            // As the `Eq`s would decide, one by one: a value `plain` has
            // no form for equals none of them (SPEC §213.2).
            // A string or binary value of a length none of the set's has
            // isn't hashed (SPEC §213.2): a long one would be read whole,
            // where comparisons stopped at the first byte that differs.
            Matcher::In {
                path,
                values,
                lengths,
            } => {
                let holds = |v: &Document| match v {
                    Document::String(s) if !lengths.contains(&s.len()) => false,
                    Document::Binary(b) if !lengths.contains(&b.len()) => false,
                    v => plain(v).is_some_and(|v| values.contains(&v)),
                };
                match path.is_multi() {
                    false => holds(path.value_or_null(doc)),
                    true => path.values(doc).into_iter().any(holds),
                }
            }
            Matcher::Not(matcher) => !matcher.matches(doc)?,
            Matcher::Custom { custom, names } => return call(custom, names.as_deref(), doc),
        })
    }
}

/// How many `Eq`s an OR on one path needs to be checked as a set of
/// their values (SPEC §213.3); a shorter one is checked branch by branch.
const IN_SET_FROM: usize = 8;

/// The field and the values of an OR of `IN_SET_FROM` or more `Eq`s, all
/// on that one field, each value with a `Plain` form (SPEC §213.2) —
/// what `Condition::is_in` builds. `None` for anything else.
fn in_set(branches: &[Condition]) -> Option<(&str, std::collections::HashSet<Plain<'_>>)> {
    if branches.len() < IN_SET_FROM {
        return None;
    }
    let Some(Condition::Compare { field, .. }) = branches.first() else {
        return None;
    };
    let values = (branches.iter())
        .map(|branch| match branch {
            Condition::Compare {
                field: f,
                op: Op::Eq,
                value,
            } if f == field => plain(value),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some((field, values))
}

/// A field, a fold, and strings folded by it.
type FoldedSet<'f> = (&'f str, Fold, std::collections::HashSet<Cow<'f, str>>);

/// The field, the fold and the folded values of an OR of `IN_SET_FROM`
/// or more `Eq`s, all on that field through that fold, each with a
/// string (SPEC §214.6). `None` for anything else.
fn folded_in_set(branches: &[Condition]) -> Option<FoldedSet<'_>> {
    if branches.len() < IN_SET_FROM {
        return None;
    }
    let Some(Condition::Folded { field, fold, .. }) = branches.first() else {
        return None;
    };
    let values = (branches.iter())
        .map(|branch| match branch {
            Condition::Folded {
                field: f,
                fold: by,
                op: Op::Eq,
                value: Document::String(s),
            } if f == field && by == fold => Some(fold.apply(s)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some((field, *fold, values))
}

/// `custom`'s closure on `doc` cut down to `names` (SPEC §136.1), its
/// panic caught (§136.2). A document read was decoded on the fields the
/// whole filter names, which may be more: the cut keeps the closure from
/// seeing a field it didn't name, wherever it runs. Not cut where it
/// holds no others.
fn call(custom: &Custom, names: Option<&[&str]>, doc: &Document) -> Result<bool, Panicked> {
    run_cut(names, doc, |doc| (custom.test)(doc))
}

/// A closure of the application's run on `doc` cut down to `names`
/// (SPEC §136.1), its panic caught (§136.2): a condition's, or a sort
/// key's (§154). Not cut where `doc` holds no others.
fn run_cut<R>(
    names: Option<&[&str]>,
    doc: &Document,
    run: impl FnOnce(&Document) -> R,
) -> Result<R, Panicked> {
    let cut;
    let doc = match (names, doc) {
        (Some(names), Document::Object(map))
            if !map.keys().all(|key| names.contains(&key.as_str())) =>
        {
            cut = Document::Object(
                map.iter()
                    .filter(|(key, _)| names.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            );
            &cut
        }
        _ => doc,
    };
    // Unwind safe: after a panic the call fails, and nothing it held is
    // looked at again.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(doc))).map_err(Panicked)
}

/// `a` against `b` by the sort `keys` — by the first, where that's
/// equal by the second, and so on (SPEC §47) — on values looked up
/// already (SPEC §102.5): `a` and `b` hold each item's value for each
/// key, in order.
fn compare_values(keys: &[Sort], a: &[Cow<Document>], b: &[Cow<Document>]) -> std::cmp::Ordering {
    (keys.iter().zip(a.iter().zip(b)))
        .map(|(key, (a, b))| sort_order(a, b, key.order))
        .find(|ord| ord.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::values::{compare, equal, is_unordered};

    /// Paths, matching and sorting as they were before SPEC §102: each
    /// path taken apart on every call, every step hashed, every sort key
    /// looked up on every comparison. The reference §102 is checked
    /// against.
    mod before_102 {
        use super::super::{
            Condition, Document, Kind, Sort, any_matches, sort_order, value_matches,
        };

        pub fn field_value<'a>(doc: &'a Document, path: &str) -> Option<&'a Document> {
            if path.is_empty() {
                return Some(doc);
            }
            path.split('.').try_fold(doc, |value, name| match value {
                Document::Object(map) => map.get(name),
                _ => None,
            })
        }

        pub fn value_or_null<'a>(doc: &'a Document, path: &str) -> &'a Document {
            field_value(doc, path).unwrap_or(&Document::Null)
        }

        /// Whether `value` is of `kind`, as SPEC §159.1 lists them.
        pub fn kind_model(kind: Kind, value: &Document) -> bool {
            let name = match value {
                Document::Bool(_) => "bool",
                Document::Int(_) => "int",
                Document::Float(_) => "float",
                Document::String(_) => "string",
                Document::Binary(_) => "binary",
                Document::Array(_) => "array",
                Document::Object(_) => "object",
                Document::Id(_) => "id",
                Document::DateTime(_) => "datetime",
                Document::Date(_) => "date",
                Document::Time(_) => "time",
                _ => return false,
            };
            match kind {
                Kind::Number => name == "int" || name == "float",
                kind => kind.name() == name,
            }
        }

        pub fn walk<'a>(doc: &'a Document, path: &str, missing_is_null: bool) -> Vec<&'a Document> {
            let missing = missing_is_null.then_some(&Document::Null);
            let mut values = vec![doc];
            for (i, step) in path.split('.').enumerate() {
                let name = step.trim_end_matches("[*]");
                let fan_outs = (step.len() - name.len()) / 3;
                if i > 0 || !name.is_empty() {
                    values = values
                        .into_iter()
                        .filter_map(|value| match value {
                            Document::Object(map) => map.get(name).or(missing),
                            _ => missing,
                        })
                        .collect();
                }
                for _ in 0..fan_outs {
                    values = values
                        .into_iter()
                        .flat_map(|value| match value {
                            Document::Array(elements) => elements.iter().collect(),
                            _ => Vec::new(),
                        })
                        .collect();
                }
            }
            values
        }

        pub fn matches(condition: &Condition, doc: &Document) -> bool {
            match condition {
                Condition::Compare { field, op, value } => {
                    if field.contains("[*]") {
                        return any_matches(op, value, walk(doc, field, true));
                    }
                    value_matches(op, value_or_null(doc, field), value)
                }
                // Newer than the model (SPEC §214): each value folded,
                // then compared as any is; `contains` folds case again,
                // which changes nothing.
                Condition::Folded {
                    field,
                    fold,
                    op,
                    value,
                } => {
                    let values: Vec<Document> = match field.contains("[*]") {
                        true => walk(doc, field, true),
                        false => vec![value_or_null(doc, field)],
                    }
                    .into_iter()
                    .map(|v| fold.value(v).into_owned())
                    .collect();
                    any_matches(op, &fold.value(value), &values)
                }
                // Newer than the model (SPEC §203): as a comparison with
                // the time it stands for now.
                Condition::AgainstNow { .. } => {
                    matches(&condition.now_is(crate::DateTime::now()), doc)
                }
                Condition::Exists { field } => !walk(doc, field, false).is_empty(),
                Condition::IsKind { field, kind } => walk(doc, field, false)
                    .into_iter()
                    .any(|value| kind_model(*kind, value)),
                Condition::Size { field, op, size } => {
                    let lengths: Vec<Document> = walk(doc, field, true)
                        .into_iter()
                        .filter_map(|value| match value {
                            Document::Array(elements) => Some(Document::Int(elements.len() as i64)),
                            _ => None,
                        })
                        .collect();
                    any_matches(op, &Document::Int(*size as i64), &lengths)
                }
                Condition::ElemMatch { field, condition } => {
                    walk(doc, field, true).into_iter().any(|value| match value {
                        Document::Array(elements) => elements.iter().any(|e| matches(condition, e)),
                        _ => false,
                    })
                }
                Condition::All(conditions) => conditions.iter().all(|c| matches(c, doc)),
                Condition::Any(conditions) => conditions.iter().any(|c| matches(c, doc)),
                Condition::Not(condition) => !matches(condition, doc),
                Condition::Custom(custom) => (custom.test)(doc),
                // The `regex` crate itself, not the crate's own `Regex`.
                #[cfg(feature = "regex")]
                Condition::Regex { field, regex } => {
                    let re = ::regex::Regex::new(regex.as_str()).unwrap();
                    let holds = |v: &Document| matches!(v, Document::String(s) if re.is_match(s));
                    match field.contains("[*]") {
                        true => walk(doc, field, true).into_iter().any(holds),
                        false => holds(value_or_null(doc, field)),
                    }
                }
            }
        }

        pub fn compare_by(keys: &[Sort], a: &Document, b: &Document) -> std::cmp::Ordering {
            keys.iter()
                .map(|key| {
                    let of = |doc| match key.fold {
                        Some(fold) => fold.value(value_or_null(doc, &key.field)).into_owned(),
                        None => value_or_null(doc, &key.field).clone(),
                    };
                    sort_order(&of(a), &of(b), key.order)
                })
                .find(|ord| ord.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        }
    }

    /// Names from a few letters, the empty one, and ones holding a dot or
    /// `[*]`, which a path can't reach or reads as a step's end.
    const NAMES: [&str; 8] = ["a", "b", "c", "", "a.b", "[*]", "a[*]", "b[*]x"];

    fn random_doc(rng: &mut crate::testing::XorShift, depth: usize) -> Document {
        match rng.below(if depth == 0 { 4 } else { 7 }) {
            0 => Document::Int(rng.below(5) as i64 - 2),
            1 => Document::String(["", "a", "Straße", "STRASSE x"][rng.below(4)].to_string()),
            2 => Document::Null,
            3 => Document::Float(f64::NAN),
            4 => Document::Array(
                (0..rng.below(4))
                    .map(|_| random_doc(rng, depth - 1))
                    .collect(),
            ),
            _ => Document::Object(
                (0..rng.below(12))
                    .map(|_| {
                        let name = NAMES[rng.below(NAMES.len())].to_string();
                        (name, random_doc(rng, depth - 1))
                    })
                    .collect(),
            ),
        }
    }

    fn random_path(rng: &mut crate::testing::XorShift) -> String {
        let steps = ["a", "b", "c", "", "[*]", "a[*]", "b[*][*]", "c[*]x", "a.b"];
        (0..rng.below(4))
            .map(|_| steps[rng.below(steps.len())])
            .collect::<Vec<_>>()
            .join(".")
    }

    fn random_condition(rng: &mut crate::testing::XorShift, depth: usize) -> Condition {
        let ops = [
            Op::Eq,
            Op::Ne,
            Op::Lt,
            Op::Lte,
            Op::Gt,
            Op::Gte,
            Op::Contains,
            Op::StartsWith,
        ];
        let op = ops[rng.below(ops.len())].clone();
        if depth == 0 || rng.below(3) == 0 {
            let field = random_path(rng);
            return match rng.below(11) {
                0 => Condition::Exists { field },
                9 => Condition::compare(crate::nocase(field), op, random_doc(rng, 0)),
                // Enough of them are checked as a set (SPEC §214.6).
                10 => {
                    let fold = [crate::nocase, crate::noaccent][rng.below(2)];
                    let values = (0..rng.below(12)).map(|_| match rng.below(20) {
                        0 => random_doc(rng, 0),
                        _ => ["A", "strasse", "é"][rng.below(3)].into(),
                    });
                    Condition::is_in(fold(field), values.collect::<Vec<_>>())
                }
                3 => Condition::IsKind {
                    field,
                    kind: Kind::ALL[rng.below(Kind::ALL.len())],
                },
                1 => Condition::Size {
                    field,
                    op,
                    size: rng.below(3),
                },
                2 => Condition::ElemMatch {
                    field,
                    condition: Box::new(random_condition(rng, depth.saturating_sub(1))),
                },
                _ => Condition::Compare {
                    field,
                    op,
                    value: random_doc(rng, 0),
                },
            };
        }
        let children = (0..rng.below(4))
            .map(|_| random_condition(rng, depth - 1))
            .collect();
        match rng.below(3) {
            0 => Condition::All(children),
            1 => Condition::Any(children),
            _ => !random_condition(rng, depth - 1),
        }
    }

    /// SPEC §102.1: a parsed path finds what taking it apart on every
    /// call found, on documents with names a path can't reach.
    #[test]
    fn a_parsed_path_finds_what_the_string_did() {
        let mut rng = crate::testing::XorShift(0x0102_9A74_0102_9A74);
        let fixed = [
            "", ".", "..", "[*]", "a", "a.", ".a", "a[*]", "a[*][*]", "a[*]b", "a.b[*]",
        ];
        for i in 0..4000 {
            let doc = random_doc(&mut rng, 4);
            let path = match fixed.get(i % 40) {
                Some(path) => path.to_string(),
                None => random_path(&mut rng),
            };
            let parsed = crate::path::Path::new(&path);
            // The same values in the document, not equal ones: NaN isn't.
            // A null by value, as a missing field reads as a constant one.
            let at = |value: &Document| match value {
                Document::Null => std::ptr::null(),
                value => value as *const Document,
            };
            let all = |values: Vec<&Document>| values.into_iter().map(at).collect::<Vec<_>>();
            assert_eq!(
                parsed.field_value(&doc).map(at),
                before_102::field_value(&doc, &path).map(at),
                "{path:?} in {doc}"
            );
            let (values, present) = (parsed.values(&doc), parsed.present(&doc));
            assert_eq!(
                all(values),
                all(before_102::walk(&doc, &path, true)),
                "{path:?}"
            );
            assert_eq!(
                all(present),
                all(before_102::walk(&doc, &path, false)),
                "{path:?}"
            );
            assert_eq!(parsed.is_multi(), path.contains("[*]"), "{path:?}");
        }
    }

    /// SPEC §102.2: a compiled condition answers as the condition did,
    /// on every kind of condition, nested, and on paths of every shape.
    #[test]
    fn a_matcher_answers_as_the_conditions_did() {
        let mut rng = crate::testing::XorShift(0x0102_3A7C_0102_3A7C);
        let (mut held, mut checked) = (0, 0);
        for _ in 0..4000 {
            let condition = random_condition(&mut rng, 3);
            let matcher = Matcher::of(&condition);
            for _ in 0..5 {
                let doc = random_doc(&mut rng, 4);
                let expected = before_102::matches(&condition, &doc);
                assert_eq!(
                    matcher.matches(&doc).ok(),
                    Some(expected),
                    "{condition:?} on {doc}"
                );
                assert_eq!(condition.matches(&doc), expected, "{condition:?} on {doc}");
                held += usize::from(expected);
                checked += 1;
            }
        }
        // Both answers, plenty of each.
        assert!(
            held > checked / 10 && held < checked * 9 / 10,
            "{held} of {checked}"
        );
    }

    /// SPEC §102.3: a name found by scanning a small object, or by hash in
    /// a larger one, is the one `IndexMap::get` finds.
    #[test]
    fn a_field_is_found_by_scan_or_by_hash_alike() {
        for len in 0..=20 {
            let map: Map = (0..len)
                .map(|i| (format!("f{i}"), Document::Int(i as i64)))
                .collect();
            for name in (0..=21)
                .map(|i| format!("f{i}"))
                .chain(["".into(), "f".into()])
            {
                assert_eq!(
                    crate::path::get(&map, &name),
                    map.get(&name),
                    "{len} {name}"
                );
            }
        }
        // Names that are each other's prefixes, changed or added one after
        // another, as `IndexMap`'s own entries would be.
        for len in 0..=12 {
            let names: Vec<String> = (1..=len).map(|n| "k".repeat(n)).collect();
            let map: Map = (names.iter().rev())
                .map(|name| (name.clone(), Document::Int(name.len() as i64)))
                .collect();
            let (mut changed, mut expected) = (map.clone(), map);
            for (i, name) in ["", "kk", "k", "kkkkkkkkkkkkk", "kkkk", "x"]
                .iter()
                .enumerate()
            {
                *crate::path::get_or_insert(&mut changed, name) = Document::Int(100 + i as i64);
                *expected.0.entry(name.to_string()).or_insert(Document::Null) =
                    Document::Int(100 + i as i64);
                let order = |m: &Map| m.keys().cloned().collect::<Vec<_>>();
                assert_eq!(order(&changed), order(&expected), "{len} fields, {name:?}");
                assert_eq!(changed, expected, "{len} fields, {name:?}");
            }
        }
    }

    /// SPEC §102.5: a sort with its keys looked up once orders, skips and
    /// limits as comparing every pair by path did — ties stable,
    /// unordered values last both ways.
    #[test]
    fn a_sort_on_values_looked_up_once_orders_as_before() {
        let mut rng = crate::testing::XorShift(0x0102_5027_0102_5027);
        let fields = ["a", "b", "a.b", "c[*]", ""];
        for _ in 0..600 {
            let items: Vec<(usize, Document)> = (0..rng.below(60))
                .map(|i| (i, random_doc(&mut rng, 3)))
                .collect();
            let mut f = Filter::new();
            for _ in 0..1 + rng.below(3) {
                let field = fields[rng.below(fields.len())];
                let field: Field = match rng.below(4) {
                    0 => crate::nocase(field),
                    1 => crate::noaccent(field),
                    _ => field.into(),
                };
                f = f.then_by(field, [SortOrder::Asc, SortOrder::Desc][rng.below(2)]);
            }
            let f = f
                .skip([0, 0, 3, 50][rng.below(4)])
                .limit([None, Some(0), Some(1), Some(7)][rng.below(4)]);
            let mut expected = items.clone();
            expected.sort_by(|(_, a), (_, b)| before_102::compare_by(&f.sort, a, b));
            let expected: Vec<usize> = expected
                .into_iter()
                .skip(f.skip)
                .take(f.limit.unwrap_or(usize::MAX))
                .map(|(i, _)| i)
                .collect();
            let arranged: Vec<usize> = f
                .arrange(items, |(_, doc)| doc)
                .unwrap_or_else(|panicked| panicked.resume())
                .into_iter()
                .map(|(i, _)| i)
                .collect();
            assert_eq!(arranged, expected, "{:?}", f.sort);
        }
    }

    /// SPEC §102: a read parses its filter's paths once, and a sort looks
    /// each key up once per item.
    #[test]
    fn paths_are_parsed_and_looked_up_once() {
        let docs: Vec<Document> = (0..1000)
            .map(|i| {
                Document::Object(
                    [
                        ("n".to_string(), Document::Int(i % 37)),
                        ("m".to_string(), Document::Int(i)),
                    ]
                    .into_iter()
                    .collect(),
                )
            })
            .collect();
        let f = Filter::new()
            .gte("n", 3)
            .lt("n", 30)
            .sort_desc("n")
            .then_asc("m")
            .limit(10);
        let parsed = crate::path::PATHS_PARSED.with(|n| n.replace(0));
        let looked_up = crate::path::LOOKUPS.with(|n| n.replace(0));
        let found = f.apply(docs);
        let parsed = crate::path::PATHS_PARSED.with(|n| n.replace(parsed));
        let looked_up = crate::path::LOOKUPS.with(|n| n.replace(looked_up));
        assert_eq!(found.len(), 10);
        // Two conditions and two sort keys.
        assert_eq!(parsed, 4);
        // One per condition checked — the second only where the first
        // held — and two per match sorted.
        let first_held = (0..1000).filter(|i| i % 37 >= 3).count();
        let matched = (0..1000).filter(|i| (3..30).contains(&(i % 37))).count();
        assert_eq!(looked_up, 1000 + first_held + 2 * matched);
    }

    /// SPEC §99.2: the top-level field of every path a filter looks at —
    /// in every kind of condition, nested, and the sort keys — once each;
    /// none for a path that starts at the document itself.
    #[test]
    fn a_filter_names_the_fields_it_looks_at() {
        let names = |f: Filter| {
            f.fields()
                .map(|n| n.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        let f = Filter::new()
            .eq("a.b", 1)
            .exists("e")
            .size("tags[*]", Op::Eq, 2)
            .elem_match("items", Condition::eq("sku", "A1"))
            .and(!(Condition::eq("n", 1) | Condition::missing("m.x")))
            .any_of([Condition::eq("a.c", 2), Condition::gt("z", 0)])
            .sort_desc("s.t")
            .then_asc("_id");
        let want = ["a", "e", "tags", "items", "n", "m", "z", "s", "_id"];
        assert_eq!(names(f.clone()), Some(want.map(String::from).to_vec()));
        // The sort keys only when asked.
        let without_sort = f.fields_with(false).unwrap();
        assert_eq!(without_sort, ["a", "e", "tags", "items", "n", "m", "z"]);
        assert_eq!(names(Filter::new()), Some(vec![]));
        // Inside an element: paths there don't name top-level fields.
        let inner = Filter::new().elem_match("rows", Condition::eq("", 1));
        assert_eq!(names(inner), Some(vec!["rows".to_string()]));
        // From the document itself: all of it.
        assert_eq!(names(Filter::new().eq("", 1)), None);
        assert_eq!(names(Filter::new().eq("[*].a", 1)), None);
        assert_eq!(
            names(Filter::new().any_of([Condition::exists("[*]")])),
            None
        );
        assert_eq!(names(Filter::new().sort_asc("")), None);
    }

    /// SPEC §69: date-times compare with date-times, in time order, and
    /// sort after ids; a string or number never equals one.
    #[test]
    fn datetimes_compare_in_time_order_and_sort_after_ids() {
        use std::cmp::Ordering::Less;
        let at = |secs| Document::DateTime(crate::DateTime::from_unix(secs, 0).unwrap());
        let (before, after) = (at(-5), at(1_790_000_000));
        let item = doc(&[("seen", after.clone())]);
        assert!(Filter::new().eq("seen", after.clone()).matches(&item));
        assert!(Filter::new().gt("seen", before.clone()).matches(&item));
        assert!(!Filter::new().lt("seen", before.clone()).matches(&item));
        assert!(
            !Filter::new()
                .eq("seen", "2026-09-21T14:13:20Z")
                .matches(&item)
        );
        assert!(!Filter::new().gte("seen", 0).matches(&item));
        assert!(Filter::new().ne("seen", 1_790_000_000).matches(&item));

        let id = Document::Id(DocId([0xFF; 16]));
        assert_eq!(sort_order(&id, &before, SortOrder::Asc), Less);
        assert_eq!(sort_order(&before, &after, SortOrder::Asc), Less);
        assert_eq!(
            sort_order(&after, &Document::Array(vec![]), SortOrder::Desc),
            Less
        );
        assert!(!is_unordered(&after));
    }

    /// SPEC §173: dates compare with dates and times with times, in
    /// their order; never with a date-time, a string or each other.
    /// Sorted after binary, dates before times.
    #[test]
    fn dates_and_times_compare_only_with_their_own_kind() {
        use std::cmp::Ordering::{Greater, Less};
        let date = |text: &str| Document::Date(text.parse().unwrap());
        let time = |text: &str| Document::Time(text.parse().unwrap());
        let item = doc(&[("due", date("2026-11-07")), ("opens", time("09:30"))]);
        assert!(Filter::new().eq("due", date("2026-11-07")).matches(&item));
        assert!(Filter::new().lt("due", date("2026-11-08")).matches(&item));
        assert!(Filter::new().gt("due", date("1969-12-31")).matches(&item));
        assert!(Filter::new().gte("opens", time("09:30:00")).matches(&item));
        assert!(
            Filter::new()
                .lt("opens", time("09:30:00.000000001"))
                .matches(&item)
        );
        let midnight = Document::DateTime("2026-11-07T00:00:00Z".parse().unwrap());
        for other in [
            midnight,
            "2026-11-07".into(),
            Document::Int(20_764),
            time("00:00"),
        ] {
            assert!(
                !Filter::new().eq("due", other.clone()).matches(&item),
                "{other:?}"
            );
            assert!(
                !Filter::new().lte("due", other.clone()).matches(&item),
                "{other:?}"
            );
            assert!(
                !Filter::new().gte("due", other.clone()).matches(&item),
                "{other:?}"
            );
            assert!(
                Filter::new().ne("due", other.clone()).matches(&item),
                "{other:?}"
            );
        }
        assert!(!Filter::new().eq("opens", "09:30:00").matches(&item));
        assert!(!Filter::new().eq("opens", date("2026-11-07")).matches(&item));

        let binary = Document::Binary(vec![0xFF; 3]);
        let (day, clock) = (date("2026-11-07"), time("09:30"));
        assert_eq!(sort_order(&binary, &day, SortOrder::Asc), Less);
        assert_eq!(sort_order(&day, &clock, SortOrder::Asc), Less);
        assert_eq!(
            sort_order(&date("2026-11-08"), &day, SortOrder::Asc),
            Greater
        );
        assert_eq!(
            sort_order(&clock, &Document::Array(vec![]), SortOrder::Desc),
            Less
        );
        assert!(!is_unordered(&day) && !is_unordered(&clock));
    }

    /// Which filters name their documents by id (SPEC §61): an `Eq` on
    /// `_id` with an id, at the top or in an `All`, the fewest of several,
    /// an OR only if every branch names some; each id once, in order.
    #[test]
    fn ids_are_what_a_filter_names_its_documents_by() {
        let (a, b, c) = (DocId([1; 16]), DocId([2; 16]), DocId([3; 16]));
        let id = |id: DocId| Condition::eq("_id", id);
        let ids = |f: Filter| f.ids();
        assert_eq!(ids(Filter::new().eq("_id", a)), Some(vec![a]));
        assert_eq!(ids(Filter::new().eq("x", 1).eq("_id", a)), Some(vec![a]));
        assert_eq!(
            ids(Filter::new().and(Condition::All(vec![id(b)]))),
            Some(vec![b])
        );
        let or = Filter::new().any_of([id(c), id(a), id(c)]);
        assert_eq!(ids(or.clone()), Some(vec![a, c]));
        assert_eq!(ids(or.eq("_id", b)), Some(vec![b]));
        assert_eq!(
            ids(Filter::new().any_of([id(a), Condition::eq("x", 1)])),
            None
        );

        assert_eq!(ids(Filter::new()), None);
        assert_eq!(ids(Filter::new().eq("_id", a.to_string())), None);
        assert_eq!(ids(Filter::new().ne("_id", a)), None);
        assert_eq!(ids(Filter::new().lt("_id", a)), None);
        assert_eq!(ids(Filter::new().eq("id", a)), None);
        assert_eq!(ids(Filter::new().eq("ref._id", a)), None);
        assert_eq!(ids(Filter::new().and(!id(a))), None);
    }

    /// SPEC §63: `id` is `eq("_id", id)`, on a `Filter` and a
    /// `Condition` alike, so it names its documents as that does.
    #[test]
    fn id_is_eq_on_the_id_field() {
        let (a, b) = (DocId([1; 16]), DocId([2; 16]));
        let ids = |f: Filter| f.ids();
        assert_eq!(ids(Filter::new().id(a)), Some(vec![a]));
        assert_eq!(ids(Filter::new().eq("x", 1).id(b)), Some(vec![b]));
        let or = Filter::new().any_of([b, a].map(Condition::id));
        assert_eq!(ids(or), Some(vec![a, b]));

        let item = doc(&[("_id", Document::Id(a)), ("id", Document::Id(b))]);
        assert!(Filter::new().id(a).matches(&item));
        assert!(!Filter::new().id(b).matches(&item), "not the `id` field");
        assert!(Condition::id(a).matches(&item));
        assert!(!Condition::id(b).matches(&item));
    }

    /// SPEC §59: ids compare with ids, by their bytes, so a filter on
    /// `_id` or on a reference finds it; with anything else, not at all.
    #[test]
    fn ids_compare_with_ids() {
        use crate::document::DocId;
        let (a, b) = (DocId([1; 16]), DocId([2; 16]));
        let item = doc(&[("_id", Document::Id(a)), ("owner", Document::Id(b))]);
        assert!(Filter::new().eq("_id", a).matches(&item));
        assert!(Filter::new().eq("owner", b).matches(&item));
        assert!(!Filter::new().eq("owner", a).matches(&item));
        assert!(Filter::new().ne("owner", a).matches(&item));
        assert!(Filter::new().lt("_id", b).matches(&item));
        assert!(
            !Filter::new().eq("owner", b.to_string()).matches(&item),
            "a string isn't an id"
        );
    }

    fn doc(pairs: &[(&str, Document)]) -> Document {
        let mut map = Map::new();
        for (k, v) in pairs {
            map.insert(k.to_string(), v.clone());
        }
        Document::Object(map)
    }

    /// `{tags: [1, "a", [2]], items: [{n: 1}, {m: 2}, 3], s: "x",
    /// o: {t: [5]}}` — arrays of mixed things, objects missing the
    /// field, a scalar where an array might be.
    fn with_arrays() -> Document {
        let array = |values: Vec<Document>| Document::Array(values);
        doc(&[
            (
                "tags",
                array(vec![
                    Document::Int(1),
                    "a".into(),
                    array(vec![Document::Int(2)]),
                ]),
            ),
            (
                "items",
                array(vec![
                    doc(&[("n", Document::Int(1))]),
                    doc(&[("m", Document::Int(2))]),
                    Document::Int(3),
                ]),
            ),
            ("s", "x".into()),
            ("o", doc(&[("t", array(vec![Document::Int(5)]))])),
        ])
    }

    /// `Exists` tells a stored null from a missing field, which no
    /// comparison can (SPEC §45.1); through `[*]` some element must
    /// have the field.
    #[test]
    fn exists_is_true_for_a_stored_null_and_false_for_a_missing_field() {
        let null = doc(&[("nick", Document::Null)]);
        let missing = doc(&[("name", "Ada".into())]);
        let set = doc(&[("nick", "Bob".into())]);
        let not_an_object = Document::Int(7);
        let docs = [&null, &missing, &set, &not_an_object];
        let exists = |field: &str| docs.map(|d| Condition::exists(field).matches(d));
        assert_eq!(exists("nick"), [true, false, true, false]);
        let missing_nick = docs.map(|d| Condition::missing("nick").matches(d));
        assert_eq!(missing_nick, [false, true, false, true]);
        // `is_null` can't tell the first two apart.
        let is_null = docs.map(|d| Condition::is_null("nick").matches(d));
        assert_eq!(is_null, [true, true, false, true]);

        let d = with_arrays();
        for (path, there) in [
            ("tags", true),
            ("s", true),
            ("o.t", true),
            ("o.u", false),
            // `s` is a string: nothing below it.
            ("s.x", false),
            ("tags[*]", true),
            ("items[*].n", true),
            ("items[*].m", true),
            ("items[*].k", false),
            // A scalar has no elements; nor does a missing field.
            ("s[*]", false),
            ("nope[*]", false),
        ] {
            assert_eq!(Condition::exists(path).matches(&d), there, "{path}");
        }
        let empty = doc(&[("tags", Document::Array(vec![]))]);
        let nulls = doc(&[("tags", Document::Array(vec![Document::Null]))]);
        assert!(Condition::exists("tags").matches(&empty));
        assert!(!Condition::exists("tags[*]").matches(&empty));
        assert!(Condition::exists("tags[*]").matches(&nulls));
    }

    /// `Size` compares an array's length (SPEC §45.2); without an array
    /// only `Ne` holds, as `Ne` is `Eq` negated.
    #[test]
    fn size_compares_the_length_of_an_array() {
        let array = |n: usize| doc(&[("tags", Document::Array(vec![Document::Int(1); n]))]);
        let docs = [
            array(0),
            array(1),
            array(3),
            doc(&[("tags", "abc".into())]),
            doc(&[("tags", Document::Null)]),
            doc(&[]),
        ];
        let size = |op: Op, n: usize| {
            docs.each_ref()
                .map(|d| Condition::size("tags", op.clone(), n).matches(d))
        };
        assert_eq!(size(Op::Eq, 0), [true, false, false, false, false, false]);
        assert_eq!(size(Op::Eq, 3), [false, false, true, false, false, false]);
        assert_eq!(size(Op::Ne, 0), [false, true, true, true, true, true]);
        assert_eq!(size(Op::Gt, 0), [false, true, true, false, false, false]);
        assert_eq!(size(Op::Gte, 1), [false, true, true, false, false, false]);
        assert_eq!(size(Op::Lt, 2), [true, true, false, false, false, false]);
        assert_eq!(size(Op::Lte, 3), [true, true, true, false, false, false]);
        assert_eq!(size(Op::Contains, 0), [false; 6]);

        // Through `[*]`: any element's array — here `[[2]]`'s one.
        let d = with_arrays();
        assert!(Condition::size("tags[*]", Op::Eq, 1).matches(&d));
        assert!(!Condition::size("tags[*]", Op::Eq, 3).matches(&d));
        assert!(Condition::size("tags", Op::Eq, 3).matches(&d));
        assert!(Condition::size("o.t", Op::Eq, 1).matches(&d));
        assert!(Condition::size("tags[*]", Op::Ne, 3).matches(&d));
        assert!(!Condition::size("tags[*]", Op::Ne, 1).matches(&d));
    }

    #[test]
    fn exists_missing_and_size_build_what_they_say() {
        let f = Filter::new().exists("a").missing("b").size("c", Op::Gte, 2);
        let text = format!("{:?}", f.conditions);
        let want = format!(
            "{:?}",
            vec![
                Condition::Exists { field: "a".into() },
                Condition::Not(Box::new(Condition::Exists { field: "b".into() })),
                Condition::Size {
                    field: "c".into(),
                    op: Op::Gte,
                    size: 2
                },
            ]
        );
        assert_eq!(text, want);
    }

    /// No index tells whether a field is there, or an array's length
    /// (SPEC §45.3): alone they scan, next to an indexed comparison they
    /// check what it finds, and in an OR they make the OR scan.
    #[test]
    fn exists_and_size_never_bound_an_index() {
        let indexes = [index("nick"), index("tags[*]"), sparse(&["team"])];
        let plan = |f: Filter| f.index_ranges(&indexes).map(|r| r[0].index.name());
        assert_eq!(plan(Filter::new().exists("nick")), None);
        assert_eq!(plan(Filter::new().missing("nick")), None);
        assert_eq!(plan(Filter::new().size("tags[*]", Op::Eq, 0)), None);
        assert_eq!(plan(Filter::new().exists("team")), None);
        assert_eq!(
            plan(Filter::new().missing("nick").eq("tags[*]", "rust")).as_deref(),
            Some("tags[*]")
        );
        let or = Filter::new().any_of([Condition::eq("nick", "a"), Condition::exists("team")]);
        assert_eq!(plan(or), None);
        let order = Filter::new().exists("team").sort_asc("team").limit(5);
        assert!(order.index_order(&indexes).is_none());
    }

    /// `{items: [{sku: "A1", qty: 1}, {sku: "B2", qty: 5}], scores: [72,
    /// 95], rows: [[1, 2], []], orders: [{lines: [{sku: "C3"}]}]}`.
    fn order() -> Document {
        let array = |values: Vec<Document>| Document::Array(values);
        let item = |sku: &str, qty: i64| doc(&[("sku", sku.into()), ("qty", qty.into())]);
        doc(&[
            ("items", array(vec![item("A1", 1), item("B2", 5)])),
            ("scores", array(vec![72.into(), 95.into()])),
            (
                "rows",
                array(vec![array(vec![1.into(), 2.into()]), array(vec![])]),
            ),
            (
                "orders",
                array(vec![doc(&[(
                    "lines",
                    array(vec![doc(&[("sku", "C3".into())])]),
                )])]),
            ),
        ])
    }

    /// One element must meet the whole condition (SPEC §46.1) — where
    /// the same comparisons on `[*]` paths may be met by two elements.
    #[test]
    fn elem_match_needs_one_element_to_meet_it_all() {
        let d = order();
        let holds = |c: Condition| c.matches(&d);
        let sku_qty = |sku: &str, qty: i64| Condition::eq("sku", sku) & Condition::gt("qty", qty);
        // A1 with qty 1, B2 with qty 5: no A1 with qty > 2.
        assert!(holds(
            Condition::eq("items[*].sku", "A1") & Condition::gt("items[*].qty", 2)
        ));
        assert!(!holds(Condition::elem_match("items", sku_qty("A1", 2))));
        assert!(holds(Condition::elem_match("items", sku_qty("B2", 2))));
        // `""` is the element itself: no score in the 80s, one in the 90s.
        let between = |low: i64, high: i64| {
            Condition::elem_match("scores", Condition::gte("", low) & Condition::lt("", high))
        };
        assert!(holds(
            Condition::gte("scores[*]", 80) & Condition::lt("scores[*]", 90)
        ));
        assert!(!holds(between(80, 90)));
        assert!(holds(between(90, 100)));
        // An element that is itself an array: `[*]` and `size` on it.
        assert!(holds(Condition::elem_match(
            "rows",
            Condition::size("", Op::Eq, 0)
        )));
        assert!(holds(Condition::elem_match(
            "rows",
            Condition::eq("[*]", 2)
        )));
        assert!(!holds(Condition::elem_match(
            "rows",
            Condition::eq("[*]", 3)
        )));
        // Nested, and under a path with `[*]`.
        let c3 = || Condition::eq("sku", "C3");
        assert!(holds(Condition::elem_match(
            "orders",
            Condition::elem_match("lines", c3())
        )));
        assert!(holds(Condition::elem_match("orders[*].lines", c3())));
        assert!(!holds(Condition::elem_match("orders", c3())));
        // Not an array, or not there: no element, so it never holds —
        // and its negation always does.
        for field in ["missing", "items[*].sku", "scores[*]"] {
            let any = Condition::elem_match(field, Condition::All(vec![]));
            assert!(!holds(any.clone()), "{field}");
            assert!(holds(!any), "{field}");
        }
        assert!(holds(Condition::elem_match(
            "items",
            Condition::All(vec![])
        )));
        assert!(!holds(Condition::elem_match(
            "items",
            Condition::Any(vec![])
        )));
        // Inside it, `Not` and `Ne` are about the one element.
        assert!(holds(Condition::elem_match(
            "items",
            Condition::ne("sku", "A1")
        )));
        assert!(holds(Condition::elem_match(
            "items",
            !Condition::eq("sku", "A1")
        )));
        assert!(!holds(Condition::ne("items[*].sku", "A1")));
    }

    /// An `ElemMatch` bounds like its condition on `field[*]` paths
    /// (SPEC §46.3): an index on `items[*].sku` finds the items, the
    /// check picks the one that meets it all.
    #[test]
    fn elem_match_bounds_through_the_elements_indexes() {
        let indexes = [
            index("items[*].sku"),
            index("scores[*]"),
            index("rows[*][*]"),
        ];
        let plan = |f: Filter| f.index_ranges(&indexes).map(|r| r[0].index.name());
        let f = Filter::new().elem_match(
            "items",
            Condition::eq("sku", "A1") & Condition::gt("qty", 2),
        );
        assert_eq!(plan(f.clone()).as_deref(), Some("items[*].sku"));
        let range = &f.index_ranges(&indexes).unwrap()[0].range;
        let key = |v: &str| key::secondary(&v.into(), crate::DocId([0; 16])).unwrap();
        assert!(range.contains(&key("A1")) && !range.contains(&key("B2")));

        let in_80s =
            Filter::new().elem_match("scores", Condition::gte("", 80) & Condition::lt("", 90));
        assert_eq!(plan(in_80s).as_deref(), Some("scores[*]"));
        let row = Filter::new().elem_match("rows", Condition::eq("[*]", 2));
        assert_eq!(plan(row).as_deref(), Some("rows[*][*]"));
        let either = Filter::new().elem_match(
            "items",
            Condition::eq("sku", "A1") | Condition::eq("sku", "B2"),
        );
        assert_eq!(plan(either).as_deref(), Some("items[*].sku"));
        // Nothing to bound by: a `Ne`, a `Not`, a field without an index,
        // an OR with a branch no index bounds.
        for inner in [
            Condition::ne("sku", "A1"),
            !Condition::eq("sku", "A1"),
            Condition::gt("qty", 2),
            Condition::eq("sku", "A1") | Condition::gt("qty", 2),
        ] {
            assert_eq!(
                plan(Filter::new().elem_match("items", inner.clone())),
                None,
                "{inner:?}"
            );
        }
        // The path it's on is part of the rewritten one.
        assert_eq!(
            plan(Filter::new().elem_match("other", Condition::eq("sku", "A1"))),
            None
        );
    }

    #[test]
    fn values_at_walks_into_arrays_only_at_brackets() {
        let d = with_arrays();
        let at = |path| values_at(&d, path).into_iter().cloned().collect::<Vec<_>>();
        let tags = match field_value(&d, "tags") {
            Some(Document::Array(tags)) => tags.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(at("tags[*]"), tags);
        assert_eq!(at("tags[*][*]"), vec![Document::Int(2)]);
        // An element without the field gives null, as a missing field
        // does; so does one that isn't an object.
        assert_eq!(
            at("items[*].n"),
            vec![Document::Int(1), Document::Null, Document::Null]
        );
        assert_eq!(at("o.t[*]"), vec![Document::Int(5)]);
        // No array, no elements: a scalar, a missing field, null.
        assert_eq!(at("s[*]"), vec![]);
        assert_eq!(at("missing[*]"), vec![]);
        assert_eq!(at("items[*].n[*]"), vec![]);
        // Without brackets, exactly one value, as before.
        assert_eq!(at("tags"), vec![field_value(&d, "tags").unwrap().clone()]);
        assert_eq!(at("missing"), vec![Document::Null]);
        assert_eq!(at("items.n"), vec![Document::Null]);
    }

    #[test]
    fn a_comparison_on_elements_holds_if_it_holds_for_any_of_them() {
        let d = with_arrays();
        let holds = |c: Condition| c.matches(&d);
        assert!(holds(Condition::eq("tags[*]", "a")));
        assert!(!holds(Condition::eq("tags[*]", "b")));
        assert!(holds(Condition::gt("tags[*]", 0)));
        assert!(!holds(Condition::lt("tags[*]", 1)));
        assert!(holds(Condition::lte("tags[*]", 1)));
        assert!(holds(Condition::contains("tags[*]", "A")));
        assert!(holds(Condition::eq("items[*].n", 1)));
        assert!(holds(Condition::is_null("items[*].n")));
        assert!(holds(Condition::eq("tags[*][*]", 2)));
        // `Ne` is `Eq` negated: no element equal.
        assert!(!holds(Condition::ne("tags[*]", "a")));
        assert!(holds(Condition::ne("tags[*]", "b")));
        assert!(holds(!Condition::eq("tags[*]", "b")));
        // No elements: nothing holds but `Ne`.
        assert!(!holds(Condition::eq("s[*]", "x")));
        assert!(!holds(Condition::is_null("missing[*]")));
        assert!(holds(Condition::ne("s[*]", "x")));
        // Without brackets an array is one value, equal to no scalar.
        assert!(!holds(Condition::eq("tags", "a")));
        assert!(holds(Condition::ne("tags", "a")));
    }

    /// Several elements may be in range; nothing ties them to one order
    /// of documents, so a multikey index is never read for a sort.
    #[test]
    fn a_multikey_index_is_not_read_in_sort_order() {
        let indexes = [index("tags[*]"), index("age")];
        let sorted = |field: &str| Filter::new().sort_asc(field).limit(5);
        assert!(sorted("tags[*]").index_order(&indexes).is_none());
        assert!(sorted("age").index_order(&indexes).is_some());
        let ranges = Filter::new()
            .eq("tags[*]", "a")
            .index_ranges(&indexes)
            .unwrap();
        assert_eq!(ranges[0].index.name(), "tags[*]");
    }

    fn compound(fields: &[&str]) -> IndexMeta {
        IndexMeta {
            fields: fields.iter().copied().map(Field::from).collect(),
            root: 1,
            unique: false,
            sparse: false,
            left_out: None,
        }
    }

    /// `Eq` on a compound index's first fields, then a range on the next:
    /// the more fields it narrows, the better it is; nothing on its first
    /// field, no use.
    #[test]
    fn a_compound_index_is_chosen_by_how_many_fields_it_narrows() {
        let indexes = [
            index("status"),
            compound(&["status", "created"]),
            compound(&["a", "b", "c"]),
        ];
        let plan = |f: Filter| f.index_ranges(&indexes).map(|r| r[0].index.name());
        let queued = || Filter::new().eq("status", "Queued");
        // One field narrowed either way: the first among equals.
        assert_eq!(plan(queued()).as_deref(), Some("status"));
        assert_eq!(
            plan(queued().gt("created", 5)).as_deref(),
            Some("(status, created)")
        );
        assert_eq!(
            plan(queued().eq("created", 5)).as_deref(),
            Some("(status, created)")
        );
        // A range on the first field is a range.
        assert_eq!(plan(Filter::new().gt("a", 1)).as_deref(), Some("(a, b, c)"));
        // Not on the first field: nothing to narrow by.
        assert_eq!(plan(Filter::new().eq("b", 1).eq("c", 2)), None);
        // `Eq` on all three: all three narrow.
        assert_eq!(
            plan(Filter::new().eq("c", 3).eq("a", 1).eq("b", 2)).as_deref(),
            Some("(a, b, c)")
        );
        let ranges = Filter::new()
            .eq("a", 1)
            .eq("b", 2)
            .lt("c", 3)
            .index_ranges(&indexes)
            .unwrap();
        let k = |c: i64| key::compound(&[&1.into(), &2.into(), &c.into()], crate::DocId([0; 16]));
        assert!(ranges[0].range.contains(&k(2)) && !ranges[0].range.contains(&k(4)));
    }

    /// Read in sort order when the sort field follows fields an `Eq`
    /// fixes — the more fixed, the better; not when one before it is
    /// free.
    #[test]
    fn a_compound_index_gives_the_order_after_its_fixed_fields() {
        let indexes = [index("created"), compound(&["status", "created"])];
        let order = |f: Filter| f.limit(20).index_order(&indexes).map(|o| o.name());
        let newest = |f: Filter| f.sort_desc("created");
        assert_eq!(
            order(newest(Filter::new().eq("status", "Queued"))).as_deref(),
            Some("(status, created)")
        );
        assert_eq!(order(newest(Filter::new())).as_deref(), Some("created"));
        assert_eq!(
            order(newest(Filter::new().gt("status", "A"))).as_deref(),
            Some("created")
        );
        assert_eq!(
            order(Filter::new().eq("status", "Queued").sort_asc("status")).as_deref(),
            Some("(status, created)")
        );
        // The range read: the fixed value, then the sort field's range.
        let range = newest(Filter::new().eq("status", "Queued").gt("created", 5))
            .limit(20)
            .index_order(&indexes)
            .unwrap()
            .range;
        let k = |status: &str, created: i64| {
            key::compound(&[&status.into(), &created.into()], crate::DocId([0; 16]))
        };
        let range = range.unwrap();
        assert!(range.contains(&k("Queued", 6)) && !range.contains(&k("Queued", 4)));
        assert!(!range.contains(&k("Done", 6)));
    }

    fn sparse(fields: &[&str]) -> IndexMeta {
        IndexMeta {
            sparse: true,
            left_out: None,
            ..compound(fields)
        }
    }

    /// Values chosen to share encodings, or to sit next to each other in
    /// them (SPEC §104.7): numbers past 2^53 a few apart, `Int` beside
    /// `Float`, strings cut alike in a key of one field and of three,
    /// and what no key encodes.
    fn colliding_values() -> Vec<Document> {
        let big = 1i64 << 60;
        let long = |n: usize, end: &str| Document::from("y".repeat(n) + end);
        let id = |n: u8| Document::Id(crate::DocId([n; 16]));
        let time = |s: i64, n: u32| Document::DateTime(crate::DateTime::from_unix(s, n).unwrap());
        vec![
            Document::Null,
            Document::Bool(false),
            Document::Bool(true),
            Document::Int(-1),
            Document::Int(0),
            Document::Int(3),
            Document::Int(big),
            Document::Int(big + 1),
            Document::Int(big + 300),
            Document::Int(i64::MAX),
            Document::Int(i64::MIN),
            Document::Float(-0.0),
            Document::Float(2.5),
            Document::Float(3.0),
            Document::Float(big as f64),
            Document::Float(f64::INFINITY),
            Document::Float(f64::NEG_INFINITY),
            Document::Float(f64::NAN),
            "".into(),
            "a".into(),
            "a\0".into(),
            "ab".into(),
            "Straße".into(),
            long(340, "1"),
            long(340, "2"),
            long(2000, "1"),
            long(2000, "2"),
            id(1),
            id(2),
            time(0, 0),
            time(0, 1),
            time(-5, 0),
            Document::Array(vec![Document::Int(1)]),
            Document::Object(Map::new()),
            Document::Binary(vec![]),
            Document::Binary(vec![0]),
            Document::Binary(vec![0, 0]),
            Document::Binary(vec![1]),
            Document::Binary(vec![1, 0]),
            Document::Binary(vec![0; 2000]),
            Document::Binary([vec![0; 2000], vec![1]].concat()),
            Document::Binary(b"a".to_vec()),
        ]
    }

    /// A random condition on `fields` and `_id`, values from `values`.
    fn byte_condition(
        rng: &mut crate::testing::XorShift,
        depth: usize,
        fields: &[&str],
        values: &[Document],
    ) -> Condition {
        if depth == 0 || rng.below(3) == 0 {
            let ops = [
                Op::Eq,
                Op::Ne,
                Op::Lt,
                Op::Lte,
                Op::Gt,
                Op::Gte,
                Op::Contains,
                Op::StartsWith,
            ];
            let field = match rng.below(fields.len() + 1) {
                i if i < fields.len() => fields[i],
                _ => ID_FIELD,
            };
            let op = ops[rng.below(ops.len())].clone();
            return Condition::compare(field, op, values[rng.below(values.len())].clone());
        }
        let children = (0..rng.below(4))
            .map(|_| byte_condition(rng, depth - 1, fields, values))
            .collect();
        match rng.below(3) {
            0 => Condition::All(children),
            1 => Condition::Any(children),
            _ => !byte_condition(rng, depth - 1, fields, values),
        }
    }

    /// A document with `values` at `fields` (a missing one now and then)
    /// and `id`, and its key in an index on `fields` — `None` where a
    /// one-field index holds no entry for it.
    fn entry_of(
        fields: &[&str],
        values: &[Option<Document>],
        id: crate::DocId,
    ) -> (Document, Option<Vec<u8>>) {
        let mut doc = Map::new();
        doc.insert(ID_FIELD.to_string(), Document::Id(id));
        let mut doc = Document::Object(doc);
        for (field, value) in fields.iter().zip(values) {
            if let (Some(value), Document::Object(map)) = (value, &mut doc) {
                *Path::new(field).slot(map) = value.clone();
            }
        }
        let at: Vec<&Document> = fields.iter().map(|f| value_or_null(&doc, f)).collect();
        let key = match at.len() {
            0 => Some(key::primary(id)),
            1 => key::secondary(at[0], id),
            _ => Some(key::compound(&at, id)),
        };
        (doc, key)
    }

    /// SPEC §104.1, §104.2: where an entry's bytes decide a filter, they
    /// decide it as its document does — on the primary index, one field,
    /// a nested one, and compound keys of two and three, whose strings
    /// are cut shorter; and they decide most of the time.
    #[test]
    fn entries_decide_on_their_bytes_as_their_documents_do() {
        let mut rng = crate::testing::XorShift(0x0104_B17E_0104_B17E);
        let values = colliding_values();
        let indexes: [&[&str]; 5] = [&[], &["a"], &["o.p"], &["a", "b"], &["a", "o.p", "c"]];
        let (mut decided, mut asked) = (0, 0);
        for fields in indexes {
            let names: Vec<Field> = fields.iter().copied().map(Field::from).collect();
            for _ in 0..1500 {
                let conditions = (0..1 + rng.below(2))
                    .map(|_| byte_condition(&mut rng, 3, fields, &values))
                    .collect();
                let filter = Filter {
                    conditions,
                    ..Filter::default()
                };
                let on_bytes = EntryMatcher::new(&filter, &names, &vec![true; names.len()]);
                let matcher = filter.matcher();
                for _ in 0..8 {
                    let at: Vec<Option<Document>> = (0..fields.len())
                        .map(|_| match rng.below(10) {
                            0 => None,
                            _ => Some(values[rng.below(values.len())].clone()),
                        })
                        .collect();
                    let id = crate::DocId([[1, 2, 7][rng.below(3)]; 16]);
                    let (doc, Some(key)) = entry_of(fields, &at, id) else {
                        continue;
                    };
                    asked += 1;
                    if let Some(answer) = on_bytes.matches(&key) {
                        decided += 1;
                        assert_eq!(
                            Some(answer),
                            matcher.matches(&doc).ok(),
                            "{filter:?} on {doc}"
                        );
                    }
                }
            }
        }
        assert!(decided > asked * 3 / 4, "{decided} of {asked}");
    }

    /// `branches` as an OR of ORs of fewer than `IN_SET_FROM` each: the
    /// same OR, checked branch by branch as before SPEC §213.
    fn in_chunks(branches: &[Condition]) -> Condition {
        Condition::Any(
            (branches.chunks(IN_SET_FROM - 1))
                .map(|chunk| Condition::Any(chunk.to_vec()))
                .collect(),
        )
    }

    /// SPEC §213.2, §213.4: an `in` of many values, checked as a set — on
    /// documents, and on the bytes of entries of the primary index, of
    /// one field, a nested one and compound keys — answers what its
    /// branches answer one by one: equal numbers of either kind, values
    /// of other kinds, null, NaN, whole values, ids and cut keys.
    #[test]
    fn an_in_checked_as_a_set_answers_as_its_branches_did() {
        let mut rng = crate::testing::XorShift(0x0213_5E70_0213_5E70);
        let mut values = colliding_values();
        values.extend([
            Document::Float(-1.0),
            Document::Float(-1.5),
            Document::Float(1e300),
            Document::Date(crate::Date::from_ymd(2026, 12, 2).unwrap()),
            Document::Time(crate::Time::from_hms(12, 0, 0).unwrap()),
        ]);
        // Half the lists of values a set holds: not null, NaN, a float
        // with a fraction, nor an array or object.
        let plain_values: Vec<Document> = (values.iter())
            .filter(|v| crate::values::plain(v).is_some())
            .cloned()
            .collect();
        let indexes: [&[&str]; 5] = [&[], &["a"], &["o.p"], &["a", "b"], &["a", "o.p", "c"]];
        let (mut sets, mut on_bytes_sets, mut held, mut checked) = (0, 0, 0, 0);
        for fields in indexes {
            let names: Vec<Field> = fields.iter().copied().map(Field::from).collect();
            for _ in 0..600 {
                let field = match rng.below(fields.len() + 1) {
                    i if i < fields.len() => fields[i],
                    _ => ID_FIELD,
                };
                let pool = [&values, &plain_values][rng.below(2)];
                // Now and then one branch on another field, or not an `Eq`.
                let branches: Vec<Condition> = (0..IN_SET_FROM + rng.below(12))
                    .map(|_| {
                        let value = pool[rng.below(pool.len())].clone();
                        match rng.below(60) {
                            0 => Condition::eq("z", value),
                            1 => Condition::gte(field, value),
                            _ => Condition::eq(field, value),
                        }
                    })
                    .collect();
                let as_set = Filter::new().and(Condition::Any(branches.clone()));
                let one_by_one = Filter::new().and(in_chunks(&branches));
                let (set, before) = (as_set.matcher(), one_by_one.matcher());
                let Matcher::All(top) = &set else {
                    unreachable!()
                };
                sets += usize::from(matches!(top[..], [Matcher::In { .. }]));
                let (bytes_set, bytes_before) = (
                    EntryMatcher::new(&as_set, &names, &vec![true; names.len()]),
                    EntryMatcher::new(&one_by_one, &names, &vec![true; names.len()]),
                );
                on_bytes_sets += usize::from(matches!(
                    bytes_set.all.as_deref(),
                    Some([OnBytes::KeyIn { .. } | OnBytes::IdIn(_)])
                ));
                for _ in 0..8 {
                    let at: Vec<Option<Document>> = (0..fields.len())
                        .map(|_| match rng.below(10) {
                            0 => None,
                            _ => Some(values[rng.below(values.len())].clone()),
                        })
                        .collect();
                    let id = match rng.below(3) {
                        0 => crate::DocId([[1, 2, 7][rng.below(3)]; 16]),
                        _ => crate::DocId([9; 16]),
                    };
                    let (doc, key) = entry_of(fields, &at, id);
                    let expected = before.matches(&doc).ok();
                    assert_eq!(set.matches(&doc).ok(), expected, "{as_set:?} on {doc}");
                    held += usize::from(expected == Some(true));
                    checked += 1;
                    if let Some(key) = key {
                        assert_eq!(
                            bytes_set.matches(&key),
                            bytes_before.matches(&key),
                            "{as_set:?} on {doc}"
                        );
                    }
                }
                // On a path with `[*]`, over the elements of an array.
                let multi: Vec<Condition> = (branches.iter())
                    .map(|branch| match branch {
                        Condition::Compare { op, value, .. } => {
                            Condition::compare("m[*]", op.clone(), value.clone())
                        }
                        other => other.clone(),
                    })
                    .collect();
                let (multi_set, multi_before) = (Condition::Any(multi.clone()), in_chunks(&multi));
                let (set, before) = (Matcher::of(&multi_set), Matcher::of(&multi_before));
                for _ in 0..4 {
                    let elements = (0..rng.below(4))
                        .map(|_| values[rng.below(values.len())].clone())
                        .collect();
                    let doc = doc(&[("m", Document::Array(elements))]);
                    assert_eq!(set.matches(&doc).ok(), before.matches(&doc).ok());
                }
            }
        }
        // Mostly checked as sets, and both answers plenty of times.
        assert!(
            sets > 3000 / 4 && on_bytes_sets > 3000 / 3,
            "{sets}, {on_bytes_sets}"
        );
        assert!(
            held > checked / 20 && held < checked * 19 / 20,
            "{held} of {checked}"
        );
    }

    /// SPEC §104.4: for a filter that accepts one interval of keys, every
    /// key between two that match on their bytes matches — and only such
    /// filters count as one.
    #[test]
    fn keys_between_two_matching_ends_of_an_interval_match() {
        let mut rng = crate::testing::XorShift(0x0104_1A7E_0104_1A7E);
        let encoded: Vec<Document> = colliding_values()
            .into_iter()
            .filter(|v| key::encode_value(v).is_some())
            .collect();
        // One type at a time, so that ranges hold, and all of them.
        let kinds: [fn(&Document) -> bool; 3] = [
            |v| matches!(v, Document::Int(_) | Document::Float(_)),
            |v| matches!(v, Document::String(_)),
            |_| true,
        ];
        let mut intervals = 0;
        for (kind, fields) in (kinds.iter()).flat_map(|k| [(k, &["a"][..]), (k, &["a", "b"])]) {
            let values: Vec<Document> = encoded.iter().filter(|v| kind(v)).cloned().collect();
            let close =
                |rng: &mut crate::testing::XorShift| values[rng.below(values.len())].clone();
            let names: Vec<Field> = fields.iter().copied().map(Field::from).collect();
            let mut entries: Vec<(Vec<u8>, Document)> = (0..400)
                .filter_map(|i| {
                    let at = fields
                        .iter()
                        .map(|_| Some(close(&mut rng)))
                        .collect::<Vec<_>>();
                    let (doc, key) = entry_of(fields, &at, crate::DocId([i as u8; 16]));
                    Some((key?, doc))
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for _ in 0..600 {
                let range = [Op::Eq, Op::Lt, Op::Lte, Op::Gt, Op::Gte];
                let kind = rng.below(7);
                let mut on = |field: &str, ops: &[Op]| {
                    Condition::compare(field, ops[rng.below(ops.len())].clone(), close(&mut rng))
                };
                let (conditions, interval) = match kind {
                    0 => (vec![on("a", &range), on("a", &range)], true),
                    1 if fields.len() == 2 => (vec![on("b", &range), on("a", &[Op::Eq])], true),
                    2 => (
                        vec![Condition::All(vec![on("a", &range), on("a", &range)])],
                        true,
                    ),
                    3 => (vec![on("a", &range), on("a", &[Op::Ne])], false),
                    4 => (
                        vec![Condition::Any(vec![on("a", &range), on("a", &range)])],
                        false,
                    ),
                    5 => (vec![!on("a", &range)], false),
                    _ if fields.len() == 2 => (vec![on("b", &range), on("a", &range[1..])], false),
                    _ => (
                        vec![
                            on("a", &range),
                            Condition::gt(ID_FIELD, crate::DocId([9; 16])),
                        ],
                        false,
                    ),
                };
                let filter = Filter {
                    conditions,
                    ..Filter::default()
                };
                let on_bytes = EntryMatcher::new(&filter, &names, &vec![true; names.len()]);
                let matcher = filter.matcher();
                assert_eq!(on_bytes.interval, interval, "{filter:?}");
                if !on_bytes.interval {
                    continue;
                }
                let ends: Vec<usize> = (0..entries.len())
                    .filter(|&i| on_bytes.matches(&entries[i].0) == Some(true))
                    .collect();
                if let (Some(&first), Some(&last)) = (ends.first(), ends.last()) {
                    intervals += 1;
                    for (key, doc) in &entries[first..=last] {
                        assert!(
                            matcher.matches(doc).is_ok_and(|m| m),
                            "{filter:?}: {doc} in {key:?}"
                        );
                    }
                }
            }
        }
        assert!(intervals > 300, "{intervals}");
    }

    /// SPEC §103.2: a sort by `_id` after `Eq`s walks the range they find
    /// the documents by, where they fix every field of its index — and
    /// only that range, the one `index_ranges` reads.
    #[test]
    fn an_eq_fixing_its_index_whole_is_walked_by_id() {
        let indexes = [
            index("tenant"),
            index("status"),
            compound(&["status", "created"]),
            compound(&["a", "b"]),
            index("tags[*]"),
            sparse(&["s"]),
        ];
        let walked = |f: Filter, order: SortOrder| {
            let f = match order {
                SortOrder::Asc => f.sort_asc("_id"),
                SortOrder::Desc => f.sort_desc("_id"),
            };
            f.then_asc("tenant").limit(20).index_order(&indexes)
        };
        for order in [SortOrder::Asc, SortOrder::Desc] {
            let name = |f: Filter| walked(f, order).map(|o| (o.name(), o.fixed, o.served));
            let one = name(Filter::new().eq("tenant", "x"));
            assert_eq!(one, Some(("tenant".to_string(), 1, 2)));
            let o = walked(Filter::new().eq("tenant", "x"), order).unwrap();
            assert!(o.by_id && o.index.is_some());
            // Two `Eq`s on indexed fields: the range the range read takes.
            let both = Filter::new().eq("status", "y").eq("tenant", "x");
            let read = both.index_ranges(&indexes).unwrap()[0].index.name();
            assert_eq!(name(both).map(|n| n.0), Some(read));
            // A compound index fixed whole is walked; fixed in part, not.
            let ab = name(Filter::new().eq("b", 2).eq("a", 1));
            assert_eq!(ab, Some(("(a, b)".to_string(), 2, 2)));
            assert_eq!(name(Filter::new().eq("a", 1)), None);
            assert_eq!(name(Filter::new().eq("a", 1).gt("b", 1)), None);
            // `(status, created)` beats `status` in the range read, and
            // isn't fixed whole.
            assert_eq!(name(Filter::new().eq("status", "y").gt("created", 1)), None);
            // A multikey path, by an `Eq` on it.
            let tags = name(Filter::new().eq("tags[*]", "t"));
            assert_eq!(tags, Some(("tags[*]".to_string(), 1, 2)));
            // An OR: several ranges, not walked.
            let either = [Condition::eq("tenant", "x"), Condition::eq("tenant", "z")];
            assert_eq!(name(Filter::new().any_of(either)), None);
            // A sparse index lacks the nulls an `Eq` on null finds: it
            // finds nothing by value, so the primary index is walked.
            let null = name(Filter::new().eq("s", Document::Null));
            assert_eq!(null, Some(("_id".to_string(), 0, 2)));
            assert_eq!(
                name(Filter::new().eq("s", 1)),
                Some(("s".to_string(), 1, 2))
            );
            // Without an `Eq` on an indexed field: the primary index.
            let primary = walked(Filter::new().gt("tenant", "x"), order).unwrap();
            assert!(primary.by_id && primary.index.is_none());
        }
        // Without a limit, or with ids: no walk.
        let unlimited = Filter::new().eq("tenant", "x").sort_asc("_id");
        assert!(unlimited.index_order(&indexes).is_none());
        let id = crate::DocId([7; 16]);
        let named = Filter::new()
            .eq("tenant", "x")
            .eq("_id", id)
            .sort_asc("_id");
        assert!(named.limit(20).index_order(&indexes).is_none());
        // A sort on another field than `_id` walks no range by id.
        let other = Filter::new()
            .eq("status", "y")
            .sort_asc("created")
            .limit(20);
        assert!(!other.index_order(&indexes).unwrap().by_id);
    }

    /// SPEC §103.3: `_id` comparisons with an id narrow the walk to the
    /// ids they hold, under the fixed values: exactly, as on the primary
    /// index; `ne`, and a comparison with what isn't an id, don't.
    #[test]
    fn id_comparisons_narrow_a_walk_under_its_fixed_values() {
        let indexes = [index("tenant"), compound(&["a", "b"])];
        let id = |n: u8| crate::DocId([n; 16]);
        let k = |tenant: &str, n: u8| key::secondary(&tenant.into(), id(n)).unwrap();
        let range = |f: Filter| {
            let order = f.eq("tenant", "x").sort_desc("_id").limit(20);
            order.index_order(&indexes).unwrap().range.unwrap()
        };
        let holds = |range: &KeyRange| (1..=9).filter(|&n| range.contains(&k("x", n))).collect();
        let held: Vec<u8> = holds(&range(Filter::new()));
        assert_eq!(held, (1..=9).collect::<Vec<_>>());
        let cases: [(Filter, Vec<u8>); 7] = [
            (Filter::new().gt("_id", id(4)), vec![5, 6, 7, 8, 9]),
            (Filter::new().gte("_id", id(4)), vec![4, 5, 6, 7, 8, 9]),
            (Filter::new().lt("_id", id(4)), vec![1, 2, 3]),
            (Filter::new().lte("_id", id(4)), vec![1, 2, 3, 4]),
            (
                Filter::new().gt("_id", id(2)).lt("_id", id(6)),
                vec![3, 4, 5],
            ),
            (Filter::new().ne("_id", id(4)), (1..=9).collect()),
            (Filter::new().gt("_id", "4"), (1..=9).collect()),
        ];
        for (filter, expected) in cases {
            let range = range(filter);
            assert_eq!(holds(&range), expected);
            // Never another tenant's ids.
            assert!(
                ["w", "xx", "y", ""]
                    .iter()
                    .all(|t| (0..=255).all(|n| !range.contains(&k(t, n))))
            );
        }
        // The walk reports the `Eq` and the comparisons it's bounded by.
        let order = Filter::new()
            .gt("_id", id(4))
            .eq("tenant", "x")
            .sort_asc("_id")
            .limit(20);
        let by = order.index_order(&indexes).unwrap().by;
        assert_eq!(
            by,
            vec![Condition::eq("tenant", "x"), Condition::gt("_id", id(4))]
        );
        // On a compound index, under both fixed values.
        let order = Filter::new()
            .eq("a", 1)
            .eq("b", 2)
            .lt("_id", id(4))
            .sort_asc("_id");
        let range = order
            .limit(20)
            .index_order(&indexes)
            .unwrap()
            .range
            .unwrap();
        let k = |a: i64, b: i64, n: u8| key::compound(&[&a.into(), &b.into()], id(n));
        assert!(range.contains(&k(1, 2, 3)) && !range.contains(&k(1, 2, 4)));
        assert!(!range.contains(&k(1, 3, 3)) && !range.contains(&k(2, 2, 3)));
    }

    /// SPEC §100.1: a read covers a filter whose every path is one of its
    /// index's fields or `_id`, in comparisons of every kind, nested any
    /// way — never `Exists`, `Size` or `ElemMatch`, a field it lacks, or a
    /// multikey index; and its sort keys, when asked, the same way.
    #[test]
    fn a_read_covers_only_what_its_entries_hold() {
        let single = compound(&["a"]);
        let nested = compound(&["o.p"]);
        let two = sparse(&["a", "b"]);
        let multi = compound(&["tags[*]"]);
        let covers =
            |f: &Filter, index: Option<&IndexMeta>| Covering::new(f, index, false).is_some();
        let id = DocId([3; 16]);
        let a = |op: Op| Condition::compare("a", op, 1);
        // Every op, also `Ne` and `Contains`, nested every way.
        for op in [
            Op::Eq,
            Op::Ne,
            Op::Lt,
            Op::Lte,
            Op::Gt,
            Op::Gte,
            Op::Contains,
        ] {
            let f = Filter::new().and(!(a(op.clone()) | Condition::id(id)) & a(Op::Ne));
            assert!(covers(&f, Some(&single)), "{op:?}");
            assert!(covers(&f, Some(&two)), "{op:?}");
            assert!(!covers(&f, Some(&nested)), "{op:?}");
            assert!(!covers(&f, None), "{op:?}");
        }
        assert_eq!(
            Filter::new().eq("b", 1).covered_by(&two.fields, false),
            Some(vec![false, true])
        );
        // Nothing named: any index, the primary one too.
        for index in [None, Some(&single), Some(&two)] {
            assert!(covers(&Filter::new(), index));
            assert!(covers(&Filter::new().gt("_id", id), index));
        }
        // A path is a field of the index as it is: not part of one, nor
        // what one is part of.
        assert!(covers(&Filter::new().eq("o.p", 1), Some(&nested)));
        assert!(!covers(&Filter::new().eq("o", 1), Some(&nested)));
        assert!(!covers(&Filter::new().eq("o.p.q", 1), Some(&nested)));
        // Not a field it lacks, anywhere in the filter.
        let other = Filter::new().any_of([a(Op::Eq), Condition::eq("c", 1)]);
        assert!(!covers(&other, Some(&two)));
        assert!(!covers(
            &Filter::new().and(!Condition::eq("c", 1)),
            Some(&two)
        ));
        // Not what tells missing from null, or looks into arrays.
        for shape in [
            Condition::exists("a"),
            Condition::missing("a"),
            Condition::size("a", Op::Eq, 0),
            Condition::elem_match("a", Condition::eq("", 1)),
        ] {
            assert!(
                !covers(&Filter::new().and(shape.clone()), Some(&single)),
                "{shape:?}"
            );
            let nested_in = Filter::new().and(Condition::any([a(Op::Eq), shape.clone()]));
            assert!(!covers(&nested_in, Some(&single)), "{shape:?}");
        }
        // Never a multikey index, whatever the filter.
        assert!(!covers(&Filter::new().eq("tags[*]", 1), Some(&multi)));
        assert!(!covers(&Filter::new(), Some(&multi)));
        // Sort keys count only when asked: the index's fields and `_id`.
        let sorted = Filter::new().eq("a", 1).sort_desc("b").then_asc("_id");
        assert!(Covering::new(&sorted, Some(&two), true).is_some());
        assert!(Covering::new(&sorted, Some(&single), false).is_some());
        assert!(Covering::new(&sorted, Some(&single), true).is_none());
        assert_eq!(sorted.covered_by(&two.fields, true), Some(vec![true, true]));
    }

    /// An entry gives the document of the named fields, at their paths,
    /// and its `_id` — or nothing, where a named value isn't exact or two
    /// fields' paths collide.
    #[test]
    fn an_entry_gives_the_named_fields_and_its_id() {
        let id = DocId([5; 16]);
        let two = compound(&["a", "o.p"]);
        let key = crate::index::key::compound(&[&Document::Int(4), &Document::from("x")], id);
        let doc = |f: &Filter| Covering::new(f, Some(&two), false).unwrap().entry(&key);
        let both = Filter::new()
            .eq("a", 1)
            .eq("o.p", "y")
            .gt("_id", DocId([0; 16]));
        let Some(Document::Object(mut got)) = doc(&both) else {
            panic!("no document");
        };
        assert_eq!(got.remove("_id"), Some(Document::Id(id)));
        assert_eq!(got.len(), 2);
        assert_eq!(
            value_or_null(&Document::Object(got.clone()), "o.p"),
            &Document::from("x")
        );
        assert!(equal(
            value_or_null(&Document::Object(got), "a"),
            &Document::Int(4)
        ));
        // Only the named ones: an inexact value no filter names is no
        // obstacle.
        let long = Document::from("z".repeat(2000));
        let key = crate::index::key::compound(&[&Document::Int(4), &long], id);
        let only_a = Filter::new().eq("a", 4);
        let entry = Covering::new(&only_a, Some(&two), false)
            .unwrap()
            .entry(&key);
        assert!(entry.is_some_and(|doc| only_a.matches(&doc)));
        let on_p = Filter::new().eq("o.p", "z");
        assert_eq!(
            Covering::new(&on_p, Some(&two), false).unwrap().entry(&key),
            None
        );
        // `a` and `a.b` in one index: one document can't hold both as
        // the key has them, so a filter naming both isn't covered; one
        // naming either is.
        let inside = compound(&["a", "a.b"]);
        let both = Filter::new().eq("a", 1).eq("a.b", Document::Null);
        assert!(Covering::new(&both, Some(&inside), false).is_none());
        assert!(Covering::new(&Filter::new().eq("a.b", 1), Some(&inside), false).is_some());
        let ab = compound(&["ab", "a"]);
        assert!(Covering::new(&Filter::new().eq("ab", 1).eq("a", 1), Some(&ab), false).is_some());
        // The primary index: the id alone, and only if named.
        let primary = Covering::new(&Filter::new().gt("_id", id), None, false).unwrap();
        let mut only_id = Map::new();
        only_id.insert("_id".to_string(), Document::Id(id));
        assert_eq!(primary.entry(&id.0), Some(Document::Object(only_id)));
        let nothing = Covering::new(&Filter::new(), None, false).unwrap();
        let empty = Document::Object(Map::new());
        assert_eq!(nothing.entry(&id.0), Some(empty));
        // Deciding entry after entry in one scratch document: each
        // entry's own values, whatever the one before left.
        let f = Filter::new().eq("a", 4).eq("o.p", "x");
        let covering = Covering::new(&f, Some(&two), false).unwrap();
        let mut scratch = Document::Null;
        for (a, p, matches) in [
            (4, "x", true),
            (4, "y", false),
            (5, "x", false),
            (4, "x", true),
        ] {
            let key = crate::index::key::compound(&[&Document::Int(a), &Document::from(p)], id);
            assert_eq!(
                covering.decide(&key, &f.matcher(), &mut scratch),
                Some(matches)
            );
        }
        assert_eq!(
            covering.decide(&key, &f.matcher(), &mut scratch),
            None,
            "the cut string"
        );
    }

    /// A sparse index has no entry for a null (SPEC §44): it bounds only
    /// by comparisons null fails, and is read in order only where the
    /// filter keeps nulls out.
    #[test]
    fn a_sparse_index_is_only_used_where_nulls_are_ruled_out() {
        let indexes = [sparse(&["nick"]), sparse(&["tags[*]"])];
        let plan = |f: Filter| f.index_ranges(&indexes).map(|r| r[0].index.name());
        assert_eq!(
            plan(Filter::new().eq("nick", "ada")).as_deref(),
            Some("nick")
        );
        assert_eq!(plan(Filter::new().gt("nick", "m")).as_deref(), Some("nick"));
        assert_eq!(plan(Filter::new().is_null("nick")), None);
        assert_eq!(plan(Filter::new().lte("nick", Document::Null)), None);
        assert_eq!(plan(Filter::new().gte("nick", Document::Null)), None);
        // An element that is null meets the first, one that is 5 the
        // second: the range read is the second's.
        let both = Filter::new().is_null("tags[*]").gt("tags[*]", 3);
        let ranges = both.index_ranges(&indexes).unwrap();
        let five = key::secondary(&Document::Int(5), crate::DocId([0; 16])).unwrap();
        assert!(ranges[0].range.contains(&five), "{:?}", ranges[0].range);

        let order = |f: Filter| f.limit(5).index_order(&indexes).map(|o| o.name());
        assert_eq!(order(Filter::new().sort_asc("nick")), None);
        assert_eq!(
            order(Filter::new().is_not_null("nick").sort_asc("nick")).as_deref(),
            Some("nick")
        );
        assert_eq!(order(Filter::new().is_null("nick").sort_asc("nick")), None);
    }

    /// A sparse compound index lacks the documents null in all of its
    /// fields: a comparison that null fails on any of them keeps those
    /// out.
    #[test]
    fn a_sparse_compound_index_needs_one_field_that_is_not_null() {
        let indexes = [sparse(&["a", "b"])];
        let plan = |f: Filter| f.index_ranges(&indexes).map(|r| r[0].index.name());
        assert_eq!(plan(Filter::new().eq("a", 1)).as_deref(), Some("(a, b)"));
        assert_eq!(plan(Filter::new().is_null("a")), None);
        assert_eq!(
            plan(Filter::new().is_null("a").eq("b", 2)).as_deref(),
            Some("(a, b)")
        );
        assert_eq!(
            plan(Filter::new().is_null("a").is_not_null("b")).as_deref(),
            Some("(a, b)")
        );
        let order = |f: Filter| f.limit(5).index_order(&indexes).map(|o| o.name());
        assert_eq!(order(Filter::new().is_null("a").sort_asc("b")), None);
        assert_eq!(
            order(Filter::new().is_null("a").gt("b", 0).sort_asc("b")).as_deref(),
            Some("(a, b)")
        );
        // Inside an AND, as its text read back flat would have it: found
        // by the fuzz program, where the two planned apart.
        let grouped = Filter::new().and(Condition::all([
            Condition::starts_with("b", "s"),
            Condition::exists("c"),
        ]));
        assert_eq!(
            order(grouped.clone().sort_asc("a")).as_deref(),
            Some("(a, b)")
        );
        let flat: Filter = grouped.to_string().parse().unwrap();
        assert_eq!(order(flat.sort_asc("a")).as_deref(), Some("(a, b)"));
        // An OR of one branch, which its text writes as the branch; one
        // whose every branch rules out null; not one with a branch that
        // doesn't.
        let one = Filter::new().any_of([Condition::starts_with("b", "s")]);
        assert_eq!(order(one.sort_asc("a")).as_deref(), Some("(a, b)"));
        let both = Filter::new().any_of([Condition::starts_with("b", "s"), Condition::gt("a", 1)]);
        assert_eq!(order(both.sort_asc("a")).as_deref(), Some("(a, b)"));
        let either =
            Filter::new().any_of([Condition::starts_with("b", "s"), Condition::exists("c")]);
        assert_eq!(order(either.sort_asc("a")), None);
    }

    /// With several sort keys (SPEC §47): an index serves as many as its
    /// next fields are, in the first key's direction; one that fixes
    /// more fields wins, then one that serves more keys.
    #[test]
    fn an_index_serves_the_sort_keys_its_fields_follow() {
        let indexes = [
            index("created"),
            compound(&["status", "created"]),
            compound(&["status", "created", "tenant"]),
        ];
        let read = |f: Filter| {
            f.limit(10)
                .index_order(&indexes)
                .map(|o| (o.name(), o.fixed, o.served))
        };
        let status_created = || Filter::new().sort_asc("status").then_asc("created");
        assert_eq!(
            read(status_created()),
            Some(("(status, created)".into(), 0, 2))
        );
        assert_eq!(
            read(status_created().then_asc("tenant")),
            Some(("(status, created, tenant)".into(), 0, 3))
        );
        // The other direction for a later key: the index serves the keys
        // before it.
        assert_eq!(
            read(Filter::new().sort_asc("status").then_desc("created")),
            Some(("(status, created)".into(), 0, 1))
        );
        assert_eq!(
            read(Filter::new().sort_desc("status").then_desc("created")),
            Some(("(status, created)".into(), 0, 2))
        );
        // Not the index's next field: only the first key.
        assert_eq!(
            read(Filter::new().sort_asc("created").then_asc("status")),
            Some(("created".into(), 0, 1))
        );
        // Fixed fields beat served keys.
        assert_eq!(
            read(
                Filter::new()
                    .eq("status", "Queued")
                    .sort_asc("created")
                    .then_asc("tenant")
            ),
            Some(("(status, created, tenant)".into(), 1, 2))
        );
        assert_eq!(
            read(Filter::new().eq("status", "Queued").sort_asc("created")),
            Some(("(status, created)".into(), 1, 1))
        );
        // Even against an index that would serve more keys.
        let fixing_or_serving = [
            compound(&["created", "tenant"]),
            compound(&["status", "created"]),
        ];
        let f = Filter::new()
            .eq("status", "Queued")
            .sort_asc("created")
            .then_asc("tenant")
            .limit(10);
        let o = f.index_order(&fixing_or_serving).unwrap();
        assert_eq!(
            (o.name(), o.fixed, o.served),
            ("(status, created)".into(), 1, 1)
        );
        // `then_*` adds; `sort_*` starts over.
        let f = status_created().sort_desc("tenant");
        assert_eq!(f.sort.len(), 1);
        assert_eq!(f.sort[0].field, "tenant");
    }

    #[test]
    fn several_sort_keys_sort_by_the_first_then_the_next() {
        let d = |a: i64, b: &str| doc(&[("a", a.into()), ("b", b.into())]);
        let docs = vec![d(2, "x"), d(1, "y"), d(2, "a"), d(1, "b"), d(1, "y")];
        let sorted = |f: Filter| {
            f.apply(docs.clone())
                .iter()
                .map(|doc| format!("{:?}{:?}", value_or_null(doc, "a"), value_or_null(doc, "b")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            sorted(Filter::new().sort_asc("a").then_desc("b")),
            r#"Int(1)String("y") Int(1)String("y") Int(1)String("b") Int(2)String("x") Int(2)String("a")"#
        );
        assert_eq!(
            sorted(Filter::new().sort_desc("b").then_asc("a")),
            r#"Int(1)String("y") Int(1)String("y") Int(2)String("x") Int(1)String("b") Int(2)String("a")"#
        );
        let literal = Filter {
            sort: vec![Sort::desc("a"), Sort::asc("b")],
            ..Filter::default()
        };
        assert_eq!(
            sorted(literal),
            r#"Int(2)String("a") Int(2)String("x") Int(1)String("b") Int(1)String("y") Int(1)String("y")"#
        );
    }

    /// `tags[*] > 5 AND tags[*] < 3` holds for `[1, 10]`: one element is
    /// above 5, another below 3. Intersected, the two ranges would be
    /// empty; one of them alone holds the document.
    #[test]
    fn ranges_on_elements_are_not_intersected() {
        let indexes = [index("tags[*]")];
        let d = doc(&[("tags", Document::Array(vec![1.into(), 10.into()]))]);
        let filter = Filter::new().gt("tags[*]", 5).lt("tags[*]", 3);
        assert!(filter.matches(&d));
        let ranges = filter.index_ranges(&indexes).unwrap();
        assert_eq!(ranges.len(), 1);
        let key = key::secondary(&Document::Int(10), crate::DocId([0; 16])).unwrap();
        assert!(ranges[0].range.contains(&key), "{:?}", ranges[0].range);

        // An `Eq` among them is the one that bounds.
        let filter = Filter::new().gt("tags[*]", 5).eq("tags[*]", 1);
        let ranges = filter.index_ranges(&indexes).unwrap();
        let key = key::secondary(&Document::Int(1), crate::DocId([0; 16])).unwrap();
        assert!(ranges[0].range.contains(&key));
    }

    #[test]
    fn and_of_comparisons() {
        let filter = Filter {
            conditions: vec![
                Condition::Compare {
                    field: "age".into(),
                    op: Op::Gte,
                    value: Document::Int(18),
                },
                Condition::Compare {
                    field: "name".into(),
                    op: Op::Eq,
                    value: Document::String("Udo".into()),
                },
            ],
            ..Default::default()
        };

        let matching = doc(&[
            ("age", Document::Int(30)),
            ("name", Document::String("Udo".into())),
        ]);
        let too_young = doc(&[
            ("age", Document::Int(10)),
            ("name", Document::String("Udo".into())),
        ]);

        assert!(filter.matches(&matching));
        assert!(!filter.matches(&too_young));
    }

    fn contains(field: &str, needle: &str) -> Filter {
        Filter {
            conditions: vec![Condition::Compare {
                field: field.into(),
                op: Op::Contains,
                value: Document::String(needle.into()),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn contains_matches_substrings_ignoring_case() {
        let title = doc(&[("title", Document::String("Senior Rust Developer".into()))]);

        assert!(contains("title", "rust").matches(&title));
        assert!(contains("title", "RUST DEV").matches(&title));
        assert!(contains("title", "senior rust developer").matches(&title));
        assert!(!contains("title", "python").matches(&title));
        assert!(!contains("title", "rustdev").matches(&title));
    }

    #[test]
    fn contains_folds_umlauts_and_sharp_s() {
        let street = doc(&[("street", Document::String("Müllerstraße 5".into()))]);

        assert!(contains("street", "MÜLLER").matches(&street));
        assert!(contains("street", "strasse").matches(&street));
        assert!(contains("street", "STRASSE").matches(&street));
        assert!(contains("street", "straße").matches(&street));
        assert!(
            !contains("street", "muller").matches(&street),
            "ü is not u — folding case, not stripping accents"
        );
    }

    #[test]
    fn contains_with_an_empty_needle_matches_every_string() {
        let filter = contains("title", "");
        assert!(filter.matches(&doc(&[("title", Document::String("anything".into()))])));
        assert!(filter.matches(&doc(&[("title", Document::String("".into()))])));
    }

    #[test]
    fn contains_only_matches_strings() {
        let filter = contains("n", "1");
        assert!(!filter.matches(&doc(&[("n", Document::Int(123))])));
        assert!(!filter.matches(&doc(&[("other", Document::String("1".into()))])));

        let non_string_needle = Filter {
            conditions: vec![Condition::Compare {
                field: "n".into(),
                op: Op::Contains,
                value: Document::Int(1),
            }],
            ..Default::default()
        };
        assert!(!non_string_needle.matches(&doc(&[("n", Document::String("1".into()))])));
    }

    #[test]
    fn the_builder_builds_what_the_literal_spells_out() {
        let cond = |field: &str, op, value| Condition::Compare {
            field: field.into(),
            op,
            value,
        };
        let built = Filter::new()
            .eq("a", 1)
            .ne("b", "x")
            .lt("c", 1.5)
            .lte("d", true)
            .gt("e", 2u8)
            .gte("f.g", -3i64)
            .contains("h", "Rust")
            .is_null("i")
            .is_not_null("j")
            .condition("k", Op::Eq, Document::Array(vec![]))
            .sort_asc("x")
            .sort_desc("y") // replaces the first
            .limit(10)
            .limit(5) // replaces the first
            .skip(3)
            .skip(1); // replaces the first
        let spelled_out = Filter {
            conditions: vec![
                cond("a", Op::Eq, Document::Int(1)),
                cond("b", Op::Ne, Document::String("x".into())),
                cond("c", Op::Lt, Document::Float(1.5)),
                cond("d", Op::Lte, Document::Bool(true)),
                cond("e", Op::Gt, Document::Int(2)),
                cond("f.g", Op::Gte, Document::Int(-3)),
                cond("h", Op::Contains, Document::String("Rust".into())),
                cond("i", Op::Eq, Document::Null),
                cond("j", Op::Ne, Document::Null),
                cond("k", Op::Eq, Document::Array(vec![])),
            ],
            sort: vec![Sort {
                fold: None,
                field: "y".into(),
                order: SortOrder::Desc,
            }],
            skip: 1,
            limit: Some(5),
            select: None,
            except: Vec::new(),
            hint: None,
            by_key: None,
        };
        // `Filter` has no `PartialEq` (a `Float` NaN isn't equal to itself).
        assert_eq!(format!("{built:?}"), format!("{spelled_out:?}"));
        assert_eq!(
            format!("{:?}", Filter::new()),
            format!("{:?}", Filter::default())
        );
    }

    #[test]
    fn or_and_not_nest_as_deep_as_needed() {
        let ada = doc(&[
            ("name", Document::String("Ada".into())),
            ("age", Document::Int(36)),
            ("role", Document::String("admin".into())),
        ]);
        let bob = doc(&[
            ("name", Document::String("Bob".into())),
            ("age", Document::Int(17)),
        ]);
        let who = |c: Condition| {
            [("Ada", &ada), ("Bob", &bob)]
                .into_iter()
                .filter(|(_, d)| c.matches(d))
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            who(Condition::any([
                Condition::eq("name", "Ada"),
                Condition::lt("age", 18)
            ])),
            ["Ada", "Bob"]
        );
        assert_eq!(
            who(Condition::all([
                Condition::eq("name", "Ada"),
                Condition::lt("age", 18)
            ])),
            Vec::<&str>::new()
        );
        assert_eq!(who(!Condition::eq("name", "Ada")), ["Bob"]);
        // NOT of a comparison on a missing field is true (SPEC §32).
        assert_eq!(who(!Condition::eq("role", "admin")), ["Bob"]);
        assert_eq!(who(!Condition::is_null("role")), ["Ada"]);
        // Empty groups: AND of nothing holds, OR of nothing doesn't.
        assert_eq!(who(Condition::all([])), ["Ada", "Bob"]);
        assert_eq!(who(Condition::any([])), Vec::<&str>::new());
        // Nested: (adult AND admin) OR (NOT adult AND name contains "o").
        let nested = Condition::any([
            Condition::all([Condition::gte("age", 18), Condition::eq("role", "admin")]),
            Condition::all([!Condition::gte("age", 18), Condition::contains("name", "O")]),
        ]);
        assert_eq!(who(nested.clone()), ["Ada", "Bob"]);
        assert_eq!(who(!nested), Vec::<&str>::new());

        // Through the builder: each call is ANDed with the rest.
        let filter = Filter::new()
            .any_of([Condition::eq("name", "Ada"), Condition::eq("name", "Bob")])
            .and(!Condition::lt("age", 18));
        assert!(filter.matches(&ada) && !filter.matches(&bob));
        assert_eq!(
            format!("{:?}", filter.conditions),
            format!(
                "{:?}",
                [
                    Condition::Any(vec![
                        Condition::eq("name", "Ada"),
                        Condition::eq("name", "Bob")
                    ]),
                    Condition::Not(Box::new(Condition::lt("age", 18))),
                ]
            )
        );
    }

    #[test]
    fn operators_build_the_same_trees_as_the_functions() {
        let (a, b, c) = (
            || Condition::eq("a", 1),
            || Condition::eq("b", 2),
            || Condition::eq("c", 3),
        );
        let same = |x: Condition, y: Condition| assert_eq!(format!("{x:?}"), format!("{y:?}"));
        // Chains flatten into one group; a group on the right stays one.
        same(a() | b() | c(), Condition::any([a(), b(), c()]));
        same(a() & b() & c(), Condition::all([a(), b(), c()]));
        same(
            a() | (b() | c()),
            Condition::any([a(), Condition::any([b(), c()])]),
        );
        // `&` binds tighter than `|`, as in Rust.
        same(
            a() | b() & c(),
            Condition::any([a(), Condition::all([b(), c()])]),
        );
        same(
            !(a() | b()),
            Condition::Not(Box::new(Condition::any([a(), b()]))),
        );
        same(
            !!a(),
            Condition::Not(Box::new(Condition::Not(Box::new(a())))),
        );
    }

    fn city_is(path: &str, city: &str) -> Filter {
        Filter {
            conditions: vec![Condition::Compare {
                field: path.into(),
                op: Op::Eq,
                value: Document::String(city.into()),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_dotted_path_walks_into_nested_objects() {
        let berlin = || Document::String("Berlin".into());
        let person = doc(&[(
            "address",
            doc(&[("city", berlin()), ("geo", doc(&[("zone", berlin())]))]),
        )]);

        assert!(city_is("address.city", "Berlin").matches(&person));
        assert!(city_is("address.geo.zone", "Berlin").matches(&person));
        assert!(!city_is("address.city", "Paris").matches(&person));
        assert!(!city_is("address.zip", "Berlin").matches(&person));
        assert!(!city_is("address.city.name", "Berlin").matches(&person));
        assert!(
            !city_is("city", "Berlin").matches(&person),
            "no deep search"
        );
    }

    #[test]
    fn a_path_never_enters_arrays_or_reaches_dotted_keys() {
        let berlin = || Document::String("Berlin".into());
        let in_array = doc(&[("address", Document::Array(vec![doc(&[("city", berlin())])]))]);
        let dotted_key = doc(&[("address.city", berlin())]);

        assert!(!city_is("address.city", "Berlin").matches(&in_array));
        assert!(!city_is("address.0.city", "Berlin").matches(&in_array));
        assert!(!city_is("address.city", "Berlin").matches(&dotted_key));
        for bad in ["", ".", "address.", ".address.city", "address..city"] {
            assert!(!city_is(bad, "Berlin").matches(&dotted_key), "{bad:?}");
        }
    }

    #[test]
    fn sort_by_a_nested_field() {
        let at = |n| doc(&[("meta", doc(&[("rank", Document::Int(n))]))]);
        let sorted = Filter {
            sort: vec![Sort {
                fold: None,
                field: "meta.rank".into(),
                order: SortOrder::Desc,
            }],
            ..Default::default()
        }
        .apply(vec![at(2), at(3), at(1)]);
        assert_eq!(sorted, vec![at(3), at(2), at(1)]);
    }

    #[test]
    fn a_missing_field_is_null() {
        let when = |op: Op, value: Document| Filter {
            conditions: vec![Condition::Compare {
                field: "nick".into(),
                op,
                value,
            }],
            ..Default::default()
        };
        let null = doc(&[("nick", Document::Null)]);
        let missing = doc(&[("name", Document::String("Ada".into()))]);
        let not_an_object = Document::Int(7);
        let set = doc(&[("nick", Document::String("Bob".into()))]);
        let bob = || Document::String("Bob".into());

        for (filter, matching) in [
            (when(Op::Eq, Document::Null), [true, true, true, false]),
            (when(Op::Ne, Document::Null), [false, false, false, true]),
            (when(Op::Lte, Document::Null), [true, true, true, false]),
            (when(Op::Gte, Document::Null), [true, true, true, false]),
            (when(Op::Lt, Document::Null), [false; 4]),
            (when(Op::Gt, Document::Null), [false; 4]),
            (when(Op::Eq, bob()), [false, false, false, true]),
            (when(Op::Ne, bob()), [true, true, true, false]),
            (when(Op::Gt, Document::Int(0)), [false; 4]),
            (
                when(Op::Contains, Document::String("".into())),
                [false, false, false, true],
            ),
        ] {
            let found = [&null, &missing, &not_an_object, &set].map(|d| filter.matches(d));
            assert_eq!(found, matching, "{:?}", filter.conditions[0]);
        }
        // Through a path too: `address` isn't there, so neither is `city`.
        let on_path = Filter::new().is_null("address.city");
        assert!(on_path.matches(&missing) && on_path.matches(&set));
    }

    #[test]
    fn sort_orders_ascending_and_descending() {
        let docs = vec![
            doc(&[("age", Document::Int(30))]),
            doc(&[("age", Document::Int(10))]),
            doc(&[("age", Document::Int(20))]),
        ];

        let asc = Filter {
            sort: vec![Sort {
                fold: None,
                field: "age".into(),
                order: SortOrder::Asc,
            }],
            ..Default::default()
        }
        .apply(docs.clone());
        assert_eq!(
            asc,
            vec![
                doc(&[("age", Document::Int(10))]),
                doc(&[("age", Document::Int(20))]),
                doc(&[("age", Document::Int(30))]),
            ]
        );

        let desc = Filter {
            sort: vec![Sort {
                fold: None,
                field: "age".into(),
                order: SortOrder::Desc,
            }],
            ..Default::default()
        }
        .apply(docs);
        assert_eq!(
            desc,
            vec![
                doc(&[("age", Document::Int(30))]),
                doc(&[("age", Document::Int(20))]),
                doc(&[("age", Document::Int(10))]),
            ]
        );
    }

    #[test]
    fn limit_caps_the_result_count() {
        let docs = vec![
            doc(&[("age", Document::Int(1))]),
            doc(&[("age", Document::Int(2))]),
            doc(&[("age", Document::Int(3))]),
        ];

        let filter = Filter {
            limit: Some(2),
            ..Default::default()
        };
        assert_eq!(filter.apply(docs).len(), 2);
    }

    #[test]
    fn most_recent_row_is_sort_desc_plus_limit_one() {
        // The time-series workload's query (SPEC §5.1): ORDER BY tst DESC LIMIT 1.
        let docs = vec![
            doc(&[("tst", Document::Int(100))]),
            doc(&[("tst", Document::Int(300))]),
            doc(&[("tst", Document::Int(200))]),
        ];

        let filter = Filter {
            sort: vec![Sort {
                fold: None,
                field: "tst".into(),
                order: SortOrder::Desc,
            }],
            limit: Some(1),
            ..Default::default()
        };

        assert_eq!(
            filter.apply(docs),
            vec![doc(&[("tst", Document::Int(300))])]
        );
    }

    /// One total order over every kind of value (SPEC §34.1), in both
    /// directions: kinds in index order, values nothing orders last, and
    /// equal values in the order they came.
    #[test]
    fn sort_orders_every_kind_of_value_totally() {
        let big = 1i64 << 53;
        let v = |value: Document| doc(&[("v", value), ("tag", Document::Int(0))]);
        let missing = doc(&[("tag", Document::Int(1))]);
        let unordered = [
            v(Document::Array(vec![])),
            v(Document::Float(f64::NAN)),
            v(Document::Object(Default::default())),
        ];
        // Ascending, as `sort` must return them (the null and the
        // missing field are equal, so they keep their input order).
        let ascending = vec![
            v(Document::Null),
            missing.clone(),
            v(Document::Bool(false)),
            v(Document::Bool(true)),
            v(Document::Float(f64::NEG_INFINITY)),
            v(Document::Int(-3)),
            v(Document::Float(0.5)),
            v(Document::Float(big as f64)),
            v(Document::Int(big + 1)),
            v(Document::Float(1e300)),
            v(Document::String("".into())),
            v(Document::String("B".into())),
            v(Document::String("a".into())),
            // By their bytes, after the kinds before them (SPEC §166).
            v(Document::Binary(vec![])),
            v(Document::Binary(vec![0])),
            v(Document::Binary(vec![0, 0])),
            v(Document::Binary(vec![1])),
            v(Document::Binary(vec![0xFF])),
        ];
        // Compared as text: NaN isn't equal to itself.
        let text = |docs: Vec<Document>| format!("{docs:?}");
        let sorted = |order, docs: Vec<Document>| {
            text(
                Filter {
                    sort: vec![Sort {
                        fold: None,
                        field: "v".into(),
                        order,
                    }],
                    ..Default::default()
                }
                .apply(docs),
            )
        };

        // Input: everything reversed, with the unordered values mixed in.
        let mut input: Vec<Document> = ascending.iter().rev().cloned().collect();
        input.insert(3, unordered[0].clone());
        input.insert(0, unordered[1].clone());
        input.push(unordered[2].clone());
        let unordered_in_input_order = [&unordered[1], &unordered[0], &unordered[2]];

        let mut expected = ascending.clone();
        // Null and missing are equal: reversed input keeps them reversed.
        expected.swap(0, 1);
        expected.extend(unordered_in_input_order.iter().map(|d| (*d).clone()));
        assert_eq!(sorted(SortOrder::Asc, input.clone()), text(expected));

        // Reversed, except null and missing: equal, so in input order —
        // which the reversed input already gave them.
        let mut expected: Vec<Document> = ascending.iter().rev().cloned().collect();
        expected.extend(unordered_in_input_order.iter().map(|d| (*d).clone()));
        assert_eq!(sorted(SortOrder::Desc, input), text(expected));
    }

    #[test]
    fn conditions_sort_and_limit_compose() {
        let docs = vec![
            doc(&[("age", Document::Int(10))]), // filtered out
            doc(&[("age", Document::Int(30))]),
            doc(&[("age", Document::Int(20))]),
            doc(&[("age", Document::Int(40))]),
        ];

        let filter = Filter {
            conditions: vec![Condition::Compare {
                field: "age".into(),
                op: Op::Gte,
                value: Document::Int(18),
            }],
            sort: vec![Sort {
                fold: None,
                field: "age".into(),
                order: SortOrder::Asc,
            }],
            skip: 0,
            limit: Some(2),
            select: None,
            except: Vec::new(),
            hint: None,
            by_key: None,
        };

        assert_eq!(
            filter.apply(docs.clone()),
            vec![
                doc(&[("age", Document::Int(20))]),
                doc(&[("age", Document::Int(30))]),
            ]
        );
        // SPEC §72: skip after the sort, before the limit.
        let second_page = filter.clone().skip(1);
        assert_eq!(
            second_page.apply(docs.clone()),
            vec![
                doc(&[("age", Document::Int(30))]),
                doc(&[("age", Document::Int(40))]),
            ]
        );
        assert_eq!(filter.clone().skip(2).apply(docs.clone()).len(), 1);
        assert_eq!(filter.clone().skip(4).apply(docs.clone()), vec![]);
        assert_eq!(filter.limit(None).skip(1).apply(docs).len(), 2);
    }

    fn cond(field: &str, op: Op, value: Document) -> Condition {
        Condition::Compare {
            field: field.into(),
            op,
            value,
        }
    }

    fn index(field: &str) -> IndexMeta {
        IndexMeta {
            fields: vec![field.into()],
            root: 1,
            unique: false,
            sparse: false,
            left_out: None,
        }
    }

    #[test]
    fn index_range_prefers_eq_and_intersects_ranges() {
        let indexes = [index("age"), index("name")];
        let filter = |conditions| Filter {
            conditions,
            ..Default::default()
        };
        let field_of = |f: &Filter| {
            let ranges = f.index_ranges(&indexes)?;
            assert_eq!(ranges.len(), 1, "one range, not a union");
            Some(ranges[0].index.name())
        };

        // No condition on an indexed field, or only unusable ones.
        assert_eq!(
            field_of(&filter(vec![cond("city", Op::Eq, Document::Int(1))])),
            None
        );
        assert_eq!(
            field_of(&filter(vec![
                cond("age", Op::Ne, Document::Int(1)),
                cond("name", Op::Contains, Document::String("a".into())),
                cond("name", Op::Eq, Document::Array(vec![])),
            ])),
            None
        );
        // An Eq wins over an earlier range condition.
        let f = filter(vec![
            cond("age", Op::Gt, Document::Int(1)),
            cond("name", Op::Eq, Document::String("Ada".into())),
        ]);
        assert_eq!(field_of(&f), Some("name".to_string()));
        // Both range conditions on one field narrow the range.
        let f = filter(vec![
            cond("age", Op::Gte, Document::Int(10)),
            cond("age", Op::Lte, Document::Int(20)),
        ]);
        let range = f.index_ranges(&indexes).unwrap().remove(0).range;
        let k = |n| key::secondary(&Document::Int(n), crate::DocId([0; 16])).unwrap();
        assert!(range.contains(&k(15)) && !range.contains(&k(9)) && !range.contains(&k(21)));
    }

    /// Which index ranges a filter with ORs, ANDs and NOTs reads (SPEC
    /// §36.3) — `None` for a scan.
    #[test]
    fn index_ranges_union_the_branches_of_an_or() {
        let indexes = [index("age"), index("name")];
        let fields = |f: Filter| -> Option<Vec<String>> {
            let ranges = f.index_ranges(&indexes)?;
            Some(ranges.iter().map(|r| r.index.name()).collect())
        };
        let ada = || Condition::eq("name", "Ada");
        let young = || Condition::lt("age", 18);
        let unindexed = || Condition::eq("city", "Berlin");

        // An OR whose every branch an index can bound: their union.
        assert_eq!(
            fields(Filter::new().any_of([ada(), young()])),
            Some(vec!["name".into(), "age".into()])
        );
        // A branch in an AND needs just one bounded condition.
        let branch = Condition::all([unindexed(), young()]);
        assert_eq!(
            fields(Filter::new().any_of([ada(), branch])),
            Some(vec!["name".into(), "age".into()])
        );
        // Nested ORs flatten into one union.
        let inner = Condition::any([ada(), Condition::eq("name", "Bob")]);
        assert_eq!(
            fields(Filter::new().any_of([inner, young()])).map(|f| f.len()),
            Some(3)
        );
        // An OR of nothing matches nothing: no range at all.
        assert_eq!(fields(Filter::new().any_of([])), Some(vec![]));

        // One branch no index bounds, or a NOT: no union — the other
        // conditions decide, or a scan.
        assert_eq!(fields(Filter::new().any_of([ada(), unindexed()])), None);
        assert_eq!(fields(Filter::new().and(!ada())), None);
        let f = Filter::new().any_of([ada(), unindexed()]).gt("age", 65);
        assert_eq!(fields(f), Some(vec!["age".into()]));

        // Eq beats a union, a union beats a range, whatever the order.
        let f = Filter::new()
            .gt("age", 65)
            .any_of([ada(), young()])
            .eq("name", "Cy");
        assert_eq!(fields(f), Some(vec!["name".into()]));
        let f = Filter::new().gt("age", 65).any_of([ada(), young()]);
        assert_eq!(fields(f).map(|f| f.len()), Some(2));
        // An AND nested at the top is like more top-level conditions.
        let f = Filter::new().and(Condition::all([unindexed(), ada()]));
        assert_eq!(fields(f), Some(vec!["name".into()]));

        // Reading in sort order gives way to an OR found by value.
        let sorted = |f: Filter| f.sort_desc("age").limit(5).index_order(&indexes).is_some();
        assert!(sorted(Filter::new().gt("age", 65)));
        assert!(!sorted(
            Filter::new().any_of([ada(), Condition::eq("name", "Bob")])
        ));
        assert!(!sorted(Filter::new().eq("name", "Ada")));
        assert!(sorted(Filter::new().any_of([ada(), unindexed()])));
    }

    /// SPEC §166: binary compares by its bytes, as SQLite compares BLOBs,
    /// with every operator but `contains`; never with another kind; and
    /// `starts with` a binary prefix holds of the values beginning with
    /// its bytes, in a filter's text too.
    #[test]
    fn binary_compares_by_its_bytes() {
        use std::cmp::Ordering::*;
        let b = |bytes: &[u8]| Document::Binary(bytes.to_vec());
        for (x, y, ord) in [
            (b(&[]), b(&[]), Equal),
            (b(&[]), b(&[0]), Less),
            (b(&[0]), b(&[0, 0]), Less),
            (b(&[0, 0xFF]), b(&[1]), Less),
            (b(&[2]), b(&[1, 9, 9]), Greater),
        ] {
            assert_eq!(compare(&x, &y), Some(ord), "{x:?} {y:?}");
            for op in [Op::Eq, Op::Ne, Op::Lt, Op::Lte, Op::Gt, Op::Gte] {
                let holds = value_matches(&op, &x, &y);
                assert_eq!(holds, super::holds(&op, Some(ord)), "{x:?} {op:?} {y:?}");
            }
        }
        for other in [Document::from("a"), Document::Int(97), Document::Null] {
            assert_eq!(compare(&b(b"a"), &other), None);
            assert!(!value_matches(&Op::Lte, &b(b"a"), &other));
            assert!(value_matches(&Op::Ne, &b(b"a"), &other));
        }
        let starts =
            |value: &Document, prefix: &Document| value_matches(&Op::StartsWith, value, prefix);
        assert!(starts(&b(&[0, 1, 2]), &b(&[0, 1])));
        assert!(starts(&b(&[0, 1]), &b(&[])));
        assert!(!starts(&b(&[0, 1]), &b(&[0, 1, 2])));
        assert!(!starts(&b(b"ab"), &"a".into()), "bytes aren't text");
        assert!(!starts(&"ab".into(), &b(b"a")));
        assert!(!value_matches(&Op::Contains, &b(b"ab"), &b(b"b")));
        assert_eq!(sort_order(&b(&[1]), &b(&[0, 5]), SortOrder::Desc), Less);

        let names = |text: &str| {
            let docs =
                [&[0u8][..], &[0, 0], &[0, 1], &[1], &[0xFF]].map(|bytes| doc(&[("v", b(bytes))]));
            let filter: Filter = text.parse().unwrap();
            let found = filter.apply(docs.to_vec());
            found
                .iter()
                .map(|doc| match doc.get("v") {
                    Some(Document::Binary(bytes)) => bytes.clone(),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        // AAA= is [0, 0]; AQ== is [1]; AA== is [0].
        assert_eq!(
            names(r#"v > {"$binary": "AAA="} and v < {"$binary": "AQ=="}"#),
            [vec![0, 1]]
        );
        assert_eq!(
            names(r#"v starts with {"$binary": "AA=="} order by v desc"#),
            [vec![0, 1], vec![0, 0], vec![0]]
        );
        let text = r#"v starts with {"$binary":"AA=="}"#;
        assert_eq!(text.parse::<Filter>().unwrap().to_string(), text);
    }

    /// What an entry is asked for is listed once a field, not once a
    /// condition: `covered_by` was quadratic in the values of an `in`
    /// (SPEC §215.3).
    #[test]
    fn a_long_in_asks_an_entry_for_its_field_once() {
        let names = || (0..10_000).map(|i| format!("n{i}"));
        let fields = [Field::from("name"), crate::nocase("name")];
        let filter = Filter::new()
            .and(Condition::is_in("name", names()))
            .and(Condition::is_in(crate::nocase("name"), names()))
            .gt("_id", crate::DocId([0; 16]))
            .sort_asc("name");
        let asked = filter.asked(&fields, true).unwrap();
        assert_eq!(asked.len(), 2);
        assert!(fields[0] == asked[0] && fields[1] == asked[1]);
        assert_eq!(filter.covered_by(&fields, true), Some(vec![true, false]));
        // A path the index hasn't got: the document is read.
        assert!(filter.eq("x", 1).asked(&fields, true).is_none());
    }
}
