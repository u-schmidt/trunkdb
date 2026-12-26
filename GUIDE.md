# trunkdb — guide

How to use trunkdb from Rust, by example. The [README](README.md) has
the short version; [DESIGN.md](DESIGN.md) says how each part works, and
the API documentation (`cargo doc --open`) lists every method. From
Python, [bindings/python/](bindings/python/README.md) shows the same
by example, documents as dicts; from C#, [bindings/dotnet/](bindings/dotnet/README.md).

## Getting started

trunkdb isn't on crates.io yet. Add it from git:

```toml
[dependencies]
trunkdb = { git = "https://github.com/u-schmidt/trunkdb" }
serde = { version = "1", features = ["derive"] }
```

```rust
use serde::{Deserialize, Serialize};
use trunkdb::{Database, DateTime, DocId, Document, IndexOptions, query::{Filter, Update}};

#[derive(Serialize, Deserialize)]
struct User {
    #[serde(rename = "_id")]
    id: Option<DocId>, // None on insert: one is made; filled in on every read
    name: String,
    email: String,
    team: String,
    age: i64,
    nick: Option<String>,
    tags: Vec<String>,
}

let db = Database::open("app.trunkdb")?;
let users = db.collection::<User>("users");
users.ensure_index_with("email", IndexOptions::new().unique())?; // once at startup; a no-op after
users.ensure_index("age")?;
users.ensure_index(["team", "age"])?; // compound: by team, in age order
users.ensure_index_with("nick", IndexOptions::new().sparse())?; // no entries for users without a nick

let id = users.insert(User { id: None, name: "Ada".into(), email: "ada@example.com".into(), team: "core".into(), age: 36, nick: None, tags: vec![] })?;
let ada = users.get(&id)?.unwrap(); // ada.id == Some(id)
let same = users.find_one(Filter::new().id(id))?; // a lookup, like get
let parsed: DocId = id.to_string().parse()?; // ids go to text and back

let oldest_adults = users.find(Filter::new().gte("age", 18).sort_desc("age").limit(10))?;
let youngest_in_core = users.find(Filter::new().eq("team", "core").sort_asc("age").limit(5))?;
let by_team_then_age = users.find(Filter::new().sort_asc("team").then_asc("age").limit(20))?;
let third_page = users.find(Filter::new().sort_asc("name").skip(40).limit(20))?;

let renamed = users.update_fields(Filter::new().eq("team", "core"), &Update::new().set("team", "platform").inc("age", 1))?;
let tagged = users.update_fields(Filter::new().id(id), &Update::new().add_to_set("tags", "admin").pull("tags", "guest"))?;
let queued = users.update_fields(Filter::new().id(id), &Update::new().mul("age", 2).push_all("tags", ["new", "beta"]).pop_first("tags"))?;

// One document per key: made from the filter's `eq`s the first time, counted after.
let visits = db.collection::<Document>("visits");
visits.upsert_fields(Filter::new().eq("page", "/home"), &Update::new().inc("hits", 1).set_on_insert("first", DateTime::now()))?;
```

## The id without serde's rename

With the `derive` feature (`trunkdb = { version = "0.22", features =
["derive"] }`), a struct says which field is its id, and the rename is
written for it:

```rust
#[trunkdb::document]
#[derive(Serialize, Deserialize)]
struct Task {
    #[id]
    id: Option<DocId>,
    title: String,
}
```

`#[trunkdb::document]` goes above the derive, which then sees
`#[serde(rename = "_id")]` where `#[id]` was. The id must be a `DocId`
or an `Option<DocId>`, on one field at most, or it doesn't compile.
Filters still name the field `_id`, or use `Filter::id`.

## Filters as text

A filter can also be written as text, in a language like SQL's `WHERE`,
for a search box, a config file or the command line. It compiles to the
same `Filter` the builders make (SPEC §111):

```rust
let filter: Filter = r#"team = "core" and age >= 30 order by name limit 10"#.parse()?;
let found = users.find(filter)?;

let page = Filter::new().eq("team", "core").sort_asc("name").skip(40).limit(20);
assert_eq!(page.to_string(), r#"team = "core" order by name limit 20 offset 40"#);
```

`is null`, `in (…)` for one of a list of values, `exists(…)`,
`size(…)`, `has (…)` for one element of an array, `not`/`and`/`or` and
`select` are there too; a mistake comes
back as `ParseFilterError`, with its line and column.

### Text without case or accents

Strings compare by their characters' code points: `=` tells `Ada` from
`ada`, and a sorted list has `Ulm`, `Zelt`, `erde`, `Übung`, in that
order. Two functions around a path leave that out, in a comparison and
in a sort (SPEC §214):

```rust
use trunkdb::{noaccent, nocase};

let ada = users.find(Filter::new().eq(nocase("name"), "ADA"))?;
let page = Filter::new().sort_asc(noaccent("name")).then_asc("name").limit(20);
assert_eq!(page.to_string(), "order by noaccent(name), name limit 20");
```

- **`nocase`** ignores case: `Straße` is `STRASSE`, but `schön` isn't
  `schon`. For finding a name however it was typed.
- **`noaccent`** ignores case and the marks on Latin letters: `Übung`
  sorts with `u`, `München` is found by `starts with "mun"`. For lists
  people read, and search boxes. It isn't any one language's order:
  Swedish puts `ä` after `z`.

The value beside it is folded as well, the document isn't changed, and
what isn't a string compares as always.

An index serves them if it is on the same function around the same path
(SPEC §215); a unique one keeps two spellings of one value apart:

```rust
use trunkdb::{IndexOptions, noaccent, nocase};

users.ensure_index_with(nocase("email"), IndexOptions::new().unique())?;
users.ensure_index(noaccent("name"))?;              // sorted lists, search boxes
users.ensure_index(("team", noaccent("name")))?;    // a tuple where only some have one
```

It doesn't serve `email = "ada@example.org"` without the function, so
write the query as the index is; an index on `email` can stand beside
it. Selecting or grouping by the field reads the document, as the index
has only the folded text.

### A regex

`matches` takes a regex, the `regex` crate's syntax, matching anywhere
in a string unless `^` or `$` anchor it; `(?i)` ignores case (SPEC
§169). In code it is `Filter::regex` with a `Regex`, compiled once:

```rust
use trunkdb::query::Regex;

let timeouts: Filter = r#"notes matches "(?i)time-?out""#.parse()?;
let fixes = Filter::new().regex("title", Regex::new("^Fix(es)? ")?);
```

Matching takes time linear in the string, whatever the pattern, so a
pattern from a user can't make a query hang; there are no
backreferences or look-arounds. A pattern that begins `^` and plain
text, as `^Fix` does, reads an index on the field as `starts with` does;
any other is checked on every document. The `regex` feature, on by
default, brings it; `default-features = false` leaves it, and two
dependencies, out.

### Parameters

A value that comes from outside, a user's input or a setting, goes in
as a parameter, never with `format!` into the text: a name like
`x" or true or name = "y` would change what the filter says. `:name`
stands where a value does, and the values come apart, as `@name` and
`SqlParameter` do in ADO.NET (SPEC §163):

```rust
use trunkdb::query::{Params, Template};

let by_team: Template<Filter> = "team = :team and age >= :min order by name limit :n".parse()?;
let filter = by_team.bind(&Params::new().set("team", team).set("min", 30).set("n", 10))?;
let found = users.find(filter)?;
```

A template is read and checked once, and binds any number of times;
`params()` lists its names. A parameter stands after a comparison, in
an `in` list or for the whole of one (`team in :teams`, an array), and
where a count does (`limit`, `offset`, `size(…)`), never for a field.
A value means what writing it there would mean, with its type: the
string `"5"` stays a string. A missing value, one the text has no
parameter for, or one that doesn't fit (`limit :n` with `-1`) is a
`BindError`. `Template<Condition>` and `Template<Aggregate>` work the
same way, and `trunkdb` takes the values as `--param team=core`.

## Moments, days and times of day

Three types hold time, each stored, compared and indexed as itself
(SPEC §69, §173), as C# has `DateTime`, `DateOnly` and `TimeOnly`:

- `DateTime` (or a `SystemTime` field): a moment, in UTC, to the
  nanosecond. `datetime("2026-11-07T14:05:00Z")` in a filter's text.
- `Date`: a day in the calendar, no time and no zone: a birthday, a due
  date. `date("2026-11-07")`.
- `Time`: a time of day, no date: opening hours. `time("14:05")`.

```rust
use trunkdb::{Date, DateTime, Time};

#[derive(Serialize, Deserialize)]
struct Shift {
    day: Date,
    starts: Time,
    logged: DateTime,
}

shifts.ensure_index("day")?;
let this_week: Filter = r#"day >= date("2026-11-02") and day < date("2026-11-09")"#.parse()?;
let today = DateTime::now().date(); // in UTC
let nine = today.at(Time::from_hms(9, 0, 0).unwrap()); // Some(DateTime), in UTC
```

Each compares only with its own kind: `date("2026-11-07")` never
equals a moment, not even its midnight, and a filter on a field of
moments writes a moment. `trunkdb fields` says which a field holds:
`datetime`, `date` or `time`. A date adds days by its count since
1970, `Date::from_days_since_epoch(day.days_since_epoch() + 7)`; for
months, zones and the rest, convert to `jiff` or `chrono`.

### Counted from now

`now` in a comparison is the time the read takes, read once per read
(SPEC §203); `now - 10m` and `now + 1h` move it, in the units a window
takes (`d`, `h`, `m`, `s`, `ms`, `us`, `ns`):

```rust
use std::time::Duration;

let ten_minutes = Duration::from_secs(600);
let silent = devices.find(Filter::new().older_than("last_seen", ten_minutes))?; // last_seen < now - 10m
let recent: Filter = "at >= now - 5m".parse()?;                                 // newer_than("at", 5 min)
let due: Filter = "due < now + 1h and done = false".parse()?;
```

An index on the field bounds the read as for any date-time. Compare
with `<`, `<=`, `>` or `>=`: `= now` holds for a nanosecond at most,
and is refused. `Filter::now_is(time)` gives the filter as it reads at
a time of your choosing, for an answer you can repeat or a test.

A live query or aggregate against `now` is read again as time passes
(SPEC §204), so a device that stops reporting is seen with nothing
written:

```rust
let silent = devices.watch(Filter::new().older_than("last_seen", ten_minutes))?;
```

With an index on `last_seen`, a thread of trunkdb's (`trunkdb-clock`)
finds the moment the next device goes silent with one seek, and reads
the live query again then; without one, every
`OpenOptions::clock_every` (1 s). Time moves a document in or out of a
live query and changes none: `Entered` and `Left`, never `Changed`. A
read-only open takes it too (SPEC §205): beside the application, the
look that reads again at each commit (`OpenOptions::watch_every`, 100
ms) also reads again at the moment; alone, the thread does.

### With `chrono` or `jiff`

Store trunkdb's types, and convert where the program does calendar
work. A `chrono::DateTime<Utc>` or `jiff::Timestamp` field serializes as
a string, and trunkdb stores it as one (SPEC §69.5): a filter with
`datetime(…)` never matches it, a window by time leaves it out, and it
sorts as text, `…:00.500Z` before `…:00Z`. Nothing warns; `trunkdb
fields` shows `string`.

The text is the bridge, with each crate's own parsing. trunkdb writes
RFC 3339 in UTC and reads any offset, so the moment is kept whatever
zone it came from:

```rust
let c: chrono::DateTime<chrono::Utc> = shift.logged.to_string().parse()?;
let logged: trunkdb::DateTime = c.to_rfc3339().parse()?;

let j: jiff::Timestamp = shift.logged.to_string().parse()?;
let logged: trunkdb::DateTime = j.to_string().parse()?;

let day: trunkdb::Date = chrono_date.to_string().parse()?; // "2026-11-07"
let starts: trunkdb::Time = jiff_time.to_string().parse()?; // "14:05:00"
```

- A jiff `Zoned` writes its zone's name, `…+01:00[Europe/Berlin]`,
  which trunkdb refuses: convert its `.timestamp()`.
- A chrono `NaiveDateTime` has no zone, so no moment: say which, as
  `.and_utc()`, first.
- Years past 9999 are written with a sign, `+10000-01-01T00:00:00Z`:
  chrono reads them, jiff can't hold them.

## A condition of your own

For a test no operator covers, a closure: name the fields it reads, and
it gets a document of just those (SPEC §136):

```rust
use trunkdb::{Document, query::Condition};

let at_example = Condition::custom(["email"], |user| {
    let email = user.get("email").and_then(Document::as_str);
    email.is_some_and(|email| email.ends_with("@example.com"))
});
let found = users.find(Filter::new().eq("team", "core").and(at_example))?;
```

The `(team, age)` index narrows the read; the closure runs on what it
leaves. A closure alone scans the collection, and has no text form. If
it panics, `find` returns `Error::ClosurePanicked`, and the database
carries on.

The closure must not read or write the database: it can run while a
write holds the database's lock, and would wait for itself. Give it
what it needs beforehand (`move` the fences in). To read or write in
response to a match, use `watch` (below): its events arrive on your
own thread, where anything goes.

## A sort of your own

To sort by something no field holds, a distance or a score, give a
closure that turns each match into a number (SPEC §154). It gets the
fields it names, as `custom` does, and `_id` only if you name it too:

```rust
let (lat, lon) = (52.52, 13.40);
let nearest = restaurants.find(
    Filter::new()
        .gte("lat", lat - 0.1) // a band an index on `lat` reads
        .lte("lat", lat + 0.1)
        .sort_by_key(["lat", "lon"], move |r| {
            let (a, b) = (r.get("lat")?.as_f64()?, r.get("lon")?.as_f64()?);
            Some((a - lat).hypot((b - lon) * lat.to_radians().cos()))
        })
        .limit(10),
)?;
```

- **Smallest first;** `sort_by_key_desc` for the best scores first.
  Equal keys go by `then_asc`/`then_desc` fields after it, then by id.
- **`None` leaves a match out,** as if it didn't match: here, a
  restaurant without a position. `count` agrees with `find`.
- **With a limit, memory stays small:** only the best ten are kept as
  the matches are read. Every match is still read and its key
  computed, so narrow the read with conditions an index serves, as the
  band on `lat` does.
- **It works everywhere a sort does:** `find`, `count`, `cursor`, the
  writes (`delete_many` of the ten nearest), `aggregate`, and `watch`,
  for a live list of the ten nearest vans.
- The same for exact nearest vectors, a few thousand of them, by a
  distance you compute; and, as with `custom`, a panic fails the call
  with `Error::ClosurePanicked`, and there is no text form.

## Atomic batches

A batch spans collections and commits all of its writes or none:

```rust
#[derive(Serialize, Deserialize)]
struct Event {
    user: DocId,
    what: String,
}

let events = db.collection::<Event>("events");
let mut batch = db.batch();
let grace = batch.insert(&users, User { id: None, name: "Grace".into(), email: "grace@example.com".into(), team: "core".into(), age: 45, nick: None, tags: vec![] })?;
batch.insert(&events, Event { user: grace, what: "joined".into() })?; // the id is known before the commit
batch.commit()?; // both, or neither: after a crash too
```

Operators go in a batch too, on one document by id, made at the commit
to the document as the ops before leave it (SPEC §144):

```rust
let mut batch = db.batch();
batch.update_fields(&users, &grace, &Update::new().inc("age", 1))?;
batch.update_fields(&users, &id, &Update::new().add_to_set("tags", "mentor"))?;
batch.commit()?;
```

A batch can also check, at the commit, that what it was decided on
still holds (SPEC §162). `require` must find a document matching its
filter, `require_none` must find none; each is checked after the ops
before it, under the same lock as the writes, so no other write comes
in between. If one fails, nothing is written:

```rust
use trunkdb::Error;

let mut batch = db.batch();
// Only while the email is free among active users: a rule no unique index holds.
batch.require_none(&users, Filter::new().eq("email", "grace@example.com").eq("active", true))?;
batch.insert(&users, grace)?;
match batch.commit() {
    Ok(_) => {}
    Err(Error::PreconditionFailed { op, .. }) => println!("op {op} no longer holds: nothing written"),
    Err(other) => return Err(other),
}
```

With `Filter::id`, `require` holds one document to what the program
read. A program that keeps a `version` field writes back only what it
read at that version, and reads again otherwise:

```rust
let mut batch = db.batch();
batch.require(&contacts, Filter::new().id(id).eq("version", read_version))?;
batch.update(&contacts, &id, changed_with_the_next_version)?;
batch.commit()?; // Error::PreconditionFailed if another write came first
```

A batch writes by a filter too (SPEC §168): `update_many` makes its
operators to every document the filter finds at the commit, after the
ops before it, and `delete_many` deletes them, so nothing writes
between finding them and changing them. `commit` says how many
documents each op wrote, and `dry_run` what it would, writing nothing:

```rust
let next = Filter::new().eq("state", "queued").sort_asc("at").limit(1);
let mut batch = db.batch();
batch.require(&jobs, Filter::new().eq("state", "queued"))?; // or nothing to take
batch.update_many(&jobs, next, &Update::new().set("state", "taken"))?;
batch.insert(&events, Event { user: grace, what: "took a job".into() })?;
let written = batch.commit()?;
assert_eq!(written.counts(), [0, 1, 1]);
```

An upsert goes in a batch too (SPEC §175): the one document the filter
finds gets the operators, or one made of its `eq`s is inserted, at the
op's place. `upserted` says which, and the id:

```rust
let mut batch = db.batch();
batch.upsert_fields(&visits, Filter::new().eq("page", "/home"), &Update::new().inc("hits", 1))?;
batch.upsert_fields(&totals, Filter::new().eq("site", "main"), &Update::new().inc("hits", 1))?;
let written = batch.commit()?;
let made = matches!(written.upserted(0), Some(Upserted::Inserted(_)));
```

Several matches fail the whole batch, and a filter with a sort, skip or
limit is refused when added: only its conditions count.

From the command line, `trunkdb batch` commits a file of such ops, one
JSON object a line, as one batch, and names the line a failure came
from:

```sh
trunkdb batch app.trunkdb - --param now='datetime("2026-11-06T12:00:00Z")' <<'END'
{"op": "update", "collection": "tasks", "filter": "due < :now and done = false", "update": {"$set": {"overdue": true}}}
{"op": "insert", "collection": "log", "document": {"what": "marked overdue tasks"}}
END
```

### Ops as text, from a program

A program that gets its writes as JSON, from a web request, a script or
another language, hands them to the library as the command does
(SPEC §178): `BatchLines` reads the lines, `Update` reads operators,
`Params` reads an object of values:

```rust
use trunkdb::BatchLines;
use trunkdb::query::{Params, Update};

let params: Params = r#"{"now": {"$date": "2026-11-06T12:00:00Z"}}"#.parse()?;
let ops = BatchLines::read(request_body, &params)?;   // every line checked first
let (batch, ids) = ops.batch(&db)?;                   // each insert's new id
let written = batch.commit()?;

let update: Update = r#"{"$inc": {"hits": 1}, "$set": {"seen": true}}"#.parse()?;
```

A mistake names its line, and a filter's says where in the filter; a
commit that fails finds its line with `ops.failed_line(&db, &error)`.

## Hearing about changes

`subscribe` hands out a receiver that hears of every batch committed
after it, from any thread (SPEC §135):

```rust
use trunkdb::Change;

let changes = db.subscribe()?;
let watcher = std::thread::spawn(move || {
    for commit in changes {                // waits for each commit
        for change in &commit.changes {
            match change {
                Change::Inserted { collection, id, .. } => println!("new in {collection}: {id}"),
                Change::Updated { collection, id, .. } => println!("{id} in {collection} written"),
                Change::Deleted { collection, id, .. } => println!("{id} gone from {collection}"),
                Change::Dropped { collection, .. } => println!("{collection} dropped"),
                _ => {}
            }
        }
    }                                      // ends when the database is dropped
});
```

- **One report per batch**, in the order they committed, sent once the
  batch is durable and reads see it: a `get` of the id finds it. A
  batch that failed is never reported.
- **Each document once, with what the batch did to it in all:**
  inserted and then updated is `Inserted`, inserted and deleted in one
  batch isn't listed at all. `drop_collection` is one `Dropped`.
- **Ids, not documents:** read the document if you need it. A later
  commit may have changed it since.
- **The writer never waits** for a subscriber, so the receiving thread
  may write to the database itself. Reports it hasn't read yet wait in
  memory.
- **A report is lost if the program stops** between a commit and its
  report. Where an event must not be lost, write it as a document in
  the same batch as the change, and work those off.

## Watching a filter

`watch` keeps a filter as a live query: it tells you which documents
come to match it and which no longer do (SPEC §138). With each van's
position in one document, entering the depot is its document coming to
match:

```rust
use trunkdb::Live;

let in_depot = vans.watch(Filter::new().eq("zone", "depot"))?;
std::thread::spawn(move || {
    for event in in_depot {                 // waits for each event
        match event {
            Ok(Live::Entered { id, doc, .. }) => println!("{id} arrived: {doc:?}"),
            Ok(Live::Left { id, .. }) => println!("{id} left"),
            Ok(Live::Changed { id, .. }) => println!("{id} moved within"),
            Ok(_) => {}
            Err(e) => eprintln!("{e}"),     // the query has ended, or a T didn't convert
        }
    }
});
```

- **What matches now comes first,** each as `Entered`, then the changes.
- **Every commit is checked as it commits,** against the state it
  left: a van that came and went before you read is reported twice,
  `Entered` and `Left`, each with the document as it was then.
- **`Left` holds `None`** for a document deleted, or its collection
  dropped.
- **Any condition goes,** a `Condition::custom` with your geometry
  among them; `select` cuts what is handed out. A skip, or a limit
  without a sort, is refused.
- **Yours to handle:** GPS noise flipping a position in and out at a
  fence's edge, and pings that arrive late after a tracker was offline
  (apply them in the order of their time).
- **In another process,** opened read-only beside the application (an
  admin tool, a dashboard), `watch` and `watch_aggregate` report its
  commits too: they are read again every `OpenOptions::watch_every`
  (100 ms) and compared, so several commits between two looks come as
  one, and a van that came and went between them isn't seen (SPEC
  §195). `trunkdb watch app.trunkdb vans 'zone = "depot"'` prints them
  as JSON lines.

### A list in order

With a sort, and a limit or none, a live query is a list: "the ten
fastest vans", kept as they change (SPEC §145). Each event says where
in the list, and applied one after another they give what `find`
answers:

```rust
let fastest = vans.watch(Filter::new().sort_desc("speed").limit(10))?;
let mut list: Vec<DocId> = Vec::new();
for event in fastest {
    match event? {
        Live::Entered { id, at: Some(at), .. } => list.insert(at, id),
        Live::Left { from: Some(from), .. } => { list.remove(from); }
        Live::Changed { id, from: Some(from), at: Some(at), .. } => {
            list.remove(from);
            list.insert(at, id);
        }
        _ => {}
    }
}
```

- **`Left` is also pushed out:** a faster van came in, and the tenth
  still drives. Its document comes with it.
- **A van that slows down past the tenth** brings in the eleventh,
  which nothing wrote: trunkdb reads the filter again for it. An index
  on the sort field keeps that a walk of ten entries.
- **Vans nobody wrote are never reported;** their places shift as
  others are taken out or put in before them.

## Reads that agree with each other

Each call reads the database as it is at that moment, so a write on
another thread can land between two calls. A snapshot is one moment
for as many reads as you like, in every collection, and holds up
nobody:

```rust
let snapshot = db.snapshot()?;
let users = snapshot.collection::<User>("users"); // a View<User>: reads only
let how_many = users.count(Filter::new())?;
let everyone = users.find(Filter::new())?; // how_many == everyone.len(), always
snapshot.export(std::fs::File::create("backup.jsonl")?)?; // the same moment
```

Drop it when the reads are done: while it's open, pages changed since
stay in memory as they were, and `compact` is refused. A `cursor` is a
snapshot of its own, for as long as it's iterated.

That memory has a limit, 256 MiB unless `OpenOptions::snapshot_memory`
says otherwise. A snapshot left open beside so many writes that it's
passed is ended, the oldest first: its reads return
`Error::SnapshotTooOld`, and a new snapshot reads on. Writes are never
held up or refused for it. `db.snapshot_info()` shows how much is kept.

## Reading only some fields

`select` hands out only the fields it names, and each document's `_id`,
as a SQL column list does (SPEC §106):

```rust
use trunkdb::Document;

let rows = db
    .collection::<Document>("users")
    .find(Filter::new().eq("team", "core").select(["name", "address.city"]))?;
// [{"_id": ..., "name": "Ada", "address": {"city": "London"}}, ...]
```

- `_id` comes first, then the paths in the order selected, nested as
  stored.
- A missing field is left out; a stored `null` is kept.
- A path doesn't walk into arrays: `items[*].sku` selects `items` whole.
- The filter and the sort see the whole document.
- Writes ignore it: `update_many` is given the whole document, since
  what it returns is written back.

The fields not selected are skipped, not decoded. Where an index holds
the filter's fields and every selected one, a match comes from its index
entry and the document isn't read at all: `(status, created)` answers
"the queued, newest first, their status and creation" from the index
alone, if `created` is a date-time. Booleans, strings, ids,
date-times, dates and times of day can come from an entry. Numbers and nulls are read from the
document, because the key keeps neither a number's type nor whether a
null field is there.

`except` is the other way round: every field but the ones it names,
for a large field a list doesn't show (SPEC §143):

```rust
let list = notes.find(Filter::new().eq("team", "core").except(["body", "meta.raw"]))?;
// in text: select * except body, meta.raw where team = "core"
```

What's left keeps its stored order, `_id` stays, and an object emptied
by it stays as `{}`. After a `select`, it takes out of what the
selection hands out.

A typed collection can also be opened with a smaller type: serde
ignores the fields it doesn't declare, so this hands back only names
and teams:

```rust
#[derive(Serialize, Deserialize)]
struct UserSummary {
    name: String,
    team: String,
}

let summaries = db.collection::<UserSummary>("users").find(Filter::new().eq("team", "core"))?;
```

Read through it, never write: `update`, `upsert`, `insert` and the
typed `update_many` store the whole value, so a `UserSummary` written
back replaces the user and drops every field it lacks. `update_many`
does so even where its closure changes nothing, and so does a full
type of an older build of the application, which lacks a field a newer
one added. To change some fields and keep the rest as stored, use
`update_fields` (SPEC §184.3).
A typed read decodes each document straight into the type, so the
fields a summary doesn't declare are skipped, not built (SPEC §99).

## Counting and summing by group

`aggregate` puts the documents a filter finds in groups and sums them up,
as SQL's `GROUP BY` does (SPEC §107):

```rust
use trunkdb::query::{Aggregate, Condition};

let per_status = db.collection::<Document>("tasks").aggregate(
    Filter::new().eq("tenant", "t1"),
    &Aggregate::new()
        .group_by("status")
        .count().named("n")                  // the group's documents
        .avg("tries").named("average_tries") // the mean of `tries`
        .max("created").named("newest")      // the largest `created`
        .having(Condition::gt("n", 10))      // rows whose "n" is over 10
        .sort_desc("n"),
)?;
// [{"status": "Done", "n": 340, "average_tries": 4.5, "newest": ...}, ...]
```

- A column says what it computes, then `named` gives it its name in
  the row, as SQL's `AS` does: `sum("tries").named("total")` is
  `sum(tries) AS total`. A column without a name doesn't compile.
- The filter picks the documents, sort and limit included, as for
  `find`; the rows have the group's values and each column, no `_id`.
- A missing field groups with `null`; `5` and `5.0` are one group.
- **Rows as your own struct:** `aggregate_as::<PerStatus>(filter,
  &aggregate)`, a field per group field and column, by name; an
  `Option` where a value may be `null` (SPEC §148).
  `watch_aggregate_as` does the same for a live aggregate.
- `sum` and `avg` add only numbers, exactly, in any order; a mean is
  rounded once, so it is finite wherever the numbers are; `min` and
  `max` pass over nulls.
- Without `group_by`, one row of everything, even of nothing.
- **As text,** as a filter has one: `"count() as n, avg(tries) as
  average_tries, max(created) as newest group by status having n > 10
  order by n desc".parse::<Aggregate>()?`, and `to_string()` writes it
  back (SPEC §157). `trunkdb aggregate` takes the same text.

A column can count or sum only some of a group's documents: `filter`
before its `named` gives that one column a condition, SQL's `FILTER
(WHERE …)` (SPEC §126). The groups and the other columns still see
every document the filter finds:

```rust
let per_team = db.collection::<Document>("tasks").aggregate(
    Filter::new(),
    &Aggregate::new()
        .group_by("team")
        .count().named("tasks") // every task of the team
        .count()                // only the open ones
        .filter(Condition::eq("status", "open"))
        .named("open_tasks")
        .avg("hours")           // the mean of `hours`, only over hours >= 4
        .filter(Condition::gte("hours", 4))
        .named("mean_long_hours"),
)?;
// [{"team": "a", "tasks": 12, "open_tasks": 3, "mean_long_hours": 6.5},
//  {"team": "b", "tasks": 4, "open_tasks": 0, "mean_long_hours": null}]
```

- `filter` belongs to its column, not to the aggregate:
  to leave documents out of every column, put the condition in the
  `Filter` instead. Then a team with no open task has no row at all.
- A team none of whose documents meets a column's condition is still a
  row: `0` for a `count` or `sum`, `null` for the others.
- Two `filter`s on one column are ANDed.

Three more columns tell what a group holds rather than add it up
(SPEC §146): `count_distinct` counts its different values, and `first`
and `last` take the value of its first or last document:

```rust
let vans = db.collection::<Document>("pings").aggregate(
    Filter::new(),
    &Aggregate::new()
        .group_by("van")
        .last("pos").by("at").named("where") // the position of the newest `at`
        .count_distinct("driver").named("drivers"),
)?;
// [{"van": "v1", "where": {"lat": 52.5, "lon": 13.4}, "drivers": 2}, ...]
```

- **First and last are by id** unless `by` names a field: by id is the
  order documents were written in, which pings sent late, after a
  tracker was offline, don't follow. `by("at")` does.
- **The last document's value, even a missing one:** `null` if it has
  none. `.filter(Condition::exists("pos"))` before `named` takes the
  last that has one.
- **`count_distinct` counts as `=` compares:** `5` and `5.0` once, `null`
  and missing not at all.

### Per element of an array

`unwind` makes each document one per element of an array before it is
grouped, MongoDB's `$unwind` (SPEC §147): sales per sku over the items
of every order.

```rust
let per_sku = db.collection::<Document>("orders").aggregate(
    Filter::new().gte("placed", since),     // picks orders, before unwinding
    &Aggregate::new()
        .unwind("items")                    // `items` is one element now
        .group_by("items.sku")
        .sum("items.qty").named("sold")     // that element's qty
        .count().named("lines"),
)?;
// [{"items": {"sku": "a-1"}, "sold": 40, "lines": 12}, ...]
```

- **Fields of one element go together:** `items.sku` and `items.qty`
  are the same item's.
- **An empty array, `null` or a missing field** leaves the order out; a
  value that isn't an array is one element.
- **Each element counts:** tags `["a", "a"]` are two in group `"a"`.
- **Unwind again** for an array inside: `.unwind("items")
  .unwind("items.parts")`.
- It reads the documents: a multikey index's entries aren't the
  elements an unwind makes (a value repeated is one entry, an object
  element none).

Where an index holds the fields an aggregate reads, its entries answer
`count`, `avg`, `min`, `max` and `count_distinct` without reading the
documents: "tasks
per status" on `(status, created)` counts the index's leaves. `sum`
reads its numbers from the documents, as the key doesn't keep whether
a number is an `Int` or a `Float`; `first` and `last` read theirs too.
A column's condition is decided from
the entries too, where the index holds the fields it names.
`explain_aggregate` says how it ran.

### Per minute, per day

A date-time is stored to the nanosecond, so grouping by it makes a
group of nearly every document. `group_by_trunc` cuts it down to the
start of its minute, hour, day, week, month or year first, SQL's
`date_trunc`; `group_by_date` takes its day, as a `Date` (SPEC §209):

```rust
use std::time::Duration;
use trunkdb::query::{Aggregate, Trunc};

let per_minute = db.collection::<Document>("readings").aggregate(
    Filter::new().gte("at", since),
    &Aggregate::new()
        .group_by("server")
        .group_by_trunc("at", Trunc::every(Duration::from_secs(60)))
        .count().named("n")
        .avg("load").named("mean"),
)?;
// [{"server": "a", "at": 2026-11-23T14:37:00Z, "n": 58, "mean": 0.4}, ...]
```

- **As text:** `count() as n group by server, trunc(at, 1m)`;
  `trunc(at, 15m)`, `trunc(at, 1d)`, `trunc(at, week)`, `trunc(at,
  month)`, `trunc(at, year)`; `date(at)` for the day as a date.
- **The row holds the bucket's start** at the field's own path, `at`
  here; `having` and `order by` name it so.
- **In UTC:** a day is a UTC day, as date-times are stored. A local day
  needs a field of your own for now.
- **Cut down, never rounded:** 14:37:59.9 is in 14:37. A duration is
  counted from 1970, so `15m` starts at :00, :15, :30 and :45.
- **A date** is cut by whole days, weeks, months or years; **any other
  value** (a number, text, `null`) groups as it is, so a document stored
  with the wrong type shows up as a row of its own.
- **An index answers it** where it holds every field the aggregate
  reads and the filter's range is one it walks: `(at, server, load)`
  here, `at` first for `at >= since`. No document is read. Where the
  cut field is the last group field in the index, `(server, at)` for
  one server's minutes, a `count` takes a bucket a leaf at a time: a
  million readings a second apart, per hour on an index on `at`, 15 ms
  against 0.7 s from the documents (SPEC §212). A `sum` still reads
  documents.

## The last five minutes, live

`window` keeps the documents close to the newest one, and
`watch_aggregate` runs an aggregate again at every commit to its
collection, telling you how its rows changed (SPEC §139). An alert
for each server whose mean load over the last five minutes is over
0.8:

```rust
use std::time::Duration;
use trunkdb::LiveRow;

readings.ensure_index("at")?;                 // the window reads through it
let busy = Aggregate::new()
    .group_by("server")
    .avg("load").named("mean")
    .window("at", Duration::from_secs(300))   // within 5 minutes of the newest
    .having(Condition::gt("mean", 0.8));
let alerts = readings.watch_aggregate(Filter::new(), &busy)?;
std::thread::spawn(move || {
    for event in alerts {
        match event {
            Ok(LiveRow::Entered { row, .. }) => println!("busy: {row:?}"),
            Ok(LiveRow::Left { group, .. }) => println!("calm again: {group:?}"),
            Ok(LiveRow::Changed { row, .. }) => println!("still busy: {row:?}"),
            Ok(_) => {}
            Err(e) => eprintln!("{e}"),       // it has ended
        }
    }
});
```

- **Five minutes back from the newest reading, not from the clock:**
  only a write changes the answer. A server that stops reporting ages
  out as the others report on, and its alert ends with `Left`. Five
  minutes back from the clock is a filter, `at >= now - 5m`, and read
  again as time passes ("Devices that go silent").
- **Every row first,** as `Entered`, then only what changed: a row in
  or out of the result, or `Changed` where a value really changed.
- **`Left` has the row as it is now,** under the limit, or `None` once
  the group has no readings left; `group` says which it was.
- **Rows of your own:** `watch_aggregate_as::<Load>` hands out each
  `row` as a `Load`, converted as you receive it; one that doesn't
  convert is an `Err`, and the events after it still come.
- **"The last ten readings"** is a filter, `sort_desc("at").limit(10)`,
  not a window; the two together are refused.
- **It runs whole at every commit to the collection:** with a window
  and an index on its path it reads a few documents. Without one, it
  reads every match each time.

### A window for each group

Where servers report at rates far apart, the window of all leaves out
the slow ones. Each group can have a window of its own instead (SPEC
§174), SQL's `row_number() over (partition by server …)`:

```rust
// The mean of each server's last ten readings.
let recent = Aggregate::new()
    .group_by("server")
    .avg("load").named("mean")
    .newest_per_group("at", 10);
// Each server's last five minutes, counted from its own newest reading.
let lately = Aggregate::new()
    .group_by("server")
    .max("load").named("peak")
    .window_per_group("at", Duration::from_secs(300));
```

- **A server that stops reporting keeps its last readings,** and its
  row. Want it to age out? Use `window`, or both: the window of all
  comes first, then each group's.
- **By count, any value that sorts:** a date-time, a sequence number.
  Equal values go by id, the later one newer; `null` and missing are
  left out.
- **It reads every match:** a group's newest can be anywhere in time.
  Bound the filter, `gte("at", an hour ago)`, where there are many
  readings; live, it runs whole at every commit.
- In the text: `window at 10 per group`, `window at 5m per group`.

## Devices that go silent

A tracker sends each device's position every second or two. One
standing still sends the same position; one switched off, out of range
or broken sends nothing. Telling the two apart is a question about
time passing with nothing written, and a comparison with `now` in a
live query answers it (SPEC §202): trunkdb reads it again at the
moment the answer can change.

**A document per device** (the way to go). Beside the readings, keep
one document per device, its `last_seen` set by each reading, in the
same batch:

```rust
use std::time::Duration;
use trunkdb::{DateTime, Live};

#[derive(Serialize, Deserialize)]
struct Device {
    name: String,
    last_seen: DateTime,
}

let devices = db.collection::<Device>("devices");
devices.ensure_index("last_seen")?;           // finds the next to go silent

// Each reading, with its device's time, in one batch:
let mut batch = db.batch();
batch.insert(&readings, reading)?;
batch.update_fields(&devices, &device_id, &Update::new().set("last_seen", DateTime::now()))?;
batch.commit()?;

let silent = devices.watch(Filter::new().older_than("last_seen", Duration::from_secs(600)))?;
for event in silent {
    match event? {
        Live::Entered { doc, .. } => println!("{} silent since {}", doc.name, doc.last_seen),
        Live::Left { doc: Some(doc), .. } => println!("{} reports again", doc.name),
        _ => {}
    }
}
```

- **The devices already silent come first,** as `Entered`, then each
  as it goes silent, ten minutes after its last reading, with nothing
  written; `Left` when it reports again.
- **`Entered` holds the device's document:** its last position and
  time, what an alert wants.
- **The index on `last_seen`** finds the next device to go silent with
  one seek, and nothing is read until then. Then the live query is
  read again whole, through the index: every device silent at that
  moment, not only the one that just went. Without the index, it is
  read whole every `OpenOptions::clock_every` (1 s).
- **Store the time a reading arrived,** `DateTime::now()` as you write
  it, where devices' clocks can't be trusted: `now` is your machine's
  clock, and a reading stamped by a device five minutes behind would
  look five minutes older.

**On the readings alone.** A live aggregate counts each device's
readings of the last ten minutes; a device that stops reporting ages
out, its row `Left`, and `Entered` when it reports again:

```rust
use trunkdb::LiveRow;

readings.ensure_index("at")?;
let per_device = Aggregate::new().group_by("device").count().named("n");
let reporting = readings.watch_aggregate(
    Filter::new().newer_than("at", Duration::from_secs(600)),
    &per_device,
)?;
for event in reporting {
    match event? {
        LiveRow::Left { group, row: None, .. } => println!("{group:?} went silent"),
        LiveRow::Entered { group, .. } => println!("{group:?} reports"),
        _ => {}
    }
}
```

It needs no second collection, but a device silent before it started
is never in it, so never reported, and each time a reading ages out it
reads ten minutes of every device's readings again: with a reading a
second, about once a second. The document per device reads the
devices silent at that moment, each time one goes silent: a few where
devices come back soon, many where a fleet stays parked overnight.

**From another process.** An admin tool, a dashboard, or C# and Python
opened read-only beside the application see the same: the look that
reads their live queries again at each commit (every
`OpenOptions::watch_every`, 100 ms) reads them again at the moment too
(SPEC §205), and `trunkdb watch` prints it:

```text
trunkdb watch fleet.trunkdb devices "last_seen < now - 10m"
```

## Telling the planner which index

The planner follows fixed rules, which don't look at the data. Where
they pick badly, say which index in the query:

```rust
// Nearly every task is "done": the rules read the whole `status = "done"`
// range, where the few created since yesterday are a short range.
let recent = Filter::new()
    .eq("status", "done")
    .gt("created", yesterday)
    .use_index("created");
// As text: status = "done" and created > … use index created
```

- `use_index` takes the fields as `ensure_index` does: `"created"`,
  `["status", "created"]`. `"_id"` is the primary index.
- `no_index()` scans every document, lookups by id too.
- The results are the same with any hint. Only how they're found
  changes.
- A hint that can't be followed is `Error::Hint`, from every read:
  there's no index on those fields, or the filter has no condition on
  it (nor a sort with a limit it can give). Dropping an index a hint
  names makes those reads fail, so you hear about it.
- `explain_run` says `hinted`, and `trunkdb find … --explain` says
  `as hinted`.

`explain_run` also lists the plans it passed over, in `alternatives`,
each with the index entries it would read. That tells you whether a
hint pays before you add it, and whether it still does afterwards:

```
plan: index on status
read: status, where status = "done", 190 entries
instead: index on created, 10 entries, fewer
instead: scan of every document, 200 entries
```

An index range is counted whole, without reading documents, so the
numbers show how much a hint saves. Past about 100,000 entries, it
says "more than". A walk in sort order is followed only as far as the
query itself read.

## What a database says about itself

A `Database` says which file it works on, how it was opened and what it
uses, for a log line, an admin screen or an error message (SPEC §208):

```rust
println!("{} ({})", db.path().display(), if db.is_read_only() { "read-only" } else { "writer" });

let info = db.open_info();
match info.mode {
    OpenMode::Writer => {}
    OpenMode::ReadOnlyBesideWriter => println!("reading what another process commits"),
    OpenMode::ReadOnlyAlone => println!("reading the file as it was when opened"),
    _ => {}
}
if info.poisoned {
    // a write failed and couldn't be finished: open the file again
}
println!("cache {} bytes, WAL at {}", info.options.cache_size, info.wal_path.display());
```

`path` is the file itself: opened through a symlink, the file it leads
to, beside which the WAL is. The options are those the open uses, its
defaults for any not set. `stats`, `file_info` and `snapshot_info` say
what is in the file and what snapshots cost.

## Backups, restores and upgrades

An export is the backup: every collection, its indexes and every
document with its id, as JSON Lines, from one moment while reads and
writes go on. It ends with a line saying how many collections and
documents came before it, so an export that was cut short, by a full
disk or a crash while it was written, is found out instead of restored
in part (SPEC §165).

**While the application runs**, the application makes it: it holds the
file locked, so `trunkdb export` from outside waits until it's closed.
`export_to_file` writes a new temporary file beside the backup, syncs
it, renames it over the last one and syncs the directory, so only a
whole backup ever takes its place, and keeps it through a power cut;
then try it:

```rust
use std::fs::File;

db.export_to_file("backup.jsonl")?; // a snapshot: the application goes on meanwhile

let verified = trunkdb::verify_export(File::open("backup.jsonl")?, "verify.trunkdb")?;
assert!(verified.is_ok() && verified.ended);
```

`verify_export` restores the export into a file of its own, runs
`check` on it, counts what's in it against the export, and deletes it
again: the only proof that a restore works is a restore. On the command
line, `trunkdb verify backup.jsonl` does the same, exit code 1 and why
if it doesn't restore.

**Restoring** is an import into a new file, which the application is
then pointed at, or which replaces the old file once it succeeded:

```
trunkdb import restored.trunkdb backup.jsonl
```

An import isn't one transaction: one that fails has written what came
before the failing line. Into a new file, that costs nothing.

**Copying the database itself** works too, but only while no process
has it open: copy `app.trunkdb` and `app.trunkdb.wal` beside it, if
it's there. The WAL can hold committed writes that aren't in the file
yet, after a crash; a clean close empties it. A copy taken while the
application runs can be torn: export instead. A `.compact` file beside
it belongs to a compaction and is never needed. **To restore a copy,**
put back the WAL that was copied with it, if one was. A WAL a crash of
the newer file left beside it doesn't belong to the copy: the open
refuses it, changes nothing, and says so
(`FormatError::WalNotThisFiles`). Move it aside, to
`app.trunkdb.wal.stale` say, to open the copy as it is, without the
writes the WAL holds.

**Upgrading** to a newer release needs nothing: it opens every file
format from 6 on, written by 0.6.0 or later, and `trunkdb info` says a
file's format and which releases created it and last wrote it. But a
newer release that opens an older file for writing stamps it with its
own format, and an older release then refuses it (`Error::Format`):
keep a copy of the file, or an export, from before the upgrade to go
back. The first open after 0.31.0 rebuilds the indexes that hold
binary values, which had no key before (SPEC §166); a unique one in
which two documents share the same bytes fails that open, so drop it
or change one of them with 0.31.0 first. 0.34.0 stores field names
once and index keys after a shared anchor, file format 14 (SPEC §170,
§171): an older file opens with nothing converted, its documents and
index pages rewritten smaller as they are written, and all of them by
`db.compact()`, which is worth running once. 0.33.0 and older refuse a
file once it has been opened for writing. The release after 0.34 adds
dates and times of day, file format 15 (SPEC §173), which 0.34.0
refuses in the same way. The release after 0.43 can index text without
case or accents, file format 18 (SPEC §215): an older file opens with
nothing converted, and 0.43.0 refuses it once it has been opened for
writing.
Export and import move data across releases either way, as far as
the export allows: releases after 0.31.0 write exports of version 3,
which 0.31.0 and older refuse, releases after 0.34 version 4, which
0.34.0 and older refuse, and releases after 0.43 version 5, which
0.43.0 and older refuse. An export without an index on `nocase(…)` or
`noaccent(…)` reads the same as version 4: make its first line
`{"$trunkdb_export":4}` to take it to 0.35.0 to 0.43.0. An export without dates or times of
day in it reads the same as version 3: make its first line
`{"$trunkdb_export":3}` to take it to 0.32.0 to 0.34.0. To take one to
0.31.0 or older, make its first line `{"$trunkdb_export":2}` and drop
its last, the `$end` line:

```
sed -e '1s/.*/{"$trunkdb_export":2}/' -e '$d' backup.jsonl > for-older.jsonl
```
