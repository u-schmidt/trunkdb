# 214. Text compared without case or accents, designed first (`values.rs`, `query.rs`, `query_text.rs`, `index/key.rs`, `catalog.rs`)

**Designed 2026-12-26.** Its five questions were answered the same day,
each as proposed (214.12). Nothing is built yet.

Strings compare by their bytes (§28.1), so a list of names sorted by
trunkdb reads wrong to a person: `Ulm`, `Zelt`, `erde`,
`Übung`, capitals first and umlauts last. `=` tells `Ada` from
`ada`, and so does a unique index. Only `contains` ignores case (§25).

An application that wants names in the order of a dictionary, or no
name twice whatever its case, has two ways today:

- **A second field, written beside the first:** `name_key`, folded by
  the application on every write. It works with everything, a unique
  index and a sort with `limit` too, but the two have to be kept in
  step, and what's stored already has to be updated once.
- **Everything read, then folded and sorted in the program.** Fine for
  a short list. With a `limit` it's wrong: trunkdb has cut the list in
  its own order before the program sees it. `sort_by_key` (§154)
  doesn't help, as its key is a number.

SQLite has `COLLATE NOCASE`, for ASCII only, and an index on an
expression; PostgreSQL an index on `lower(name)` and ICU collations;
MongoDB a collation with a strength; LiteDB ignores case by default.
This section gives trunkdb two *folds*, `nocase` and `noaccent`, for
conditions, sorts and indexes.

## 214.1 What it looks like
In a filter's text:

```text
nocase(name) = "ada"                       Ada, ADA, ada
nocase(email) in ["a@x.org", "b@x.org"]
noaccent(city) starts with "mun"           München, Munster
country = "DE" order by noaccent(name) limit 20
```

In Rust:

```rust
use trunkdb::{IndexOptions, noaccent, nocase};

Filter::new().eq(nocase("name"), "ada");
Filter::new().eq("country", "DE").sort_asc(noaccent("name")).limit(20);

users.ensure_unique_index(nocase("email"))?;
places.ensure_index(("country", noaccent("name")))?;
```

- **A fold goes around a path,** where a path goes: on the left of a
  comparison, in `order by`, in an index's fields. The value beside it
  is folded too, so `nocase(name) = "ADA"` finds `ada`.
- **`Field`** is the new type: a path and its fold, if any. `nocase`
  and `noaccent` make one, and every `Into<String>` makes one without a
  fold, so calls that pass a string read as before. (Tried: the blanket
  `impl<T: Into<String>> From<T> for Field` compiles beside the
  standard library's own.)
- **A tuple names an index's fields** where some have a fold and some
  don't, since an array holds one type. `IndexFields` is sealed, so
  that can be added.
- **No reserved word:** `nocase(` and `noaccent(` are functions before
  a parenthesis, one of the places §111.3 keeps free. Fields named
  `nocase` stay as they are.

## 214.2 Two folds, because one isn't enough
| | `nocase` | `noaccent` |
|---|---|---|
| `Ada` and `ada` | equal | equal |
| `Straße` and `STRASSE` | equal | equal |
| `schön` and `schon` | different | equal |
| `Übung` sorts | after `z` | with `u` |
| Meant for | `=`, unique | `order by`, search as typed |

Whoever checks for duplicates wants `nocase`: `schon` and `schön` are
two words. Whoever sorts a list for people wants `noaccent`. One
application may want both on one field, so the fold belongs to the
condition, the sort and the index, not to the field or the collection.

- **`nocase`** is Unicode's full case folding (`CaseFolding.txt`, its
  C and F lines), one character at a time.
- **`noaccent`** is `nocase`, then Latin letters without their marks:
  `ä` to `a`, `é` to `e`, `ç` to `c`; also those that Unicode doesn't
  take apart, `ø` to `o`, `ł` to `l`, `đ` to `d`, `æ` to `ae`, `œ` to
  `oe`. A combining mark after a Latin letter is dropped. Other scripts
  keep theirs: `й` isn't `и`.

**One character at a time** matters. `str::to_lowercase`, which
`contains` uses, looks at a character's neighbours: a Greek `Σ` at the
end of a word becomes `ς`, elsewhere `σ`. So `ΟΔΟΣ` folded is not the
beginning of `ΟΔΟΣΑ` folded, and today `contains` misses it. A prefix
read as a range of an index needs that the fold of a beginning is the
beginning of the fold. A fold character by character gives it.

## 214.3 What a fold does to a value
- **A string** is folded. The document keeps what was written; a fold
  only decides what matches and in which order.
- **Anything else** is left as it is: `nocase(x) = 5` is `x = 5`, null
  and missing stay null (§32), and arrays and objects compare whole and
  unfolded.
- **`[*]`** folds each element: `nocase(tags[*]) = "rust"`. In a `has`,
  `nocase(@)` is the element.

**The operators:**
- `=`, `!=`, `<`, `<=`, `>`, `>=`, `in` and `starts with`: both sides
  folded, then as today.
- `contains`: under `nocase` what it does already; under `noaccent` it
  finds `München` by `munch`.
- `matches`: refused. A regex has its own `(?i)`, and folding a pattern
  would change what it says.
- `is null`, `exists`, `size` and `is <kind>`: refused around a fold,
  as they ask nothing about text. The error names the plain path.

**A sort** by a fold leaves `Ada` and `ada` tied, and ties go as they do
in any sort. A second key settles them:
`order by noaccent(name), name`.

## 214.4 An index on a fold
`ensure_index(nocase("name"))` keeps the folded string in each key,
encoded as any string is (§28.1). To the planner `nocase(name)` is a
field in its own right, beside `name` and `noaccent(name)`:

- **It serves** conditions and sorts on the same path with the same
  fold, alone or in a compound index: `country = "DE" order by
  noaccent(name) limit 20` through `(country, noaccent(name))` reads
  20 documents.
- **It doesn't serve** `name = "Ada"`. It could, reading everything
  that folds to `ada` and checking each; left out until asked (214.11).
- **Its entries decide** a condition on the same fold without the
  document (§100). They never give the field's value, which is gone
  from the key: selecting `name` reads the document.
- **Unique** forbids two values equal after the fold. Building one
  where `Ada` and `ada` are both stored fails as it does today for two
  equal values, naming one.
- **A hint, `drop_index`, `indexes` and `explain`** name it as it was
  made, `nocase(name)`. An index on `name` can stand beside it.

## 214.5 The rule belongs to the file
A folded key is only right while everyone folds alike. If the rule
changed, an index would hold keys no lookup asks for: documents not
found, and a unique index letting a duplicate in, without an error.

`to_lowercase` follows the Unicode tables of the Rust release a program
is built with, so two programs on one file can disagree, and a compiler
update can change the answer. Therefore:

- **trunkdb has its own tables,** generated once from a named Unicode
  version and checked in, as data and not as a dependency (§25.2
  declined one). A test compares them with the standard library's.
- **Each fold has a number,** and the catalog stores that number with
  the index's field. A changed rule is a new number and never a changed
  table. The index says which one it was built with.
- **A character newer than the tables** folds to itself, in every
  build.

## 214.6 The file and the export
- **The catalog:** a new kind of index cell, as kind 3 (§43.1) with a
  byte per field for its fold, 0 for none. Only an index with a fold is
  written so.
- **File format 18.** An older build doesn't know the cell and would
  leave the index behind on a write, so it has to refuse the file
  (§33.4). A format 17 file is a valid format 18 one, without such an
  index, and opens as it is.
- **The export** writes such a field as `{"nocase": "name"}` where a
  plain one is `"name"`, under export version 5. Imports read 1 to 4 as
  before.
- **`check`** folds each document's value and compares it with the
  entry, as it does the value today.

## 214.7 In the bindings
Filters cross the C ABI as text, so C#, Python and the command have the
folds in conditions and sorts with nothing new. An index's fields cross
as JSON and take the export's form, `{"nocase": "name"}`; C# and Python
get a small helper that makes one. A string there stays a path, never
read as `nocase(…)`, since a field may have parentheses in its name.

## 214.8 What stays as it is
- **`=`, `<` and `order by` without a fold** compare bytes, and every
  index there is keeps its keys. A default that ignores case, as
  LiteDB's, would change what existing programs find.
- **`contains`** keeps its meaning, case ignored and accents not. It
  moves to `nocase`'s table, so there is one rule: the difference is
  characters such as `ς`, where it now misses a match (214.2).

## 214.9 Room for a word index
Full-text search isn't planned (ROADMAP.md, "Not planned"), and this
doesn't bring it nearer: an index on a fold has one entry for a whole
value, a word index one for each word. Should it come, nothing here is
in its way:

- **It would be a kind of index of its own,** with its own cell in the
  catalog. The fold is a byte on a field, not a flag on the index, so
  the two don't share a place.
- **It could use the folds:** a word is cut out, then folded by
  `noaccent`. A rule it needs besides, word stems for one, gets a
  number of its own.
- **Its words are kept free:** no operator or function here is named
  `search`, `text`, `words` or `match`.
- **`contains` stays a piece of a string** and never comes to mean a
  word.

## 214.10 Rejected
- **A collation as an option of the index,** as MongoDB has it: the
  query then has to name the same one, or silently reads without the
  index. Here the query says what it compares, and the index is found
  by it.
- **A fold set for a field or a collection:** a schema by another name,
  and one field may want both (214.2).
- **ICU, the order of each language:** `icu_collator` is right where
  this is an approximation: Swedish sorts `ä` after `z`, a German phone
  book as `ae`. It is a large dependency whose data changes with each
  release, and keys built from it with them. An application that needs
  it writes a key field of its own.
- **`sort_by_key` with a string for its key:** it would sort any way at
  all, but has no text for the bindings, and no index can serve it.
- **Functions in general,** `lower(trim(name))`: a language of
  expressions, for a need that two folds cover (§209.8 says the same of
  `group by`).

## 214.11 Steps, a section each
| Step | What | Seen from outside |
|---|---|---|
| 1 | The tables; `Field`, `nocase`, `noaccent`; conditions and sorts from documents, live queries among them; the text and `Display`; the refusals; `contains` on the new table. Measured: a scan and a sort with a fold against one without | filters and sorts, in every binding and the command; no change to the file |
| 2 | Indexes: key, catalog, unique, planner, hint, `check`, export 5, format 18 with its fixture (§120), the ABI and the bindings. Measured: a sorted page of 20 out of 100,000 | the same results, faster; unique without case |

**Deferred until asked:** `group by nocase(city)`, `count_distinct` of a
fold, and an index on a fold serving a plain `=`.

## 214.12 The questions, decided
Each was decided on 2026-12-26 as proposed.

1. **The names:** `nocase` and `noaccent` (proposed)? `nocase` is
   SQLite's word. `noaccent` doesn't say that it ignores case as well;
   `letters` or `plain` would say less still.
2. **Two folds (proposed),** or `nocase` alone at first? Then a sorted
   list would still have `Übung` after `Zelt`.
3. **`noaccent` for Latin letters only (proposed),** or Greek too,
   where `ά` to `α` is as usual in a search?
4. **Punctuation:** a name in quotes, `„Das Boot“`, sorts before every
   letter. Left to the application (proposed), or skipped at the start
   by `noaccent`? Skipping would make `"a"` and `a` equal under `=`,
   which is more than the name says.
5. **`contains` on the new table (proposed),** or untouched, with two
   rules that differ in a few characters?

## 214.13 Limits
- **Not a language's order** (214.10): `noaccent` is close to a German
  dictionary's, and wrong for Swedish or Turkish.
- **`ü` in one character or two:** `u` followed by a combining mark
  isn't `ü` under `nocase`, as it isn't under `=`. Under `noaccent` both
  are `u`. macOS may hand out file names in the second form.
- **Long strings:** a key keeps about 1,000 bytes of a string (§28.1),
  of the folded one here. Beyond that the document decides, as today.
