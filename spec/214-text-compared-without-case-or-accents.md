# 214. Text compared without case or accents (`fold/`, `query.rs`, `query_text.rs`)

**Designed 2026-12-26 in two steps, the first built the same day:**
`nocase` and `noaccent` around a path, in a comparison and in `order
by`, read from documents. Finds, counts, updates, deletes, aggregates
and live queries have them, and so do C#, Python and the command,
through the text. The file format, the export and the ABI are unchanged.
Step 2, an index on a fold, was designed here (214.9) and is built in
§215.

Strings compare by their bytes (§28.1), so a list of names sorted by
trunkdb reads wrong to a person: `Ulm`, `Zelt`, `erde`,
`Übung`, capitals first and umlauts last. `=` tells `Ada` from
`ada`, and so does a unique index. Only `contains` ignored case (§25).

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
This section gives trunkdb two *folds*, `nocase` and `noaccent`.

## 214.1 What it looks like
In a filter's text:

```text
nocase(name) = "ada"                       Ada, ADA, ada
nocase(email) in ("a@x.org", "b@x.org")
noaccent(city) starts with "mun"           München, Munster
country = "DE" order by noaccent(name) limit 20
```

In Rust:

```rust
use trunkdb::{noaccent, nocase};

Filter::new().eq(nocase("name"), "ada");
Filter::new().eq("country", "DE").sort_asc(noaccent("name")).limit(20);
```

- **A fold goes around a path,** where a path goes: on the left of a
  comparison and in `order by`. The value beside it is folded too, so
  `nocase(name) = "ADA"` finds `ada`.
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
condition and the sort, not to the field or the collection.

- **`nocase`** is Unicode's full case folding (`CaseFolding.txt`, its
  C and F lines), one character at a time.
- **`noaccent`** is `nocase`, then Latin letters without their marks:
  `ä` to `a`, `é` to `e`, `ç` to `c`; also those that Unicode doesn't
  take apart, `ø` to `o`, `ł` to `l`, `đ` to `d`, `æ` to `ae`, `œ` to
  `oe`. A combining mark after a Latin letter is dropped. Other scripts
  keep theirs: `й` isn't `и`.

**One character at a time** matters. `str::to_lowercase`, which
`contains` used, looks at a character's neighbours: a Greek `Σ` at the
end of a word becomes `ς`, elsewhere `σ`. So `ΟΔΟΣ` folded is not the
beginning of `ΟΔΟΣΑ` folded, and `contains` missed it. A prefix
read as a range of an index needs that the fold of a beginning is the
beginning of the fold. A fold character by character gives it.

**Punctuation counts:** a name in quotes, `„Das Boot“`, sorts before
every letter. Skipping it would make `"a"` and `a` equal under `=`,
which is more than the name says.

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
- `contains`: under `nocase` what it does without a fold; under
  `noaccent` it finds `München` by `munch`.
- `matches`: refused. A regex has its own `(?i)`, and folding a pattern
  would change what it says.
- `is null`, `exists`, `size` and `is <kind>`: refused around a fold,
  as they ask nothing about text. The error names the plain path.

**A sort** by a fold leaves `Ada` and `ada` tied, and ties go as they do
in any sort. A second key settles them:
`order by noaccent(name), name`.

## 214.4 The API
- **`Field`** is a path with a `Fold` or none, and every `Into<String>`
  makes one without. The comparisons of `Filter` and `Condition`, `is_in`,
  `contains`, `starts_with`, the sorts, and the row sorts of an
  `Aggregate` take an `impl Into<Field>` where they took an
  `impl Into<String>`, so calls that pass a string read as before.
- **What asks nothing about text** still takes a string (`exists`,
  `size`, `is_kind`, `elem_match`, `regex`, the comparisons with the
  clock), so a fold there doesn't compile. In the text it is an error
  that says what to write instead.
- **`Condition::Folded`** is a variant of its own beside `Compare`, as
  `Regex` is, and holds the value as it was given, for `Display`. Were
  the fold a field of `Compare`, every place that takes a comparison to
  an index would have to remember to look at it, and one that forgot
  would find wrong documents. A new variant is served by nothing until
  something says so, and the compiler listed most of the places; one
  behind a `_ =>` it didn't (214.13).
- **An upsert's new document** isn't given a folded `=`'s value, as it
  isn't given a range's: `nocase(name) = "ada"` doesn't say how the name
  is written.

## 214.5 The tables, which never change
Once an index holds folded keys (214.9), they are only right while
everyone folds alike. If the rule changed, an index would hold keys no
lookup asks for: documents not found, and a unique index letting a
duplicate in, without an error.

`to_lowercase` follows the Unicode tables of the Rust release a program
is built with, so two programs on one file can disagree, and a compiler
update can change the answer. Therefore:

- **trunkdb has its own tables,** generated once and checked in, as
  data and not as a dependency (§25.2 declined one).
- **A released table never changes.** A changed rule is a new fold beside
  these.
- **A character newer than the tables** folds to itself, in every
  build.

`fold/tables.rs`, written by `fold/tables.py` from the Unicode 16 data
in Python's standard library, and checked in:

- **`ONE`:** characters that fold to one other, as 200 runs: first,
  last, how far apart, how far each moves.
- **`SEVERAL`:** the 104 that fold to more, `ß` to `ss`.
- **`MARKED`:** 253 case-folded Latin letters with a mark, and the
  letters without it.

Each is searched by halves; text in ASCII alone goes by none of them. A
combining mark is dropped by `noaccent` only right after a Latin letter,
so `й` in two characters stays apart from `и`, as in one.

`tables.py` is there to say where the tables came from, and for a fold
beside these, not for an update.

## 214.6 Checking and sorting
- **A condition's value is folded once,** when the matcher is made; each
  document's string as it is checked. A value that isn't a string goes
  through as it is.
- **An `in` of 8 or more strings** through one fold on one path is
  checked against a set of the folded strings, as §213 does without. One
  value that isn't a string, and it's checked branch by branch.
- **A sort folds each document's key once,** not at every comparison:
  `Filter::arrange` and the ranking of a sort with a limit (§176) look
  each key up once already (§102.5), and a live query keeps the folded
  key with each row.
- **`contains`** without a fold uses `nocase`'s table (214.8).

## 214.7 The planner
As of step 1 no index holds folded keys (§215 adds them), so none is
looked up by a folded condition or walked for a folded sort. What the rest of the filter uses stays as
it was: `country = "DE" order by noaccent(name) limit 20` reads the
German ones through an index on `country`, and sorts those; `order by
kind, noaccent(name)` walks an index on `kind`, and sorts within each
kind.

**An index on the plain field still helps:** its entries hold the value
itself. Where another condition has them read, as `kind = "k1" and
nocase(name) = "ada"` does with one on `(kind, name)`, they decide the
folded condition and give the sort its key, and only the documents
handed out are read (§100). The value is decoded from the key and folded
for that, as for `contains`; the bytes alone don't tell (§104).

`nocase(_id)` is allowed, and is no lookup by id.

## 214.8 What stays as it is
- **`=`, `<` and `order by` without a fold** compare bytes, and every
  index there is keeps its keys. A default that ignores case, as
  LiteDB's, would change what existing programs find.
- **`contains`** keeps its meaning, case ignored and accents not. It
  moved to `nocase`'s table, so there is one rule: the difference is
  characters such as `ς`, where it missed a match (214.2).

## 214.9 Step 2: an index on a fold
**Built as designed, the same day: §215.** What follows is the design.

```rust
users.ensure_unique_index(nocase("email"))?;
places.ensure_index(("country", noaccent("name")))?;
```

`ensure_index(nocase("name"))` keeps the folded string in each key,
encoded as any string is (§28.1). To the planner `nocase(name)` is a
field in its own right, beside `name` and `noaccent(name)`:

- **It serves** conditions and sorts on the same path with the same
  fold, alone or in a compound index: `country = "DE" order by
  noaccent(name) limit 20` through `(country, noaccent(name))` reads
  20 documents.
- **It doesn't serve** `name = "Ada"`. It could, reading everything
  that folds to `ada` and checking each; left out until asked.
- **Its entries decide** a condition on the same fold without the
  document (§100). They never give the field's value, which is gone
  from the key: selecting `name` reads the document.
- **Unique** forbids two values equal after the fold. Building one
  where `Ada` and `ada` are both stored fails as it does today for two
  equal values, naming one.
- **A hint, `drop_index`, `indexes` and `explain`** name it as it was
  made, `nocase(name)`. An index on `name` can stand beside it.
- **A tuple names an index's fields** where some have a fold and some
  don't, since an array holds one type. `IndexFields` is sealed, so
  that can be added.

**The file and the export:**
- **The catalog:** a new kind of index cell, as kind 3 (§43.1) with a
  byte per field for its fold, 0 for none: each fold has a number, and
  the index says which it was built with. Only an index with a fold is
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

**In the bindings** an index's fields cross as JSON and take the export's
form, `{"nocase": "name"}`; C# and Python get a small helper that makes
one. A string there stays a path, never read as `nocase(…)`, since a
field may have parentheses in its name.

**To be measured:** a sorted page of 20 out of 100,000.

**Deferred until asked:** `group by nocase(city)`, `count_distinct` of a
fold, and an index on a fold serving a plain `=`.

## 214.10 Room for a word index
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

## 214.11 Rejected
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
- **Folding without a new string** (comparing two iterators of
  characters): saves an allocation per document, and needs `=`, `<`,
  `starts with` and `contains` written again beside the ones there are.
  What it could save is the difference in 214.12's table.
- **`str::to_lowercase` for `nocase`:** depends on a character's
  neighbours, and on the compiler's version (214.2, 214.5).
- **`nocase(name) is null` read as `name is null`:** harmless, but the
  text would then print other than it was written, or need a fold on
  conditions that don't use it.
- **`nocase` alone:** a sorted list would still have `Übung` after `Zelt`.
- **`noaccent` for Greek too,** `ά` to `α`, as is usual in a search:
  Latin letters only, until asked.

## 214.12 Measured
`cargo run --release --bin folds` (new, in `bench/`): 100,000 documents
with 200 bytes of text beside the names, no index, Apple M1 Pro,
2026-12-26, one run, each the median of 9. `name` has a letter past
ASCII in most, `plain` in none.

| read | results | no fold | `nocase` | `noaccent` |
|---|---:|---:|---:|---:|
| `plain = …` | 0 | 35.9 ms | 39.1 ms | 39.2 ms |
| `name = …` | 0 | 36.8 ms | 44.5 ms | 47.6 ms |
| `name starts with …` | 1610 | 38.4 ms | 45.5 ms | 46.7 ms |
| `name contains …` | 1610 | 48.2 ms | 47.5 ms | 51.1 ms |
| `name in` 100 values | 38 | 38.4 ms | 46.6 ms | 50.0 ms |
| `order by name limit 20` | 20 | 44.9 ms | 50.5 ms | 52.2 ms |
| `order by name` | 100000 | 158.9 ms | 159.9 ms | 160.0 ms |

- **A scan costs 10 % more on text in ASCII, 20 to 30 % on other text:**
  80 to 120 ns a string, a new string and a search in the tables for
  each character past ASCII.
- **`contains` costs what it did,** as it folds either way.
- **A sort of everything** costs the same within the noise: each key is
  folded once, and the comparisons outweigh that.

## 214.13 Tests
- `fold/`: pairs that fold alike and pairs that don't; every character
  there is, against the standard library's lowercase (those that differ
  are ones newer than the tables), and folded twice as once; the fold of
  a beginning is the beginning of the fold, on 5,000 random strings.
- `tests/folds.rs`: each operator, on fields, elements and values that
  aren't strings; sorts with and without a limit; the same documents in
  the same order with indexes on the plain fields as without any;
  updates and deletes; a live sorted list; text and builder alike;
  the refusals.
- The random tests of the matcher (§102.2), the sort (§102.5) and the
  text (§111) make folds, and the first two check them against a plain
  model.
- **The `queries` fuzz target** (§105) puts one path in four in a fold,
  in comparisons, lists and sort keys. It found one mistake while this
  was built: entries were let decide a fold, but `names_id`, which says
  whether `_id` has to be filled in for that, passed over a folded
  condition in its `_ =>` arm, so `nocase(_id) <= …` compared null.
  Fixed, with a test of its own; since then 1,500 programs from three
  seeds with 19,000 folds, no difference from the model.
- One test each in C# and Python.

## 214.14 Mutations
29 by hand, on a copy of the repository, each run against the unit
tests above and `tests/folds.rs`. In the first round of 27 one didn't
compile (a folded condition's field left out of what a read decodes:
the match is exhaustive), 20 were caught, 6 weren't:

- **Four were gaps in the tests, closed since:** a set made of an OR
  with one branch on another field or fold, or with one that isn't an
  `=`; a live query's list kept by the unfolded key; an index on the
  plain field walked for a folded first sort key, where the results
  were right and only the plan wasn't.
- **One showed a check too many:** entries of a plain index refused for
  a folded sort. They answer it (214.7), so the check is gone.
- **One is equivalent:** ids merged in order (§167) for `order by
  nocase(_id)`. An id isn't text, so that is the order of `_id`; the
  check stays, as it costs nothing.

A second round, those four again and two new ones, was caught whole.

## 214.15 Limits
- **No index:** every folded condition reads what the rest of the filter
  leaves, up to the whole collection. Lifted by §215.
- **Not a language's order** (214.11): `noaccent` is close to a German
  dictionary's, and wrong for Swedish or Turkish.
- **`ü` in one character or two:** `u` followed by a combining mark
  isn't `ü` under `nocase`, as it isn't under `=`. Under `noaccent` both
  are `u`. macOS may hand out file names in the second form.
- **Long strings, in an index on a fold (§215):** a key keeps about 1,000 bytes of a string
  (§28.1), of the folded one here. Beyond that the document decides, as
  today.
