---
name: trunkdb
description: Look into and change trunkdb database files with the `trunkdb` command — what collections they hold, what their documents look like, finding and counting documents, inserting, updating and deleting them, adding indexes, checking a file for damage, backing it up as JSON Lines. Use this whenever a task involves a trunkdb file (often `*.trunkdb`, with a `*.trunkdb.wal` beside it) or a database written by an app built on the trunkdb crate, even if the user just says "look at this database", "what's in this file" or asks a question about the data in it.
---

# Inspecting trunkdb files

trunkdb is an embedded document database: one file holds named
collections of schema-less JSON-like documents, each with an `_id`.
The `trunkdb` command reads such a file and answers in text and JSON
Lines, so you never need to read the file's bytes yourself: they are
pages of a B-tree, not text, and reading them only costs context.

Check the command is there with `trunkdb --help`. If it isn't, ask the
user before installing it (`cargo install --git
https://github.com/u-schmidt/trunkdb`, which needs Rust).

## Work from the outside in

A database can hold millions of documents, and everything a command
prints lands in your context. So learn the shape first, then ask
narrow questions:

1. **`trunkdb info <file>`** — the collections, how many documents
   each holds, and their indexes, and which trunkdb releases created
   and last wrote the file. A few lines; start here.
2. **`trunkdb fields <file> <collection>`** — every field path the
   documents have, in how many documents, and as which types. There is
   no schema, so this is the only way to know which fields exist
   without guessing from samples, and which are optional (count lower
   than the collection's) or mixed (several types). Paths are printed
   exactly as filters write them, so copy them. On a large collection
   add `limit 10000` to sum up a sample: it reads only those. **A count
   lower than the collection's** means the rest lack the field: a sum
   or a filter on it passes them over. **A path with several types** (`int 211, string 9`) matters: comparisons and
   `sum`/`avg` pass over the values of the other type without a word.
   Say so in your answer, with the counts; `references/filters.md`
   shows how to find those documents.
3. **`trunkdb find <file> <collection> '<filter>'`** — the documents a
   filter finds, one JSON document per line, then `found N documents`
   on stderr. Always give it `limit`, and `select` the fields you need:
   `'select name, team where status = "open" order by due limit 20'`.
4. **`trunkdb count <file> <collection> '<filter>'`** — how many
   documents a filter finds, the number alone on stdout; from index
   entries where they can tell, so it's cheap.
5. **`trunkdb aggregate <file> <collection> '<filter>' '<aggregate>'`**
   — counts, sums and the like per group, one JSON row per group, so
   only the totals reach you: `trunkdb aggregate app.trunkdb tasks
   'status = "open"' 'count() as n, sum(hours) as hours group by team
   order by n desc limit 10'`. `''` for no filter. The aggregate's
   language is in `references/aggregates.md`.
6. **`--explain`** after a filter (or an aggregate) says how it ran instead of what it
   found: the index used, entries and documents examined, the time. Use
   it when the user asks why a query is slow or whether an index helps.
   Its `instead:` lines are the plans it passed over, with the entries
   each would read; one marked `fewer` is the index to hint with
   `use index …`.
7. **`trunkdb get <file> <collection> <id>`** — one document by its id,
   written bare (`0192f0c4-…`) or as `id("…")`; exit code 1 if there is
   none.

`trunkdb watch <file> <collection> '<filter>'` prints what matches,
then what the running app changes, one JSON event a line (a filter
against `now`, `last_seen < now - 10m`, also as time passes: devices
going silent), and **doesn't end on its own**: run it only when the user wants to follow changes,
and end it after a few lines (`| head -n 5`) or let the user stop it.

`info`, `fields` and `check` take `--json` at the end: `info` and
`check` print one JSON object, `fields` one per path (`path`,
`documents`, `kinds`). Use it when you go on with `jq` or code; the
text is shorter to read.

There is no `now()`: for "today" or "overdue", write the moment
yourself, in UTC, `due < datetime("2026-11-02T00:00:00Z")`, or the day,
`due < date("2026-11-02")`, as the field holds, and say in your answer
which you used.

The filter language is SQL's `WHERE` with a few additions for nested
documents and arrays. Wrap the whole filter in single quotes for the
shell; strings inside it take double quotes (`'name = "Ada"'`, never
`"name = 'Ada'"`). Times come in three kinds, and each matches only
its own: a moment, `datetime("2026-10-01T12:00:00Z")`; a day,
`date("2026-10-01")`; a time of day, `time("14:05")`. `trunkdb fields`
says which a field holds (`datetime`, `date`, `time`): `date(…)` on a
field of moments finds nothing. A field of times that `fields` says
holds `string` was likely written from `chrono` or `jiff` types, which
trunkdb stores as text: `datetime(…)` doesn't match it, and it sorts
as text. Compare it with a string of the same form, and tell the user
it should be a `trunkdb::DateTime`. The common forms:

```text
status = "open" and hours >= 4
name contains "ann"                      (substring, any case)
title starts with "Fix"                  (a prefix, case counting)
nocase(name) = "ada"                     (any case; noaccent(name): any accents too)
notes matches "time-?out"                (a regex; "(?i)…" for any case)
team in ("core", "web")
due is null                              (null or missing)
last_seen < now - 10m                    (the clock, read once per read: now, now - 5m, now + 1h)
hours is string                          (a type: number, string, datetime, date, …)
exists(address.city)                     (present, null included)
tags[*] = "urgent"                       (any element of the array)
items has (sku = "A1" and qty > 2)       (one element meets all of it)
size(tags) > 2
created >= datetime("2026-01-01T00:00:00Z")
due < date("2026-12-01") and opens < time("09:30")
owner = id("0192f0c4-…")
select name, address.city where age > 30 order by name desc limit 10 offset 20
```

**A value from the user goes in a `--param`, never into the filter's
text**: `trunkdb find app.trunkdb users 'name = :name' --param
"name=$NAME"`. `:name` stands where a value does, after a comparison,
in `in (…)` or for the whole list (`team in :teams`, a JSON array), and
for a count (`limit :n`). The value is JSON (`20`, `true`, `"20"` for
the string), `id("…")`, `datetime("…")`, `date("…")` or `time("…")`,
or else the string as written,
quotes and all, and nothing in it can change the filter. A parameter
without a value, or a value without a parameter, is exit code 2.

For anything beyond these — backticks for names with spaces or that
are keywords, `@` inside `has`, how null and missing compare, what a
mistake message means — read `references/filters.md`.

## Two collections

There are no joins. A document refers to another by its id
(`"assignee": {"$id": "…"}`), and you put the two together yourself:

- **Names for ids:** group or find by the id, then read the few
  documents it refers to and put their names in your answer:
  `trunkdb aggregate app.trunkdb tasks 'status = "done"' 'sum(hours) as
  hours group by assignee'`, then `trunkdb find app.trunkdb users
  'select name'`.
- **By something of the other collection** ("the tasks of the web
  team's people"): find the ids first, then filter by them,
  `assignee in (id("…"), id("…"))`.
- **An id to write:** look it up, `trunkdb find app.trunkdb users
  'select _id where name = "Ada"'`, and write it as `{"$id": "…"}` in a
  document or an update.

## Making a query fast

`--explain` after `find` (or `aggregate`) shows which index it read and
how many entries, and its `instead:` lines what the others would have
read. Which conditions an index can serve is in `references/filters.md`;
in short, `=`, ranges, `in`, `starts with`, `is null` and a regex
beginning `^` and plain text (`matches "^Fix"`) can, while `!=`, `not
in`, `not`, `contains`, any other regex, `exists` and a type (`is
string`) read every document. A condition or sort on `nocase(name)`
needs an index on `nocase(name)`, one on `name` doesn't serve it, nor
the other way round; the same for `noaccent`. To speed up a query:

1. Run it with `--explain`. A `scan of every document` with many
   documents is what an index helps.
2. Rewrite what you can into conditions an index serves: `status in
   ("open", "late")` for `status not in ("done", "cancelled")`.
3. Add an index on the field the most selective condition is on, or on
   several, the `=` field first, then the range's: `trunkdb index
   app.trunkdb tasks add status due` serves `status = "open" and due <
   …`, and `status in ("open", "late") and due < …` too, each status's
   range of `due` read on its own. For text in any case, quoted for the
   shell: `trunkdb index app.trunkdb users add 'nocase(email)'`.
4. Run `--explain` again and show the user the entries before and
   after. `count` has no `--explain`: explain the same filter with
   `find`.

## Reading what it prints

Documents are compact JSON with tags for what JSON has no type for:
`{"$id": "…"}` (a document id, a UUIDv7, so ids sort by creation
time), `{"$date": "2026-10-01T12:00:00Z"}` (a moment, in UTC), `{"$date":
"2026-10-01"}` (a day), `{"$time": "14:05:00"}` (a time of day),
`{"$binary": "<base64>"}`, `{"$float": "NaN"}`. In a filter they are
written `id("…")`, `datetime("…")`, `date("…")` and `time("…")`. `5` is
an int and `5.0` a float; they compare equal.

A filter that doesn't parse exits with code 2 and shows the line with a
`^` under the mistake: fix that spot and run it again. A misspelled
collection is an error (exit 1), not an empty result.

## What not to do

- **Don't `export` to answer a question.** `trunkdb export <file>
  [out.jsonl]` writes every document of every collection. It's the
  backup to make before anything changes the file, and the way to hand
  the data to another tool, but `fields` and `find` answer questions
  for a fraction of the output. An export is JSON Lines: a first line
  `{"$trunkdb_export": 5}`, then for each collection a line
  `{"$collection": "…", "$indexes": […]}` and one line per document,
  and last `{"$end": {"collections": n, "documents": n}}`;
  `trunkdb import <new file> <export>` makes a database of it again.
  `trunkdb verify <export>` says whether one restores, by restoring it
  into a temporary file and checking it: run it on a backup before
  telling the user it's good, and before a change it's meant to undo.
- **Don't write unless the user asked for that change.** `insert`,
  `update`, `delete`, `index`, `drop`, `compact` and `import` write to
  the file (see "Changing documents" below). `info`, `check`, `export`,
  `find`, `fields`, `count`, `get`, `aggregate` and `watch` only read
  it and can't damage it.
- **"in use by another program"** means an app has the database open,
  which locks it: for a write, against every other open; for a read,
  against writes. Tell the user, and ask them to close the app. Don't
  copy the file to get around the lock, since a copy taken while the
  app writes can miss what is still in its `.wal` file.

## Changing documents

Each write is one atomic batch: it happens whole, or not at all. Work
like this:

1. **Count first.** Run the same filter with `count`, or the write with
   `--dry-run`, which makes the write without keeping it: it says how
   many documents it would change, or fails as the write would, and
   writes nothing. Tell the user the number if it isn't the one they
   expect.
2. **Back up before a large change:** `trunkdb export <file>
   backup.jsonl`, then `trunkdb verify backup.jsonl`. `import` of that
   into a new file undoes anything.
3. **Then write**, the filter and the update each one argument in
   single quotes:

```text
trunkdb insert app.trunkdb tasks '{"title": "Write docs", "status": "open"}'
printf '%s\n' '{"title": "a"}' '{"title": "b"}' | trunkdb insert app.trunkdb tasks -
trunkdb update app.trunkdb tasks 'status = "open" and due < datetime("2026-01-01T00:00:00Z")' \
  '{"$set": {"status": "late"}, "$inc": {"reminders": 1}}'
trunkdb update app.trunkdb counters 'name = "visits"' '{"$inc": {"n": 1}}' --upsert
trunkdb delete app.trunkdb tasks 'status = "done" and closed < datetime("2025-01-01T00:00:00Z")'
trunkdb index app.trunkdb tasks add status due      # one index on both, in that order
trunkdb index app.trunkdb users add email --unique
```

- **`insert`** takes one JSON object, or `-` and one per line on stdin;
  it prints each new id. Ids, moments, days and times of day are
  written `{"$id": "…"}`, `{"$date": "…"}` and `{"$time": "…"}` inside
  JSON. A collection that doesn't exist is an
  error, so a typo can't create one; add `--create` only when the user
  wants a new collection.
- **`update`** takes MongoDB's operators: `$set`, `$unset` (a list of
  paths), `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$push` (with
  `{"$each": […]}` for several), `$addToSet` (with `$each`), `$pull`,
  `$pop` (1 the last, -1 the first), and `$setOnInsert` with
  `--upsert`. A whole document isn't replaced: `{"title": "x"}` without
  an operator is refused. `--upsert` updates the one match, or inserts
  a document made of the filter's `=` conditions and the update.
  "updated N documents" counts the documents that changed: one already
  as the update leaves it doesn't count.
- **An update or delete that would change every document** of a
  collection is refused unless you add `--all`. Add it only when the
  user asked for all of them.
- **`batch`** commits several writes as one: a file of ops, or `-` for
  stdin, one JSON object a line, all written or none. Use it when the
  writes belong together ("mark the overdue tasks and log it"), or when
  one must only happen if something still holds:

  ```text
  trunkdb batch app.trunkdb - --dry-run --param now='datetime("2026-11-06T12:00:00Z")' <<'END'
  {"op": "require", "collection": "tasks", "filter": "due < :now and done = false"}
  {"op": "update", "collection": "tasks", "filter": "due < :now and done = false", "update": {"$set": {"overdue": true}}}
  {"op": "insert", "collection": "log", "document": {"what": "marked overdue tasks"}}
  {"op": "delete", "collection": "drafts", "filter": "empty = true"}
  END
  ```

  Each line has `op` and `collection`: `insert` takes `document`;
  `update` takes `filter` and `update` (operators as above); `delete`
  takes `filter`; `upsert` takes `filter` and `update`, and changes the
  one document found or inserts one made of the filter's `=`, printing
  its id; `require` and `require_none` take `filter` and stop
  the whole batch unless a document matches, or none does. Each op sees
  what the lines before it wrote. An update or delete with an empty
  filter needs `"all": true`. Run it with `--dry-run` first: it prints
  what each line would write and writes nothing. A failure names its
  line and writes nothing.
- **`drop`** removes a collection with its documents and indexes; it
  can't be undone without a backup. Confirm with the user first.
- **`index add`** on a unique index fails, and adds nothing, if two
  documents already share a value; `find` them with the field sorted
  to show the user which.

## Checking a file

`trunkdb check <file>` reads the whole file and reports problems, exit
code 1 if there are any. Run it when the user suspects damage, or
before trusting a file that came from elsewhere. `info` also shows
where the pages go and how much `compact` would save.

## From Python

When the task is Python code that uses a trunkdb file, or the `trunkdb`
command isn't there and `python -c "import trunkdb"` works, the module
does what the command does: `references/python.md` maps each command to
its call. The same care holds: `count` before `find`, a `limit` on
every `find`, and a write tried with `dry_run=True` and confirmed first.
