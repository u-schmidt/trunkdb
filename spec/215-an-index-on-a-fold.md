# 215. An index on text without case or accents (`catalog.rs`, `query.rs`, `write.rs`, `export.rs`)

**Built 2026-12-26: step 2 of §214,** as designed in 214.9. An index can
be on `nocase(name)` or `noaccent(name)`, alone or beside other fields,
sparse or unique. It serves the conditions and sorts of the same fold.
File format 18, export version 5; the C ABI's functions are unchanged.

## 215.1 What it looks like

```rust
use trunkdb::{IndexOptions, noaccent, nocase};

users.ensure_index_with(nocase("email"), IndexOptions::new().unique())?;
places.ensure_index(("country", noaccent("name")))?;

users.find_one(Filter::new().eq(nocase("email"), "ADA@example.org"))?;
places.find(r#"country = "DE" order by noaccent(name) limit 20"#.parse::<Filter>()?)?;
```

- **A tuple of 2 to 8** names fields where some have a fold and some
  don't: an array holds one type, and `"country"` isn't a `Field`.
  Arrays, slices and `Vec`s of `Field` work too, so `info.fields()`
  goes back in as it came out.
- **`IndexInfo::fields()` and `IndexStats::fields` hold `Field`s** where
  they held strings. That breaks code that names the type; one that
  compares or prints them goes on, as `Field == "name"` is true for a
  field without a fold, and a `Field` prints as it was made,
  `nocase(name)`. A list of names that dropped the fold would have been
  worse: two different indexes would look the same.
- **A string is a path,** never read as `nocase(…)`: a field may have
  parentheses in its name. Only the filter's text (`use index
  nocase(name)`) and the command's arguments (215.6) read it so.

## 215.2 The keys
Where a key had the value's bytes it has those of the folded value,
encoded as before (§28.1): nothing in the B-tree or its order is new.
What isn't text keeps the key it has in a plain index, so `null`,
numbers and dates sort where they did.

- **One place folds,** `Field`'s own `in_fold`: a write, building an
  index, a compaction's rebuild, `check` and the test for duplicates all
  take a document's value through it.
- **Unique** compares folded values, in the key and, where a long string
  is cut in it (§28.1), in the documents. An update that changes only the
  spelling isn't a duplicate of itself. Building one over `Ada` and `ada`
  fails, naming one of them, and makes nothing.
- **A long string** is folded whole and then cut: the key keeps the first
  1,000 or so bytes of the folded one, fewer in an index on several
  fields.

## 215.3 The planner
To it `nocase(name)` is a field in its own right, equal to neither
`name` nor `noaccent(name)`. The rules for which index to read (§28.4,
§43.3) are untouched: they compare fields, and a field now has a fold.
A condition gives them its value folded as the keys are.

- **A sparse index** (§44) is used where nulls are ruled out, by a
  condition with the fold or without: a fold leaves null null, and
  nothing else becomes it.
- **`_id` can't be in an index,** with a fold or without.

**A fold never stands for the value.** An entry answers what is asked of
it without the document (§100, §104), and one with `ada` in it doesn't
know whether the document says `Ada`:

- conditions and sort keys in its fold are answered from it;
- the plain field, the other fold, `select`, `group by` and the
  aggregates aren't, and read the document;
- a plain field's entry still answers for its folds (214.7), since it
  has the value.

An index can hold one path twice, `(nocase(name), name)`: every name,
sorted without case and then by spelling. The document made of an entry
has one place for a path, so only one of the two speaks for it: the one
in the fold if that is all the filter asks of the path, else the plain
one. If the index has only folds and the filter asks for two of them, or
for the value, the documents are read. The decision about an entry is
kept while the bytes it came from stay the same (§104), so it is taken
from the bytes of the speaking fields alone.

What the filter asks for is listed once a field and fold, however many
conditions name it. At first it was once a condition, and each compared
with all: an `in` of 10,000 values took 506 ms where it had taken 44
(found in review; 45 ms since).

## 215.4 What it doesn't serve
- **`name = "Ada"`** by an index on `nocase(name)`: it could read all
  that fold to `ada` and check each. An index on `name` can stand beside
  it. Deferred until asked.
- **`contains`, `!=`, `not`** choose no index, with a fold as without.
  Where another field has the entries read, they decide.
- **`noaccent` by `nocase`,** though everything equal under `nocase` is
  equal under `noaccent`: the keys are in another order.

## 215.5 The file and the export
**A new kind of cell in the catalog,** 6, written only for an index with
a fold in it:

```
[kind = 6: u8][root page: u64][collection length: u8][collection]
[flags: u8][left out: u64, if flag 4][count of fields: u8]
then per field: [fold: u8][length: u8][name]
```

The fold is 0 for none, 1 for `nocase`, 2 for `noaccent`. Flags 1 and 2
are unique and sparse, as before; flag 4 says that the count of
documents left out (§181) follows, which kind 5 had a kind of its own
for. An unknown fold or flag, or a cell of this kind with no fold, is
an error: an index read with the wrong fold would give wrong answers
without a word.

**File format 18.** 0.43.0 doesn't know the cell, so it has to refuse
the file (§33.4). A file at 6 to 17 opens as before and is stamped by
the first open that writes. Only that number changes: a file without
such an index is what 0.43.0 wrote.

**A reader beside a writer** (§187) looked for exactly the current
format to know that a file has lock files. It now asks for 17 or later,
so a file 0.40.0 to 0.43.0 wrote is read beside a writer as it was, and
a reader that is open reads on when a newer writer stamps the file 18.

**Export version 5** writes a field in a fold as an object:

```json
{"$collection":"places","$indexes":[["country",{"noaccent":"name"}],{"field":{"nocase":"name"},"sparse":true}]}
```

Versions 1 to 4 import as before. An export without such an index is
the same as version 4 but for its first line.

**The tables are part of the format now.** Keys are built with them, so
a later release that folds a character otherwise needs a new fold
number, or to rebuild these indexes (214.5).

## 215.6 The bindings and the command
- **C:** `trunkdb_index_ensure` and `trunkdb_index_drop` take
  `"name"`, `{"nocase":"name"}` or an array of either; `trunkdb_indexes`
  and the stats give fields back the same way.
- **C#:** `IndexField`, made by `IndexField.NoCase("email")`,
  `IndexField.NoAccent("name")` or from a string:
  `EnsureIndex(["country", IndexField.NoAccent("name")])`.
  `IndexInfo.Fields` and `IndexStats.Fields` hold them where they held
  strings. A `string[]` or `List<string>` still goes in, by extension
  methods: as overloads they would make `["a", "b"]` ambiguous in C# 12.
- **Python:** `trunkdb.nocase("email")` and `trunkdb.noaccent("name")`
  return the one-entry dict that `indexes()` shows:
  `ensure_index(["country", trunkdb.noaccent("name")])`.
- **The command:** `trunkdb index app.trunkdb users add 'nocase(email)'
  --unique`, quoted for the shell. A field whose own name reads
  `nocase(x)` can't be indexed by the command, only in code.

## 215.7 Rejected
- **The fold as an option of the index,** `IndexOptions::nocase()`: it
  would be one for all fields, and `(country, noaccent(name))` has two.
- **`IndexInfo::fields()` left as strings with a second method for the
  folds:** old code would compile and take `nocase(email)` for an index
  on `email`.
- **The value stored beside the folded key,** so that an entry could
  give it: every key twice as long. `(noaccent(name), name)` does it for
  who wants it.

## 215.8 Measured
`cargo run --release --bin folds`, which now makes the indexes after the
reads without: 100,000 documents, Apple M1 Pro, 2026-12-26, one run,
each the median of 9.

| read | results | `nocase`, no index | with one | `noaccent`, no index | with one |
|---|---:|---:|---:|---:|---:|
| `plain = …` | 0 | 39.2 ms | 0.004 ms | 39.1 ms | 0.004 ms |
| `name = …` | 0 | 45.5 ms | 0.005 ms | 46.1 ms | 0.005 ms |
| `name starts with …` | 1610 | 45.3 ms | 1.4 ms | 46.9 ms | 1.1 ms |
| `name contains …` | 1610 | 48.8 ms | 48.0 ms | 50.0 ms | 49.1 ms |
| `name in` 100 values | 38 | 46.3 ms | 0.48 ms | 49.2 ms | 0.51 ms |
| `order by name limit 20` | 20 | 50.6 ms | 0.015 ms | 52.2 ms | 0.015 ms |
| `order by name` | 100000 | 162.0 ms | 161.7 ms | 159.1 ms | 159.8 ms |

- **It reads as fast as a plain index** on the same field, 0.015 ms for
  the page of 20 with either.
- **It costs what a plain one does:** 203 to 210 ms to build, a plain one
  196 to 206, and 522 to 541 pages, a plain one 522 to 541.
- `contains` reads every document, and a sort without a limit isn't
  walked through an index (§34.2), as before.

## 215.9 Tests
- `tests/fold_indexes.rs`: about 30 filters and sorts, each with the
  same results with the indexes as without, by the plan it should; what
  entries decide and what they leave to the document; a path twice in an
  index; a folded text shorter than its value; unique, built and
  written; names, hints and refusals; writes, a reopen, a compaction, a
  read-only open, an export read back.
- `catalog.rs`: the cell read back and refused where it is damaged;
  `database.rs`: a reader of a file at 17 reads on as a writer stamps it.
- **The `queries` fuzz target** makes fold indexes, unique ones too: 4,200
  programs from six seeds, no difference from the model.
- One test each in the C ABI, C#, Python and the command.
- `tests/old_files.rs` makes them in the file it keeps for a release, so
  the fixture of format 18 will have some.

## 215.10 Mutations
30 by hand, on copies of the repository. In the first complete round
eight weren't caught:

- **Six were gaps in the tests, closed since:** the values of one fold
  sought in the keys of another; a set made of an OR over two folds of a
  path; a walk in one fold's order where the other's index finds a few;
  the fold missing from `to_document`; and two about a path twice in an
  index, one with the document made of an entry holding the folded text
  for the value, one with a sort by both.
- **One is equivalent:** ids merged in order for `order by nocase(_id)`
  (214.14).

One more passed for equivalent and wasn't: deciding by a field that
doesn't speak for its path (215.3). A plain key holds all that its fold
does, unless it is cut: `noaccent` drops marks, so a long name can have a
whole folded key beside a cut plain one, and two such entries would
have shared a decision. It has a test now.

## 215.11 Limits
- **The release that writes format 18 is a step without a way back** for
  the file, as each format was: 0.43.0 refuses it. An export goes back
  (GUIDE.md, "Upgrading").
- **Deferred until asked:** an index on a fold serving a plain `=`,
  `group by nocase(city)`, and `count_distinct` of a fold.
