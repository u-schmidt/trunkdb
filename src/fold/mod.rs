//! Text compared without its case, or without case and accents (SPEC
//! §214): the two folds, and `Field`, a path with one around it.

mod tables;

use crate::document::Document;
use std::borrow::Cow;
use tables::{MARKED, ONE, SEVERAL};

/// What a comparison or a sort leaves out of account in a string (SPEC
/// §214.2): its case, or its case and its accents. Made by `nocase` and
/// `noaccent`. The document keeps what was written.
///
/// The rules are trunkdb's own tables, from Unicode 16, and don't change
/// with the compiler (§214.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Fold {
    /// Without case, `nocase`: Unicode's full case folding, so `Ada` is
    /// `ada`, and `Straße` is `STRASSE`. `schön` isn't `schon`.
    Case,
    /// Without case and accents, `noaccent`: Latin letters lose their
    /// marks too, so `Übung` sorts with `u` and `München` begins with
    /// `mun`. `æ` is `ae`, `ø` is `o`. Other scripts keep theirs.
    Accent,
}

impl Fold {
    const ALL: [Fold; 2] = [Fold::Case, Fold::Accent];

    /// The fold `name` names, `None` if none is called that.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Fold::ALL.into_iter().find(|fold| fold.name() == name)
    }

    /// Its name, as a filter's text has it: `nocase`, `noaccent`.
    pub fn name(self) -> &'static str {
        match self {
            Fold::Case => "nocase",
            Fold::Accent => "noaccent",
        }
    }

    /// `text` folded, character by character: what a character becomes
    /// never depends on the ones after it, so the fold of a beginning is
    /// the beginning of the fold (SPEC §214.2).
    pub fn apply(self, text: &str) -> Cow<'_, str> {
        if text.is_ascii() {
            return match text.bytes().any(|b| b.is_ascii_uppercase()) {
                true => Cow::Owned(text.to_ascii_lowercase()),
                false => Cow::Borrowed(text),
            };
        }
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match folded(c) {
                Folded::One(c) => self.push(c, &mut out),
                Folded::Several(s) => s.chars().for_each(|c| self.push(c, &mut out)),
            }
        }
        Cow::Owned(out)
    }

    /// One case-folded character, its marks left out where this fold
    /// does.
    fn push(self, c: char, out: &mut String) {
        if self == Fold::Case || c.is_ascii() {
            out.push(c);
        } else if let Ok(at) = MARKED.binary_search_by_key(&(c as u32), |(c, _)| *c) {
            out.push_str(MARKED[at].1);
        } else if !(is_mark(c) && out.chars().next_back().is_some_and(is_latin)) {
            out.push(c);
        }
    }

    /// Its number in an index's catalog cell (SPEC §215.5), which files
    /// keep: never changed, nor given to another fold. 0 is none.
    pub(crate) fn number(self) -> u8 {
        match self {
            Fold::Case => 1,
            Fold::Accent => 2,
        }
    }

    /// The fold of a `number`; `None` for one no fold has.
    pub(crate) fn numbered(number: u8) -> Option<Self> {
        Fold::ALL.into_iter().find(|fold| fold.number() == number)
    }

    /// `value` as a comparison or a sort with this fold sees it: a string
    /// folded, anything else as it is (SPEC §214.3).
    pub(crate) fn value(self, value: &Document) -> Cow<'_, Document> {
        match value {
            Document::String(s) => match self.apply(s) {
                Cow::Borrowed(_) => Cow::Borrowed(value),
                Cow::Owned(folded) => Cow::Owned(Document::String(folded)),
            },
            _ => Cow::Borrowed(value),
        }
    }
}

enum Folded {
    One(char),
    Several(&'static str),
}

/// `c`'s case folding (Unicode's C and F). A character newer than the
/// tables is its own.
fn folded(c: char) -> Folded {
    if c.is_ascii() {
        return Folded::One(c.to_ascii_lowercase());
    }
    let n = c as u32;
    // The run that could hold it: the last that starts at or before it.
    let at = ONE.partition_point(|(first, ..)| *first <= n);
    if let Some(&(first, last, step, by)) = at.checked_sub(1).map(|at| &ONE[at])
        && n <= last
        && (n - first).is_multiple_of(step)
    {
        let to = n.checked_add_signed(by).and_then(char::from_u32);
        return Folded::One(to.expect("a folding is a character"));
    }
    match SEVERAL.binary_search_by_key(&n, |(c, _)| *c) {
        Ok(at) => Folded::Several(SEVERAL[at].1),
        Err(_) => Folded::One(c),
    }
}

/// A combining mark, as one may follow a Latin letter: `u` and `U+0308`
/// are `ü` in two characters.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}')
}

/// A Latin letter, case folded; the ranges are `tables.py`'s.
fn is_latin(c: char) -> bool {
    matches!(c,
        'a'..='z'
        | '\u{df}'..='\u{f6}'
        | '\u{f8}'..='\u{2af}'
        | '\u{1e00}'..='\u{1eff}'
        | '\u{2c60}'..='\u{2c7f}'
        | '\u{a722}'..='\u{a7ff}'
        | '\u{ab30}'..='\u{ab64}')
}

/// A path, and the fold a comparison or a sort looks at it through, if
/// any (SPEC §214.1). Every string is one, without a fold; `nocase` and
/// `noaccent` make one with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Field {
    pub(crate) path: String,
    pub(crate) fold: Option<Fold>,
}

impl Field {
    /// The path (SPEC §31).
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The fold around it.
    pub fn fold(&self) -> Option<Fold> {
        self.fold
    }
}

/// As an index's name has it: `name`, `nocase(name)`.
impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.fold {
            None => f.write_str(&self.path),
            Some(fold) => write!(f, "{}({})", fold.name(), self.path),
        }
    }
}

/// A path alone is the field without a fold, so `nocase(name)` isn't
/// equal to `"name"`: whoever looks for the value itself never takes the
/// folded one for it (SPEC §215.3).
impl PartialEq<str> for Field {
    fn eq(&self, path: &str) -> bool {
        self.fold.is_none() && self.path == path
    }
}

impl PartialEq<&str> for Field {
    fn eq(&self, path: &&str) -> bool {
        *self == **path
    }
}

impl PartialEq<String> for Field {
    fn eq(&self, path: &String) -> bool {
        *self == **path
    }
}

/// A `Field` borrowed: what a condition or a sort key asks of an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldRef<'a> {
    pub path: &'a str,
    pub fold: Option<Fold>,
}

impl PartialEq<FieldRef<'_>> for Field {
    fn eq(&self, other: &FieldRef<'_>) -> bool {
        self.fold == other.fold && self.path == other.path
    }
}

/// `value` in `fold`, or itself without one.
pub(crate) fn in_fold(fold: Option<Fold>, value: &Document) -> Cow<'_, Document> {
    match fold {
        Some(fold) => fold.value(value),
        None => Cow::Borrowed(value),
    }
}

/// Several fields as an index names them: one alone, more in parentheses.
pub(crate) fn names(fields: &[Field]) -> String {
    match fields {
        [one] => one.to_string(),
        many => {
            let many: Vec<String> = many.iter().map(Field::to_string).collect();
            format!("({})", many.join(", "))
        }
    }
}

impl<T: Into<String>> From<T> for Field {
    fn from(path: T) -> Self {
        Field {
            path: path.into(),
            fold: None,
        }
    }
}

/// The field at `path` without its case (SPEC §214): what is compared
/// with it loses its case too. For finding a name however it is written.
///
/// ```
/// use trunkdb::{Document, nocase, query::Filter};
///
/// let ada: Document = r#"{"name": "Ada"}"#.parse()?;
/// assert!(Filter::new().eq(nocase("name"), "ADA").matches(&ada));
/// assert!(!Filter::new().eq("name", "ADA").matches(&ada));
/// let same: Filter = r#"nocase(name) = "ADA""#.parse()?;
/// assert!(same.matches(&ada));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn nocase(path: impl Into<String>) -> Field {
    Field {
        path: path.into(),
        fold: Some(Fold::Case),
    }
}

/// The field at `path` without its case and accents (SPEC §214): for a
/// list in the order a person looks a name up in.
///
/// ```
/// use trunkdb::{Document, noaccent, query::Filter};
///
/// let cities = ["Zürich", "Übach", "ulm", "Uri"].map(|city| {
///     Document::Object([("city".to_string(), city.into())].into_iter().collect())
/// });
/// let sorted = Filter::new().sort_asc(noaccent("city")).apply(cities);
/// let names: Vec<_> = sorted.iter().filter_map(|doc| doc.get("city")?.as_str()).collect();
/// assert_eq!(names, ["Übach", "ulm", "Uri", "Zürich"]);
/// ```
pub fn noaccent(path: impl Into<String>) -> Field {
    Field {
        path: path.into(),
        fold: Some(Fold::Accent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(s: &str) -> String {
        Fold::Case.apply(s).into_owned()
    }

    fn accent(s: &str) -> String {
        Fold::Accent.apply(s).into_owned()
    }

    #[test]
    fn case_folds_as_unicode_says() {
        for (a, b) in [
            ("Ada", "aDA"),
            ("MÜLLER", "müller"),
            ("Straße", "STRASSE"),
            ("STRAẞE", "strasse"),
            ("ΟΔΟΣ", "οδος"),
            ("ЙОД", "йод"),
            ("ﬁn", "FIN"),
        ] {
            assert_eq!(case(a), case(b), "{a} {b}");
        }
        for (a, b) in [("schön", "schon"), ("ü", "u\u{308}"), ("ı", "i")] {
            assert_ne!(case(a), case(b), "{a} {b}");
        }
    }

    #[test]
    fn accents_are_left_out_of_latin_letters_alone() {
        for (a, b) in [
            ("Übung", "ubung"),
            ("Ångström", "angstrom"),
            ("Łódź", "lodz"),
            ("Ærø", "aero"),
            ("Œuvre", "oeuvre"),
            ("Đà Nẵng", "da nang"),
            ("ǼǾ", "aeo"),
            ("İstanbul Iı", "istanbul ii"),
            ("u\u{308}bung", "ubung"),
            ("n\u{303}\u{301}", "n"),
            ("ß", "ss"),
        ] {
            assert_eq!(accent(a), b, "{a}");
        }
        // Not Latin: й isn't и, in one character or two.
        for s in ["й", "и\u{306}", "ά", "が"] {
            assert_eq!(accent(s), s);
        }
        // A mark with nothing before it stays.
        assert_eq!(accent("\u{308}x"), "\u{308}x");
        // ÷ lies between the letters, and isn't one.
        assert_eq!(accent("÷\u{308}"), "÷\u{308}");
    }

    #[test]
    fn plain_text_is_lent() {
        assert!(matches!(Fold::Case.apply("ada 7"), Cow::Borrowed(_)));
        let doc = Document::Int(5);
        assert!(matches!(Fold::Accent.value(&doc), Cow::Borrowed(_)));
    }

    /// Every character: the tables are sorted and hit what they mean, a
    /// fold folded again is the same, and the case folding agrees with
    /// the standard library's lowercase, but for characters newer than
    /// the tables.
    #[test]
    fn every_character_folds_as_the_standard_library_lowercases() {
        assert!(ONE.is_sorted_by(|a, b| a.1 < b.0));
        assert!(SEVERAL.is_sorted_by(|a, b| a.0 < b.0));
        assert!(MARKED.is_sorted_by(|a, b| a.0 < b.0));
        let mut newer = 0;
        for c in '\0'..=char::MAX {
            let s = c.to_string();
            for fold in [Fold::Case, Fold::Accent] {
                let once = fold.apply(&s).into_owned();
                assert_eq!(fold.apply(&once), once, "{c:?} {fold:?}");
            }
            if case(&s) != case(&c.to_lowercase().to_string()) {
                assert_eq!(case(&s), s, "{c:?}: not left as it is, but unlike std");
                newer += 1;
            }
        }
        match char::UNICODE_VERSION.0 {
            16 => assert_eq!(newer, 0),
            _ => assert!(newer < 200, "{newer} unlike std"),
        }
    }

    #[test]
    fn the_fold_of_a_beginning_begins_the_fold() {
        let pieces = [
            "A", "Σ", "ς", "ß", "İ", "U", "\u{308}", "й", "\u{306}", "Æ", " ", "ǰ",
        ];
        let mut rng = crate::testing::XorShift(214);
        for _ in 0..5_000 {
            let text: Vec<&str> = (0..rng.below(8)).map(|_| pieces[rng.below(12)]).collect();
            let (head, whole) = (text[..rng.below(text.len() + 1)].concat(), text.concat());
            for fold in [Fold::Case, Fold::Accent] {
                let (h, w) = (fold.apply(&head), fold.apply(&whole));
                assert!(w.starts_with(h.as_ref()), "{head:?} {whole:?}");
            }
        }
    }
}
