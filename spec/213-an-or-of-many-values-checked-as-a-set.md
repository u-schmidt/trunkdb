# 213. An OR of many values, checked as a set (`query.rs`, `values.rs`)

**Built 2026-12-02.** A filter whose OR names many ids,
`Condition::is_in("_id", ids)` (§61, §164), or many values of one
field, `Condition::is_in("from", values)`, cost one comparison per
branch for every document it looked at: n ids, n² comparisons. Now an
OR of 8 or more `Eq`s on one path is checked against a set of its
values, one lookup a document. The results are the same; nothing in the
API, the text, the file format or the ABI changed.

## 213.1 The problem
Measured in an application that loads the documents a query names by
an OR of their ids, release build: 10,000 documents, an
OR of all 10,000 ids took 348 ms, sorted with a limit 2.2 s, where the
same ids in 200 finds of 50 took 17 ms, and a `custom` condition checking
a `HashSet` of them over every document 11 ms. An OR of 5,000 values of
an indexed field took 155 ms, 36 ms in finds of 50. The application
chunked its ids, and kept a custom condition for the sorted case, to
get around it.

The plan was right: `ById` looks each id up in the primary index, the
`from` OR reads one range of its index per value (§28.4). What each
candidate then went through was not:
- **Its entry, on its bytes** (§104): `ById`'s entries, and the index's
  for `from`, decide the filter, so each key was checked against the OR
  branch by branch, `OnBytes::Any`, before the document was read. That
  was the 348 ms.
- **Its document, again** where a sort needed a field the key doesn't
  hold (`n`, for `sort_desc("n")`): the entry decided the match, but a
  match with no sort key in its entry is read, and a read candidate is
  checked against the whole filter, `Matcher::Any`, branch by branch
  again. That was the rest of the sorted case: two linear checks, not
  one. Not another plan: sorted and unsorted, the same lookups.

## 213.2 On documents
`Matcher::In`, made by `Matcher::of` from a `Condition::Any` of
`IN_SET_FROM` (8) or more branches, every one an `Eq` on the same path,
every value with a `Plain` form: a `HashSet` of those forms, and a
document matches if its value at the path, or on a path with `[*]` any
of them (§42.1), has a form in it.

`Plain` (`values.rs`) is a value as `eq` sees it, in a form that
hashes: two values `equal` finds equal have the same form, two it
doesn't have different ones. Bools, ints, strings, binary, ids,
date-times, dates and times as they are; a float with a whole value an
`i64` holds as that int (as `canonical`, §124.4, makes it), so `3.0`
finds `3` and `3` finds `3.0`, by exact value (§34.1). No form for null,
a float with a fraction or NaN, an array or an object:
- **An OR with such a value is checked branch by branch**, as before:
  `x in [null, …]` finds missing fields (§32), and arrays and objects
  compare by contents (§124). Rare in a list of ids or keys.
- **A document value with no form matches none of the set**, which is
  what the branches answer: a null or missing field equals no value
  with a form, a fraction or NaN no whole number nor anything else, an
  array or object no scalar, values of different kinds never (§34.1).

## 213.3 How many
8: below it an OR is checked branch by branch, as before, so small ORs,
`status in ["open", "closed"]`, make no set and read as they did. A set
costs a hash of each value once per read, and a hash per document;
around 8 comparisons cost about that. Not measured: the cases that
matter have hundreds or thousands of values, where any small number
does.

## 213.4 On index entries
`OnBytes::KeyIn`, made by `EntryMatcher::new` from the same kind of OR,
all on one of the index's fields: the encodings of its values, as an
`Eq` compares them (`key::encode_for`), in a set. And `OnBytes::IdIn`
for the id at the key's end: the ids among the values. Neither takes an
array or object value, which an `Eq` on bytes can't decide either
(§124.3). Each answers what the `Eq`s one by one answered, three-valued
(§104.2):
- a key part with no bytes is undecided, as `compare_part` leaves it;
- a part that is no value's encoding: no match, as every branch said
  (another kind, other bytes, or a value with no key);
- a part that is one's encoding: a match, or undecided where the key
  holds only part of the value (a cut string, a number past 2^53,
  §104.1), for the document to tell — and no match for an array or
  object's tag, which no scalar's encoding begins with anyway.
For an id, the key's id in the set or not. An `in` with an array or
object, or with any other branch, stays branch by branch.

## 213.5 Rejected
- **Skipping the check for candidates the lookup settled:** a `ById`
  candidate is a document whose id is in the list, so the OR of ids
  holds for it, and only the filter's other conditions need checking.
  It would fix `ById` alone: the OR of `from` values, one range per
  value, would still be checked branch by branch, and so would a scan
  with such an OR, an OR beside ids (§164), a count, an aggregate and a
  live query. It also needs the planner to say which conditions a read
  settled, which it says nowhere today. The set fixes the check
  wherever it runs.
- **Sorting the values and searching them** (no hashing): the same for
  documents, with `compare` as the order; but `compare` is no total
  order across kinds, and the forms a hash needs are needed for that
  as well.
- **A set for any OR of `Eq`s, on several paths:** a set per path, the
  rest branch by branch. Nothing asked for it; `is_in` builds one path.

## 213.6 Measured
`cargo run --release --bin many_ids` (new, in `bench/`): 10,000
documents of four fields and 200 bytes of text, an index on `from`
(two documents a value), Apple M1 Pro, 2026-12-02, each the mean of
three calls after one warm-up; before from one run on `main`, now the
median of three runs.

| read | results | before | now |
|---|---:|---:|---:|
| every document, no filter | 10,000 | 6.7 ms | 6.6 ms |
| an OR of every id | 10,000 | 347 ms | 14 ms |
| the same, sorted by `n` descending, limit 10 | 10 | 992 ms | 15 ms |
| the same, sorted by `n`, no limit | 10,000 | 986 ms | 16 ms |
| the same ids in finds of 50 | 10,000 | 15 ms | 15 ms |
| a custom condition on a set of the ids | 10,000 | 8.2 ms | 7.9 ms |
| an OR of 5,000 `from` values (indexed) | 10,000 | 137 ms | 20 ms |
| the same, sorted by `n` descending, limit 10 | 10 | 497 ms | 21 ms |

- **An OR of 10,000 ids costs what 10,000 lookups by id cost**, sorted
  or not, the same as finds of 50: 25 to 66 times faster. What is left
  over reading every document (7 ms) is a lookup per id, a descent of
  the primary index each, where the scan walks its leaves in order, and
  no one place: decoding, allocations, the B-tree, the set's hashing.
- **The `from` OR:** 20 ms, a range of its index read per value, two
  entries each.
- **The sorted case was 3 times the unsorted** before (992 ms against
  347, here; 2.2 s against 348 ms in the report, on bigger documents):
  the second, linear check of every read document. Now the same.

## 213.7 Tests
- `an_in_checked_as_a_set_answers_as_its_branches_did` (unit, `query.rs`):
  `in` lists of 8 to 19 values from §104's colliding values (equal
  numbers of either kind, numbers past 2^53, cut strings and binary,
  null, NaN, arrays, objects, ids, date-times, dates and times), half
  of them only values with a form, now and then a branch on another
  field or not an `Eq`; on documents and on keys of the primary index,
  one field, a nested one and compound keys of two and three, and on a
  path with `[*]`: the set answers exactly what the same OR, split into
  ORs of 7, answers branch by branch, three-valued on keys. Most lists
  made sets, and both answers came often.
- The whole suite, unchanged, as before.
- `tests/many_ids.rs`: whole finds — every id, a third of them with two
  that don't exist, ids twice; values of an indexed field, a multikey
  one with null among them, and a field of ints and floats — unsorted,
  sorted both ways with and without a limit and a skip, and counted,
  the same as the OR split into ORs of 7 and scanned; an OR of ids
  still `ById`, each document read and matched once; an aggregate.

## 213.8 Mutations
Twelve by hand (a scratchpad script, each run against both tests); 11
caught:
- no OR ever made a set (`IN_SET_FROM` out of reach): the unit test's
  count of sets.
- `plain` taking a float with a fraction as its whole part (`-1.5` as
  `-1`); null given a form; a whole float not as its int: both tests or
  the unit test.
- `Matcher::In` on a path with `[*]` reading only the first value; a
  set made with a branch on another field, or not an `Eq`, on documents
  and on keys; `KeyIn` a match for a cut key; `IdIn` a match for any id:
  the unit test.
- **Missed, and equivalent:** `KeyIn` answering no match for an empty
  key part, where it answers undecided as `compare_part` does. Every
  part of a key begins with its tag, so none is empty.
