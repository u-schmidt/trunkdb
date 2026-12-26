//! A differential target for queries (SPEC §105): any bytes as a program
//! of writes and reads on a valid database, every read held against the
//! same filter applied in memory to a model of what is stored.
//!
//! Unlike the other targets, an `Err` isn't a correct answer here: a
//! read never fails, and a write fails only where the model says it must
//! — a duplicate id, a missing one, or a duplicate in a unique index,
//! found with the database's own filters (SPEC §119).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use trunkdb::query::{
    Aggregate, Condition, Filter, Kind, Offset, Op, Regex, SortOrder, Trunc, Update,
};
use trunkdb::{
    Change, Database, DocId, Document, Error, Field, Fold, IndexOptions, Live, LiveAggregate,
    LiveQuery, LiveRow, Map, Upserted, noaccent, nocase,
};

/// Steps a program runs at most, and documents it keeps at most.
const MAX_STEPS: usize = 64;
const MAX_DOCS: usize = 400;
/// Snapshots kept at once (SPEC §105.2).
const MAX_SNAPSHOTS: usize = 2;
const COLLECTION: &str = "docs";

/// The indexes a program can make, each plain or sparse, unique or not
/// (SPEC §105.2, §119), some on fields in a fold (SPEC §215).
const INDEXES: [&[Key]; 16] = [
    &[plain("a")],
    &[plain("b")],
    &[plain("o.p")],
    &[plain("tags[*]")],
    &[plain("tags[*].k")],
    &[plain("a"), plain("b")],
    &[plain("b"), plain("a")],
    &[plain("a"), plain("o.p"), plain("c")],
    // `aa` before `a`: a name and its prefix in one entry's document
    // (SPEC §102.3).
    &[plain("aa"), plain("a")],
    &[case("a")],
    &[accent("b")],
    &[case("tags[*]")],
    &[plain("b"), accent("a")],
    &[case("a"), plain("o.p"), case("c")],
    // One path twice: in a fold and without, and in both folds.
    &[case("a"), plain("a")],
    &[accent("a"), case("a"), plain("b")],
];

const fn plain(path: &'static str) -> Key {
    (path, None)
}

const fn case(path: &'static str) -> Key {
    (path, Some(Fold::Case))
}

const fn accent(path: &'static str) -> Key {
    (path, Some(Fold::Accent))
}

/// The fields of index `at`, as the library takes them.
fn index_fields(at: usize) -> Vec<Field> {
    INDEXES[at].iter().copied().map(field).collect()
}
/// Paths conditions compare: the documents' fields, an element of
/// `tags`, `_id`, and one nothing has.
const PATHS: [&str; 11] = [
    "a",
    "aa",
    "b",
    "c",
    "o",
    "o.p",
    "tags",
    "tags[*]",
    "tags[*].k",
    "_id",
    "z",
];
/// Paths a read selects (SPEC §106): the conditions' paths, the whole
/// document, a path inside `o.p`.
const SELECTED: [&str; 13] = [
    "a",
    "aa",
    "b",
    "c",
    "o",
    "o.p",
    "o.p.q",
    "tags",
    "tags[*].k",
    "_id",
    "z",
    "",
    "missing.x",
];
/// Paths an aggregate groups by and sums up (SPEC §107): the documents'
/// fields, without `[*]`.
const AGGREGATED: [&str; 7] = ["a", "aa", "b", "c", "o.p", "tags", "z"];
const SORT_KEYS: [&str; 6] = ["a", "b", "o.p", "c", "tags", "_id"];
const OPS: [Op; 8] = [
    Op::Eq,
    Op::Ne,
    Op::Lt,
    Op::Lte,
    Op::Gt,
    Op::Gte,
    Op::Contains,
    Op::StartsWith,
];

/// The input, read a byte at a time; past its end every read is 0, so
/// any bytes are a program.
pub struct Program<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Program<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Program { bytes, at: 0 }
    }

    fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn byte(&mut self) -> u8 {
        let byte = self.bytes.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        byte
    }

    /// A number in `0..n`, from one byte (two past 256).
    fn below(&mut self, n: usize) -> usize {
        let raw = match n > 256 {
            true => usize::from(self.byte()) << 8 | usize::from(self.byte()),
            false => usize::from(self.byte()),
        };
        raw % n.max(1)
    }

    /// True one time in `n`.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// What a run did, for the smoke run's counts (SPEC §105.6).
#[derive(Default, Debug)]
pub struct Ran {
    /// Steps run, by kind (`STEP_NAMES`).
    pub steps: [usize; STEP_NAMES.len()],
    /// The plans `explain_run` reported, by name.
    pub plans: BTreeSet<String>,
    /// Results `explain_run` counted as answered from their index
    /// entries (SPEC §106.5).
    pub answered: u64,
    /// Matches `explain_aggregate` counted as aggregated from their
    /// index entries (SPEC §107.5).
    pub aggregated: u64,
    /// Unique indexes made (SPEC §119).
    pub unique_indexes: u64,
    /// Writes refused as duplicates in a unique index, where the model
    /// said they must be, and unique indexes refused over duplicates.
    pub refused_duplicates: u64,
    /// Documents reported changed by `Database::subscribe` (SPEC §135).
    pub reported: u64,
    /// Conditions made a `Condition::custom` (SPEC §136).
    pub custom: u64,
    /// Regex conditions made (SPEC §169).
    pub regexes: u64,
    /// Paths in a fold (SPEC §214), in conditions and sorts.
    pub folds: u64,
    /// Comparisons with the clock made (SPEC §203), and live queries and
    /// aggregates made with one (§204).
    pub against_now: u64,
    pub live_now: u64,
    /// Aggregates given a window (SPEC §139).
    pub windows: u64,
    /// Aggregates given a window per group, by time or by count (SPEC
    /// §174).
    pub group_windows: u64,
    /// Aggregates with a window refused beside a filter's sort, skip or
    /// limit (SPEC §139.2, §174).
    pub windows_refused: u64,
    /// Events live aggregates reported (SPEC §139), each as the model
    /// says.
    pub live_rows: u64,
    /// Events live queries reported (SPEC §138), each as the model says.
    pub live_events: u64,
    /// `count_distinct`, `first` and `last` columns made (SPEC §146).
    pub distinct_and_ends: u64,
    /// Aggregates that unwind (SPEC §147).
    pub unwound: u64,
    /// Group fields cut to a unit or to their day (SPEC §210, §209.6).
    pub cut_groups: u64,
    /// Live queries with a sort (SPEC §145), and their events.
    pub live_sorted: u64,
    pub live_sorted_events: u64,
    /// Reads with an `except` (SPEC §143).
    pub excepted: u64,
    /// `upsert_fields` calls (SPEC §144.2), and how many inserted.
    pub upserted_fields: u64,
    pub upsert_fields_inserted: u64,
    /// A batch's `update_fields` ops (SPEC §144.1), and the batches with
    /// them that committed.
    pub batch_fields: u64,
    pub batch_fields_committed: u64,
    /// Of the batches with them and no earlier op failing, those failing
    /// on a missing id, an operator, and a duplicate.
    pub batch_fields_failed: [u64; 3],
    /// Batches whose ops failed before operators could be added.
    pub batch_fields_skipped: u64,
    /// A batch's `upsert_fields` ops (SPEC §175), how many inserted, and
    /// how many failed as the model says.
    pub batch_upserts: u64,
    pub batch_upserts_inserted: u64,
    pub batch_upserts_failed: u64,
}

pub const STEP_NAMES: [&str; 15] = [
    "ensure index",
    "drop index",
    "insert",
    "batch",
    "replace",
    "delete",
    "delete_many",
    "update_fields",
    "upsert",
    "checkpoint",
    "compact",
    "reopen",
    "snapshot",
    "read",
    "aggregate",
];

/// Why the model says a batch fails: its first op that does.
#[derive(Debug)]
enum Refusal {
    DuplicateId,
    NotFound,
    /// `id` written as a duplicate of the documents in `colliding`
    /// (SPEC §119).
    Duplicate {
        id: DocId,
        colliding: Vec<DocId>,
    },
}

impl Refusal {
    fn duplicate(id: DocId, colliding: Vec<DocId>) -> Option<Self> {
        (!colliding.is_empty()).then_some(Refusal::Duplicate { id, colliding })
    }
}

/// A document read through a typed collection: only its id (SPEC §99).
#[derive(Serialize, Deserialize)]
struct IdOnly {
    #[serde(rename = "_id")]
    id: DocId,
}

/// A sort key: a path, in a fold if it has one (SPEC §214).
type Key = (&'static str, Option<Fold>);

/// `path` in `fold`, if any.
fn field((path, fold): Key) -> Field {
    match fold {
        None => path.into(),
        Some(Fold::Case) => nocase(path),
        Some(Fold::Accent) => noaccent(path),
        Some(fold) => unreachable!("a fold the program doesn't make: {fold:?}"),
    }
}

/// A query as the program made it. `Filter` keeps its parts to itself
/// (SPEC §60), and the checks need them: whether it sorts, skips or
/// limits.
#[derive(Clone, Debug)]
struct Query {
    conditions: Vec<Condition>,
    sort: Vec<(Key, SortOrder)>,
    skip: usize,
    limit: Option<usize>,
    /// The paths selected (SPEC §106); `None`: whole documents.
    select: Option<Vec<&'static str>>,
    /// The paths taken out of what it hands out (SPEC §143).
    except: Vec<&'static str>,
}

impl Query {
    fn filter(&self) -> Filter {
        self.matching().skip(self.skip).limit(self.limit)
    }

    /// Its conditions, sort and selection, without skip and limit.
    fn matching(&self) -> Filter {
        let mut filter = self.conditions_only();
        for (key, order) in &self.sort {
            filter = filter.then_by(field(*key), *order);
        }
        if let Some(paths) = &self.select {
            filter = filter.select(paths.iter().copied());
        }
        filter.except(self.except.iter().copied())
    }

    /// The same query handing out whole documents.
    fn unselected(&self) -> Self {
        Query {
            select: None,
            except: Vec::new(),
            ..self.clone()
        }
    }

    fn conditions_only(&self) -> Filter {
        (self.conditions.iter().cloned()).fold(Filter::new(), Filter::and)
    }

    /// What `find_one` reads: at most the first.
    fn first(&self) -> Filter {
        let limit = self.limit.map_or(1, |l| l.min(1));
        self.matching().skip(self.skip).limit(limit)
    }

    /// Limited to at most `n`: a `delete_many` or `update_fields` of
    /// everything would leave little for the steps after it to read,
    /// and none of the long runs and many leaves a read should meet.
    fn few(mut self, n: usize) -> Self {
        self.limit = Some(self.limit.unwrap_or(n).clamp(1, n));
        self
    }

    /// With a total order where its skip or limit picks among matches:
    /// `delete_many` and `update_fields` act on what `find` returns,
    /// which without one isn't defined.
    fn total(mut self) -> Self {
        let picks = self.skip > 0 || self.limit.is_some();
        if picks && !self.sort.iter().any(|(key, _)| *key == ("_id", None)) {
            self.sort.push((("_id", None), SortOrder::Asc));
        }
        self
    }
}

/// The values documents and conditions take (SPEC §105.3): chosen to
/// share encodings, or to sit side by side in them, as in §104.7; and
/// strings near the key budget, so that a leaf holds a few entries.
fn pool() -> Vec<Document> {
    let big = 1i64 << 60;
    let long = |n: usize, end: &str| Document::from("y".repeat(n) + end);
    let id = |n: u8| Document::Id(DocId([n; 16]));
    let time = |s: i64, n: u32| Document::DateTime(trunkdb::DateTime::from_unix(s, n).unwrap());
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
        "strasse".into(),
        "É".into(),
        "e\u{301}".into(),
        "STRASSE".into(),
        long(340, "1"),
        long(340, "2"),
        long(990, "1"),
        long(990, "2"),
        long(1100, "1"),
        long(1100, "2"),
        id(1),
        id(2),
        time(0, 0),
        time(0, 1),
        time(-5, 0),
        Document::Array(vec![Document::Int(1)]),
        Document::Object(Map::new()),
        Document::Binary(vec![1]),
        // Equal and unequal by their contents (SPEC §124): `[1]` and
        // `[1.0]`, fields in either order, nested, other bytes.
        Document::Array(vec![Document::Float(1.0)]),
        Document::Array(vec![Document::Int(1), Document::Int(2)]),
        Document::Array(vec![Document::Int(2), Document::Int(1)]),
        object([("a", Document::Int(1)), ("b", Document::Int(2))]),
        object([("b", Document::Int(2)), ("a", Document::Int(1))]),
        object([(
            "a",
            object([("x", Document::Array(vec![Document::Int(1)]))]),
        )]),
        object([(
            "a",
            object([("x", Document::Array(vec![Document::Float(1.0)]))]),
        )]),
        Document::Binary(vec![1, 2]),
        // Dates and times of day (SPEC §173): equal to no date-time,
        // keyed after binary.
        Document::Date(trunkdb::Date::from_days_since_epoch(-1).unwrap()),
        Document::Date(trunkdb::Date::UNIX_EPOCH),
        Document::Time(trunkdb::Time::MIDNIGHT),
        Document::Time(trunkdb::Time::from_nanos_since_midnight(1).unwrap()),
    ]
}

/// Whether `condition` is or holds a `Condition::custom`.
fn holds_custom(condition: &Condition) -> bool {
    match condition {
        Condition::Custom(_) => true,
        Condition::All(all) | Condition::Any(all) => all.iter().any(holds_custom),
        Condition::Not(inner)
        | Condition::ElemMatch {
            condition: inner, ..
        } => holds_custom(inner),
        _ => false,
    }
}

/// The paths `condition` reads, for a closure that checks it.
fn paths(condition: &Condition, into: &mut Vec<String>) {
    match condition {
        Condition::Compare { field, .. }
        | Condition::Folded { field, .. }
        | Condition::AgainstNow { field, .. }
        | Condition::Exists { field, .. }
        | Condition::IsKind { field, .. }
        | Condition::Size { field, .. }
        | Condition::ElemMatch { field, .. } => into.push(field.clone()),
        Condition::All(all) | Condition::Any(all) => all.iter().for_each(|c| paths(c, into)),
        Condition::Not(inner) => paths(inner, into),
        Condition::Custom(custom) => into.extend(custom.fields().iter().cloned()),
        Condition::Regex { field, .. } => into.push(field.clone()),
        _ => unreachable!("a condition the program doesn't make"),
    }
}

/// The state of a run: the database, its model, what the program made.
struct Run<'p> {
    path: std::path::PathBuf,
    db: Option<Database>,
    /// What the database should hold, by id, each as stored.
    model: BTreeMap<DocId, Document>,
    /// Kept snapshots, each with the model as it was.
    snapshots: Vec<(trunkdb::Snapshot, BTreeMap<DocId, Document>)>,
    /// The menu's indexes made, with their options.
    indexes: BTreeMap<usize, IndexOptions>,
    pool: Vec<Document>,
    next_id: u16,
    /// In eighths, how often a value is a long string: the program
    /// chooses, so that some build indexes of many short leaves.
    long: usize,
    /// Whether long strings come from four values, two common and two
    /// rare: runs of one value over several leaves, with a short run
    /// between, which is where a range's bounds meet whole leaves.
    runs: bool,
    /// A subscription to the database's commits (SPEC §135), made after
    /// the prelude and again at every reopen.
    changes: Option<trunkdb::Changes>,
    /// Live queries (SPEC §138), made with the subscription: each with
    /// its filter and the ids it has reported matching.
    live: Vec<Watched>,
    /// A live aggregate (SPEC §139), made with them: its filter, its
    /// aggregate, and the rows it has reported in the result.
    aggregates: Vec<WatchedAggregate>,
    ran: Ran,
    step: usize,
    /// `QUERIES_TRACE` set: each step said on stderr, for a replay.
    trace: bool,
    program: Program<'p>,
}

/// A live query and what it has said so far.
struct Watched {
    filter: Filter,
    query: LiveQuery<Document>,
    matching: BTreeSet<DocId>,
    /// With a sort (SPEC §145): the list kept by applying each event's
    /// places in turn.
    list: Option<Vec<DocId>>,
}

/// A live aggregate and the result it has reported so far, each row
/// with its group values as canonical text.
struct WatchedAggregate {
    filter: Filter,
    aggregate: Aggregate,
    live: LiveAggregate,
    rows: Vec<(String, Document)>,
}

/// Whether `aggregate` has a window, of all or per group: its `Debug`
/// says so, as the fields aren't public.
fn aggregate_has_window(aggregate: &Aggregate) -> bool {
    let debug = format!("{aggregate:?}");
    debug.contains("window: Some") || debug.contains("per_group: Some")
}

/// Runs the program `input` (SPEC §105.2), panicking where the database
/// answers otherwise than the model says it must.
pub fn run(input: &[u8]) -> Ran {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queries.trunkdb");
    let db = Database::open(&path).unwrap();
    let mut run = Run {
        path,
        db: Some(db),
        model: BTreeMap::new(),
        snapshots: Vec::new(),
        indexes: BTreeMap::new(),
        pool: pool(),
        next_id: 0,
        long: 1,
        runs: false,
        changes: None,
        live: Vec::new(),
        aggregates: Vec::new(),
        ran: Ran::default(),
        step: 0,
        trace: std::env::var_os("QUERIES_TRACE").is_some(),
        program: Program::new(input),
    };
    run.prelude();
    run.changes = Some(run.db().subscribe().unwrap());
    run.watch();
    while !run.program.done() && run.step < MAX_STEPS {
        run.step();
        run.step += 1;
    }
    run.check();
    let everything = Query {
        conditions: Vec::new(),
        sort: Vec::new(),
        skip: 0,
        limit: None,
        select: None,
        except: Vec::new(),
    };
    for at in 0..run.snapshots.len() {
        run.read_snapshot(at, &everything);
    }
    run.ran
}

impl Run<'_> {
    fn db(&self) -> &Database {
        self.db.as_ref().expect("open between steps")
    }

    fn docs(&self) -> trunkdb::Collection<Document> {
        self.db().collection(COLLECTION)
    }

    /// A start with data (SPEC §105.3): a few indexes, and 100 to 300
    /// documents in one batch, so that the steps after it meet indexes of
    /// several leaves from the first.
    fn prelude(&mut self) {
        self.long = [1, 1, 4, 7][self.program.below(4)];
        self.runs = self.program.one_in(3);
        for _ in 0..self.program.below(4) {
            self.ensure_index();
        }
        let docs = self.docs();
        let mut batch = self.db().batch();
        for _ in 0..100 + self.program.below(201) {
            let id = self.new_id();
            let doc = Self::with_id(self.document(), id);
            // One a unique index made above would refuse is left out.
            if self.model.contains_key(&id) || !self.collisions(&self.model, id, &doc).is_empty() {
                continue;
            }
            self.model.insert(id, doc.clone());
            batch.insert(&docs, doc).unwrap();
        }
        batch.commit().unwrap();
        self.stored_is_model();
    }

    fn step(&mut self) {
        let kind = self.program.below(STEP_NAMES.len() + 4);
        // Reads and inserts come up more often than the rest.
        let kind = match kind {
            k if k >= STEP_NAMES.len() => [13, 13, 2, 3][k - STEP_NAMES.len()],
            k => k,
        };
        self.ran.steps[kind] += 1;
        if self.trace {
            eprintln!(
                "step {}: {} ({} documents, indexes {:?}, snapshots {})",
                self.step,
                STEP_NAMES[kind],
                self.model.len(),
                self.indexes.keys().map(|&i| INDEXES[i]).collect::<Vec<_>>(),
                self.snapshots.len()
            );
        }
        // The steps that write documents, and the model before them.
        let before = (2..=8).contains(&kind).then(|| self.model.clone());
        match kind {
            0 => self.ensure_index(),
            1 => self.drop_index(),
            2 => self.insert(),
            3 => self.batch(),
            4 => self.replace(),
            5 => self.delete(),
            6 => self.delete_many(),
            7 => self.update_fields(),
            8 => self.upsert(),
            9 => self.db().checkpoint().unwrap(),
            10 => self.compact(),
            11 => self.reopen(),
            12 => self.keep_snapshot(),
            14 => self.aggregate(),
            _ => {
                let query = self.query();
                self.read(&query);
            }
        }
        self.changes_are_reported(kind, before);
        self.live_is_model();
        // Rule 1 in full on one write step in four, and after a
        // compaction or a reopen; on the others, the count and a few
        // documents (SPEC §105.4: reading every document every step was
        // most of a run's time).
        match kind {
            13 => {}
            10 | 11 => self.stored_is_model(),
            _ if self.program.one_in(4) => self.stored_is_model(),
            _ => self.stored_looks_like_model(),
        }
        // Traced, a replay checks the file after every step, to find the
        // first that leaves it wrong.
        if self.program.one_in(16) || self.trace {
            self.check();
        }
    }

    /// What the step says, for a failure's message.
    fn at(&self) -> String {
        format!("step {} of {}", self.step, MAX_STEPS)
    }

    // --- Documents and values (SPEC §105.3) ---

    /// A value: small numbers and short strings that repeat, so that an
    /// `Eq` finds runs; long strings that differ only at their end, so
    /// that an index has many leaves and cut values share their keys; or
    /// one of the pool.
    fn value(&mut self) -> Document {
        if self.program.below(8) < self.long {
            // 400 bytes: exact in a key of one or two fields, cut in one
            // of three; 990: exact in one field; 1100: cut everywhere.
            // Their ends from 8 or 256, for long runs or short ones.
            if self.runs {
                let end = [0, 0, 0, 1, 2, 2, 2, 3][self.program.below(8)];
                return Document::String("y".repeat(990) + &end.to_string());
            }
            let n = [400, 990, 1100][self.program.below(3)];
            let ends = [8, 256][self.program.below(2)];
            let end = self.program.below(ends);
            // Now and then in capitals, which a fold makes the same.
            let letter = ["y", "y", "y", "Y"][self.program.below(4)];
            return Document::String(letter.repeat(n) + &end.to_string());
        }
        match self.program.below(7) {
            0 | 1 => Document::Int(self.program.below(8) as i64),
            2 | 3 => {
                // Equal in a fold, or not at all (SPEC §214).
                let letter = ["s", "s", "S", "ś"][self.program.below(4)];
                Document::String(format!("{letter}{}", self.program.below(8)))
            }
            _ => self.pool[self.program.below(self.pool.len())].clone(),
        }
    }

    /// A value a stored document holds at `path`, now and then; else one
    /// from the pool.
    fn value_for(&mut self, path: &str) -> Document {
        if self.program.below(3) != 0 && !self.model.is_empty() {
            let at = self.program.below(self.model.len());
            let doc = self.model.values().nth(at).expect("in range");
            let mut found = values_at(doc, path);
            if !found.is_empty() {
                let pick = self.program.below(found.len());
                return found.swap_remove(pick);
            }
        }
        if path == "_id" {
            return Document::Id(self.some_id());
        }
        self.value()
    }

    fn new_id(&mut self) -> DocId {
        self.next_id = self.next_id.wrapping_add(1);
        let mut id = [0u8; 16];
        id[0] = self.program.byte();
        id[14..].copy_from_slice(&self.next_id.to_be_bytes());
        DocId(id)
    }

    /// A stored document's id mostly, a new one now and then.
    fn some_id(&mut self) -> DocId {
        match self.model.is_empty() || self.program.one_in(5) {
            true => self.new_id(),
            false => {
                let at = self.program.below(self.model.len());
                *self.model.keys().nth(at).expect("in range")
            }
        }
    }

    fn document(&mut self) -> Map {
        let mut fields = Map::new();
        for name in ["a", "aa", "b", "c"] {
            if !self.program.one_in(6) {
                let value = self.value();
                fields.insert(name.to_string(), value);
            }
        }
        match self.program.below(5) {
            0 => {}
            1 => {
                let value = self.value();
                fields.insert("o".into(), value);
            }
            _ => {
                let p = self.value();
                fields.insert("o".into(), object([("p", p)]));
            }
        }
        match self.program.below(8) {
            0 => {}
            1 => {
                let value = self.value();
                fields.insert("tags".into(), value);
            }
            _ => {
                let tags = (0..self.program.below(5))
                    .map(|_| match self.program.one_in(3) {
                        true => {
                            let k = self.value();
                            object([("k", k)])
                        }
                        false => self.value(),
                    })
                    .collect();
                fields.insert("tags".into(), Document::Array(tags));
            }
        }
        if self.program.one_in(12) {
            fields.insert("blob".into(), Document::from("z".repeat(5000)));
        }
        fields
    }

    /// A document with `id` as its `_id`, as an insert stores it.
    fn with_id(fields: Map, id: DocId) -> Document {
        let mut doc = Map::new();
        doc.insert("_id".to_string(), Document::Id(id));
        doc.extend(fields);
        Document::Object(doc)
    }

    // --- Queries (SPEC §105.3) ---

    fn condition(&mut self, depth: usize) -> Condition {
        if depth == 0 || self.program.below(3) != 0 {
            let leaf = self.leaf();
            return self.maybe_custom(leaf);
        }
        let children: Vec<Condition> = (0..self.program.below(4))
            .map(|_| self.condition(depth - 1))
            .collect();
        match self.program.below(3) {
            0 => Condition::all(children),
            1 => Condition::any(children),
            _ => !self.condition(depth - 1),
        }
    }

    /// One time in six, `condition` made a closure that checks it
    /// (SPEC §136), naming the paths it reads: in every plan it must
    /// answer as the condition does, so the model, which checks the
    /// closure as it checks the condition, says what it finds.
    fn maybe_custom(&mut self, condition: Condition) -> Condition {
        if !self.program.one_in(6) {
            return condition;
        }
        self.ran.custom += 1;
        let mut fields = Vec::new();
        paths(&condition, &mut fields);
        Condition::custom(fields, move |doc| condition.matches(doc))
    }

    fn leaf(&mut self) -> Condition {
        {
            match self.program.below(14) {
                // A comparison with the clock (SPEC §203), its edge put
                // among the pool's date-times (-5 s, 0, 1 ns) or past
                // them all. Each edge is far enough from the nearest one
                // that the clock moving while the program runs, at
                // least 2.5 s, changes no answer; the database and the
                // model each read it themselves.
                13 => {
                    let path = PATHS[self.program.below(PATHS.len())];
                    let op = [Op::Lt, Op::Lte, Op::Gt, Op::Gte][self.program.below(4)].clone();
                    let edge: i128 = match self.program.below(5) {
                        0 => -2_500_000_000,
                        1 => 1_000_000_000,
                        2 => -365 * 86_400 * 1_000_000_000,
                        _ => i128::MAX,
                    };
                    self.ran.against_now += 1;
                    let offset = match edge {
                        // Now itself, or an hour after it: after them all.
                        i128::MAX if self.program.one_in(2) => Offset::NONE,
                        i128::MAX => Offset::after(Duration::from_secs(3600)),
                        edge => {
                            let now = trunkdb::DateTime::now();
                            let now = i128::from(now.unix_seconds()) * 1_000_000_000
                                + i128::from(now.subsec_nanos());
                            Offset::before(Duration::from_nanos((now - edge) as u64))
                        }
                    };
                    Condition::against_now(path, op, offset)
                }
                0 => Condition::exists(PATHS[self.program.below(PATHS.len())]),
                // A regex (SPEC §169): with a fixed prefix, which an
                // index reads as a range (a long one past a key's
                // budget too), and without one.
                12 => {
                    let patterns = [
                        "^a",
                        "^ab",
                        "^a\\x00",
                        "^Stra",
                        "(?i)^stra",
                        "ß",
                        "^$",
                        "",
                        "1$",
                        "^yyy",
                        "^y{1100}2",
                        "^a|^S",
                        "^[a]b",
                    ];
                    let pattern = patterns[self.program.below(patterns.len())];
                    let path = PATHS[self.program.below(PATHS.len())];
                    self.ran.regexes += 1;
                    Condition::regex(path, Regex::new(pattern).expect("a pattern of the menu"))
                }
                // A kind (SPEC §159), any of them, on any path.
                11 => {
                    let kind = Kind::ALL[self.program.below(Kind::ALL.len())];
                    Condition::is_kind(PATHS[self.program.below(PATHS.len())], kind)
                }
                1 => Condition::missing(PATHS[self.program.below(PATHS.len())]),
                2 => {
                    let op = OPS[self.program.below(6)].clone();
                    Condition::size("tags", op, self.program.below(5))
                }
                // An OR of `eq`s on two paths, which a union of index
                // ranges reads where both are indexed (SPEC §36.3); with
                // `_id`, ids looked up beside a range (§164).
                4 => {
                    let paths = ["a", "b", "o.p", "tags[*]", "tags[*].k", "_id"];
                    let (a, b) = (
                        self.program.below(paths.len()),
                        self.program.below(paths.len()),
                    );
                    let mut value = |path: &str| match path {
                        "_id" => Document::Id(self.some_id()),
                        _ => self.value_for(path),
                    };
                    let (x, y) = (value(paths[a]), value(paths[b]));
                    Condition::eq(paths[a], x) | Condition::eq(paths[b], y)
                }
                // `in` (SPEC §115): an OR of `eq`s on one path, a point
                // of its index per value; none, nothing.
                5 => {
                    let paths = ["a", "b", "o.p", "tags[*]", "_id"];
                    let path = paths[self.program.below(paths.len())];
                    let values: Vec<Document> = (0..self.program.below(4))
                        .map(|_| match path {
                            "_id" => Document::Id(self.some_id()),
                            _ => self.value_for(path),
                        })
                        .collect();
                    // Enough for a set (SPEC §213, §214.6), now and then.
                    let values = match self.program.one_in(4) {
                        true => values
                            .iter()
                            .cycle()
                            .take(values.len() * 8)
                            .cloned()
                            .collect(),
                        false => values,
                    };
                    let fold = self.fold();
                    Condition::is_in(field((path, fold)), values)
                }
                3 => {
                    let inner = match self.program.one_in(2) {
                        true => "",
                        false => "k",
                    };
                    let op = OPS[self.program.below(OPS.len())].clone();
                    let value = self.value_for("tags[*]");
                    Condition::elem_match("tags", Condition::compare(inner, op, value))
                }
                _ => {
                    let path = PATHS[self.program.below(PATHS.len())];
                    let op = OPS[self.program.below(OPS.len())].clone();
                    let value = self.value_for(path);
                    let fold = self.fold();
                    Condition::compare(field((path, fold)), op, value)
                }
            }
        }
    }

    /// A fold for one path in four (SPEC §214).
    fn fold(&mut self) -> Option<Fold> {
        let fold = match self.program.below(8) {
            0 => Fold::Case,
            1 => Fold::Accent,
            _ => return None,
        };
        self.ran.folds += 1;
        Some(fold)
    }

    fn query(&mut self) -> Query {
        if !self.indexes.is_empty() && self.program.one_in(2) {
            return self.focused();
        }
        let conditions = (0..self.program.below(4))
            .map(|_| self.condition(3))
            .collect();
        let sort = (0..self.program.below(4))
            .map(|_| {
                let key = SORT_KEYS[self.program.below(SORT_KEYS.len())];
                (
                    (key, self.fold()),
                    [SortOrder::Asc, SortOrder::Desc][self.program.below(2)],
                )
            })
            .collect();
        let n = self.model.len();
        let skip = match self.program.below(4) {
            0 | 1 => 0,
            2 => self.program.below(4),
            _ => self.program.below(n + 2),
        };
        let limit = match self.program.below(6) {
            0 | 1 => None,
            2 => Some(0),
            3 => Some(1),
            4 => Some(1 + self.program.below(20)),
            _ => Some(n + 1 + self.program.below(4)),
        };
        let select = self.selection(None);
        let except = self.excepted();
        Query {
            conditions,
            sort,
            skip,
            limit,
            select,
            except,
        }
    }

    /// A query on one existing index's fields (SPEC §105.3): `eq`s fixing
    /// its first fields, a range on the next, now and then `ne`,
    /// `contains`, an OR or a NOT on its fields and an `_id` bound;
    /// sorted by `_id`, by the index's fields or anyhow. These are the
    /// queries whose entries decide (§100, §104), whose leaves are passed
    /// whole (§101) and which walk an `Eq`-fixed range by id (§103).
    fn focused(&mut self) -> Query {
        let at = self.program.below(self.indexes.len());
        let index = *self.indexes.keys().nth(at).expect("in range");
        let fields = INDEXES[index];
        let fixed = self.program.below(fields.len() + 1);
        let mut conditions = Vec::new();
        for key in &fields[..fixed] {
            let value = self.value_for(key.0);
            conditions.push(Condition::eq(field(*key), value));
        }
        // Ranges on the field after the fixed ones, and now and then on
        // the one after that too, which the first range leaves unordered.
        let ranged = 1 + usize::from(self.program.one_in(2));
        for &(next, fold) in fields.iter().skip(fixed).take(ranged) {
            let on = || field((next, fold));
            // Strictly between two stored values, now and then: where a
            // range's bounds meet runs of their own values (SPEC §104.4).
            if !next.contains(['.', '[']) && self.program.one_in(3) {
                let (x, y) = (self.value_for(next), self.value_for(next));
                let y_above = Condition::gt(on(), x.clone()).matches(&object([(next, y.clone())]));
                let (low, high) = if y_above { (x, y) } else { (y, x) };
                conditions.push(Condition::gt(on(), low));
                conditions.push(Condition::lt(on(), high));
                continue;
            }
            for _ in 0..self.program.below(3) {
                let op = [Op::Gt, Op::Gte, Op::Lt, Op::Lte][self.program.below(4)].clone();
                let value = self.value_for(next);
                conditions.push(Condition::compare(on(), op, value));
            }
        }
        let key = fields[self.program.below(fields.len())];
        let on = || field(key);
        match self.program.below(6) {
            0 => {
                let value = self.value_for(key.0);
                conditions.push(Condition::ne(on(), value));
            }
            1 => {
                let needle = match self.value_for(key.0) {
                    Document::String(s) => s.chars().skip(self.program.below(3)).take(4).collect(),
                    _ => "s".to_string(),
                };
                conditions.push(Condition::contains(on(), needle));
            }
            2 => {
                let (x, y) = (self.value_for(key.0), self.value_for(key.0));
                conditions.push(Condition::eq(on(), x) | Condition::lt(on(), y));
            }
            3 => {
                let value = self.value_for(key.0);
                conditions.push(!Condition::gte(on(), value));
            }
            _ => {}
        }
        if self.program.one_in(4) {
            let op = [Op::Gt, Op::Gte, Op::Lt, Op::Lte, Op::Ne][self.program.below(5)].clone();
            let id = Document::Id(self.some_id());
            conditions.push(Condition::compare("_id", op, id));
        }
        let order = [SortOrder::Asc, SortOrder::Desc][self.program.below(2)];
        let sort = match self.program.below(4) {
            0 => Vec::new(),
            1 => vec![(("_id", None), order)],
            2 => fields
                .iter()
                .filter(|(path, _)| !path.contains("[*]"))
                // The index's own order, but for one key in four.
                .map(|&(path, fold)| match self.program.one_in(4) {
                    true => ((path, self.fold()), order),
                    false => ((path, fold), order),
                })
                .collect(),
            _ => {
                let key = SORT_KEYS[self.program.below(SORT_KEYS.len())];
                vec![((key, self.fold()), order)]
            }
        };
        let n = self.model.len();
        let skip = match self.program.below(3) {
            0 => 0,
            1 => self.program.below(8),
            _ => self.program.below(n + 2),
        };
        let limit = match self.program.below(4) {
            0 => None,
            _ => Some(1 + self.program.below(30)),
        };
        let select = self.selection(Some(fields));
        let except = self.excepted();
        Query {
            conditions,
            sort,
            skip,
            limit,
            select,
            except,
        }
    }

    /// What a read selects, half the time (SPEC §106): some of `index`'s
    /// fields, whose entries may answer it (§106.5), or any of
    /// `SELECTED`.
    fn selection(&mut self, index: Option<&'static [Key]>) -> Option<Vec<&'static str>> {
        match (self.program.below(4), index) {
            (0 | 1, _) => None,
            (2, Some(fields)) => {
                let some = &fields[..1 + self.program.below(fields.len())];
                Some(some.iter().map(|(path, _)| *path).collect())
            }
            _ => Some(
                (0..self.program.below(4))
                    .map(|_| SELECTED[self.program.below(SELECTED.len())])
                    .collect(),
            ),
        }
    }

    /// What a read takes out of what it hands out, a quarter of the time
    /// (SPEC §143): one or two of `SELECTED`, with a selection or
    /// without.
    fn excepted(&mut self) -> Vec<&'static str> {
        match self.program.below(4) {
            0 => (0..1 + self.program.below(2))
                .map(|_| SELECTED[self.program.below(SELECTED.len())])
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Rule 2 for an aggregate (SPEC §107): `aggregate` answers as
    /// `Aggregate::apply` does on the model's matches. Half the time its
    /// filter neither sorts nor limits and its fields are an existing
    /// index's, so that the entries may answer (§107.5); half its columns
    /// have a condition (§126).
    fn aggregate(&mut self) {
        // A skip or a limit picks among matches only in a total order.
        let mut query = self.query().unselected().total();
        if self.program.one_in(2) {
            query.sort.clear();
            query.skip = 0;
            query.limit = None;
        }
        let index_fields: Vec<&'static str> = match self.indexes.is_empty() {
            false if self.program.one_in(2) => {
                let at = self.program.below(self.indexes.len());
                let index = *self.indexes.keys().nth(at).expect("in range");
                INDEXES[index]
                    .iter()
                    .map(|(path, _)| *path)
                    .filter(|f| !f.contains('['))
                    .collect()
            }
            _ => Vec::new(),
        };
        let fields: Vec<&'static str> = match index_fields.is_empty() {
            true => AGGREGATED.to_vec(),
            false => index_fields,
        };
        let aggregate = self.made_aggregate(&fields);
        let filter = query.filter();
        let matches = self.expected(&self.model, &filter);
        let docs = self.docs();
        let picks = query.skip > 0 || query.limit.is_some() || !query.sort.is_empty();
        if aggregate_has_window(&aggregate) && picks {
            // A window by time beside one by count (SPEC §139.2).
            let refused = docs.aggregate(filter.clone(), &aggregate).unwrap_err();
            assert!(
                refused.to_string().contains("window"),
                "{}: {refused}",
                self.at()
            );
            self.ran.windows_refused += 1;
            return;
        }
        let expected = aggregate.apply(matches).unwrap();
        let found = docs.aggregate(filter.clone(), &aggregate).unwrap();
        let agree =
            found.len() == expected.len() && found.iter().zip(&expected).all(|(a, b)| same(a, b));
        if !agree {
            let text = |rows: &[Document]| rows.iter().map(canonical).collect::<Vec<_>>();
            assert_eq!(
                text(&found),
                text(&expected),
                "{}: aggregate {filter:?} {aggregate:?}",
                self.at()
            );
        }
        let run = docs.explain_aggregate(filter.clone(), &aggregate).unwrap();
        assert_eq!(
            run.stats.documents_returned as usize,
            expected.len(),
            "{}",
            self.at()
        );
        self.ran.aggregated += run.stats.from_entries;
    }

    /// An aggregate of `fields` (SPEC §107): up to two group fields, one
    /// to three columns, some with a condition, at times a row sort and
    /// limit, and at times a window (§139).
    fn made_aggregate(&mut self, fields: &[&'static str]) -> Aggregate {
        let mut aggregate = Aggregate::new();
        // Unwound `tags` (SPEC §147), one aggregate in six, where it is
        // among the fields: then a path of `tags` is `tags.k` one time in
        // two, a field of the element, as a value or an object holds it.
        let unwinds = fields.contains(&"tags") && self.program.one_in(6);
        if unwinds {
            aggregate = aggregate.unwind("tags");
            self.ran.unwound += 1;
        }
        let pick = |program: &mut Program| {
            let field = fields[program.below(fields.len())];
            match unwinds && field == "tags" && program.one_in(2) {
                true => "tags.k",
                false => field,
            }
        };
        let mut grouped: Vec<&str> = Vec::new();
        for _ in 0..self.program.below(3) {
            let field = pick(&mut self.program);
            // `tags` and `tags.k` both would be one inside the other.
            let first = |f: &str| f.split('.').next().unwrap_or_default().to_string();
            if !grouped.iter().any(|g| first(g) == first(field)) {
                grouped.push(field);
                // Cut one group field in four (SPEC §210): by a second, a
                // minute or a month, or to its day, which makes the pool's
                // date-times of 1970-01-01 one group with its date.
                aggregate = match self.program.below(8) {
                    0 => {
                        self.ran.cut_groups += 1;
                        aggregate.group_by_date(field)
                    }
                    1 => {
                        self.ran.cut_groups += 1;
                        let unit = match self.program.below(3) {
                            0 => Trunc::every(std::time::Duration::from_secs(1)),
                            1 => Trunc::every(std::time::Duration::from_secs(60)),
                            _ => Trunc::Month,
                        };
                        aggregate.group_by_trunc(field, unit)
                    }
                    _ => aggregate.group_by(field),
                };
            }
        }
        for c in 0..1 + self.program.below(3) {
            let name = format!("c{c}");
            let path = pick(&mut self.program);
            // The new kinds one column in ten: they read documents, and
            // every aggregate with one is one less from entries (§107.5).
            let kind = match self.program.one_in(10) {
                true => 5 + self.program.below(3),
                false => self.program.below(5),
            };
            let mut column = match kind {
                0 => aggregate.count(),
                1 => aggregate.sum(path),
                2 => aggregate.min(path),
                3 => aggregate.max(path),
                4 => aggregate.avg(path),
                // SPEC §146, `first` and `last` by a field one time in two.
                5 => {
                    self.ran.distinct_and_ends += 1;
                    aggregate.count_distinct(path)
                }
                kind => {
                    self.ran.distinct_and_ends += 1;
                    let column = match kind {
                        6 => aggregate.first(path),
                        _ => aggregate.last(path),
                    };
                    match self.program.one_in(2) {
                        true => column.by(fields[self.program.below(fields.len())]),
                        false => column,
                    }
                }
            };
            // A condition on the column (SPEC §126), as a filter's
            // conditions are made.
            if self.program.one_in(2) {
                column = column.filter(self.condition(1));
            }
            aggregate = column.named(name);
        }
        if self.program.one_in(4) {
            aggregate = aggregate.sort_desc("c0").limit(1 + self.program.below(3));
        }
        // A window on a path of the pool's date-times (0 s, 1 ns, -5 s):
        // widths at their gaps, and one past all of time.
        let window = self.program.one_in(3);
        let path = fields[self.program.below(fields.len())];
        // A window keeps documents: not on a path unwound.
        if window && !(unwinds && path == "tags") {
            let duration = [
                Duration::ZERO,
                Duration::from_nanos(1),
                Duration::from_secs(5),
                Duration::new(5, 1),
                Duration::MAX,
            ][self.program.below(5)];
            aggregate = aggregate.window(path, duration);
            self.ran.windows += 1;
        }
        // A window per group (SPEC §174), on a field of documents: not
        // where a group field or its path is in the array unwound.
        let path = fields[self.program.below(fields.len())];
        let in_tags = |f: &str| f.split('.').next() == Some("tags");
        let keyed = grouped.iter().any(|g| in_tags(g)) || in_tags(path);
        if self.program.one_in(4) && !(unwinds && keyed) {
            aggregate = match self.program.one_in(2) {
                true => aggregate.newest_per_group(path, self.program.below(4)),
                false => {
                    let duration = [Duration::ZERO, Duration::from_secs(5), Duration::MAX]
                        [self.program.below(3)];
                    aggregate.window_per_group(path, duration)
                }
            };
            self.ran.group_windows += 1;
        }
        aggregate
    }

    // --- Index steps ---

    fn ensure_index(&mut self) {
        let at = self.program.below(INDEXES.len());
        if self.indexes.contains_key(&at) {
            return;
        }
        let mut options = IndexOptions::new();
        if self.program.one_in(3) {
            options = options.sparse();
        }
        if self.program.one_in(3) {
            options = options.unique();
        }
        let made = self
            .docs()
            .ensure_index_with(index_fields(at), options.clone());
        // Over documents that hold a duplicate, a unique index is refused
        // and nothing is made (SPEC §33.2).
        let duplicates = options.is_unique()
            && self
                .model
                .iter()
                .any(|(id, doc)| !Self::collisions_in(at, &self.model, *id, doc).is_empty());
        if duplicates {
            let named = match &made {
                Err(Error::DuplicateValue { id, existing, .. }) => Some((*id, *existing)),
                _ => None,
            };
            assert!(
                named.is_some_and(|(id, existing)| self.model.get(&id).is_some_and(|doc| {
                    Self::collisions_in(at, &self.model, id, doc).contains(&existing)
                })),
                "{}: unique {:?} over duplicates: {made:?}",
                self.at(),
                INDEXES[at]
            );
            let fields = |info: &trunkdb::IndexInfo| info.fields() == index_fields(at);
            assert!(
                !self.docs().indexes().unwrap().iter().any(fields),
                "{}: a refused unique {:?} was made",
                self.at(),
                INDEXES[at]
            );
            self.ran.refused_duplicates += 1;
            return;
        }
        assert!(
            made.unwrap(),
            "{}: ensure_index {:?}",
            self.at(),
            INDEXES[at]
        );
        self.ran.unique_indexes += u64::from(options.is_unique());
        self.indexes.insert(at, options);
    }

    fn drop_index(&mut self) {
        let Some(&at) = self.indexes.keys().nth(self.program.below(INDEXES.len())) else {
            return;
        };
        assert!(
            self.docs().drop_index(index_fields(at)).unwrap(),
            "{}",
            self.at()
        );
        self.indexes.remove(&at);
    }

    // --- Writes (SPEC §105.1) ---

    fn room(&self) -> bool {
        self.model.len() < MAX_DOCS
    }

    fn insert(&mut self) {
        let id = self.some_id();
        let doc = Self::with_id(self.document(), id);
        if !self.room() && !self.model.contains_key(&id) {
            return;
        }
        let result = self.docs().insert(doc.clone());
        if self.model.contains_key(&id) {
            assert!(
                matches!(result, Err(Error::DuplicateId { .. })),
                "{}: insert of a stored id: {result:?}",
                self.at()
            );
            return;
        }
        let colliding = self.collisions(&self.model, id, &doc);
        if self.refused(&result, id, &doc, &colliding, "insert") {
            return;
        }
        assert_eq!(result.unwrap(), id, "{}", self.at());
        self.model.insert(id, doc);
    }

    fn batch(&mut self) {
        let docs = self.docs();
        let mut batch = self.db().batch();
        let mut after = self.model.clone();
        // The first op that fails, which fails the batch (SPEC §17.3):
        // each is checked against the state the ops before it left
        // (§33.2), so the model goes op by op as well.
        let mut fails: Option<Refusal> = None;
        // One batch in three ends with operators (SPEC §144.1), after a
        // few ops, so that most of them get as far as their operators.
        let with_fields = self.program.one_in(3);
        let ops = match with_fields {
            true => 1 + self.program.below(4),
            false => 1 + self.program.below(32),
        };
        for _ in 0..ops {
            // Half inserts, so that collections grow as much as they
            // shrink, with deletes and the rest of the steps.
            let kind = self.program.below(4);
            // Before operators, ops the model says succeed, mostly: an
            // insert of a new id, the others on one the batch holds.
            let id = match (with_fields, kind, after.len()) {
                (true, 0 | 1, _) => self.new_id(),
                (true, _, n) if n > 0 => *after.keys().nth(self.program.below(n)).unwrap(),
                _ => self.some_id(),
            };
            let refusal = match kind {
                0 | 1 if after.len() < MAX_DOCS => {
                    let doc = Self::with_id(self.document(), id);
                    let refusal = match after.contains_key(&id) {
                        true => Some(Refusal::DuplicateId),
                        false => Refusal::duplicate(id, self.collisions(&after, id, &doc)),
                    };
                    after.insert(id, doc.clone());
                    batch.insert(&docs, doc).unwrap();
                    refusal
                }
                2 => {
                    let doc = Self::with_id(self.document(), id);
                    let refusal = match after.contains_key(&id) {
                        false => Some(Refusal::NotFound),
                        true => Refusal::duplicate(id, self.collisions(&after, id, &doc)),
                    };
                    after.insert(id, doc.clone());
                    batch.update(&docs, &id, doc).unwrap();
                    refusal
                }
                _ => {
                    batch.delete(&docs, &id);
                    after.remove(&id).is_none().then_some(Refusal::NotFound)
                }
            };
            if self.trace {
                eprintln!("  batch op on {id}: the model says {refusal:?}");
            }
            fails = fails.or(refusal);
        }
        // Operators last (SPEC §144.1): the model doesn't apply them, so
        // no op after them depends on what they leave. A refusal before
        // them still comes first; one of theirs may be an operator that
        // can't be made, or a duplicate, before a missing id.
        let earlier = fails.is_some();
        let mut fields = Vec::new();
        if with_fields && earlier {
            self.ran.batch_fields_skipped += 1;
        }
        // Half of them end with an upsert instead (SPEC §175), checked
        // against what the ops before it leave.
        if with_fields && !earlier && self.program.one_in(2) {
            return self.batch_upsert(batch, after);
        }
        if with_fields && !earlier {
            for _ in 0..1 + self.program.below(3) {
                // Mostly a document the batch holds by then, so that most
                // of these batches can commit.
                let id = match after.len() {
                    0 => self.some_id(),
                    _ if self.program.one_in(8) => self.some_id(),
                    n => *after.keys().nth(self.program.below(n)).unwrap(),
                };
                let update = self.random_update();
                match batch.update_fields(&docs, &id, &update) {
                    Ok(()) => {
                        self.ran.batch_fields += 1;
                        fields.push(id);
                        if !after.contains_key(&id) {
                            fails = fails.or(Some(Refusal::NotFound));
                        }
                    }
                    Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput => {}
                    Err(e) => panic!("{}: update_fields {update:?} added: {e:?}", self.at()),
                }
            }
        }
        let result = batch.commit();
        if !earlier && !fields.is_empty() {
            match &result {
                Ok(_) => {
                    assert!(fails.is_none(), "{}: the model says {fails:?}", self.at());
                    self.ran.batch_fields_committed += 1;
                    self.model = after;
                    for id in fields {
                        let stored = self.docs().get(&id).unwrap().expect("updated");
                        self.model.insert(id, stored);
                    }
                    self.no_duplicates("a batch's update_fields");
                }
                Err(Error::NotFound { id, .. }) => {
                    assert!(
                        fields.contains(id) && !after.contains_key(id),
                        "{}: {result:?}",
                        self.at()
                    );
                    self.ran.batch_fields_failed[0] += 1;
                }
                Err(Error::Update { id, .. }) => {
                    assert!(fields.contains(id), "{}: {result:?}", self.at());
                    self.ran.batch_fields_failed[1] += 1;
                }
                Err(Error::DuplicateValue { id, .. }) if fields.contains(id) => {
                    self.ran.refused_duplicates += 1;
                    self.ran.batch_fields_failed[2] += 1;
                }
                Err(e) => panic!("{}: a batch with operators: {e:?}", self.at()),
            }
            return;
        }
        let as_said = match (&fails, &result) {
            (None, Ok(_)) => {
                self.model = after;
                return;
            }
            (Some(Refusal::DuplicateId), Err(Error::DuplicateId { .. })) => true,
            (Some(Refusal::NotFound), Err(Error::NotFound { .. })) => true,
            (
                Some(Refusal::Duplicate { id, colliding }),
                Err(Error::DuplicateValue {
                    id: i, existing, ..
                }),
            ) => {
                self.ran.refused_duplicates += 1;
                i == id && colliding.contains(existing)
            }
            _ => false,
        };
        assert!(
            as_said,
            "{}: a batch the model says {fails:?} of: {result:?}",
            self.at()
        );
    }

    /// `batch`, ending with an `upsert_fields` op on `after`, the model as
    /// the ops before it leave it: it fails, or commits, as
    /// `Collection::upsert_fields` would on that model (SPEC §175).
    fn batch_upsert(&mut self, mut batch: trunkdb::Batch, after: BTreeMap<DocId, Document>) {
        let query = self.query();
        // Mostly its conditions alone; one in eight with the rest of the
        // query, which is refused if it sorts, skips, limits or selects.
        let whole = self.program.one_in(8);
        let filter = match whole {
            true => query.filter(),
            false => query.conditions_only(),
        };
        // One in four by the id of a document the batch holds, so that
        // as many find one as find none or several.
        let held = match after.len() {
            n if n > 0 && self.program.one_in(4) => {
                Some(*after.keys().nth(self.program.below(n)).unwrap())
            }
            _ => None,
        };
        let (filter, query) = match held {
            Some(id) => {
                let by_id = Query {
                    conditions: vec![Condition::id(id)],
                    ..query
                };
                (by_id.conditions_only(), by_id)
            }
            None => (filter, query),
        };
        let whole = whole && held.is_none();
        let update = self.random_update();
        let conditions = query.conditions_only();
        let matches: Vec<DocId> = (self.expected(&after, &conditions).iter())
            .map(id_of)
            .collect();
        if matches.is_empty() && after.len() >= MAX_DOCS {
            return;
        }
        let at = batch.len();
        // Only its conditions count: a sort, skip, limit or selection is
        // refused, as for a precondition.
        let docs = self.docs();
        let added = batch.upsert_fields(&docs, filter.clone(), &update);
        let plain = !whole
            || query.sort.is_empty()
                && query.skip == 0
                && query.limit.is_none()
                && query.select.is_none()
                && query.except.is_empty();
        match added {
            Ok(()) => assert!(plain, "{}: {filter:?} added", self.at()),
            // Refused as written: the update, the filter's `eq`s, or what
            // only conditions may be.
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput => return,
            Err(e) => panic!("{}: upsert_fields {filter:?} added: {e:?}", self.at()),
        }
        self.ran.batch_upserts += 1;
        let rehearsed = batch.dry_run();
        let result = batch.commit();
        if self.trace {
            eprintln!("  batch upsert {filter:?} {update:?}, matching {matches:?}: {result:?}");
        }
        assert_eq!(
            format!("{rehearsed:?}"),
            format!("{result:?}"),
            "{}: a dry run says what commit does",
            self.at()
        );
        let into = match (&matches[..], &result) {
            (_, Err(Error::MultipleMatches { count, .. })) if matches.len() > 1 => {
                assert_eq!(*count, matches.len(), "{}", self.at());
                None
            }
            ([one], Err(Error::Update { id, .. })) if id == one => None,
            ([], Err(Error::Update { .. })) => None,
            ([one], Err(Error::DuplicateValue { id, existing, .. }))
                if id == one && after.contains_key(existing) =>
            {
                self.ran.refused_duplicates += 1;
                None
            }
            ([], Err(Error::DuplicateValue { id, existing, .. }))
                if !after.contains_key(id) && after.contains_key(existing) =>
            {
                self.ran.refused_duplicates += 1;
                None
            }
            ([], Err(Error::DuplicateId { id, .. })) if after.contains_key(id) => None,
            ([one], Ok(written)) if written.upserted(at) == Some(Upserted::Updated(*one)) => {
                Some(*one)
            }
            ([], Ok(written)) => match written.upserted(at) {
                Some(Upserted::Inserted(id)) if !after.contains_key(&id) => {
                    self.ran.batch_upserts_inserted += 1;
                    Some(id)
                }
                other => panic!("{}: batch upsert inserting: {other:?}", self.at()),
            },
            _ => panic!(
                "{}: batch upsert {filter:?} {update:?}, matching {matches:?}: {result:?}",
                self.at()
            ),
        };
        let Some(id) = into else {
            self.ran.batch_upserts_failed += 1;
            return;
        };
        self.model = after;
        let stored = self.docs().get(&id).unwrap().expect("upserted");
        self.model.insert(id, stored);
        self.no_duplicates(&format!("a batch's upsert_fields {filter:?} {update:?}"));
    }

    fn replace(&mut self) {
        let id = self.some_id();
        let fields = self.document();
        let doc = Self::with_id(fields, id);
        let result = self.docs().update(&id, doc.clone());
        if self.model.contains_key(&id) {
            let colliding = self.collisions(&self.model, id, &doc);
            if self.refused(&result, id, &doc, &colliding, "update") {
                return;
            }
        }
        let replaced = result.unwrap();
        assert_eq!(replaced, self.model.contains_key(&id), "{}", self.at());
        if replaced {
            self.model.insert(id, doc);
        }
    }

    fn delete(&mut self) {
        let id = self.some_id();
        let deleted = self.docs().delete(&id).unwrap();
        assert_eq!(deleted, self.model.remove(&id).is_some(), "{}", self.at());
    }

    fn delete_many(&mut self) {
        let filter = self.query().few(10).total().filter();
        let doomed = self.expected(&self.model, &filter);
        let deleted = self.docs().delete_many(filter.clone()).unwrap();
        assert_eq!(
            deleted,
            doomed.len(),
            "{}: delete_many {filter:?}",
            self.at()
        );
        for doc in doomed {
            self.model.remove(&id_of(&doc));
        }
    }

    /// One to three operators on the fields documents hold (SPEC §68,
    /// §73, §142), `set_on_insert` too (§144.3).
    fn random_update(&mut self) -> Update {
        let mut update = Update::new();
        let fields = ["a", "b", "c", "o.p", "tags", "z"];
        for _ in 0..1 + self.program.below(3) {
            let path = fields[self.program.below(fields.len())];
            let value = self.value();
            update = match self.program.below(14) {
                0 => update.set(path, value),
                1 => update.unset(path),
                2 => update.inc(path, Document::Int(self.program.below(3) as i64)),
                3 => update.min(path, value),
                4 => update.max(path, value),
                5 => update.push(path, value),
                6 => update.pull(path, value),
                7 => update.add_to_set(path, value),
                8 => update.mul(path, Document::Int(self.program.below(3) as i64 - 1)),
                9 => update.push_all(path, [value.clone(), value]),
                10 => update.pop_first(path),
                11 => update.pop_last(path),
                12 => update.set_on_insert(path, value),
                _ => update.rename(path, fields[self.program.below(fields.len())]),
            };
        }
        update
    }

    fn update_fields(&mut self) {
        let filter = self.query().few(20).total().filter();
        let update = self.random_update();
        let touched: Vec<DocId> = (self.expected(&self.model, &filter).iter())
            .map(id_of)
            .collect();
        if self.trace {
            eprintln!("  update_fields {filter:?} {update:?}, touching {touched:?}");
        }
        match self.docs().update_fields(filter.clone(), &update) {
            Ok(changed) => {
                assert!(
                    changed <= touched.len(),
                    "{}: {changed} of {}",
                    self.at(),
                    touched.len()
                );
                // The model doesn't apply operators: the touched documents
                // come back as stored, and the others must stay as they
                // are (SPEC §105.1).
                for id in touched {
                    let doc = self.docs().get(&id).unwrap();
                    self.model
                        .insert(id, doc.expect("an updated document stays"));
                }
                // Nor does it know which update would make a duplicate,
                // so whatever was let through mustn't hold one (SPEC
                // §119).
                self.no_duplicates(&format!("update_fields {filter:?} {update:?}"));
            }
            // Refused: a document it changes, colliding with one stored.
            Err(Error::DuplicateValue { id, existing, .. }) => {
                assert!(
                    touched.contains(&id) && self.model.contains_key(&existing),
                    "{}: update_fields {filter:?} {update:?} refused {id} for {existing}",
                    self.at()
                );
                self.ran.refused_duplicates += 1;
            }
            Err(Error::Update { .. }) => {}
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(e) => panic!("{}: update_fields {filter:?} {update:?}: {e:?}", self.at()),
        }
    }

    /// After operators the model doesn't apply: whatever was let through
    /// mustn't hold a duplicate in a unique index (SPEC §119).
    fn no_duplicates(&self, what: &str) {
        for (id, doc) in &self.model {
            let colliding = self.collisions(&self.model, *id, doc);
            assert!(
                colliding.is_empty(),
                "{}: {what} left {id} a duplicate of {colliding:?}",
                self.at()
            );
        }
    }

    /// SPEC §144.2: the one match updated, or a document inserted, read
    /// back as stored; several matches refused; what can't be made
    /// refused, writing nothing.
    fn upsert_fields(&mut self) {
        let query = self.query();
        let filter = query.filter();
        let update = self.random_update();
        let conditions = query.conditions_only();
        let matches: Vec<DocId> = (self.expected(&self.model, &conditions).iter())
            .map(id_of)
            .collect();
        if matches.is_empty() && !self.room() {
            return;
        }
        let result = self.docs().upsert_fields(filter.clone(), &update);
        self.ran.upserted_fields += 1;
        if self.trace {
            eprintln!("  upsert_fields {filter:?} {update:?}, matching {matches:?}: {result:?}");
        }
        let into = match (&matches[..], &result) {
            // Refused as written, the update or the filter's `eq`s.
            (_, Err(Error::Io(e))) if e.kind() == std::io::ErrorKind::InvalidInput => None,
            (_, Err(Error::MultipleMatches { count, .. })) if matches.len() > 1 => {
                assert_eq!(*count, matches.len(), "{}", self.at());
                None
            }
            ([one], Err(Error::Update { id, .. })) if id == one => None,
            // The operators fail on what would be inserted, first: under
            // a new id, or under the filter's `_id`, one that doesn't
            // match, which the insert would refuse after (SPEC §144.2).
            ([], Err(Error::Update { .. })) => None,
            ([one], Err(Error::DuplicateValue { id, existing, .. }))
                if id == one && self.model.contains_key(existing) =>
            {
                self.ran.refused_duplicates += 1;
                None
            }
            ([], Err(Error::DuplicateValue { id, existing, .. }))
                if !self.model.contains_key(id) && self.model.contains_key(existing) =>
            {
                self.ran.refused_duplicates += 1;
                None
            }
            // The filter's `_id` names a document that doesn't match.
            ([], Err(Error::DuplicateId { id, .. })) if self.model.contains_key(id) => None,
            ([one], Ok(Upserted::Updated(id))) if id == one => Some(*id),
            ([], Ok(Upserted::Inserted(id))) if !self.model.contains_key(id) => {
                self.ran.upsert_fields_inserted += 1;
                Some(*id)
            }
            _ => panic!(
                "{}: upsert_fields {filter:?} {update:?}, matching {matches:?}: {result:?}",
                self.at()
            ),
        };
        if let Some(id) = into {
            let stored = self.docs().get(&id).unwrap().expect("upserted");
            self.model.insert(id, stored);
            self.no_duplicates(&format!("upsert_fields {filter:?} {update:?}"));
        }
    }

    fn upsert(&mut self) {
        if self.program.one_in(3) {
            return self.upsert_fields();
        }
        let query = self.query();
        let filter = query.filter();
        let id = self.new_id();
        if !self.room() {
            return;
        }
        let doc = Self::with_id(self.document(), id);
        // Sort, skip and limit don't matter to an upsert.
        let conditions = query.conditions_only();
        let matches: Vec<DocId> = (self.expected(&self.model, &conditions).iter())
            .map(id_of)
            .collect();
        let result = self.docs().upsert(filter.clone(), doc.clone());
        // An upsert replaces its one match, keeping its id, or inserts.
        let into = match matches[..] {
            [one] => Some(one),
            [] => Some(id),
            _ => None,
        };
        if let Some(into) = into {
            let colliding = self.collisions(&self.model, into, &doc);
            if self.refused(&result, into, &doc, &colliding, "upsert") {
                return;
            }
        }
        match matches[..] {
            [] => {
                assert!(
                    matches!(result, Ok(Upserted::Inserted(i)) if i == id),
                    "{}: upsert {filter:?}: {result:?}",
                    self.at()
                );
                self.model.insert(id, doc);
            }
            [one] => {
                assert!(
                    matches!(result, Ok(Upserted::Updated(i)) if i == one),
                    "{}: upsert {filter:?}: {result:?}",
                    self.at()
                );
                let stored = self.docs().get(&one).unwrap().expect("upserted");
                self.model.insert(one, stored);
            }
            _ => assert!(
                matches!(result, Err(Error::MultipleMatches { .. })),
                "{}: upsert {filter:?}: {result:?}",
                self.at()
            ),
        }
    }

    // --- Unique indexes (SPEC §119) ---

    /// The documents of `model`, other than `id`, that `doc` would be a
    /// duplicate of in the unique index `at`. No rule of its own: §33.1
    /// says a unique index holds exactly what `find(field == v)` never
    /// finds twice, so each value `doc` holds there (each element, for
    /// `[*]`) is looked for with the database's own `Eq`, the AND of
    /// them for a compound index. A null — or a field missing, which a
    /// filter can't tell from null — collides with nothing; nor do
    /// arrays and objects, which `Eq` compares by content but a unique
    /// index doesn't check (SPEC §124.5); `NaN` equals nothing. Binary
    /// collides by its bytes, since it has an index key (SPEC §166).
    fn collisions_in(
        at: usize,
        model: &BTreeMap<DocId, Document>,
        id: DocId,
        doc: &Document,
    ) -> Vec<DocId> {
        let fields = INDEXES[at];
        let tuples: Vec<Vec<Document>> = match fields {
            [(one, _)] => values_at(doc, one).into_iter().map(|v| vec![v]).collect(),
            many => vec![
                many.iter()
                    .map(|(path, _)| {
                        values_at(doc, path)
                            .into_iter()
                            .next()
                            .unwrap_or(Document::Null)
                    })
                    .collect(),
            ],
        };
        let mut colliding = Vec::new();
        for tuple in tuples {
            if tuple.iter().any(|value| {
                matches!(
                    value,
                    Document::Null | Document::Array(_) | Document::Object(_)
                )
            }) {
                continue;
            }
            let filter = (fields.iter().zip(tuple))
                .fold(Filter::new(), |f, (key, value)| f.eq(field(*key), value));
            let others = model.values().filter(|other| id_of(other) != id).cloned();
            colliding.extend(filter.apply(others).iter().map(id_of));
        }
        colliding
    }

    /// Where `doc` and the stored `other` collide, for a failure's
    /// message: each unique index, its fields' values in both.
    fn collision_shown(&self, doc: &Document, other: DocId) -> String {
        let other = self.model.get(&other).cloned().unwrap_or(Document::Null);
        (self.indexes.iter())
            .filter(|(_, options)| options.is_unique())
            .map(|(&at, options)| {
                let values = |d: &Document| -> Vec<Vec<Document>> {
                    INDEXES[at].iter().map(|(f, _)| values_at(d, f)).collect()
                };
                format!(
                    "{:?} ({options:?}): {:?} against {:?}",
                    INDEXES[at],
                    values(doc),
                    values(&other)
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// `collisions_in` every unique index made.
    fn collisions(
        &self,
        model: &BTreeMap<DocId, Document>,
        id: DocId,
        doc: &Document,
    ) -> Vec<DocId> {
        (self.indexes.iter())
            .filter(|(_, options)| options.is_unique())
            .flat_map(|(&at, _)| Self::collisions_in(at, model, id, doc))
            .collect()
    }

    /// Whether a write of `id` the model says is a duplicate of
    /// `colliding` was refused as one, naming one of them; it must be,
    /// and one that isn't mustn't be.
    fn refused<T: std::fmt::Debug>(
        &mut self,
        result: &Result<T, Error>,
        id: DocId,
        doc: &Document,
        colliding: &[DocId],
        what: &str,
    ) -> bool {
        match (colliding.is_empty(), result) {
            (true, Err(Error::DuplicateValue { .. })) => {
                panic!(
                    "{}: {what} of {id} refused as a duplicate: {result:?}",
                    self.at()
                )
            }
            (true, _) => false,
            (
                false,
                Err(Error::DuplicateValue {
                    id: i, existing, ..
                }),
            ) if *i == id && colliding.contains(existing) => {
                self.ran.refused_duplicates += 1;
                true
            }
            (false, _) => panic!(
                "{}: {what} of {id}, a duplicate of {colliding:?}: {result:?}; {}",
                self.at(),
                self.collision_shown(doc, colliding[0])
            ),
        }
    }

    // --- Upkeep ---

    fn compact(&mut self) {
        let result = self.db().compact();
        if self.trace {
            eprintln!("  compact: {result:?}");
        }
        match self.snapshots.is_empty() {
            true => {
                result.unwrap();
                self.check();
            }
            // Refused, unless the file is as small as it would get, and
            // nothing is rewritten.
            false => assert!(
                matches!(&result, Err(Error::SnapshotOpen))
                    || matches!(&result, Ok(c) if c.pages_after == c.pages_before),
                "{}: compact beside a snapshot: {result:?}",
                self.at()
            ),
        }
    }

    fn reopen(&mut self) {
        self.snapshots.clear();
        self.db = None;
        self.db = Some(Database::open(&self.path).unwrap());
        // The old subscription ended with the database it was on.
        assert_eq!(self.changes.take().and_then(|old| old.try_recv()), None);
        self.changes = Some(self.db().subscribe().unwrap());
        // The old live queries ended with it too.
        for old in std::mem::take(&mut self.live) {
            assert!(old.query.try_recv().is_none(), "{}", self.at());
        }
        for old in std::mem::take(&mut self.aggregates) {
            assert!(old.live.try_recv().is_none(), "{}", self.at());
        }
        self.watch();
        self.check();
    }

    /// One or two live queries of the program's conditions (SPEC §138):
    /// first an `Entered` for every document the model has matching.
    /// Where the program's query sorts, one time in two with its sort
    /// and limit, a list (SPEC §145).
    fn watch(&mut self) {
        for _ in 0..1 + self.program.below(2) {
            let query = self.query();
            let sorted = !query.sort.is_empty() && self.program.one_in(2);
            let mut filter = query.conditions_only();
            if sorted {
                for (key, order) in &query.sort {
                    filter = filter.then_by(field(*key), *order);
                }
                filter = filter.limit(query.limit);
                self.ran.live_sorted += 1;
            }
            let query = match self.docs().watch(filter.clone()) {
                Ok(query) => query,
                Err(e) => panic!("{e} at {}", self.at()),
            };
            // Against the clock, read again as time passes (SPEC §204):
            // no edge comes near a value while a program runs, so it
            // reports what the model has, as any.
            if filter.to_string().contains("now") {
                self.ran.live_now += 1;
            }
            self.live.push(Watched {
                filter,
                query,
                matching: BTreeSet::new(),
                list: sorted.then(Vec::new),
            });
        }
        // A live aggregate of the program's conditions, without a sort,
        // skip or limit of the filter's, so a window may go beside them.
        let filter = self.query().conditions_only();
        let mut aggregate = self.made_aggregate(&AGGREGATED);
        if self.program.one_in(3) {
            aggregate = aggregate.having(self.condition_on("c0"));
        }
        let live = match self.docs().watch_aggregate(filter.clone(), &aggregate) {
            Ok(live) => live,
            Err(e) => panic!("{e} at {}", self.at()),
        };
        if format!("{filter} {aggregate}").contains("now") {
            self.ran.live_now += 1;
        }
        self.aggregates.push(WatchedAggregate {
            filter,
            aggregate,
            live,
            rows: Vec::new(),
        });
        self.live_is_model();
    }

    /// A condition on column `name` of an aggregate's rows: a `having`.
    fn condition_on(&mut self, name: &str) -> Condition {
        let op = OPS[self.program.below(OPS.len())].clone();
        let value = self.value();
        Condition::compare(name, op, value)
    }

    /// What a sorted live query reported for the step (SPEC §145): each
    /// event names a document as the model has it now, at places in the
    /// list as the events before left it; `Left` one that is gone, no
    /// longer matches, or was pushed out. After them, the list is what
    /// `find` answers on the model.
    fn sorted_is_model(
        at: &str,
        model: &BTreeMap<DocId, Document>,
        (filter, query): (&Filter, &LiveQuery<Document>),
        list: &mut Vec<DocId>,
        ran: &mut Ran,
    ) {
        while let Some(event) = query.try_recv() {
            let event = event.unwrap_or_else(|e| panic!("{at}: {e}"));
            ran.live_sorted_events += 1;
            let id = event.id();
            let now = model.get(&id);
            let is_now = |doc: &Document| {
                assert!(
                    now.is_some_and(|model| same(model, doc)),
                    "{at}: {id} reported as {doc:?}, the model has {now:?}"
                );
            };
            match event {
                Live::Entered { doc, at: to, .. } => {
                    is_now(&doc);
                    assert!(filter.matches(&doc), "{at}: {id} entered, not matching");
                    let to = to.unwrap_or_else(|| panic!("{at}: {id} entered at no place"));
                    assert!(
                        to <= list.len(),
                        "{at}: {id} entered at {to} of {}",
                        list.len()
                    );
                    assert!(!list.contains(&id), "{at}: {id} entered twice");
                    list.insert(to, id);
                }
                Live::Left { doc, from, .. } => {
                    match doc {
                        Some(doc) => is_now(&doc),
                        None => assert!(now.is_none(), "{at}: {id} left as gone, isn't"),
                    }
                    let from = from.unwrap_or_else(|| panic!("{at}: {id} left from no place"));
                    assert_eq!(list.get(from), Some(&id), "{at}: {id} left from {from}");
                    list.remove(from);
                }
                Live::Changed {
                    doc, from, at: to, ..
                } => {
                    is_now(&doc);
                    assert!(filter.matches(&doc), "{at}: {id} changed, not matching");
                    let (from, to) = from
                        .zip(to)
                        .unwrap_or_else(|| panic!("{at}: {id} no places"));
                    assert_eq!(list.get(from), Some(&id), "{at}: {id} changed from {from}");
                    list.remove(from);
                    assert!(
                        to <= list.len(),
                        "{at}: {id} changed to {to} of {}",
                        list.len()
                    );
                    list.insert(to, id);
                }
                other => panic!("{at}: {other:?}"),
            }
        }
        let expected: Vec<DocId> = filter
            .apply(model.values().cloned())
            .iter()
            .map(id_of)
            .collect();
        assert_eq!(*list, expected, "{at}: sorted live query {filter:?}");
    }

    /// What each live query reported for the step, a commit at most:
    /// every event names a document as the model has it now, `Entered`
    /// one it didn't report matching and that matches, `Left` one it did
    /// that no longer does or is gone, `Changed` one it did that still
    /// does. After them, it reports matching exactly what matches in the
    /// model.
    fn live_is_model(&mut self) {
        let at = self.at();
        for watched in &mut self.live {
            if let Some(list) = &mut watched.list {
                Self::sorted_is_model(
                    &at,
                    &self.model,
                    (&watched.filter, &watched.query),
                    list,
                    &mut self.ran,
                );
                continue;
            }
            while let Some(event) = watched.query.try_recv() {
                let event = event.unwrap_or_else(|e| panic!("{at}: {e}"));
                self.ran.live_events += 1;
                let id = event.id();
                let now = self.model.get(&id);
                let is_now = |doc: &Document| {
                    assert!(
                        now.is_some_and(|model| same(model, doc)),
                        "{at}: {id} reported as {doc:?}, the model has {now:?}"
                    );
                    watched.filter.matches(doc)
                };
                match event {
                    Live::Entered { doc, .. } => {
                        assert!(is_now(&doc), "{at}: {id} entered, not matching");
                        assert!(watched.matching.insert(id), "{at}: {id} entered twice");
                    }
                    Live::Left { doc, .. } => {
                        match doc {
                            Some(doc) => assert!(!is_now(&doc), "{at}: {id} left, matching"),
                            None => assert!(now.is_none(), "{at}: {id} left as gone, isn't"),
                        }
                        assert!(watched.matching.remove(&id), "{at}: {id} left, never in");
                    }
                    Live::Changed { doc, .. } => {
                        assert!(is_now(&doc), "{at}: {id} changed, not matching");
                        assert!(watched.matching.contains(&id), "{at}: {id} changed, not in");
                    }
                    other => panic!("{at}: {other:?}"),
                }
            }
            let expected: BTreeSet<DocId> = self
                .model
                .iter()
                .filter(|(_, doc)| watched.filter.matches(doc))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(
                watched.matching, expected,
                "{at}: live query {:?}",
                watched.filter
            );
        }
        // Each live aggregate: `Entered` a row not in what it reported,
        // `Left` and `Changed` one in it, `Changed` to other values.
        // After them, what it reported is the model's result.
        for watched in &mut self.aggregates {
            while let Some(event) = watched.live.try_recv() {
                let event = event.unwrap_or_else(|e| panic!("{at}: {e}"));
                self.ran.live_rows += 1;
                let group = group_key(event.group());
                let at_row = watched.rows.iter().position(|(g, _)| *g == group);
                match (event, at_row) {
                    (LiveRow::Entered { row, .. }, None) => watched.rows.push((group, row)),
                    (LiveRow::Left { .. }, Some(i)) => {
                        watched.rows.remove(i);
                    }
                    (LiveRow::Changed { row, .. }, Some(i)) => {
                        assert!(
                            !same(&watched.rows[i].1, &row),
                            "{at}: changed to the same {row:?}"
                        );
                        watched.rows[i].1 = row;
                    }
                    (event, at_row) => panic!("{at}: {event:?}, in the result: {at_row:?}"),
                }
            }
            let matches: Vec<Document> = (self.model.values())
                .filter(|doc| watched.filter.matches(doc))
                .cloned()
                .collect();
            let expected = watched.aggregate.apply(matches).unwrap();
            let reported: Vec<&Document> = watched.rows.iter().map(|(_, row)| row).collect();
            let agree = reported.len() == expected.len()
                && expected
                    .iter()
                    .all(|row| reported.iter().any(|r| same(r, row)));
            assert!(
                agree,
                "{at}: live aggregate {:?} {:?}: reported {reported:?}, the model has {expected:?}",
                watched.filter, watched.aggregate
            );
        }
    }

    /// What the subscription received for the step (SPEC §135): at most
    /// one commit, from a step that writes documents, which names
    /// exactly the documents the model gained and lost, and as updated
    /// only some it kept, among them every one whose contents changed.
    fn changes_are_reported(&mut self, kind: usize, before: Option<BTreeMap<DocId, Document>>) {
        let changes = self.changes.as_ref().expect("subscribed");
        let commits: Vec<_> = std::iter::from_fn(|| changes.try_recv()).collect();
        let Some(before) = before else {
            assert!(
                commits.is_empty(),
                "{}: {} reported {commits:?}",
                self.at(),
                STEP_NAMES[kind]
            );
            return;
        };
        assert!(commits.len() <= 1, "{}: {commits:?}", self.at());
        let (mut inserted, mut updated, mut deleted) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for change in commits.iter().flat_map(|commit| &commit.changes) {
            assert_eq!(change.collection(), COLLECTION, "{}", self.at());
            let (set, id) = match change {
                Change::Inserted { id, .. } => (&mut inserted, id),
                Change::Updated { id, .. } => (&mut updated, id),
                Change::Deleted { id, .. } => (&mut deleted, id),
                other => panic!("{}: {other:?}", self.at()),
            };
            assert!(set.insert(*id), "{}: {id} twice: {commits:?}", self.at());
            self.ran.reported += 1;
        }
        let gained: BTreeSet<DocId> = self
            .model
            .keys()
            .filter(|id| !before.contains_key(id))
            .copied()
            .collect();
        let lost: BTreeSet<DocId> = before
            .keys()
            .filter(|id| !self.model.contains_key(id))
            .copied()
            .collect();
        let changed: BTreeSet<DocId> = self
            .model
            .iter()
            .filter(|(id, doc)| before.get(id).is_some_and(|was| !same(was, doc)))
            .map(|(id, _)| *id)
            .collect();
        let at = self.at();
        assert_eq!(inserted, gained, "{at}: inserted");
        assert_eq!(deleted, lost, "{at}: deleted");
        assert!(
            changed.is_subset(&updated),
            "{at}: changed {changed:?}, updated {updated:?}"
        );
        assert!(
            updated
                .iter()
                .all(|id| before.contains_key(id) && self.model.contains_key(id)),
            "{at}: updated {updated:?}"
        );
    }

    fn keep_snapshot(&mut self) {
        if self.snapshots.len() == MAX_SNAPSHOTS {
            self.snapshots.remove(0);
        }
        let snapshot = self.db().snapshot().unwrap();
        self.snapshots.push((snapshot, self.model.clone()));
    }

    fn check(&self) {
        let report = self.db().check().unwrap();
        assert!(
            report.is_ok(),
            "{}: check: {:#?}",
            self.at(),
            report.problems
        );
    }

    // --- The oracle (SPEC §105.1) ---

    /// `filter` applied to `model`, in id order: what a read must answer.
    fn expected(&self, model: &BTreeMap<DocId, Document>, filter: &Filter) -> Vec<Document> {
        filter.apply(model.values().cloned())
    }

    /// Rule 1: a plain read of every document gives the model.
    fn stored_is_model(&self) {
        let mut stored = self.docs().find(Filter::default()).unwrap();
        stored.sort_by_key(id_of);
        let agree = stored.len() == self.model.len()
            && stored
                .iter()
                .zip(self.model.values())
                .all(|(a, b)| same(a, b));
        if !agree {
            let stored: Vec<String> = stored.iter().map(canonical).collect();
            let model: Vec<String> = self.model.values().map(canonical).collect();
            let only = |a: &[String], b: &[String]| -> Vec<String> {
                a.iter()
                    .filter(|d| !b.contains(d))
                    .take(3)
                    .cloned()
                    .collect()
            };
            panic!(
                "{}: stored {} documents, the model {}; only stored: {:#?}; only in the model: {:#?}",
                self.at(),
                stored.len(),
                model.len(),
                only(&stored, &model),
                only(&model, &stored),
            );
        }
    }

    /// Rule 1, cheaply: as many documents, and a few of them as the
    /// model has them.
    fn stored_looks_like_model(&mut self) {
        let docs = self.docs();
        let count = docs.count(Filter::new()).unwrap();
        assert_eq!(count, self.model.len(), "{}: stored count", self.at());
        for _ in 0..4.min(self.model.len()) {
            let at = self.program.below(self.model.len());
            let (id, doc) = self.model.iter().nth(at).expect("in range");
            let stored = docs.get(id).unwrap();
            let agree = stored.as_ref().is_some_and(|s| same(s, doc));
            assert!(
                agree,
                "{}: stored {:?}, the model {}",
                self.at(),
                stored.as_ref().map(canonical),
                canonical(doc)
            );
        }
    }

    /// Rule 2: every way of reading answers as the model does.
    fn read(&mut self, query: &Query) {
        let filter = &query.filter();
        let docs = self.docs();
        let typed = self.db().collection::<IdOnly>(COLLECTION);
        let expected = self.expected(&self.model, filter);
        let explained = docs.explain_run(filter.clone()).unwrap();
        self.ran.plans.insert(plan_name(&explained.plan));
        self.ran.answered += explained.stats.from_entries;
        if !query.except.is_empty() {
            self.ran.excepted += 1;
        }
        if query.select.is_some() || !query.except.is_empty() {
            // A selection reads the documents the same filter does, less
            // those answered from their entries (SPEC §106.5).
            let whole = docs.explain_run(query.unselected().filter()).unwrap();
            assert_eq!(
                explained.stats.documents_examined + explained.stats.from_entries,
                whole.stats.documents_examined,
                "{}: {filter:?} read {explained:?}, unselected {whole:?}",
                self.at()
            );
        }
        // The typed read takes the query as its text reads it back
        // (SPEC §111): the same text, and the same answers.
        let from_text = self.read_back(query, filter);
        let answers = Answers {
            find: docs.find(filter.clone()).unwrap(),
            typed: typed
                .find(from_text)
                .unwrap()
                .into_iter()
                .map(|d| d.id)
                .collect(),
            cursor: docs
                .cursor(filter.clone())
                .unwrap()
                .map(Result::unwrap)
                .collect(),
            one: docs.find_one(filter.clone()).unwrap(),
            count: docs.count(filter.clone()).unwrap(),
            returned: explained.stats.documents_returned as usize,
        };
        let context = format!("{} via {:?}", self.at(), explained.plan);
        answers.agree(query, &expected, &self.model, &context);
        self.alternative_holds(filter, &explained);
        self.read_hinted(query, &expected);
        for at in 0..self.snapshots.len() {
            self.read_snapshot(at, query);
        }
    }

    /// One of the plans `explain_run` passed over, at random, run under
    /// its hint (SPEC §133): the plan it named, and the entries it
    /// counted — exactly, or more than it said.
    fn alternative_holds(&mut self, filter: &Filter, run: &trunkdb::query::Explained) {
        use trunkdb::query::{EntryCount, QueryPlan};
        if run.alternatives.is_empty() {
            return;
        }
        let other = &run.alternatives[self.program.below(run.alternatives.len())];
        let name = |fields: &[Field]| match fields {
            [one] => one.to_string(),
            several => {
                let several: Vec<String> = several.iter().map(Field::to_string).collect();
                format!("({})", several.join(", "))
            }
        };
        let index = |named: &str| -> Option<Vec<Field>> {
            if named == "_id" {
                return Some(vec!["_id".into()]);
            }
            (0..INDEXES.len())
                .map(index_fields)
                .find(|f| name(f) == named)
        };
        let hinted = match &other.plan {
            QueryPlan::Scan => filter.clone().no_index(),
            QueryPlan::ById => filter.clone().use_index("_id"),
            QueryPlan::Index { field, .. } | QueryPlan::IndexOrder { field, .. } => filter
                .clone()
                .use_index(index(field).expect("a made index")),
            QueryPlan::IndexUnion { fields, .. } => match fields.first() {
                Some(first) => filter
                    .clone()
                    .use_index(index(first).expect("a made index")),
                None => return, // `false`, under any secondary index's hint
            },
            other => panic!("{}: {other:?}", self.at()),
        };
        let ran = self.docs().explain_run(hinted.clone()).unwrap();
        let context = format!("{}: {hinted} for {:?}", self.at(), other);
        assert_eq!(ran.plan, other.plan, "{context}");
        let read = ran.stats.keys_examined;
        match other.entries {
            EntryCount::Exactly(n) => assert_eq!(read, n, "{context}"),
            EntryCount::MoreThan(n) => assert!(read > n, "{context}: {read}"),
            _ => unreachable!(),
        }
        let fewer = matches!(other.entries, EntryCount::Exactly(n) if n < run.stats.keys_examined);
        assert_eq!(other.fewer, fewer, "{context}");
        self.ran.plans.insert(
            format!("alternative {:?}", other.entries)
                .split('(')
                .next()
                .unwrap()
                .to_string(),
        );
    }

    /// `filter`, of `query`, as its text reads it back (SPEC §111), which
    /// prints the same text. A closure has no text to read back
    /// (§136.5): the parser refuses one, and `filter` itself is taken.
    fn read_back(&self, query: &Query, filter: &Filter) -> Filter {
        let text = filter.to_string();
        if query.conditions.iter().any(holds_custom) {
            let refused = text.parse::<Filter>().expect_err("a closure has no text");
            assert!(refused.to_string().contains("custom(…)"), "{}", self.at());
            return filter.clone();
        }
        let from_text: Filter = text
            .parse()
            .unwrap_or_else(|e| panic!("{}: {text}: {e}", self.at()));
        assert_eq!(from_text.to_string(), text, "{}", self.at());
        from_text
    }

    /// The same read under a hint (SPEC §132): no index, the primary
    /// one, or any of `INDEXES`, made or not. A hint chooses how, never
    /// which: the same answers — or, where it can't be followed,
    /// `Error::Hint` from every read alike.
    fn read_hinted(&mut self, query: &Query, expected: &[Document]) {
        let choice = self.program.below(INDEXES.len() + 2);
        let hint = |filter: Filter| match choice {
            0 => filter.no_index(),
            1 => filter.use_index("_id"),
            at => filter.use_index(index_fields(at - 2)),
        };
        let hinted = hint(query.filter());
        let text = hinted.to_string();
        let from_text = self.read_back(query, &hinted);
        let docs = self.docs();
        let typed = self.db().collection::<IdOnly>(COLLECTION);
        let explained = match docs.explain_run(hinted.clone()) {
            Ok(explained) => explained,
            Err(Error::Hint { .. }) => {
                let refused = |result: Result<(), Error>| matches!(result, Err(Error::Hint { .. }));
                assert!(
                    refused(docs.explain(&hinted).map(drop))
                        && refused(docs.find(hinted.clone()).map(drop))
                        && refused(typed.find(from_text).map(drop))
                        && refused(docs.cursor(hinted.clone()).map(drop))
                        && refused(docs.count(hinted.clone()).map(drop)),
                    "{}: {text} refused by explain_run only",
                    self.at()
                );
                // `find_one` reads its filter with a limit of one, which
                // a walk in sort order can follow where no limit can't.
                let first = hint(query.first());
                assert_eq!(
                    refused(docs.find_one(hinted.clone()).map(drop)),
                    refused(docs.explain(&first).map(drop)),
                    "{}: find_one of {text}",
                    self.at()
                );
                self.ran.plans.insert("refused hint".to_string());
                return;
            }
            Err(e) => panic!("{}: {text}: {e}", self.at()),
        };
        assert!(explained.hinted, "{}: {text}", self.at());
        self.ran
            .plans
            .insert(format!("hinted {}", plan_name(&explained.plan)));
        let answers = Answers {
            find: docs.find(hinted.clone()).unwrap(),
            typed: typed
                .find(from_text)
                .unwrap()
                .into_iter()
                .map(|d| d.id)
                .collect(),
            cursor: docs
                .cursor(hinted.clone())
                .unwrap()
                .map(Result::unwrap)
                .collect(),
            one: docs.find_one(hinted.clone()).unwrap(),
            count: docs.count(hinted).unwrap(),
            returned: explained.stats.documents_returned as usize,
        };
        let context = format!("{}, {text}, via {:?}", self.at(), explained.plan);
        answers.agree(query, expected, &self.model, &context);
    }

    /// Rule 2 on a kept snapshot, against the model as it was.
    fn read_snapshot(&self, at: usize, query: &Query) {
        let filter = &query.filter();
        let (snapshot, model) = &self.snapshots[at];
        let docs = snapshot.collection::<Document>(COLLECTION);
        let typed = snapshot.collection::<IdOnly>(COLLECTION);
        let expected = self.expected(model, filter);
        let explained = docs.explain_run(filter.clone()).unwrap();
        let answers = Answers {
            find: docs.find(filter.clone()).unwrap(),
            typed: typed
                .find(filter.clone())
                .unwrap()
                .into_iter()
                .map(|d| d.id)
                .collect(),
            cursor: docs
                .cursor(filter.clone())
                .unwrap()
                .map(Result::unwrap)
                .collect(),
            one: docs.find_one(filter.clone()).unwrap(),
            count: docs.count(filter.clone()).unwrap(),
            returned: explained.stats.documents_returned as usize,
        };
        let context = format!("{}, snapshot {at}, via {:?}", self.at(), explained.plan);
        answers.agree(query, &expected, model, &context);
    }
}

/// What every way of reading answered for one filter.
struct Answers {
    find: Vec<Document>,
    typed: Vec<DocId>,
    cursor: Vec<Document>,
    one: Option<Document>,
    count: usize,
    returned: usize,
}

impl Answers {
    fn agree(
        &self,
        query: &Query,
        expected: &[Document],
        model: &BTreeMap<DocId, Document>,
        context: &str,
    ) {
        let filter = query.filter();
        let n = expected.len();
        assert_eq!(self.count, n, "{context}: count of {filter:?}");
        assert_eq!(self.returned, n, "{context}: explain_run of {filter:?}");
        let ids = |docs: &[Document]| docs.iter().map(id_of).collect::<Vec<_>>();
        let first = query.first().apply(model.values().cloned());
        if !query.sort.is_empty() {
            // Ties come in id order on both sides (SPEC §105.1).
            for (how, docs) in [("find", &self.find), ("cursor", &self.cursor)] {
                let agree = docs.len() == n && docs.iter().zip(expected).all(|(a, b)| same(a, b));
                if !agree {
                    let text = |docs: &[Document]| docs.iter().map(canonical).collect::<Vec<_>>();
                    assert_eq!(text(docs), text(expected), "{context}: {how} {filter:?}");
                }
            }
            assert_eq!(
                self.typed,
                ids(&self.find),
                "{context}: typed find {filter:?}"
            );
            let one = self.one.as_ref().map(canonical);
            assert_eq!(
                one,
                first.first().map(canonical),
                "{context}: find_one {filter:?}"
            );
            return;
        }
        // No order: the same set, or, picked by a skip or limit, as many
        // distinct matches.
        let whole = query.skip == 0 && query.limit.is_none();
        let allowed: BTreeMap<DocId, Document> = (query.matching().apply(model.values().cloned()))
            .into_iter()
            .map(|doc| (id_of(&doc), doc))
            .collect();
        let allows = |doc: &Document| allowed.get(&id_of(doc)).is_some_and(|d| same(d, doc));
        for (how, docs) in [("find", &self.find), ("cursor", &self.cursor)] {
            let found: BTreeSet<DocId> = docs.iter().map(id_of).collect();
            assert_eq!(found.len(), docs.len(), "{context}: {how} twice {filter:?}");
            assert_eq!(docs.len(), n, "{context}: {how} of {filter:?}");
            if let Some(odd) = docs.iter().find(|doc| !allows(doc)) {
                panic!(
                    "{context}: {how} a non-match {filter:?}: {}",
                    canonical(odd)
                );
            }
            if whole {
                assert_eq!(found.len(), allowed.len(), "{context}: {how} {filter:?}");
            }
        }
        let mut typed = self.typed.clone();
        typed.sort();
        let typed_len = typed.len();
        typed.dedup();
        assert_eq!(
            (typed.len(), typed_len),
            (n, n),
            "{context}: typed find {filter:?}"
        );
        match &self.one {
            Some(one) => assert!(allows(one), "{context}: find_one {filter:?}"),
            None => assert!(first.is_empty(), "{context}: find_one none {filter:?}"),
        }
    }
}

/// Whether two documents are the same: fields in any order, as a
/// field's place in an object means nothing to a query; floats by their
/// bits, as a NaN isn't equal to itself.
fn same(a: &Document, b: &Document) -> bool {
    match (a, b) {
        (Document::Object(x), Document::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        (Document::Array(x), Document::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same(v, w))
        }
        (Document::Float(x), Document::Float(y)) => x.to_bits() == y.to_bits(),
        (x, y) => x == y,
    }
}

/// A document as text with every object's fields in name order, for a
/// failure's message.
/// A row's group values as one key: the values a filter finds equal
/// (SPEC §107.2) one key, so `5` and `5.0` and whole floats are ints.
fn group_key(group: &Document) -> String {
    fn folded(doc: &Document) -> Document {
        const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
        match doc {
            Document::Float(f) if f.fract() == 0.0 && *f >= -TWO_POW_63 && *f < TWO_POW_63 => {
                Document::Int(*f as i64)
            }
            Document::Object(map) => {
                Document::Object(map.iter().map(|(k, v)| (k.clone(), folded(v))).collect())
            }
            Document::Array(items) => Document::Array(items.iter().map(folded).collect()),
            other => other.clone(),
        }
    }
    canonical(&folded(group))
}

fn canonical(doc: &Document) -> String {
    fn sorted(doc: &Document) -> Document {
        match doc {
            Document::Object(map) => {
                let mut fields: Vec<(&String, &Document)> = map.iter().collect();
                fields.sort_by(|a, b| a.0.cmp(b.0));
                Document::Object(
                    fields
                        .into_iter()
                        .map(|(k, v)| (k.clone(), sorted(v)))
                        .collect(),
                )
            }
            Document::Array(items) => Document::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    format!("{:?}", sorted(doc))
}

fn id_of(doc: &Document) -> DocId {
    match doc {
        Document::Object(map) => match map.get("_id") {
            Some(Document::Id(id)) => *id,
            other => panic!("a document without an id: {other:?}"),
        },
        other => panic!("a document that isn't an object: {other:?}"),
    }
}

fn object<const N: usize>(fields: [(&str, Document); N]) -> Document {
    Document::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// The values at `path` in `doc`, for conditions that match: a plain
/// path's value, each element at `tags[*]`, each element's `k`.
fn values_at(doc: &Document, path: &str) -> Vec<Document> {
    let field = |doc: &Document, name: &str| match doc {
        Document::Object(map) => map.get(name).cloned(),
        _ => None,
    };
    match path {
        "o.p" => field(doc, "o")
            .and_then(|o| field(&o, "p"))
            .into_iter()
            .collect(),
        "tags[*]" | "tags[*].k" => match field(doc, "tags") {
            Some(Document::Array(items)) => items
                .iter()
                .filter_map(|item| match path {
                    "tags[*]" => Some(item.clone()),
                    _ => field(item, "k"),
                })
                .collect(),
            _ => Vec::new(),
        },
        name => field(doc, name).into_iter().collect(),
    }
}

/// `explain`'s plan, by kind and index.
fn plan_name(plan: &trunkdb::query::QueryPlan) -> String {
    format!("{plan:?}")
}
