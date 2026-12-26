//! Filters and conditions as text (SPEC §111), and aggregates (§157):
//! `FromStr` reads the SQL-like language into a `Filter`, `Condition` or
//! `Aggregate`, `Display` writes one back. The text says what the
//! builders say, no more: it compiles to the same filter, which the
//! planner sees as it sees any other. A `Template` reads a text with
//! parameters, `:name` where a value stands, and binds values to them
//! (§163).

use crate::aggregate::{Column, GroupWindow, Kind, Size, Window};
use crate::datetime::{Date, DateTime, Time};
use crate::document::{DocId, Document};
use crate::fold::{Field, Fold};
use crate::query::{
    Aggregate, Condition, Filter, Hint, Kind as ValueKind, Offset, Op, Sort, SortOrder,
};
use crate::trunc::{Cut, Trunc};
use std::collections::BTreeMap;
use std::fmt::{self, Formatter, Write};
use std::marker::PhantomData;
use std::str::FromStr;
use std::time::Duration;

/// Words that are never a bare field name: written in backticks, a field
/// may have any of them as its name (`` `order` ``). The other keywords
/// (`is`, `has`, `contains`, `by`, `asc`, `desc`, and `exists`, `size`,
/// `id`, `datetime`, `date`, `time` before a `(`) only mean something
/// where a field can't
/// be, so `size > 3` compares a field named `size`.
const RESERVED: [&str; 11] = [
    "and", "or", "not", "true", "false", "null", "select", "where", "order", "limit", "offset",
];

/// Text that isn't a filter (SPEC §111.5): what's wrong, and where.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} at line {line} column {column}")]
pub struct ParseFilterError {
    message: String,
    offset: usize,
    line: usize,
    column: usize,
}

impl ParseFilterError {
    fn new(text: &str, offset: usize, message: impl Into<String>) -> Self {
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |at| at + 1);
        ParseFilterError {
            message: message.into(),
            offset,
            line: before.matches('\n').count() + 1,
            column: before[line_start..].chars().count() + 1,
        }
    }

    /// Where in the text, in bytes from its start: for a tool to mark it.
    pub fn offset(&self) -> usize {
        self.offset
    }
}

/// A filter from its text (SPEC §111):
///
/// ```
/// use trunkdb::query::Filter;
///
/// let newest_complete: Filter = r#"
///     status = "Complete" and seen >= 10
///     order by started_at desc
///     limit 1
/// "#.parse()?;
/// # Ok::<(), trunkdb::query::ParseFilterError>(())
/// ```
impl FromStr for Filter {
    type Err = ParseFilterError;

    fn from_str(text: &str) -> Result<Filter, ParseFilterError> {
        let mut parser = Parser::new(text, Mode::Plain("Filter"));
        let filter = parser.filter()?;
        parser.end()?;
        Ok(filter)
    }
}

/// An aggregate from its text (SPEC §157), SQL's select list, `GROUP BY`
/// and what follows it, for `Collection::aggregate` beside a filter:
///
/// ```
/// use trunkdb::query::Aggregate;
///
/// let per_team: Aggregate = r#"
///     count() as n, avg(hours) as mean,
///     count() filter (where status = "open") as open,
///     last(status order by changed) as latest
///     group by team
///     having n > 10
///     order by n desc
///     limit 5
/// "#.parse()?;
/// # Ok::<(), trunkdb::query::ParseFilterError>(())
/// ```
///
/// `[window <path> <duration>] [unwind <paths>] [<column>, …] [group by
/// <paths>] [having <condition>] [order by <columns>] [limit <n>]
/// [offset <n>]`, in that order. A column is `count()`, `sum(p)`,
/// `min(p)`, `max(p)`, `avg(p)`, `count(distinct p)`, `first(p)` or
/// `last(p)`, `first` and `last` with `order by <path>` inside, then
/// `filter (where <condition>)` if it takes in only some documents, then
/// `as <name>`. A duration is a whole number and a unit: `ns`, `us`,
/// `ms`, `s`, `m`, `h` or `d`, `5m`. These words mean something only
/// here, and only where a path can't be, so filters keep theirs.
impl FromStr for Aggregate {
    type Err = ParseFilterError;

    fn from_str(text: &str) -> Result<Aggregate, ParseFilterError> {
        let mut parser = Parser::new(text, Mode::Plain("Aggregate"));
        let aggregate = parser.aggregate()?;
        parser.end()?;
        Ok(aggregate)
    }
}

/// A condition from its text (SPEC §111): what follows `where`.
impl FromStr for Condition {
    type Err = ParseFilterError;

    fn from_str(text: &str) -> Result<Condition, ParseFilterError> {
        let mut parser = Parser::new(text, Mode::Plain("Condition"));
        let condition = parser.condition()?;
        parser.end()?;
        Ok(condition)
    }
}

/// A text with parameters (SPEC §163): `:name` where a value stands,
/// read once and bound to values any number of times, each time a `T`,
/// for `T` one of `Filter`, `Condition` and `Aggregate`. The value is
/// never read as text, so nothing in it can change what the text means.
///
/// ```
/// use trunkdb::query::{Filter, Params, Template};
///
/// let open: Template<Filter> = "status = :status and owner = :me order by due limit :n".parse()?;
/// assert_eq!(open.params(), ["status", "me", "n"]);
///
/// let mine = open.bind(&Params::new().set("status", "open").set("me", "ada").set("n", 20))?;
/// assert_eq!(mine.to_string(), r#"status = "open" and owner = "ada" order by due limit 20"#);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// A parameter stands where a value does: after a comparison, in an `in`
/// list, for the whole list (`in :list`, an array), and where a count
/// does (`limit :n`, `offset :n`, `size(p) > :n`, a whole number from
/// 0). Never for a field, a sort key, an index, a duration, or inside
/// `id(…)`, `datetime(…)`, `date(…)` or `time(…)`: a value passed for
/// `:id` is an id already.
/// Binding a value means what writing it there would mean, with its
/// type: the string `"5"` stays a string.
pub struct Template<T> {
    text: String,
    uses: Vec<Use>,
    read: PhantomData<fn() -> T>,
}

/// Where a parameter stands in a template's text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Use {
    name: String,
    /// The byte its `:` is at.
    offset: usize,
    place: Place,
}

/// What a parameter's value must be, by where it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Any value.
    Value,
    /// `in :list`: an array.
    List,
    /// `limit`, `offset`, `size`: a whole number from 0.
    Count,
    /// After `matches` (SPEC §169): a string that is a regex.
    #[cfg(feature = "regex")]
    Pattern,
}

impl<T> Template<T> {
    fn read(text: &str, kind: fn(&mut Parser<'_>) -> Parsed<T>) -> Result<Self, ParseFilterError> {
        let mut parser = Parser::new(text, Mode::Collect(Vec::new()));
        kind(&mut parser)?;
        parser.end()?;
        let Mode::Collect(uses) = parser.mode else {
            unreachable!("the mode a template is read in");
        };
        Ok(Template {
            text: text.to_string(),
            uses,
            read: PhantomData,
        })
    }

    /// The parameters' names, each once, in the order they first stand
    /// in the text.
    pub fn params(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for used in &self.uses {
            if !names.contains(&used.name.as_str()) {
                names.push(&used.name);
            }
        }
        names
    }

    /// What `bind` refuses (SPEC §163.4), the first in the text: a
    /// parameter without a value, or one whose value doesn't fit where
    /// it stands; then a value no parameter takes.
    fn check(&self, params: &Params) -> Result<(), BindError> {
        for used in &self.uses {
            let name = used.name.clone();
            let offset = used.offset;
            let Some(value) = params.values.get(&used.name) else {
                return Err(BindError::Missing { name, offset });
            };
            match used.place {
                Place::Value => {}
                Place::List if matches!(value, Document::Array(_)) => {}
                Place::List => return Err(BindError::NotAnArray { name, offset }),
                Place::Count if count_of(value).is_some() => {}
                Place::Count => return Err(BindError::NotACount { name, offset }),
                #[cfg(feature = "regex")]
                Place::Pattern => {
                    if let Some(reason) = not_a_pattern(value) {
                        return Err(BindError::NotAPattern {
                            name,
                            offset,
                            reason,
                        });
                    }
                }
            }
        }
        match (params.values.keys()).find(|name| !self.uses.iter().any(|u| &u.name == *name)) {
            Some(name) => Err(BindError::Unused { name: name.clone() }),
            None => Ok(()),
        }
    }

    fn bind_with(
        &self,
        params: &Params,
        kind: fn(&mut Parser<'_>) -> Parsed<T>,
    ) -> Result<T, BindError> {
        self.check(params)?;
        let mut parser = Parser::new(&self.text, Mode::Bind(params));
        let bound = kind(&mut parser).and_then(|bound| parser.end().map(|()| bound));
        // The text read as a template, and every value checked to fit
        // where it stands: it reads the same with them.
        Ok(bound.expect("a template's text, read before, with values that fit"))
    }
}

/// A template's text, as it was read, `:name` and all.
impl<T> fmt::Display for Template<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl<T> fmt::Debug for Template<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Template").field(&self.text).finish()
    }
}

impl<T> Clone for Template<T> {
    fn clone(&self) -> Self {
        Template {
            text: self.text.clone(),
            uses: self.uses.clone(),
            read: PhantomData,
        }
    }
}

/// Two templates are equal if their texts are.
impl<T> PartialEq for Template<T> {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl<T> Eq for Template<T> {}

/// `FromStr` and `bind` for each kind of text a template can be.
macro_rules! template_of {
    ($kind:ty, $read:ident) => {
        impl FromStr for Template<$kind> {
            type Err = ParseFilterError;

            fn from_str(text: &str) -> Result<Self, ParseFilterError> {
                Template::read(text, |parser| parser.$read())
            }
        }

        impl Template<$kind> {
            /// The text with `params`' values where its parameters stand
            /// (SPEC §163.3): an ordinary one, printing and planned as the
            /// text with the values written out would be. Every parameter
            /// needs a value that fits where it stands, and every value a
            /// parameter.
            pub fn bind(&self, params: &Params) -> Result<$kind, BindError> {
                self.bind_with(params, |parser| parser.$read())
            }
        }
    };
}

template_of!(Filter, filter);
template_of!(Condition, condition);
template_of!(Aggregate, aggregate);

/// The values of a template's parameters, by name (SPEC §163.3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Params {
    values: BTreeMap<String, Document>,
}

impl Params {
    /// No values yet.
    pub fn new() -> Self {
        Params::default()
    }

    /// `name`'s value, as the builder takes one (`Filter::eq`): any
    /// `impl Into<Document>`. Setting a name again replaces its value.
    pub fn set(mut self, name: impl Into<String>, value: impl Into<Document>) -> Self {
        self.values.insert(name.into(), value.into());
        self
    }

    /// `name`'s value from any `T: Serialize`, as a document is made of
    /// one (`to_document`).
    pub fn set_value<T: serde::Serialize>(
        self,
        name: impl Into<String>,
        value: &T,
    ) -> Result<Self, crate::DocumentError> {
        Ok(self.set(name, crate::serde_bridge::to_document(value)?))
    }

    /// The names that have a value, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    /// Only the values of `names`, those that have one: for a text of
    /// several that share the values, as a filter and an aggregate do,
    /// or a batch's lines (SPEC §178). `bind` refuses a value its text
    /// has no parameter of, so each text is bound to its own.
    pub fn only(&self, names: &[&str]) -> Params {
        let values = (self.values.iter())
            .filter(|(name, _)| names.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        Params { values }
    }

    /// The first value none of `names` is the name of: where a call's
    /// texts are each bound to `only` their own, a value none of them
    /// has a parameter of, which the call refuses as `bind` does (SPEC
    /// §163.4, §198). `names` are every text's parameters together.
    pub fn unused(&self, names: &[&str]) -> Option<&str> {
        self.names().find(|name| !names.contains(name))
    }
}

/// Why a document isn't a template's values (SPEC §178).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ParseParamsError {
    message: String,
}

/// The values from an object, each field's name a parameter's, without
/// its `:`, `{"status": "open", "n": 10}` (SPEC §178): how a program
/// that speaks JSON, through the C ABI (§177), passes them.
impl TryFrom<Document> for Params {
    type Error = ParseParamsError;

    fn try_from(doc: Document) -> Result<Self, ParseParamsError> {
        match doc {
            Document::Object(fields) => Ok(Params {
                values: fields.into_iter().collect(),
            }),
            _ => Err(ParseParamsError {
                message:
                    r#"the parameters are an object of names and values, like {"status": "open"}"#
                        .to_string(),
            }),
        }
    }
}

/// The values from the JSON text of an object, as `TryFrom<Document>`
/// reads it.
impl FromStr for Params {
    type Err = ParseParamsError;

    fn from_str(text: &str) -> Result<Self, ParseParamsError> {
        let doc: Document = text.parse().map_err(|e| ParseParamsError {
            message: format!("the parameters aren't JSON: {e}"),
        })?;
        Params::try_from(doc)
    }
}

/// Why `Template::bind` refused the values (SPEC §163.4). `offset` is
/// where the parameter first stands, in bytes from the text's start, as
/// `ParseFilterError::offset` says.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BindError {
    /// A parameter of the text without a value.
    #[error("no value for the parameter :{name}")]
    Missing {
        /// The parameter's name, without its `:`.
        name: String,
        /// Where it first stands.
        offset: usize,
    },
    /// A value for a name the text has no parameter of: a typo, or a
    /// value meant for another text.
    #[error("a value for :{name}, which the text has no parameter of")]
    Unused {
        /// The value's name.
        name: String,
    },
    /// `in :list` with a value that isn't an array.
    #[error("the parameter :{name} is a list, after `in`: its value must be an array")]
    NotAnArray {
        /// The parameter's name, without its `:`.
        name: String,
        /// Where it first stands.
        offset: usize,
    },
    /// `limit`, `offset` or `size` with a value that isn't a whole
    /// number from 0.
    #[error("the parameter :{name} is a count: its value must be a whole number from 0")]
    NotACount {
        /// The parameter's name, without its `:`.
        name: String,
        /// Where it first stands.
        offset: usize,
    },
    /// `matches :pattern` with a value that isn't a string, or isn't a
    /// regex (SPEC §169).
    #[error("the parameter :{name} is a regex, after `matches`: {reason}")]
    NotAPattern {
        /// The parameter's name, without its `:`.
        name: String,
        /// Where it first stands.
        offset: usize,
        /// Why the value isn't one.
        reason: String,
    },
}

impl BindError {
    /// The parameter's name, without its `:`.
    pub fn name(&self) -> &str {
        match self {
            BindError::Missing { name, .. }
            | BindError::Unused { name }
            | BindError::NotAnArray { name, .. }
            | BindError::NotACount { name, .. }
            | BindError::NotAPattern { name, .. } => name,
        }
    }

    /// Where the parameter first stands in the text; `None` for a value
    /// the text has no parameter of.
    pub fn offset(&self) -> Option<usize> {
        match self {
            BindError::Missing { offset, .. }
            | BindError::NotAnArray { offset, .. }
            | BindError::NotACount { offset, .. }
            | BindError::NotAPattern { offset, .. } => Some(*offset),
            BindError::Unused { .. } => None,
        }
    }
}

/// Why `value` can't stand after `matches`, `None` if it can: a string
/// that compiles as a regex (SPEC §169).
#[cfg(feature = "regex")]
fn not_a_pattern(value: &Document) -> Option<String> {
    match value {
        Document::String(pattern) => crate::query::Regex::new(pattern)
            .err()
            .map(|e| e.to_string()),
        _ => Some("its value must be a string".to_string()),
    }
}

/// A value that can stand where a count does.
fn count_of(value: &Document) -> Option<usize> {
    match value {
        Document::Int(n) => usize::try_from(*n).ok(),
        _ => None,
    }
}

type Parsed<T> = Result<T, ParseFilterError>;

/// What the parser does with a parameter, `:name` (SPEC §163).
enum Mode<'t> {
    /// None may be there: the text was read as this type, not as a
    /// template of it.
    Plain(&'static str),
    /// A template read: each parameter recorded, a stand-in in its place.
    Collect(Vec<Use>),
    /// A template bound: each parameter's value in its place, checked
    /// to fit before (`Template::check`).
    Bind(&'t Params),
}

/// A recursive descent over the text, without tokens: what a word or a
/// `[` means depends on where it is.
struct Parser<'t> {
    text: &'t str,
    /// The byte the next read starts at.
    at: usize,
    mode: Mode<'t>,
    /// Every value, list and count read, where it stands: for a test to
    /// put parameters in their places.
    #[cfg(test)]
    literals: Vec<Literal>,
}

/// A value, a list or a count as the text writes it.
#[cfg(test)]
#[derive(Debug, Clone)]
struct Literal {
    start: usize,
    end: usize,
    place: Place,
    value: Document,
}

impl<'t> Parser<'t> {
    fn new(text: &'t str, mode: Mode<'t>) -> Self {
        Parser {
            text,
            at: 0,
            mode,
            #[cfg(test)]
            literals: Vec::new(),
        }
    }

    #[cfg(test)]
    fn literal(&mut self, start: usize, place: Place, value: &Document) {
        let end = self.at;
        let value = value.clone();
        self.literals.push(Literal {
            start,
            end,
            place,
            value,
        });
    }

    #[cfg(not(test))]
    fn literal(&mut self, _: usize, _: Place, _: &Document) {}

    /// A parameter where `place` is, if next (SPEC §163.1): its value,
    /// bound, or a stand-in while a template is read. Refused in a text
    /// read as a filter, condition or aggregate itself.
    fn parameter(&mut self, place: Place) -> Parsed<Option<Document>> {
        self.skip_space();
        let Some(after) = self.rest().strip_prefix(':') else {
            return Ok(None);
        };
        let offset = self.at;
        let len = match after.starts_with(starts_word) {
            true => after.find(|c| !in_word(c)).unwrap_or(after.len()),
            false => 0,
        };
        if len == 0 {
            return self.error("expected a parameter's name after `:`");
        }
        let name = after[..len].to_string();
        let value = match &mut self.mode {
            &mut Mode::Plain(kind) => {
                return self.error(format!(
                    "`:{name}` is a parameter: read the text as a `Template<{kind}>` and bind it"
                ));
            }
            Mode::Collect(uses) => {
                uses.push(Use {
                    name,
                    offset,
                    place,
                });
                Document::Null
            }
            // Every parameter has a value, checked before.
            Mode::Bind(params) => params.values.get(&name).cloned().unwrap_or(Document::Null),
        };
        self.at += 1 + len;
        Ok(Some(value))
    }

    /// An error if a parameter is next, where none may stand (SPEC
    /// §163.1): `what` it can't stand for.
    fn no_parameter(&mut self, what: &str) -> Parsed<()> {
        self.skip_space();
        match self.rest().starts_with(':') {
            true => self.error(format!(
                "a parameter can't stand for {what}: only for a value or a count"
            )),
            false => Ok(()),
        }
    }

    fn rest(&self) -> &'t str {
        &self.text[self.at..]
    }

    fn skip_space(&mut self) {
        self.at = self.text.len() - self.rest().trim_start().len();
    }

    fn error<T>(&self, message: impl Into<String>) -> Parsed<T> {
        self.error_at(self.at, message)
    }

    fn error_at<T>(&self, at: usize, message: impl Into<String>) -> Parsed<T> {
        Err(ParseFilterError::new(self.text, at, message))
    }

    /// An error here, past any space: `expected {what}, found` what's
    /// next — a word, a character, or the end.
    fn expected<T>(&mut self, what: &str) -> Parsed<T> {
        self.skip_space();
        let word = self.peek_word();
        let found = match self.rest().chars().next() {
            None => "the end".to_string(),
            Some(_) if !word.is_empty() => format!("`{word}`"),
            Some(c) => format!("`{c}`"),
        };
        self.error(format!("expected {what}, found {found}"))
    }

    /// Past `symbol`, after any space, if it's next.
    fn eat(&mut self, symbol: &str) -> bool {
        self.skip_space();
        let next = self.rest().starts_with(symbol);
        if next {
            self.at += symbol.len();
        }
        next
    }

    fn expect(&mut self, symbol: &str) -> Parsed<()> {
        match self.eat(symbol) {
            true => Ok(()),
            false => self.expected(&format!("`{symbol}`")),
        }
    }

    /// The word starting here, not read past: empty if none does.
    fn peek_word(&self) -> &'t str {
        let rest = self.rest();
        if !rest.starts_with(starts_word) {
            return "";
        }
        let end = rest.find(|c| !in_word(c)).unwrap_or(rest.len());
        &rest[..end]
    }

    /// The kind named next, in any case, and past it (SPEC §159.3).
    fn kind(&mut self) -> Option<ValueKind> {
        self.skip_space();
        let word = self.peek_word();
        let kind =
            (ValueKind::ALL.iter().copied()).find(|kind| word.eq_ignore_ascii_case(kind.name()))?;
        self.at += word.len();
        Some(kind)
    }

    /// Past `keyword`, in any case, if it's the next word.
    fn keyword(&mut self, keyword: &str) -> bool {
        self.skip_space();
        let word = self.peek_word();
        let next = word.eq_ignore_ascii_case(keyword);
        if next {
            self.at += word.len();
        }
        next
    }

    fn expect_keyword(&mut self, keyword: &str) -> Parsed<()> {
        match self.keyword(keyword) {
            true => Ok(()),
            false => self.expected(&format!("`{keyword}`")),
        }
    }

    /// Whether the next word is `name` and a `(` follows it: a function,
    /// where a field of that name would be compared.
    fn at_function(&mut self, name: &str) -> bool {
        self.skip_space();
        let word = self.peek_word();
        word.eq_ignore_ascii_case(name) && self.rest()[word.len()..].trim_start().starts_with('(')
    }

    fn end(&mut self) -> Parsed<()> {
        self.skip_space();
        match self.rest().is_empty() {
            true => Ok(()),
            false => self.expected("the end"),
        }
    }

    /// `[select (paths | *) [except paths]] [where] [condition] [order by
    /// keys] [limit n] [offset n]` (SPEC §111.1, §143). `except` means
    /// something only after `select`'s paths or `*`, where a field can't
    /// be, so it isn't reserved.
    fn filter(&mut self) -> Parsed<Filter> {
        let mut filter = Filter::new();
        let selects = self.keyword("select");
        if selects {
            if !self.eat("*") {
                filter.select = Some(self.paths()?);
            }
            if self.keyword("except") {
                filter.except = self.paths()?;
            }
        }
        let condition = match self.keyword("where") {
            true => Some(self.condition()?),
            false if self.at_clause_end() => None,
            false if selects => {
                return self.expected("`where` before the condition");
            }
            false => Some(self.condition()?),
        };
        filter.conditions = match condition {
            // `a and b`: each its own, as `Filter::and` adds them. A
            // lone `true` stays, so that it prints as it was written.
            Some(Condition::All(conditions)) if conditions.len() >= 2 => conditions,
            Some(condition) => vec![condition],
            None => Vec::new(),
        };
        if self.keyword("order") {
            self.expect_keyword("by")?;
            filter.sort = self.sort_keys()?;
        }
        if self.keyword("limit") {
            filter.limit = Some(self.count()?);
        }
        if self.keyword("offset") {
            filter.skip = self.count()?;
        }
        filter.hint = self.hint()?;
        Ok(filter)
    }

    /// The keys after `order by`, each `asc` or `desc`, between commas.
    fn sort_keys(&mut self) -> Parsed<Vec<Sort>> {
        let mut keys = Vec::new();
        loop {
            // What `Display` writes of a `Filter::sort_by_key` (SPEC §154).
            if self.at_function("key") {
                return self.error(
                    "`key(…)` is a closure in code, which has no text: build the filter in code",
                );
            }
            let Field { path, fold } = self.field()?;
            let order = match self.keyword("desc") {
                true => SortOrder::Desc,
                false => {
                    self.keyword("asc");
                    SortOrder::Asc
                }
            };
            keys.push(Sort {
                field: path,
                fold,
                order,
            });
            if !self.eat(",") {
                return Ok(keys);
            }
        }
    }

    /// An aggregate's text (SPEC §157), as `FromStr for Aggregate` says.
    fn aggregate(&mut self) -> Parsed<Aggregate> {
        let mut aggregate = Aggregate::new();
        // One window of all, one per group, either first (SPEC §174).
        while self.keyword("window") {
            let start = self.at;
            let path = self.path()?;
            self.skip_space();
            let size_at = self.at;
            let size = self.window_size()?;
            if self.keyword("per") {
                self.expect_keyword("group")?;
                if aggregate.per_group.is_some() {
                    return self.error_at(start, "two windows per group");
                }
                aggregate.per_group = Some(GroupWindow { path, size });
                continue;
            }
            match size {
                // The newest ten of all are the filter's sort and limit.
                Size::Count(_) if self.text[size_at..].starts_with(':') => {
                    return self.error_at(
                        size_at,
                        "a parameter can't stand for a duration: only for a value or a \
                         count, as a window per group's",
                    );
                }
                Size::Count(_) => {
                    return self.expected(
                        "a unit after the number: ns, us, ms, s, m, h or d; or `per group` \
                         after a count",
                    );
                }
                Size::Time(_) if aggregate.window.is_some() => {
                    return self.error_at(start, "two windows of all");
                }
                Size::Time(duration) => aggregate.window = Some(Window { path, duration }),
            }
        }
        if self.keyword("unwind") {
            aggregate.unwind = self.paths()?;
        }
        if self.at_column() {
            loop {
                aggregate.columns.push(self.column()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        if self.keyword("group") {
            self.expect_keyword("by")?;
            loop {
                let (path, cut) = self.group_field()?;
                aggregate.group_by.push(path);
                aggregate.cuts.push(cut);
                if !self.eat(",") {
                    break;
                }
            }
        }
        if self.keyword("having") {
            aggregate.rows.conditions = match self.condition()? {
                Condition::All(conditions) if conditions.len() >= 2 => conditions,
                condition => vec![condition],
            };
        }
        if self.keyword("order") {
            self.expect_keyword("by")?;
            aggregate.rows.sort = self.sort_keys()?;
        }
        if self.keyword("limit") {
            aggregate.rows.limit = Some(self.count()?);
        }
        if self.keyword("offset") {
            aggregate.rows.skip = self.count()?;
        }
        Ok(aggregate)
    }

    /// Whether a column starts here: a column's function and its `(`.
    fn at_column(&mut self) -> bool {
        COLUMNS.iter().any(|(name, _)| self.at_function(name))
    }

    /// `count()`, `sum(p)` and the rest, then `filter (where …)` if any,
    /// then `as <name>`.
    fn column(&mut self) -> Parsed<Column> {
        self.skip_space();
        let word = self.peek_word();
        let Some(&(_, kind)) = (COLUMNS.iter())
            .find(|(name, _)| word.eq_ignore_ascii_case(name) && self.at_function(name))
        else {
            return self.expected(
                "a column: count(), sum(…), min(…), max(…), avg(…), count(distinct …), first(…) or last(…)",
            );
        };
        self.at += word.len();
        self.expect("(")?;
        let (kind, path) = match kind {
            Kind::Count if self.keyword("distinct") => (Kind::CountDistinct, Some(self.path()?)),
            Kind::Count => {
                if !self.eat("*") && !self.rest().trim_start().starts_with(')') {
                    return self.error(
                        "count() takes no path: it counts the documents. Those with a value \
                         at a path: count() filter (where exists(p)); different values: \
                         count(distinct p)",
                    );
                }
                (Kind::Count, None)
            }
            kind => (kind, Some(self.path()?)),
        };
        let by = match kind {
            Kind::First | Kind::Last if self.keyword("order") => {
                self.expect_keyword("by")?;
                Some(self.path()?)
            }
            _ => None,
        };
        self.expect(")")?;
        let condition = match self.keyword("filter") {
            true => {
                self.expect("(")?;
                self.expect_keyword("where")?;
                let condition = self.condition()?;
                self.expect(")")?;
                Some(condition)
            }
            false => None,
        };
        if !self.keyword("as") {
            return self.expected("`as` and the column's name");
        }
        let name = self.path()?;
        Ok(Column {
            name,
            kind,
            path,
            condition,
            by,
        })
    }

    /// A window's size (SPEC §174): a duration, or a count, a number
    /// without a unit or a parameter.
    fn window_size(&mut self) -> Parsed<Size> {
        self.skip_space();
        if self.rest().starts_with(':') {
            return Ok(Size::Count(self.count()?));
        }
        let start = self.at;
        let n = self.count()?;
        match self.unit_after(start, n)? {
            Some(duration) => Ok(Size::Time(duration)),
            None => Ok(Size::Count(n)),
        }
    }

    /// A group field: a path, `trunc(path, unit)` or `date(path)` (SPEC
    /// §210). A field named `trunc` or `date` is a path where no `(`
    /// follows it.
    fn group_field(&mut self) -> Parsed<(String, Option<Cut>)> {
        if self.at_function("trunc") {
            self.keyword("trunc");
            self.expect("(")?;
            let path = self.path()?;
            self.expect(",")?;
            let unit = self.trunc_unit()?;
            self.expect(")")?;
            return Ok((path, Some(Cut::Trunc(unit))));
        }
        if self.at_function("date") {
            self.keyword("date");
            self.expect("(")?;
            let path = self.path()?;
            self.expect(")")?;
            return Ok((path, Some(Cut::Date)));
        }
        Ok((self.path()?, None))
    }

    /// `trunc`'s unit: a duration, as a window's (`15m`), or `week`,
    /// `month` or `year` (SPEC §210).
    fn trunc_unit(&mut self) -> Parsed<Trunc> {
        for (word, unit) in [
            ("week", Trunc::Week),
            ("month", Trunc::Month),
            ("year", Trunc::Year),
        ] {
            if self.keyword(word) {
                return Ok(unit);
            }
        }
        self.skip_space();
        let start = self.at;
        if self.rest().starts_with(':') {
            return self.error("a parameter can't stand for a unit");
        }
        if !self.rest().starts_with(|c: char| c.is_ascii_digit()) {
            return self.expected("a duration such as `1m`, or `week`, `month` or `year`");
        }
        let n = self.count()?;
        match self.unit_after(start, n)? {
            Some(duration) if duration.is_zero() => {
                self.error_at(start, "a duration of zero cuts nothing")
            }
            Some(duration) => Ok(Trunc::Every(duration)),
            None => self.expected("a unit after the number: ns, us, ms, s, m, h or d"),
        }
    }

    /// The duration of `n` and the unit next, if one is: `5m` (SPEC
    /// §157).
    fn unit_after(&mut self, start: usize, n: usize) -> Parsed<Option<Duration>> {
        let rest = self.rest();
        let Some(&(unit, nanos)) = (UNITS.iter())
            .filter(|(unit, _)| rest.starts_with(unit))
            .max_by_key(|(unit, _)| unit.len())
            .filter(|(unit, _)| !rest[unit.len()..].starts_with(in_word))
        else {
            return Ok(None);
        };
        self.at += unit.len();
        match (n as u128).checked_mul(nanos) {
            Some(total) if total <= u64::MAX as u128 * 1_000_000_000 => {
                let secs = (total / 1_000_000_000) as u64;
                Ok(Some(Duration::new(secs, (total % 1_000_000_000) as u32)))
            }
            _ => self.error_at(start, "the duration is too long"),
        }
    }

    /// Whether `use index` or `use no index` is next (SPEC §132.4): two
    /// words, so that a field named `use` stays free.
    fn at_hint(&mut self) -> bool {
        let start = self.at;
        let hint = self.keyword("use") && (self.keyword("index") || self.keyword("no"));
        self.at = start;
        hint
    }

    /// A path, or one in a fold (SPEC §214.1): `nocase(name)`,
    /// `noaccent(name)`. A field named `nocase` is a path where no `(`
    /// follows it.
    fn field(&mut self) -> Parsed<Field> {
        for fold in [Fold::Case, Fold::Accent] {
            if self.at_function(fold.name()) {
                self.keyword(fold.name());
                self.expect("(")?;
                let path = self.path()?;
                self.expect(")")?;
                return Ok(Field {
                    path,
                    fold: Some(fold),
                });
            }
        }
        Ok(self.path()?.into())
    }

    /// The comparison after a field in a fold (SPEC §214.3): the
    /// operators that compare text, `in` among them.
    fn folded(&mut self, field: Field) -> Parsed<Condition> {
        if self.keyword("in") {
            return self.list(field);
        }
        let start = self.at;
        if self.keyword("not") {
            if self.keyword("in") {
                return Ok(Condition::Not(Box::new(self.list(field)?)));
            }
            self.at = start;
        }
        if let Some(op) = self.op() {
            return Ok(Condition::compare(field, op, self.value()?));
        }
        let name = field.fold.map_or("", Fold::name);
        for (word, instead) in [
            ("matches", "a regex ignores case by itself, with `(?i)`"),
            ("is", "it asks nothing about text"),
            ("has", "put the fold inside: `tags has (nocase(@) = …)`"),
        ] {
            let at = self.at;
            if self.keyword(word) {
                return self.error_at(
                    at,
                    format!("`{word}` takes the field without `{name}(…)`: {instead}"),
                );
            }
        }
        self.expected("a comparison (=, !=, <, <=, >, >=, contains, starts with, in)")
    }

    /// `use index <fields>` or `use no index`, if next: `use_index` and
    /// `no_index` (SPEC §132.4). The fields as an index is named, one
    /// path or several in parentheses: `use index (status, created)`.
    fn hint(&mut self) -> Parsed<Option<Hint>> {
        if !self.at_hint() {
            return Ok(None);
        }
        self.keyword("use");
        if self.keyword("no") {
            self.expect_keyword("index")?;
            return Ok(Some(Hint::NoIndex));
        }
        self.keyword("index");
        if !self.eat("(") {
            return Ok(Some(Hint::Index(vec![self.field()?])));
        }
        let mut fields = vec![self.field()?];
        while self.eat(",") {
            fields.push(self.field()?);
        }
        self.expect(")")?;
        Ok(Some(Hint::Index(fields)))
    }

    /// Nothing but the clauses after a condition left: no condition.
    /// Paths, one or more, between commas.
    fn paths(&mut self) -> Parsed<Vec<String>> {
        let mut paths = vec![self.path()?];
        while self.eat(",") {
            paths.push(self.path()?);
        }
        Ok(paths)
    }

    fn at_clause_end(&mut self) -> bool {
        self.skip_space();
        let word = self.peek_word();
        self.rest().is_empty()
            || ["order", "limit", "offset"]
                .iter()
                .any(|k| word.eq_ignore_ascii_case(k))
            || self.at_hint()
    }

    /// `or` binds least, then `and`, then `not` (SPEC §111.2).
    fn condition(&mut self) -> Parsed<Condition> {
        let mut any = vec![self.and()?];
        while self.keyword("or") {
            any.push(self.and()?);
        }
        Ok(one_or(any, Condition::Any))
    }

    fn and(&mut self) -> Parsed<Condition> {
        let mut all = vec![self.not()?];
        while self.keyword("and") {
            all.push(self.not()?);
        }
        Ok(one_or(all, Condition::All))
    }

    fn not(&mut self) -> Parsed<Condition> {
        match self.keyword("not") {
            true => Ok(Condition::Not(Box::new(self.not()?))),
            false => self.atom(),
        }
    }

    fn atom(&mut self) -> Parsed<Condition> {
        if self.eat("(") {
            let condition = self.condition()?;
            self.expect(")")?;
            return Ok(condition);
        }
        if self.keyword("true") {
            return Ok(Condition::All(Vec::new()));
        }
        if self.keyword("false") {
            return Ok(Condition::Any(Vec::new()));
        }
        if self.at_function("exists") {
            self.keyword("exists");
            self.expect("(")?;
            let field = self.path()?;
            self.expect(")")?;
            return Ok(Condition::Exists { field });
        }
        // What `Display` writes of a `Condition::custom` (SPEC §136.5).
        if self.at_function("custom") {
            return self.error(
                "`custom(…)` is a closure in code, which has no text: build the filter in code",
            );
        }
        if self.at_function("size") {
            self.keyword("size");
            self.expect("(")?;
            let field = self.path()?;
            self.expect(")")?;
            let Some(op) = self.op() else {
                return self.expected("a comparison after `size(…)`");
            };
            let size = self.count()?;
            return Ok(Condition::Size { field, op, size });
        }
        let field = self.field()?;
        if field.fold.is_some() {
            return self.folded(field);
        }
        let field = field.path;
        if self.keyword("is") {
            let not = self.keyword("not");
            if self.keyword("null") {
                let op = if not { Op::Ne } else { Op::Eq };
                let value = Document::Null;
                return Ok(Condition::Compare { field, op, value });
            }
            // A kind (SPEC §159.3), `is not` its NOT.
            let Some(kind) = self.kind() else {
                return self.expected(
                    "`null` or a kind (bool, int, float, number, string, binary, array, object, id, datetime, date, time)",
                );
            };
            let is = Condition::IsKind { field, kind };
            return Ok(match not {
                true => Condition::Not(Box::new(is)),
                false => is,
            });
        }
        if self.keyword("in") {
            return self.list(field.into());
        }
        if self.keyword("not") {
            self.expect_keyword("in")?;
            return Ok(Condition::Not(Box::new(self.list(field.into())?)));
        }
        if self.keyword("has") {
            self.expect("(")?;
            let condition = Box::new(self.condition()?);
            self.expect(")")?;
            return Ok(Condition::ElemMatch { field, condition });
        }
        if self.keyword("matches") {
            return self.pattern(field);
        }
        let Some(op) = self.op() else {
            return self.expected(
                "a comparison (=, !=, <, <=, >, >=, contains, starts with, matches, is null, in, has)",
            );
        };
        self.skip_space();
        let start = self.at;
        if self.keyword("now") {
            if !matches!(op, Op::Lt | Op::Lte | Op::Gt | Op::Gte) {
                return self.error_at(
                    start,
                    format!(
                        "`{}` against `now` holds for a nanosecond at most: compare with <, <=, > or >=",
                        op_text(&op)
                    ),
                );
            }
            let offset = self.offset()?;
            return Ok(Condition::AgainstNow { field, op, offset });
        }
        let value = self.value()?;
        Ok(Condition::Compare { field, op, value })
    }

    /// What may follow `now` (SPEC §203): `- 10m`, `+ 1h`, or nothing.
    /// The duration is written out, a number and its unit, as a window's
    /// is (§157); a parameter isn't one.
    fn offset(&mut self) -> Parsed<Offset> {
        let later = match () {
            _ if self.eat("-") => false,
            _ if self.eat("+") => true,
            _ => return Ok(Offset::NONE),
        };
        self.skip_space();
        let start = self.at;
        let rest = self.rest();
        let len = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if len == 0 {
            return self.expected("a duration after `now`, like 10m");
        }
        let n: usize = rest[..len]
            .parse()
            .or_else(|_| self.error(format!("`{}` is too large", &rest[..len])))?;
        self.at += len;
        let Some(duration) = self.unit_after(start, n)? else {
            return self.expected("a unit after the number (d, h, m, s, ms, us, ns)");
        };
        Ok(match later {
            true => Offset::after(duration),
            false => Offset::before(duration),
        })
    }

    /// A regex after `matches` (SPEC §169): a string, or a parameter whose
    /// value is one, compiled here; one that doesn't compile is a
    /// mistake at the string.
    #[cfg(feature = "regex")]
    fn pattern(&mut self, field: String) -> Parsed<Condition> {
        use crate::query::Regex;
        if let Some(value) = self.parameter(Place::Pattern)? {
            let regex = match (&self.mode, value) {
                // Checked to compile before (`Template::check`).
                (Mode::Bind(_), Document::String(pattern)) => {
                    Regex::new(&pattern).expect("a pattern checked at bind")
                }
                // A stand-in, while a template is read.
                _ => Regex::new("").expect("the empty pattern"),
            };
            return Ok(Condition::regex(field, regex));
        }
        self.skip_space();
        let start = self.at;
        let value = self.value_here()?;
        self.literal(start, Place::Pattern, &value);
        let Document::String(pattern) = value else {
            return self.error_at(start, r#"a regex is a string, like "time-?out""#);
        };
        match Regex::new(&pattern) {
            Ok(regex) => Ok(Condition::regex(field, regex)),
            Err(e) => self.error_at(start, e.to_string()),
        }
    }

    /// `matches` in a build without the `regex` feature (SPEC §169.5).
    #[cfg(not(feature = "regex"))]
    fn pattern(&mut self, _field: String) -> Parsed<Condition> {
        self.error(
            "`matches` takes a regex, and this build of trunkdb is without its `regex` feature",
        )
    }

    /// `(value, …)` after `in` (SPEC §115): an `eq` of `field` per value,
    /// as `Condition::is_in` makes them.
    fn list(&mut self, field: Field) -> Parsed<Condition> {
        // `in :list`, the whole list (SPEC §163.1).
        if let Some(list) = self.parameter(Place::List)? {
            let values = match list {
                Document::Array(values) => values,
                _ => Vec::new(),
            };
            return Ok(Condition::is_in(field, values));
        }
        self.skip_space();
        let start = self.at;
        self.expect("(")?;
        let mut values = Vec::new();
        if !self.eat(")") {
            loop {
                values.push(self.value()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
        }
        self.literal(start, Place::List, &Document::Array(values.clone()));
        Ok(Condition::is_in(field, values))
    }

    fn op(&mut self) -> Option<Op> {
        self.skip_space();
        let symbols = [
            ("<=", Op::Lte),
            (">=", Op::Gte),
            ("!=", Op::Ne),
            ("<>", Op::Ne),
            ("=", Op::Eq),
            ("<", Op::Lt),
            (">", Op::Gt),
        ];
        for (symbol, op) in symbols {
            if self.rest().starts_with(symbol) {
                self.at += symbol.len();
                return Some(op);
            }
        }
        if self.keyword("contains") {
            return Some(Op::Contains);
        }
        // Two words (SPEC §158.3): `starts` alone is no operator.
        let before = self.at;
        if self.keyword("starts") {
            if self.keyword("with") {
                return Some(Op::StartsWith);
            }
            self.at = before;
        }
        None
    }

    /// A field path (SPEC §111.3): names, bare or in backticks, joined by
    /// `.`, each followed by any number of `[*]`; or `@`, the empty
    /// path, which inside `has` is the element itself.
    fn path(&mut self) -> Parsed<String> {
        self.skip_space();
        if self.rest().starts_with('@') {
            self.at += 1;
            if self.rest().starts_with(['.', '[']) {
                return self
                    .error("`@` is the element itself: a field of it is named without `@.`");
            }
            return Ok(String::new());
        }
        let mut path = String::new();
        loop {
            self.name(&mut path)?;
            while self.rest().starts_with("[*]") {
                path.push_str("[*]");
                self.at += 3;
            }
            if !self.rest().starts_with('.') {
                return Ok(path);
            }
            path.push('.');
            self.at += 1;
        }
    }

    /// One name of a path, onto `path`.
    fn name(&mut self, path: &mut String) -> Parsed<()> {
        self.no_parameter("a field")?;
        if self.rest().starts_with('`') {
            let start = self.at;
            self.at += 1;
            loop {
                let rest = self.rest();
                let Some(tick) = rest.find('`') else {
                    return self.error_at(start, "a name in backticks isn't closed");
                };
                path.push_str(&rest[..tick]);
                self.at += tick + 1;
                // A doubled backtick is one in the name.
                match self.rest().starts_with('`') {
                    true => {
                        path.push('`');
                        self.at += 1;
                    }
                    false => return Ok(()),
                }
            }
        }
        let word = self.peek_word();
        if word.is_empty() {
            return self.expected("a field");
        }
        if is_reserved(word) {
            return self.error(format!(
                "expected a field, found the keyword `{word}`; a field of that name is written `` `{word}` ``"
            ));
        }
        path.push_str(word);
        self.at += word.len();
        Ok(())
    }

    /// A value (SPEC §111.4): JSON, tags and all, as `Document` reads it
    /// (§71), or `id("…")`, `datetime("…")`, `date("…")` or `time("…")`
    /// (§173).
    fn value(&mut self) -> Parsed<Document> {
        self.skip_space();
        let start = self.at;
        let value = self.value_here()?;
        self.literal(start, Place::Value, &value);
        Ok(value)
    }

    fn value_here(&mut self) -> Parsed<Document> {
        let start = self.at;
        let rest = self.rest();
        let len = match rest.chars().next() {
            Some(':') => {
                let value = self.parameter(Place::Value)?;
                return Ok(value.unwrap_or(Document::Null));
            }
            Some('"') => string_len(rest),
            Some('[' | '{') => nested_len(rest),
            Some(c) if c == '-' || c.is_ascii_digit() => Some(number_len(rest)),
            _ => {
                return self.word_value();
            }
        };
        let Some(len) = len else {
            return self.error("a value isn't closed");
        };
        self.at += len;
        rest[..len]
            .parse()
            .or_else(|e| self.error_at(start, format!("not a value: {e}")))
    }

    fn word_value(&mut self) -> Parsed<Document> {
        if self.keyword("true") {
            return Ok(Document::Bool(true));
        }
        if self.keyword("false") {
            return Ok(Document::Bool(false));
        }
        if self.keyword("null") {
            return Ok(Document::Null);
        }
        if self.at_function("id") {
            self.keyword("id");
            let (start, text) = self.argument()?;
            return match text.parse::<DocId>() {
                Ok(id) => Ok(Document::Id(id)),
                Err(e) => self.error_at(start, format!("not an id: {e}")),
            };
        }
        if self.at_function("datetime") {
            self.keyword("datetime");
            let (start, text) = self.argument()?;
            return match text.parse::<DateTime>() {
                Ok(time) => Ok(Document::DateTime(time)),
                Err(e) => self.error_at(start, format!("not a date-time: {e}")),
            };
        }
        // A date alone, or a date and a time as `date` read them before
        // `datetime` (SPEC §173): the text says which.
        if self.at_function("date") {
            self.keyword("date");
            let (start, text) = self.argument()?;
            if let Ok(day) = text.parse::<Date>() {
                return Ok(Document::Date(day));
            }
            return match text.parse::<DateTime>() {
                Ok(time) => Ok(Document::DateTime(time)),
                Err(_) => self.error_at(
                    start,
                    format!("not a date: {text:?} is neither a date like \"2026-09-27\" nor a date and time"),
                ),
            };
        }
        if self.at_function("time") {
            self.keyword("time");
            let (start, text) = self.argument()?;
            return match text.parse::<Time>() {
                Ok(time) => Ok(Document::Time(time)),
                Err(e) => self.error_at(start, format!("not a time of day: {e}")),
            };
        }
        self.expected("a value")
    }

    /// `("…")`, the string inside, and where it starts.
    fn argument(&mut self) -> Parsed<(usize, String)> {
        self.expect("(")?;
        self.no_parameter("the text inside `id(…)`, `date(…)` and the like: its value is the id or date itself, `_id = :id`")?;
        self.skip_space();
        let start = self.at;
        let Some(len) = self
            .rest()
            .starts_with('"')
            .then(|| string_len(self.rest()))
            .flatten()
        else {
            return self.expected("a string");
        };
        let text = serde_json::from_str(&self.rest()[..len])
            .or_else(|e| self.error_at(start, format!("not a string: {e}")))?;
        self.at += len;
        self.expect(")")?;
        Ok((start, text))
    }

    /// A count: `limit`, `offset`, `size`.
    fn count(&mut self) -> Parsed<usize> {
        if let Some(n) = self.parameter(Place::Count)? {
            return Ok(count_of(&n).unwrap_or(0));
        }
        self.skip_space();
        let start = self.at;
        let rest = self.rest();
        let len = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if len == 0 {
            return self.expected("a number");
        }
        let n: usize = rest[..len]
            .parse()
            .or_else(|_| self.error(format!("`{}` is too large", &rest[..len])))?;
        self.at += len;
        if let Ok(whole) = i64::try_from(n) {
            self.literal(start, Place::Count, &Document::Int(whole));
        }
        Ok(n)
    }
}

/// An aggregate as text (SPEC §157), which reads back to the same one:
/// each clause in its order, a column's function and its name.
impl fmt::Display for Aggregate {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut gap = "";
        if let Some(window) = &self.window {
            f.write_str("window ")?;
            write_path(f, &window.path)?;
            write!(f, " {}", DurationText(window.duration))?;
            gap = " ";
        }
        if let Some(window) = &self.per_group {
            write!(f, "{gap}window ")?;
            write_path(f, &window.path)?;
            match window.size {
                Size::Time(duration) => write!(f, " {} per group", DurationText(duration))?,
                Size::Count(n) => write!(f, " {n} per group")?,
            }
            gap = " ";
        }
        if !self.unwind.is_empty() {
            write!(f, "{gap}unwind ")?;
            write_list(f, &self.unwind, |f, path| write_path(f, path))?;
            gap = " ";
        }
        if !self.columns.is_empty() {
            f.write_str(gap)?;
            write_list(f, &self.columns, write_column)?;
            gap = " ";
        }
        if !self.group_by.is_empty() {
            write!(f, "{gap}group by ")?;
            for (i, path) in self.group_by.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                match self.cut(i) {
                    None => write_path(f, path)?,
                    Some(Cut::Date) => {
                        f.write_str("date(")?;
                        write_path(f, path)?;
                        f.write_str(")")?;
                    }
                    Some(Cut::Trunc(unit)) => {
                        f.write_str("trunc(")?;
                        write_path(f, path)?;
                        match unit {
                            Trunc::Every(duration) => write!(f, ", {})", DurationText(duration))?,
                            Trunc::Week => f.write_str(", week)")?,
                            Trunc::Month => f.write_str(", month)")?,
                            Trunc::Year => f.write_str(", year)")?,
                        }
                    }
                }
            }
            gap = " ";
        }
        let rows = &self.rows;
        if !rows.conditions.is_empty() {
            write!(f, "{gap}having ")?;
            match rows.conditions.as_slice() {
                [one] => write_condition(f, one, OR)?,
                all => {
                    for (i, condition) in all.iter().enumerate() {
                        if i > 0 {
                            f.write_str(" and ")?;
                        }
                        write_condition(f, condition, NOT)?;
                    }
                }
            }
            gap = " ";
        }
        if !rows.sort.is_empty() {
            write!(f, "{gap}order by ")?;
            write_list(f, &rows.sort, |f, sort| {
                write_field(f, &sort.field, sort.fold)?;
                match sort.order {
                    SortOrder::Asc => Ok(()),
                    SortOrder::Desc => f.write_str(" desc"),
                }
            })?;
            gap = " ";
        }
        if let Some(limit) = rows.limit {
            write!(f, "{gap}limit {limit}")?;
            gap = " ";
        }
        if rows.skip > 0 {
            write!(f, "{gap}offset {}", rows.skip)?;
        }
        Ok(())
    }
}

/// One column: its function, `filter (where …)`, `as` its name.
fn write_column(f: &mut Formatter<'_>, column: &Column) -> fmt::Result {
    let function = match column.kind {
        Kind::Count | Kind::CountDistinct => "count",
        Kind::Sum => "sum",
        Kind::Min => "min",
        Kind::Max => "max",
        Kind::Avg => "avg",
        Kind::First => "first",
        Kind::Last => "last",
    };
    write!(f, "{function}(")?;
    if column.kind == Kind::CountDistinct {
        f.write_str("distinct ")?;
    }
    if let Some(path) = &column.path {
        write_path(f, path)?;
    }
    if let Some(by) = &column.by {
        f.write_str(" order by ")?;
        write_path(f, by)?;
    }
    f.write_char(')')?;
    if let Some(condition) = &column.condition {
        f.write_str(" filter (where ")?;
        write_condition(f, condition, OR)?;
        f.write_char(')')?;
    }
    f.write_str(" as ")?;
    write_path(f, &column.name)
}

/// A duration as the parser reads it: the longest unit it is a whole
/// number of, `300s` as `5m`.
struct DurationText(Duration);

impl fmt::Display for DurationText {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let nanos = self.0.as_nanos();
        let (unit, size) = (UNITS.iter())
            .find(|(_, size)| nanos.is_multiple_of(*size))
            .expect("every duration is whole nanoseconds");
        match nanos {
            0 => f.write_str("0s"),
            _ => write!(f, "{}{unit}", nanos / size),
        }
    }
}

/// The functions an aggregate's column is (SPEC §157); `count`'s
/// `distinct` makes it `count_distinct`.
const COLUMNS: [(&str, Kind); 7] = [
    ("count", Kind::Count),
    ("sum", Kind::Sum),
    ("min", Kind::Min),
    ("max", Kind::Max),
    ("avg", Kind::Avg),
    ("first", Kind::First),
    ("last", Kind::Last),
];

/// A duration's units and their length in nanoseconds, longest first:
/// `Display` writes the longest that is whole.
const UNITS: [(&str, u128); 7] = [
    ("d", 86_400_000_000_000),
    ("h", 3_600_000_000_000),
    ("m", 60_000_000_000),
    ("s", 1_000_000_000),
    ("ms", 1_000_000),
    ("us", 1_000),
    ("ns", 1),
];

fn one_or(mut conditions: Vec<Condition>, many: fn(Vec<Condition>) -> Condition) -> Condition {
    match conditions.len() {
        1 => conditions.pop().expect("one"),
        _ => many(conditions),
    }
}

fn starts_word(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_reserved(word: &str) -> bool {
    RESERVED.iter().any(|r| word.eq_ignore_ascii_case(r))
}

/// The length of the JSON string `text` starts with, quotes included;
/// `None` if it isn't closed.
fn string_len(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, b) in text.bytes().enumerate().skip(1) {
        match b {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// The length of the JSON array or object `text` starts with, as far as
/// its brackets go; whether it's JSON is for the parse to say.
fn nested_len(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = 0;
    while at < text.len() {
        match text.as_bytes()[at] {
            b'"' => at += string_len(&text[at..])? - 1,
            b'[' | b'{' => depth += 1,
            b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The length of the number `text` starts with, as far as its characters
/// go; whether it's a number is for the parse to say.
fn number_len(text: &str) -> usize {
    text.find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')))
        .unwrap_or(text.len())
}

/// How tightly each form binds, to know where parentheses are needed.
const OR: u8 = 1;
const AND: u8 = 2;
const NOT: u8 = 3;
const ATOM: u8 = 4;

/// A filter as text (SPEC §111.6), which reads back as the same query.
impl fmt::Display for Filter {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut gap = "";
        let selects = self.select.is_some() || !self.except.is_empty();
        if selects {
            f.write_str("select ")?;
            match self.select.as_deref() {
                None => f.write_str("*")?,
                // Only `_id`, which `select` hands out anyway (§106).
                Some([]) => f.write_str("_id")?,
                Some(paths) => write_list(f, paths, |f, path| write_path(f, path))?,
            }
            if !self.except.is_empty() {
                f.write_str(" except ")?;
                write_list(f, &self.except, |f, path| write_path(f, path))?;
            }
            gap = " ";
        }
        if !self.conditions.is_empty() {
            f.write_str(gap)?;
            if selects {
                f.write_str("where ")?;
            }
            match self.conditions.as_slice() {
                [one] => write_condition(f, one, OR)?,
                all => {
                    for (i, condition) in all.iter().enumerate() {
                        if i > 0 {
                            f.write_str(" and ")?;
                        }
                        write_condition(f, condition, NOT)?;
                    }
                }
            }
            gap = " ";
        }
        if self.sorted() {
            write!(f, "{gap}order by ")?;
            // What the parser refuses (SPEC §154): a closure has no text.
            if let Some(by_key) = &self.by_key {
                f.write_str("key(")?;
                write_list(f, by_key.fields(), |f, path| write_path(f, path))?;
                f.write_char(')')?;
                if by_key.order() == SortOrder::Desc {
                    f.write_str(" desc")?;
                }
                if !self.sort.is_empty() {
                    f.write_str(", ")?;
                }
            }
            write_list(f, &self.sort, |f, sort| {
                write_field(f, &sort.field, sort.fold)?;
                match sort.order {
                    SortOrder::Asc => Ok(()),
                    SortOrder::Desc => f.write_str(" desc"),
                }
            })?;
            gap = " ";
        }
        if let Some(limit) = self.limit {
            write!(f, "{gap}limit {limit}")?;
            gap = " ";
        }
        if self.skip > 0 {
            write!(f, "{gap}offset {}", self.skip)?;
            gap = " ";
        }
        match &self.hint {
            None => {}
            Some(Hint::NoIndex) => write!(f, "{gap}use no index")?,
            Some(Hint::Index(fields)) => {
                write!(f, "{gap}use index ")?;
                match &fields[..] {
                    [one] => write_field(f, &one.path, one.fold)?,
                    several => {
                        f.write_char('(')?;
                        write_list(f, several, |f, one| write_field(f, &one.path, one.fold))?;
                        f.write_char(')')?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A condition as text (SPEC §111.6), which reads back as the same one.
impl fmt::Display for Condition {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write_condition(f, self, OR)
    }
}

fn write_list<T>(
    f: &mut Formatter<'_>,
    items: &[T],
    mut write: impl FnMut(&mut Formatter<'_>, &T) -> fmt::Result,
) -> fmt::Result {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write(f, item)?;
    }
    Ok(())
}

/// `condition`, in parentheses if it binds less tightly than `least`.
fn write_condition(f: &mut Formatter<'_>, condition: &Condition, least: u8) -> fmt::Result {
    // An OR of `eq`s of one field is `in`, and its NOT `not in` (SPEC
    // §115): one comparison each, needing no parentheses.
    if let Some((field, fold, values)) = in_list(condition) {
        return write_in(f, field, fold, " in (", &values);
    }
    if let Condition::Not(inner) = condition
        && let Some((field, fold, values)) = in_list(only(inner))
    {
        return write_in(f, field, fold, " not in (", &values);
    }
    // A kind's NOT is `is not` (SPEC §159.3), as a stored null's is.
    if let Condition::Not(inner) = condition
        && let Condition::IsKind { field, kind } = only(inner)
    {
        write_path(f, field)?;
        return write!(f, " is not {}", kind.name());
    }
    let binds = match condition {
        Condition::Any(any) if any.len() >= 2 => OR,
        Condition::All(all) if all.len() >= 2 => AND,
        Condition::Any(one) | Condition::All(one) if one.len() == 1 => {
            return write_condition(f, &one[0], least);
        }
        Condition::Not(_) => NOT,
        _ => ATOM,
    };
    if binds < least {
        f.write_char('(')?;
    }
    match condition {
        Condition::Compare { field, op, value } => {
            write_path(f, field)?;
            match (op, value) {
                (Op::Eq, Document::Null) => f.write_str(" is null")?,
                (Op::Ne, Document::Null) => f.write_str(" is not null")?,
                _ => {
                    write!(f, " {} ", op_text(op))?;
                    write_value(f, value)?;
                }
            }
        }
        // Never `is null`, which the parser refuses after a fold.
        Condition::Folded {
            field,
            fold,
            op,
            value,
        } => {
            write_field(f, field, Some(*fold))?;
            write!(f, " {} ", op_text(op))?;
            write_value(f, value)?;
        }
        Condition::IsKind { field, kind } => {
            write_path(f, field)?;
            write!(f, " is {}", kind.name())?;
        }
        Condition::AgainstNow { field, op, offset } => {
            write_path(f, field)?;
            write!(f, " {} now", op_text(op))?;
            if !offset.duration().is_zero() {
                let sign = if offset.is_after() { '+' } else { '-' };
                write!(f, " {sign} {}", DurationText(offset.duration()))?;
            }
        }
        #[cfg(feature = "regex")]
        Condition::Regex { field, regex } => {
            write_path(f, field)?;
            f.write_str(" matches ")?;
            write_value(f, &Document::String(regex.as_str().to_string()))?;
        }
        Condition::Exists { field } => {
            f.write_str("exists(")?;
            write_path(f, field)?;
            f.write_char(')')?;
        }
        Condition::Size { field, op, size } => {
            f.write_str("size(")?;
            write_path(f, field)?;
            write!(f, ") {} {size}", op_text(op))?;
        }
        Condition::ElemMatch { field, condition } => {
            write_path(f, field)?;
            f.write_str(" has (")?;
            write_condition(f, condition, OR)?;
            f.write_char(')')?;
        }
        Condition::All(all) if all.is_empty() => f.write_str("true")?,
        Condition::Any(any) if any.is_empty() => f.write_str("false")?,
        Condition::All(all) => write_joined(f, all, " and ", NOT)?,
        Condition::Any(any) => write_joined(f, any, " or ", AND)?,
        Condition::Not(inner) => {
            f.write_str("not ")?;
            write_condition(f, inner, NOT)?;
        }
        // The one condition that doesn't read back (SPEC §136.5): the
        // parser refuses `custom(`, saying a closure has no text.
        Condition::Custom(custom) => {
            f.write_str("custom(")?;
            write_list(f, custom.fields(), |f, path| write_path(f, path))?;
            f.write_char(')')?;
        }
    }
    if binds < least {
        f.write_char(')')?;
    }
    Ok(())
}

/// `condition`, past any AND or OR of it alone, which print as it does.
fn only(mut condition: &Condition) -> &Condition {
    while let Condition::All(one) | Condition::Any(one) = condition
        && let [inner] = one.as_slice()
    {
        condition = inner;
    }
    condition
}

/// The field, its fold, and the values of an OR of two or more `eq`s of
/// one field, through one fold or none. A
/// branch is looked at past an AND or OR of it alone, as it prints: else
/// `Any([All([a = 1]), a = 2])` printed `a = 1 or a = 2`, which reads
/// back as `in` and prints so, and the text didn't read back the same.
fn in_list(condition: &Condition) -> Option<(&str, Option<Fold>, Vec<&Document>)> {
    let Condition::Any(any) = only(condition) else {
        return None;
    };
    let mut field = None;
    let mut values = Vec::new();
    for branch in any {
        let (this, value) = match only(branch) {
            Condition::Compare {
                field,
                op: Op::Eq,
                value,
            } => ((field.as_str(), None), value),
            Condition::Folded {
                field,
                fold,
                op: Op::Eq,
                value,
            } => ((field.as_str(), Some(*fold)), value),
            _ => return None,
        };
        if field.is_some_and(|field| field != this) {
            return None;
        }
        field = Some(this);
        values.push(value);
    }
    let (field, fold) = field?;
    (values.len() >= 2).then_some((field, fold, values))
}

fn write_in(
    f: &mut Formatter<'_>,
    field: &str,
    fold: Option<Fold>,
    keyword: &str,
    values: &[&Document],
) -> fmt::Result {
    write_field(f, field, fold)?;
    f.write_str(keyword)?;
    write_list(f, values, |f, value| write_value(f, value))?;
    f.write_char(')')
}

fn write_joined(
    f: &mut Formatter<'_>,
    conditions: &[Condition],
    with: &str,
    least: u8,
) -> fmt::Result {
    for (i, condition) in conditions.iter().enumerate() {
        if i > 0 {
            f.write_str(with)?;
        }
        write_condition(f, condition, least)?;
    }
    Ok(())
}

pub(crate) fn op_text(op: &Op) -> &'static str {
    match op {
        Op::Eq => "=",
        Op::Ne => "!=",
        Op::Lt => "<",
        Op::Lte => "<=",
        Op::Gt => ">",
        Op::Gte => ">=",
        Op::Contains => "contains",
        Op::StartsWith => "starts with",
    }
}

/// A path, in its fold if it has one, as `field` reads it.
fn write_field(f: &mut Formatter<'_>, path: &str, fold: Option<Fold>) -> fmt::Result {
    let Some(fold) = fold else {
        return write_path(f, path);
    };
    write!(f, "{}(", fold.name())?;
    write_path(f, path)?;
    f.write_char(')')
}

/// `path` as `path` reads it: names that aren't bare words, or are
/// reserved, in backticks; the empty path as `@`.
fn write_path(f: &mut Formatter<'_>, path: &str) -> fmt::Result {
    if path.is_empty() {
        return f.write_char('@');
    }
    for (i, step) in path.split('.').enumerate() {
        if i > 0 {
            f.write_char('.')?;
        }
        let name = step.trim_end_matches("[*]");
        let bare = name.starts_with(starts_word) && name.chars().all(in_word) && !is_reserved(name);
        match bare {
            true => f.write_str(name)?,
            false => write!(f, "`{}`", name.replace('`', "``"))?,
        }
        f.write_str(&step[name.len()..])?;
    }
    Ok(())
}

/// `value` as `value` reads it: tagged JSON (§71), but ids, date-times,
/// dates and times by name.
fn write_value(f: &mut Formatter<'_>, value: &Document) -> fmt::Result {
    match value {
        Document::Id(id) => write!(f, "id(\"{id}\")"),
        Document::DateTime(time) => write!(f, "datetime(\"{time}\")"),
        Document::Date(day) => write!(f, "date(\"{day}\")"),
        Document::Time(time) => write!(f, "time(\"{time}\")"),
        other => write!(f, "{other}"),
    }
}

#[cfg(test)]
mod tests {
    /// SPEC §169.5: without the `regex` feature, `matches` is refused,
    /// saying what it would need.
    #[cfg(not(feature = "regex"))]
    #[test]
    fn matches_needs_the_regex_feature() {
        let error = r#"title matches "^Fix""#.parse::<Filter>().unwrap_err();
        assert!(
            error.to_string().contains("without its `regex` feature"),
            "{error}"
        );
    }

    use super::*;
    use crate::testing::XorShift;

    fn parse(text: &str) -> Filter {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn error(text: &str) -> String {
        match text.parse::<Filter>() {
            Ok(filter) => panic!("{text} parsed as {filter:?}"),
            Err(e) => e.to_string(),
        }
    }

    fn same(text: &str, filter: Filter) {
        assert_eq!(
            format!("{:?}", parse(text)),
            format!("{filter:?}"),
            "{text}"
        );
    }

    /// SPEC §143: `select *` and `except` after it or after paths, a
    /// field named `except` where a field can be, printed back as it
    /// reads.
    #[test]
    fn except_reads_after_select() {
        same("select * except body", Filter::new().except(["body"]));
        same(
            "SELECT * EXCEPT body, meta.raw WHERE a = 1",
            Filter::new().except(["body", "meta.raw"]).eq("a", 1),
        );
        same(
            "select address except address.zip order by n",
            Filter::new()
                .select(["address"])
                .except(["address.zip"])
                .sort_asc("n"),
        );
        same("select * where a = 1", Filter::new().eq("a", 1));
        same("select except", Filter::new().select(["except"]));
        same("except = 1", Filter::new().eq("except", 1));
        same(
            "select * except `except`, @",
            Filter::new().except(["except", ""]),
        );
        for text in [
            "select * except body",
            "select * except body, meta.raw where a = 1",
            "select address except address.zip order by n",
            "select _id except a",
            "select * except @",
        ] {
            assert_eq!(parse(text).to_string(), text);
        }
        // Not reserved: a field named `except` needs no backticks.
        let named = Filter::new().except(["except"]);
        assert_eq!(named.to_string(), "select * except except");
        same("select * except except", named);
        for bad in [
            "select * except",
            "select * a = 1",
            "select * except a b = 1",
        ] {
            error(bad);
        }
    }

    /// A hint last (SPEC §132.4): `use index` with a path or several in
    /// parentheses, `use no index`; printed back as it reads.
    #[test]
    fn a_hint_reads_as_use_index_and_no_index() {
        same(
            r#"status = "done" and created > 5 use index created"#,
            Filter::new()
                .eq("status", "done")
                .gt("created", 5)
                .use_index("created"),
        );
        same(
            "a = 1 order by b limit 2 offset 3 USE INDEX (a, b.c)",
            Filter::new()
                .eq("a", 1)
                .sort_asc("b")
                .limit(2)
                .skip(3)
                .use_index(["a", "b.c"]),
        );
        same("use no index", Filter::new().no_index());
        same(
            "select a use index `first name`",
            Filter::new().select(["a"]).use_index("first name"),
        );
        for text in [
            r#"status = "done" use index created"#,
            "a = 1 order by b limit 2 offset 3 use index (a, b.c)",
            "use no index",
            "offset 3 use no index",
            "use index _id",
            "select a use index `first name`",
            "tags[*] = 1 use index tags[*]",
        ] {
            assert_eq!(parse(text).to_string(), text);
        }
        // `use` without `index` or `no` after it is a field.
        same("use = 1", Filter::new().eq("use", 1));
        same(
            "use = 1 use index use",
            Filter::new().eq("use", 1).use_index("use"),
        );
        same(
            "index = 1 or no = 2",
            "index = 1 or no = 2".parse().unwrap(),
        );
        assert!(error("a = 1 use index").contains("expected"));
        assert!(error("a = 1 use no").contains("expected `index`"));
        assert!(error("a = 1 use index (a, b").contains("expected `)`"));
        // Last, after `offset`: anywhere else it's not the end.
        assert!(error("a = 1 use no index limit 2").contains("expected the end"));
    }

    #[test]
    fn the_examples_read_as_their_builders() {
        same(
            r#"status = "Complete" and seen >= 10 order by started_at desc limit 1"#,
            Filter::new()
                .eq("status", "Complete")
                .gte("seen", 10)
                .sort_desc("started_at")
                .limit(1),
        );
        same(
            "select name, address.city where tags has (@ = \"urgent\") or not exists(done)",
            Filter::new()
                .and(
                    Condition::elem_match("tags", Condition::eq("", "urgent"))
                        | Condition::missing("done"),
                )
                .select(["name", "address.city"]),
        );
        same(
            "order by name, born desc limit 20 offset 40",
            Filter::new()
                .sort_asc("name")
                .then_desc("born")
                .skip(40)
                .limit(20),
        );
        same(
            r#"items has (sku = "A1" and qty > 2) and size(items) <= 3 and x is null and y is not null"#,
            Filter::new()
                .elem_match(
                    "items",
                    Condition::eq("sku", "A1") & Condition::gt("qty", 2),
                )
                .size("items", Op::Lte, 3)
                .is_null("x")
                .is_not_null("y"),
        );
        same(
            r#"a != 1 and b <> 2 and c < 3 and d contains "x" and e = [1, 2.0] and f = {"g": null} and h = ["]", "\"}"]"#,
            Filter::new()
                .ne("a", 1)
                .ne("b", 2)
                .lt("c", 3)
                .contains("d", "x")
                .eq("e", Document::Array(vec![1.into(), 2.0.into()]))
                .eq("f", r#"{"g": null}"#.parse::<Document>().unwrap())
                .eq("h", Document::Array(vec!["]".into(), "\"}".into()])),
        );
        same("", Filter::new());
        same("  where a = 1  ", Filter::new().eq("a", 1));
    }

    #[test]
    fn ids_and_date_times_have_their_own_literals() {
        let id = DocId::NIL;
        let time = DateTime::from_unix(1_714_564_800, 5).unwrap();
        let text = format!(r#"_id = id("{id}") and at < datetime("{time}")"#);
        same(&text, Filter::new().id(id).lt("at", time));
        // `date` with a time in it is a date-time, as before `datetime`.
        same(
            &format!(r#"_id = id("{id}") and at < date("{time}")"#),
            Filter::new().id(id).lt("at", time),
        );
        // The tags of §71 are values too.
        let tagged = format!(r#"_id = {{"$id": "{id}"}} and at < {{"$date": "{time}"}}"#);
        same(&tagged, Filter::new().id(id).lt("at", time));
        assert_eq!(parse(&tagged).to_string(), text);
    }

    /// SPEC §173: `date("…")` a day, `time("…")` a time of day,
    /// `datetime("…")` a moment, each written back by its name; the
    /// tags read as the same values.
    #[test]
    fn dates_and_times_have_their_own_literals() {
        let day: crate::Date = "2026-11-07".parse().unwrap();
        let opens: crate::Time = "09:30".parse().unwrap();
        let text = r#"due = date("2026-11-07") and opens < time("09:30:00")"#;
        same(text, Filter::new().eq("due", day).lt("opens", opens));
        same(
            r#"due = {"$date": "2026-11-07"} and opens < {"$time": "09:30"}"#,
            Filter::new().eq("due", day).lt("opens", opens),
        );
        same(
            r#"opens in (time("09:30"), time("10:00"))"#,
            Filter::new().is_in("opens", [opens, "10:00".parse::<crate::Time>().unwrap()]),
        );
        assert!(error(r#"a = datetime("2026-11-07")"#).contains("not a date-time"));
        assert!(error(r#"a = date("2026-13-01")"#).contains("not a date: \"2026-13-01\""));
        assert!(error(r#"a = time("9:30")"#).contains("not a time of day"));
        assert!(error(r#"a = time(:t)"#).contains("its value is the id or date itself"));
        // A field may be named after them.
        same(
            "date = 1 and time = 2",
            Filter::new().eq("date", 1).eq("time", 2),
        );
        same(
            "datetime is date",
            Filter::new().is_kind("datetime", crate::query::Kind::Date),
        );
    }

    #[test]
    fn not_binds_tighter_than_and_than_or() {
        let (a, b, c) = (
            Condition::eq("a", 1),
            Condition::eq("b", 2),
            Condition::eq("c", 3),
        );
        let read = |text: &str| text.parse::<Condition>().unwrap();
        assert_eq!(
            read("a = 1 or b = 2 and c = 3"),
            a.clone() | (b.clone() & c.clone())
        );
        assert_eq!(
            read("(a = 1 or b = 2) and c = 3"),
            (a.clone() | b.clone()) & c.clone()
        );
        assert_eq!(read("not a = 1 and b = 2"), !a.clone() & b.clone());
        assert_eq!(read("not (a = 1 and b = 2)"), !(a.clone() & b.clone()));
        assert_eq!(read("not not a = 1"), !!a.clone());
        assert_eq!(
            read("a = 1 or b = 2 or c = 3").to_string(),
            "a = 1 or b = 2 or c = 3"
        );
        assert_eq!(
            (a.clone() & (b.clone() | c.clone())).to_string(),
            "a = 1 and (b = 2 or c = 3)"
        );
        assert_eq!(
            (!(a.clone() | b.clone())).to_string(),
            "not (a = 1 or b = 2)"
        );
        assert_eq!(read("true"), Condition::all([]));
        assert_eq!(
            read("false or a = 1"),
            Condition::Any(vec![Condition::any([]), a])
        );
    }

    #[test]
    fn keywords_are_any_case_and_names_in_backticks_any_name() {
        same(
            "SELECT a WHERE b IS NOT NULL AND c CONTAINS \"x\" ORDER BY d DESC LIMIT 1 OFFSET 2",
            Filter::new()
                .is_not_null("b")
                .contains("c", "x")
                .sort_desc("d")
                .limit(1)
                .skip(2)
                .select(["a"]),
        );
        // Words that mean something only where a field can't be are fields.
        same(
            "size > 3 and exists = 1 and is = 2 and date = date(\"2024-01-01T00:00:00Z\") order by asc desc",
            Filter::new()
                .gt("size", 3)
                .eq("exists", 1)
                .eq("is", 2)
                .eq("date", "2024-01-01T00:00:00Z".parse::<DateTime>().unwrap())
                .sort_desc("asc"),
        );
        same(
            "`order` = 1 and `first name`.`a.b` = 2 and `tick``s`[*] = 3 and ``[*].x = 4 and `@` = 5",
            Filter::new()
                .eq("order", 1)
                .eq("first name.a.b", 2)
                .eq("tick`s[*]", 3)
                .eq("[*].x", 4)
                .eq("@", 5),
        );
        let filter = Filter::new()
            .eq("order", 1)
            .eq("first name", 2)
            .eq("tick`s[*]", 3)
            .eq("Ünïcode", 4);
        assert_eq!(
            filter.to_string(),
            "`order` = 1 and `first name` = 2 and `tick``s`[*] = 3 and Ünïcode = 4"
        );
    }

    /// `in` and `not in` (SPEC §115): an OR of `eq`s of one field, read
    /// and printed as a list.
    #[test]
    fn a_list_of_values_reads_as_an_or_of_eqs_and_prints_as_in() {
        same(
            r#"status in ("open", "blocked") and n not in (1, 2.0, null)"#,
            Filter::new()
                .is_in("status", ["open", "blocked"])
                .and(!Condition::is_in(
                    "n",
                    [Document::Int(1), Document::Float(2.0), Document::Null],
                )),
        );
        let read = |text: &str| text.parse::<Condition>().unwrap();
        assert_eq!(
            read(r#"status in ("open", "blocked")"#),
            Condition::eq("status", "open") | Condition::eq("status", "blocked")
        );
        assert_eq!(read("a IN ()"), Condition::any([]));
        assert_eq!(
            read("`in` in (1)"),
            Condition::Any(vec![Condition::eq("in", 1)])
        );
        let print = |text: &str| read(text).to_string();
        // Printed as `in` however it was written; anything else as it is.
        assert_eq!(print("a = 1 or a = 2 or a = 3"), "a in (1, 2, 3)");
        // Branches wrapped alone in an AND or OR print as they would
        // bare: as `in`, so the text reads back the same (found by the
        // `queries` target, seed 123123).
        let wrapped = Condition::Any(vec![
            Condition::All(vec![Condition::eq("a", "s0")]),
            Condition::Any(vec![Condition::eq("a", 0)]),
        ]);
        assert_eq!(wrapped.to_string(), r#"a in ("s0", 0)"#);
        assert_eq!((!wrapped.clone()).to_string(), r#"a not in ("s0", 0)"#);
        let alone = Condition::All(vec![wrapped]);
        assert_eq!(alone.to_string(), r#"a in ("s0", 0)"#);
        for condition in [alone.clone(), !alone] {
            let text = condition.to_string();
            let back: Condition = text.parse().unwrap();
            assert_eq!(back.to_string(), text);
        }
        assert_eq!(print("not (a = 1 or a = 2)"), "a not in (1, 2)");
        assert_eq!(print("x = 0 and (a = 1 or a = 2)"), "x = 0 and a in (1, 2)");
        assert_eq!(print("a in (1, 2) or b = 3"), "a in (1, 2) or b = 3");
        assert_eq!(print("a = 1 or b = 2"), "a = 1 or b = 2");
        assert_eq!(print("a = 1 or a > 2"), "a = 1 or a > 2");
        assert_eq!(print("a in (1)"), "a = 1");
        assert_eq!(print("a in ()"), "false");
        assert_eq!(
            print(r#"tags[*] in ([1], {"b": null}, id("00000000-0000-0000-0000-000000000000"))"#),
            r#"tags[*] in ([1], {"b":null}, id("00000000-0000-0000-0000-000000000000"))"#
        );
        assert_eq!(
            error("a in 1"),
            "expected `(`, found `1` at line 1 column 6"
        );
        assert_eq!(
            error("a in (1,)"),
            "expected a value, found `)` at line 1 column 9"
        );
        assert_eq!(
            error("a not = 1"),
            "expected `in`, found `=` at line 1 column 7"
        );
    }

    #[test]
    fn the_places_kept_free_are_errors() {
        // SPEC §111.3: what a later version may give a meaning.
        for text in [
            "a = b",
            "a in (1, b)",
            "a = :b",
            ":a = 1",
            "a = $b",
            "$a = 1",
            "a = 1 group by b",
            "set a = 1",
        ] {
            error(text);
        }
    }

    #[test]
    fn mistakes_are_named_where_they_are() {
        assert_eq!(
            error("a = "),
            "expected a value, found the end at line 1 column 5"
        );
        assert_eq!(
            error("a = 1 b = 2"),
            "expected the end, found `b` at line 1 column 7"
        );
        assert_eq!(
            error("a == 1"),
            "expected a value, found `=` at line 1 column 4"
        );
        assert_eq!(
            error("a = 1\n  and order = 1"),
            "expected a field, found the keyword `order`; a field of that name is written `` `order` `` at line 2 column 7"
        );
        assert_eq!(
            error("a"),
            "expected a comparison (=, !=, <, <=, >, >=, contains, starts with, matches, is null, in, has), found the end at line 1 column 2"
        );
        assert_eq!(
            error("select a b = 1"),
            "expected `where` before the condition, found `b` at line 1 column 10"
        );
        assert_eq!(
            error("(a = 1"),
            "expected `)`, found the end at line 1 column 7"
        );
        assert_eq!(
            error("order name"),
            "expected `by`, found `name` at line 1 column 7"
        );
        assert_eq!(
            error("limit -1"),
            "expected a number, found `-` at line 1 column 7"
        );
        assert_eq!(
            error("limit 99999999999999999999999"),
            "`99999999999999999999999` is too large at line 1 column 7"
        );
        assert_eq!(
            error("a = 'x'"),
            "expected a value, found `'` at line 1 column 5"
        );
        assert_eq!(error("a = \"x"), "a value isn't closed at line 1 column 5");
        assert_eq!(
            error("`a = 1"),
            "a name in backticks isn't closed at line 1 column 1"
        );
        assert_eq!(
            error("@.a = 1"),
            "`@` is the element itself: a field of it is named without `@.` at line 1 column 2"
        );
        assert!(error("a = 18446744073709551615").starts_with("not a value: "));
        assert!(error("a = [1,]").starts_with("not a value: "));
        assert!(error("a = id(\"nope\")").starts_with("not an id: "));
        assert!(error("a = date(\"nope\")").ends_with("at line 1 column 10"));
        assert_eq!(
            error("where"),
            "expected a field, found the end at line 1 column 6"
        );
        let e = "a = 1 and ü ?".parse::<Filter>().unwrap_err();
        assert_eq!(
            (e.offset(), e.to_string().ends_with("column 13")),
            (13, true)
        );
    }

    #[test]
    fn a_parsed_filter_reads_what_its_builder_reads() {
        let docs: Vec<Document> = (0..30)
            .map(|i| {
                format!(
                    r#"{{"n": {i}, "s": "v{}", "tags": ["t{}", "u"], "o": {{"k": {}}}}}"#,
                    i % 4,
                    i % 3,
                    i % 5
                )
                .parse()
                .unwrap()
            })
            .collect();
        let text = r#"select n, o.k where (s = "v1" or tags has (@ = "t2")) and not o.k > 3 order by o.k desc, n limit 5 offset 1"#;
        let built = Filter::new()
            .any_of([
                Condition::eq("s", "v1"),
                Condition::elem_match("tags", Condition::eq("", "t2")),
            ])
            .and(!Condition::gt("o.k", 3))
            .sort_desc("o.k")
            .then_asc("n")
            .skip(1)
            .limit(5)
            .select(["n", "o.k"]);
        let read = parse(text).apply(docs.clone());
        assert_eq!(read, built.apply(docs));
        assert_eq!(read.len(), 5);
        assert_eq!(built.to_string(), text);
    }

    /// Random filters of every shape, values and names of every kind:
    /// each one's text reads back as a filter with the same text, which
    /// picks the same documents in the same order.
    #[test]
    fn every_filter_reads_back_from_its_text() {
        let mut rng = XorShift(0x5eed_1111);
        let docs: Vec<Document> = (0..40).map(|_| random_doc(&mut rng, 2)).collect();
        for round in 0..3000 {
            let filter = random_filter(&mut rng);
            let text = filter.to_string();
            let read: Filter = text
                .parse()
                .unwrap_or_else(|e| panic!("round {round}: {text}: {e}"));
            assert_eq!(read.to_string(), text, "round {round}");
            let again: Filter = read.to_string().parse().unwrap();
            assert_eq!(
                format!("{again:?}"),
                format!("{read:?}"),
                "round {round}: {text}"
            );
            let (want, got) = (filter.apply(docs.clone()), read.apply(docs.clone()));
            assert_eq!(
                format!("{got:?}"),
                format!("{want:?}"),
                "round {round}: {text}"
            );
        }
    }

    /// SPEC §163.9: each random filter's text, its values, lists and
    /// counts swapped at random for parameters, read as a template and
    /// bound to what they were: the same filter, printing the same.
    #[test]
    fn a_random_template_bound_is_its_filter_written_out() {
        let mut rng = XorShift(0x5eed_1630);
        let mut swapped = [0; 3];
        for round in 0..3000 {
            let text = random_filter(&mut rng).to_string();
            let mut parser = Parser::new(&text, Mode::Plain("Filter"));
            let plain = parser.filter().unwrap();
            parser.end().unwrap();
            let mut literals = parser.literals.clone();
            // A list before the values in it.
            literals.sort_by_key(|literal| (literal.start, std::cmp::Reverse(literal.end)));
            let (mut template, mut params, mut from) = (String::new(), Params::new(), 0);
            for (n, literal) in literals.iter().enumerate() {
                // In a list taken whole already, or left as it is.
                if literal.start < from || rng.below(4) == 0 {
                    continue;
                }
                template.push_str(&text[from..literal.start]);
                write!(template, ":p{n}").unwrap();
                params = params.set(format!("p{n}"), literal.value.clone());
                from = literal.end;
                swapped[literal.place as usize] += 1;
            }
            template.push_str(&text[from..]);
            let read: Template<Filter> =
                (template.parse()).unwrap_or_else(|e| panic!("round {round}: {template}: {e}"));
            assert_eq!(read.to_string(), template, "round {round}");
            let bound =
                (read.bind(&params)).unwrap_or_else(|e| panic!("round {round}: {template}: {e}"));
            assert_eq!(bound.to_string(), text, "round {round}: {template}");
            assert_eq!(
                format!("{bound:?}"),
                format!("{plain:?}"),
                "round {round}: {template}"
            );
        }
        // Each place, many times.
        assert!(swapped.iter().all(|&n| n > 200), "{swapped:?}");
    }

    /// SPEC §163.1: where a parameter can't stand, refused at its `:`,
    /// read as a template or not.
    #[test]
    fn a_parameter_stands_only_for_a_value_or_a_count() {
        for (text, at) in [
            (":a = 1", 0),
            ("a.:b = 1", 2),
            ("a = 1 order by :b", 15),
            ("select :a where a = 1", 7),
            ("a = 1 use index :a", 16),
            ("_id = id(:x)", 9),
            ("t > date( :x)", 10),
            ("tags has (:a = 1)", 10),
        ] {
            let e = text.parse::<Template<Filter>>().unwrap_err();
            assert_eq!(e.offset(), at, "{text}: {e}");
            assert!(
                e.to_string().contains("a parameter can't stand for"),
                "{text}: {e}"
            );
        }
        for text in [
            "window at :span count() as n",
            "count() as :n",
            "sum(:p) as n",
        ] {
            let e = text.parse::<Template<Aggregate>>().unwrap_err();
            assert!(e.to_string().contains("a parameter"), "{text}: {e}");
        }
        assert_eq!(
            "a = : b"
                .parse::<Template<Filter>>()
                .unwrap_err()
                .to_string(),
            "expected a parameter's name after `:` at line 1 column 5"
        );
        assert_eq!(
            error("a = 1 and b = :b"),
            "`:b` is a parameter: read the text as a `Template<Filter>` and bind it at line 1 column 15"
        );
        let e = "n > :n".parse::<Condition>().unwrap_err().to_string();
        assert!(e.contains("`Template<Condition>`"), "{e}");
        let e = "count() as n having n > :n"
            .parse::<Aggregate>()
            .unwrap_err();
        assert!(e.to_string().contains("`Template<Aggregate>`"), "{e}");
    }

    /// Random aggregates of every shape (SPEC §157), their paths and
    /// names drawn also from the words the aggregate's text gives a
    /// meaning: each one's text reads back as an aggregate with the same
    /// text, which gives the same rows.
    #[test]
    fn every_aggregate_reads_back_from_its_text() {
        let mut rng = XorShift(0x5eed_2222);
        let docs: Vec<Document> = (0..40).map(|_| random_doc(&mut rng, 2)).collect();
        for round in 0..3000 {
            let aggregate = random_aggregate(&mut rng);
            let text = aggregate.to_string();
            let read: Aggregate = text
                .parse()
                .unwrap_or_else(|e| panic!("round {round}: {text}: {e}"));
            assert_eq!(read.to_string(), text, "round {round}");
            // Read twice, the same: a condition of one, `All([c])`, is
            // written as `c`, as for a filter.
            let again: Aggregate = read.to_string().parse().unwrap();
            assert_eq!(
                format!("{again:?}"),
                format!("{read:?}"),
                "round {round}: {text}"
            );
            let (want, got) = (aggregate.apply(docs.clone()), read.apply(docs.clone()));
            assert_eq!(
                format!("{got:?}"),
                format!("{want:?}"),
                "round {round}: {text}"
            );
        }
    }

    /// A path, or one of the aggregate's words, as a name.
    fn random_aggregate_path(rng: &mut XorShift) -> String {
        const WORDS: [&str; 13] = [
            "count", "group", "by", "having", "as", "filter", "window", "unwind", "distinct",
            "last", "order", "limit", "per",
        ];
        match rng.below(3) {
            0 => WORDS[rng.below(WORDS.len())].to_string(),
            _ => random_path(rng),
        }
    }

    fn random_aggregate(rng: &mut XorShift) -> Aggregate {
        let mut aggregate = Aggregate::new();
        if rng.below(4) == 0 {
            let duration = [
                Duration::from_secs(300),
                Duration::from_millis(1500),
                Duration::from_nanos(7),
                Duration::from_secs(2 * 86_400),
                Duration::ZERO,
            ][rng.below(5)];
            aggregate = aggregate.window(random_aggregate_path(rng), duration);
        }
        // A window per group (SPEC §174), by time or by count.
        match rng.below(8) {
            0 => {
                let duration = [Duration::from_secs(60), Duration::ZERO][rng.below(2)];
                aggregate = aggregate.window_per_group(random_aggregate_path(rng), duration);
            }
            1 => aggregate = aggregate.newest_per_group(random_aggregate_path(rng), rng.below(4)),
            _ => {}
        }
        for _ in 0..rng.below(3) {
            aggregate = aggregate.unwind(random_aggregate_path(rng));
        }
        for i in 0..rng.below(4) {
            let path = random_aggregate_path(rng);
            let column = match rng.below(8) {
                0 => aggregate.count(),
                1 => aggregate.sum(path),
                2 => aggregate.min(path),
                3 => aggregate.max(path),
                4 => aggregate.avg(path),
                5 => aggregate.count_distinct(path),
                6 => aggregate.first(path),
                _ => aggregate.last(path),
            };
            let column = match rng.below(3) {
                0 => column.filter(random_condition(rng, 2)),
                _ => column,
            };
            // A name of its own: two columns of one name are refused.
            let name = format!("{}{i}", random_aggregate_path(rng));
            aggregate = column.named(name);
        }
        if let Some(by) = (rng.below(3) == 0).then(|| random_aggregate_path(rng)) {
            // `by` on a `first` or `last` only, the last column added.
            if let Some(column) = aggregate.columns.last_mut()
                && matches!(column.kind, Kind::First | Kind::Last)
            {
                column.by = Some(by);
            }
        }
        for _ in 0..rng.below(3) {
            let path = random_aggregate_path(rng);
            aggregate = match rng.below(8) {
                0 => aggregate.group_by_date(path),
                1 => aggregate.group_by_trunc(path, Trunc::Month),
                2 => {
                    let nanos = 1 + rng.below(100_000_000_000) as u64;
                    aggregate.group_by_trunc(path, Trunc::every(Duration::from_nanos(nanos)))
                }
                _ => aggregate.group_by(path),
            };
        }
        if rng.below(3) == 0 {
            aggregate = aggregate.having(random_condition(rng, 2));
        }
        for _ in 0..rng.below(3) {
            aggregate = match rng.below(2) {
                0 => aggregate.then_asc(random_aggregate_path(rng)),
                _ => aggregate.then_desc(random_aggregate_path(rng)),
            };
        }
        if rng.below(3) == 0 {
            aggregate = aggregate.limit(rng.below(5));
        }
        if rng.below(3) == 0 {
            aggregate = aggregate.skip(rng.below(5));
        }
        aggregate
    }

    /// What the aggregate's text means, against the builders (SPEC §157):
    /// the doc's example, each column's spelling, a duration's units.
    #[test]
    fn an_aggregate_s_text_says_what_its_builders_say() {
        let read =
            |text: &str| -> Aggregate { text.parse().unwrap_or_else(|e| panic!("{text}: {e}")) };
        let built = Aggregate::new()
            .count()
            .named("n")
            .avg("hours")
            .named("mean")
            .count()
            .filter(Condition::eq("status", "open"))
            .named("open")
            .last("status")
            .by("changed")
            .named("latest")
            .group_by("team")
            .having(Condition::gt("n", 10))
            .sort_desc("n")
            .limit(5);
        let text = r#"count() as n, avg(hours) as mean,
            count() filter (where status = "open") as open,
            last(status order by changed) as latest
            group by team having n > 10 order by n desc limit 5"#;
        assert_eq!(format!("{:?}", read(text)), format!("{built:?}"));
        assert_eq!(
            built.to_string(),
            r#"count() as n, avg(hours) as mean, count() filter (where status = "open") as open, last(status order by changed) as latest group by team having n > 10 order by n desc limit 5"#
        );
        // `count(*)` is `count()`; `distinct` makes it `count_distinct`;
        // any case.
        assert_eq!(read("COUNT(*) AS n").to_string(), "count() as n");
        assert_eq!(
            format!("{:?}", read("count(distinct tags) as kinds")),
            format!(
                "{:?}",
                Aggregate::new().count_distinct("tags").named("kinds")
            )
        );
        let windowed = |text: &str| read(text).window.map(|w| (w.path, w.duration));
        assert_eq!(
            windowed("window at 5m"),
            Some(("at".into(), Duration::from_secs(300)))
        );
        assert_eq!(
            windowed("window at 90s").unwrap().1,
            Duration::from_secs(90)
        );
        assert_eq!(
            windowed("window at 250ms").unwrap().1,
            Duration::from_millis(250)
        );
        assert_eq!(
            windowed("window at 2d").unwrap().1,
            Duration::from_secs(172_800)
        );
        assert_eq!(read("window at 120m").to_string(), "window at 2h");
        assert_eq!(read("window at 90s").to_string(), "window at 90s");
        assert_eq!(read("window at 0ns").to_string(), "window at 0s");
        assert_eq!(
            read("unwind items, items.parts sum(items.parts.qty) as n group by items.sku")
                .to_string(),
            "unwind items, items.parts sum(items.parts.qty) as n group by items.sku"
        );
        assert_eq!(read("").to_string(), "");
        assert_eq!(read("group by a, b").group_by, ["a", "b"]);
        // A cut group field, and fields named as the functions are.
        for (text, written) in [
            (
                "count() as n group by trunc(created, 1m)",
                "count() as n group by trunc(created, 1m)",
            ),
            (
                "group by TRUNC ( at , 60s ), server",
                "group by trunc(at, 1m), server",
            ),
            ("group by trunc(at, 90s)", "group by trunc(at, 90s)"),
            ("group by trunc(at, 24h)", "group by trunc(at, 1d)"),
            (
                "group by trunc(at, week), trunc(b, Month), trunc(c, year)",
                "group by trunc(at, week), trunc(b, month), trunc(c, year)",
            ),
            ("group by date(created)", "group by date(created)"),
            (
                "group by trunc(`a b`.c, 1ms)",
                "group by trunc(`a b`.c, 1ms)",
            ),
            ("group by trunc, date", "group by trunc, date"),
        ] {
            assert_eq!(read(text).to_string(), written, "{text}");
        }
        let cut = read("group by trunc(at, 15m), date(day), plain");
        assert_eq!(cut.group_by, ["at", "day", "plain"]);
        assert_eq!(
            cut.cuts,
            [
                Some(Cut::Trunc(Trunc::every(Duration::from_secs(900)))),
                Some(Cut::Date),
                None
            ]
        );
        // Its words are paths and names where a clause can't start.
        let words = read("count() as having, sum(group) as as group by group having having > 1");
        assert_eq!(words.group_by, ["group"]);
        assert_eq!(
            (words
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()),
            ["having", "as"]
        );
        assert_eq!(words.columns[1].path.as_deref(), Some("group"));
        assert_eq!(words.rows.conditions.len(), 1);
        assert_eq!(read(&words.to_string()).to_string(), words.to_string());
    }

    /// An aggregate's text that isn't one, and what is said of it.
    #[test]
    fn an_aggregate_s_mistakes_are_named() {
        let error = |text: &str| match text.parse::<Aggregate>() {
            Ok(aggregate) => panic!("{text} parsed as {aggregate:?}"),
            Err(e) => e.to_string(),
        };
        for (text, says) in [
            (
                "count() n",
                "expected `as` and the column's name, found `n`",
            ),
            ("count() as", "expected a field"),
            ("sum() as n", "expected a field"),
            ("median(x) as m", "expected the end, found `median`"),
            ("count() as n,", "expected a column"),
            ("count() as n group status", "expected `by`"),
            ("count() as n having", "expected"),
            ("first(a order b) as f", "expected `by`"),
            ("sum(a order by b) as s", "expected `)`"),
            ("count() filter (status = 1) as n", "expected `where`"),
            ("window at 5", "expected a unit after the number"),
            ("window at 5min", "expected a unit after the number"),
            ("window at m", "expected a number"),
            ("window at 99999999999999999999d", "too large"),
            ("window at 999999999999999d", "the duration is too long"),
            ("count() as n limit x", "expected a number"),
            ("count(hours) as n", "count() takes no path"),
            ("group by a count() as n", "expected the end"),
            ("group by trunc(at)", "expected `,`"),
            ("group by trunc(at, 0s)", "a duration of zero cuts nothing"),
            ("group by trunc(at, 5)", "expected a unit after the number"),
            (
                "group by trunc(at, day)",
                "expected a duration such as `1m`",
            ),
            (
                "group by trunc(at, :unit)",
                "a parameter can't stand for a unit",
            ),
            ("group by trunc(at, 1m", "expected `)`"),
            ("group by date(at, 1d)", "expected `)`"),
        ] {
            let message = error(text);
            assert!(message.contains(says), "{text}: {message}");
        }
    }

    const NAMES: [&str; 9] = [
        "a",
        "b",
        "tags",
        "o",
        "order",
        "first name",
        "",
        "tick`",
        "Größe",
    ];

    fn random_path(rng: &mut XorShift) -> String {
        let steps = 1 + rng.below(3);
        let mut path = String::new();
        for i in 0..steps {
            if i > 0 {
                path.push('.');
            }
            path.push_str(NAMES[rng.below(NAMES.len())]);
            if rng.below(4) == 0 {
                path.push_str("[*]");
            }
        }
        path
    }

    fn random_value(rng: &mut XorShift, depth: usize) -> Document {
        match rng.below(if depth == 0 { 9 } else { 11 }) {
            0 => Document::Null,
            1 => Document::Bool(rng.below(2) == 0),
            2 => Document::Int(rng.below(7) as i64 - 3),
            3 => Document::Float([0.5, -2.0, 1e300, f64::NAN, f64::INFINITY, 3.0][rng.below(6)]),
            4 => Document::String(
                ["", "u", "t1", "v2", "q\"uo\\te", "Ünï\n", "]}\"[{"][rng.below(7)].into(),
            ),
            5 => Document::Id(DocId([rng.below(3) as u8; 16])),
            6 => match rng.below(3) {
                0 => Document::DateTime(
                    DateTime::from_unix(rng.below(3) as i64, rng.below(2) as u32).unwrap(),
                ),
                1 => Document::Date(Date::from_days_since_epoch(rng.below(3) as i64 - 1).unwrap()),
                _ => Document::Time(Time::from_nanos_since_midnight(rng.below(3) as u64).unwrap()),
            },
            7 => Document::Binary(vec![rng.below(256) as u8; rng.below(3)]),
            8 => Document::Int(i64::MIN),
            9 => Document::Array(
                (0..rng.below(3))
                    .map(|_| random_value(rng, depth - 1))
                    .collect(),
            ),
            _ => Document::Object(
                (0..rng.below(3))
                    .map(|_| {
                        (
                            NAMES[rng.below(NAMES.len())].to_string(),
                            random_value(rng, depth - 1),
                        )
                    })
                    .collect(),
            ),
        }
    }

    fn random_doc(rng: &mut XorShift, depth: usize) -> Document {
        Document::Object(
            (0..1 + rng.below(4))
                .map(|_| {
                    (
                        NAMES[rng.below(NAMES.len())].to_string(),
                        random_value(rng, depth),
                    )
                })
                .collect(),
        )
    }

    fn random_op(rng: &mut XorShift) -> Op {
        [
            Op::Eq,
            Op::Ne,
            Op::Lt,
            Op::Lte,
            Op::Gt,
            Op::Gte,
            Op::Contains,
            Op::StartsWith,
        ][rng.below(8)]
        .clone()
    }

    /// A path, one time in three in a fold (SPEC §214).
    fn random_field(rng: &mut XorShift) -> Field {
        match rng.below(6) {
            0 => crate::nocase(random_path(rng)),
            1 => crate::noaccent(random_path(rng)),
            _ => random_path(rng).into(),
        }
    }

    fn random_condition(rng: &mut XorShift, depth: usize) -> Condition {
        let kinds = if depth == 0 { 5 } else { 9 };
        let few = |rng: &mut XorShift| {
            (0..rng.below(4))
                .map(|_| random_condition(rng, depth - 1))
                .collect()
        };
        match rng.below(kinds) {
            0 | 1 => Condition::compare(random_field(rng), random_op(rng), random_value(rng, 1)),
            2 if rng.below(2) == 0 => Condition::exists(random_path(rng)),
            2 => {
                let kind = ValueKind::ALL[rng.below(ValueKind::ALL.len())];
                Condition::is_kind(random_path(rng), kind)
            }
            3 => Condition::size(random_path(rng), random_op(rng), rng.below(3)),
            4 => {
                let values: Vec<Document> =
                    (0..rng.below(4)).map(|_| random_value(rng, 1)).collect();
                Condition::is_in(random_field(rng), values)
            }
            5 => Condition::elem_match(random_path(rng), random_condition(rng, depth - 1)),
            6 => Condition::All(few(rng)),
            7 => Condition::Any(few(rng)),
            _ => !random_condition(rng, depth - 1),
        }
    }

    fn random_filter(rng: &mut XorShift) -> Filter {
        let mut filter = Filter::new();
        for _ in 0..rng.below(3) {
            filter = filter.and(random_condition(rng, 3));
        }
        for _ in 0..rng.below(3) {
            let order = [SortOrder::Asc, SortOrder::Desc][rng.below(2)];
            filter = filter.then_by(random_field(rng), order);
        }
        if rng.below(3) == 0 {
            filter = filter.limit(rng.below(5));
        }
        if rng.below(3) == 0 {
            filter = filter.skip(rng.below(5));
        }
        if rng.below(3) == 0 {
            filter = filter.select(
                (0..rng.below(3))
                    .map(|_| random_path(rng))
                    .collect::<Vec<_>>(),
            );
        }
        if rng.below(3) == 0 {
            filter = filter.except(
                (0..rng.below(3))
                    .map(|_| random_path(rng))
                    .collect::<Vec<_>>(),
            );
        }
        filter
    }
}
