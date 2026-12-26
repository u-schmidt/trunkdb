//! Export and import: the whole database as JSON Lines (SPEC §30).
//!
//! ```text
//! {"$trunkdb_export":3}
//! {"$collection":"users","$indexes":["age"]}
//! {"name":"Ada","age":36,"_id":{"$id":"0199…"}}
//! {"name":"Bob","age":41,"_id":{"$id":"0199…"}}
//! {"$collection":"pings","$indexes":[]}
//! …
//! {"$end":{"collections":2,"documents":…}}
//! ```
//!
//! One header line, then for each collection a line naming it and its
//! indexed fields, followed by its documents, one per line, in tagged
//! JSON (`json.rs`), and since version 3 an end line saying how many of
//! each came before it (SPEC §165). The file is independent of the page layout, so it's
//! also how data moves from one file format version to the next.

use crate::catalog::IndexOptions;
use crate::collection::get_or_create_meta;
use crate::database::{Database, ReadGuard};
use crate::fold::{Field, Fold};
use crate::id::IdGenerator;
use crate::index::{BTreeIndex, Index};
use crate::json::{document_line, parse_document_line};
use crate::txn::WriteOp;
use crate::{Error, data};
use serde_json::{Map, Value};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// The version of the export format itself — not the file format
/// (SPEC §21.2), which an export deliberately doesn't depend on. 2 since
/// `$date` (SPEC §69), 3 since the end line (§165), 4 since `$time` and
/// `$date` holding a date alone (§173), 5 since an index's field in a
/// fold (§215.5); an import reads 1 to 4 too, without them.
const EXPORT_VERSION: u64 = 5;
/// The first version with an end line (SPEC §165.1).
const ENDED_VERSION: u64 = 3;
const OLDEST_EXPORT_VERSION: u64 = 1;
const HEADER_KEY: &str = "$trunkdb_export";
const COLLECTION_KEY: &str = "$collection";
const INDEXES_KEY: &str = "$indexes";
const FIELD_KEY: &str = "field";
const FIELDS_KEY: &str = "fields";
const UNIQUE_KEY: &str = "unique";
const SPARSE_KEY: &str = "sparse";
const END_KEY: &str = "$end";
const COLLECTIONS_KEY: &str = "collections";
const DOCUMENTS_KEY: &str = "documents";

/// An import writes a batch at most this many documents…
const CHUNK_DOCUMENTS: usize = 1000;
/// …or about this many bytes of JSON, whichever comes first: a batch
/// holds every page it changes in memory until it commits (SPEC §19.9).
const CHUNK_BYTES: usize = 8 << 20;

/// What an export wrote or an import read.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Summary {
    /// Collections written or read.
    pub collections: usize,
    /// Documents written or read, every collection's together.
    pub documents: usize,
    /// Whether the export ends with its end line (SPEC §165.1): one an
    /// export writes always, an import of version 3 requires, and one of
    /// version 1 or 2 never has, so that whether it is whole can't be
    /// told.
    pub ended: bool,
}

impl Database {
    /// The names of all collections, sorted.
    pub fn collections(&self) -> crate::Result<Vec<String>> {
        Self::collections_of(&self.read()?)
    }

    /// `collections`, of the commit `state` reads.
    pub(crate) fn collections_of(state: &ReadGuard<'_>) -> crate::Result<Vec<String>> {
        let mut names: Vec<String> = state
            .catalog()
            .collection_names()
            .map(str::to_string)
            .collect();
        names.sort();
        Ok(names)
    }

    /// Writes every collection — its name, its indexed fields and all its
    /// documents with their ids — to `out` as JSON Lines, collections in
    /// name order, documents in id order.
    ///
    /// A consistent snapshot (SPEC §80): the database as it was when the
    /// export began, whatever is written while it runs. Reads and writes
    /// go on beside it; only a `compact` waits for it. `out` is buffered
    /// here.
    pub fn export(&self, out: impl Write) -> crate::Result<Summary> {
        Self::export_of(&self.read()?, out)
    }

    /// `export` to the file at `out`, written beside it to a new file
    /// and renamed over it only once complete and synced, the directory
    /// synced after (SPEC §179, §182): a failed export leaves a file
    /// already there as it was. Through a symlink, its
    /// target is written. `out` can't be this database's file or its
    /// WAL: that is `Error::Io` of kind `InvalidInput`, nothing written.
    pub fn export_to_file(&self, out: impl AsRef<Path>) -> crate::Result<Summary> {
        let out = out.as_ref();
        let wal = self.wal_path();
        // The database's own file, which the WAL is named after (§127).
        let file = wal.with_extension("");
        for protected in [file.as_path(), wal] {
            if same_file(out, protected) {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "is the database or its log; choose another file",
                )));
            }
        }
        let target = std::fs::canonicalize(out).unwrap_or_else(|_| out.into());
        let (temp, file) = new_beside(&target)?;
        let written = (|| {
            let summary = self.export(&file)?;
            file.sync_all()?;
            std::fs::rename(&temp, &target)?;
            // The new name kept through a power cut too (SPEC §182).
            crate::storage::sync_dir(&target)?;
            Ok::<_, Error>(summary)
        })();
        // Ours alone to remove: `new_beside` created it.
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written
    }

    /// `export`, of the commit `state` reads.
    pub(crate) fn export_of(state: &ReadGuard<'_>, out: impl Write) -> crate::Result<Summary> {
        let mut out = BufWriter::new(out);
        let mut summary = Summary::default();
        let at = state.snapshot();

        write_line(&mut out, &object([(HEADER_KEY, EXPORT_VERSION.into())]))?;
        let mut names: Vec<&str> = at.catalog.collection_names().collect();
        names.sort();
        for name in names {
            let indexes = at
                .catalog
                .indexes(name)
                .iter()
                .map(|index| {
                    let fields = || index.fields.iter().map(field_line).collect();
                    if index.options() == IndexOptions::default() {
                        return match index.single() {
                            Some(field) => field_line(field),
                            None => Value::Array(fields()),
                        };
                    }
                    let mut entry = Map::new();
                    match index.single() {
                        Some(field) => entry.insert(FIELD_KEY.into(), field_line(field)),
                        None => entry.insert(FIELDS_KEY.into(), Value::Array(fields())),
                    };
                    for (key, set) in [(UNIQUE_KEY, index.unique), (SPARSE_KEY, index.sparse)] {
                        if set {
                            entry.insert(key.into(), true.into());
                        }
                    }
                    Value::Object(entry)
                })
                .collect();
            let header = object([
                (COLLECTION_KEY, name.into()),
                (INDEXES_KEY, Value::Array(indexes)),
            ]);
            write_line(&mut out, &header)?;
            summary.collections += 1;

            let meta = at.catalog.get(name).expect("a listed collection");
            let mut records = data::Records::new(&at.store, at.catalog.names());
            for (_key, loc) in BTreeIndex::new(meta.index_root).scan(&at.store)? {
                let (id, doc) = records.get(loc)?;
                write_line(&mut out, &document_line(id, &doc))?;
                summary.documents += 1;
            }
        }
        // Last, once every document is out: an export that stops before
        // it has none (SPEC §165.1).
        write_line(&mut out, &end_line(&summary))?;
        summary.ended = true;
        out.flush()?;
        Ok(summary)
    }

    /// Reads an export (or a hand-written file in the same shape) from
    /// `input` into this database, keeping every document's id; a
    /// document line without an `_id` gets a new one.
    ///
    /// Not atomic: documents are written in batches of about 1000
    /// (SPEC §30.3). If a line is invalid, or an id already exists
    /// (`Error::DuplicateId`), the import stops, and everything written
    /// before that batch stays. Importing into a new, empty file and
    /// switching over only when it succeeds is the safe way to use it.
    /// Each collection's indexes are built once its documents are in.
    ///
    /// A line longer than `ImportOptions::max_line_bytes` (256 MiB unless
    /// changed) stops the import before it is read in full (SPEC §86);
    /// `import_with` takes another limit.
    pub fn import(&self, input: impl Read) -> crate::Result<Summary> {
        self.import_with(input, ImportOptions::default())
    }

    /// `import`, with `options`.
    pub fn import_with(&self, input: impl Read, options: ImportOptions) -> crate::Result<Summary> {
        self.import_counting(input, options, &mut Vec::new())
    }

    /// `import_with`, each collection's documents counted into `counts`
    /// as they are read, a collection named twice counted once: what
    /// `verify_export` holds the restored database to (SPEC §165.2).
    fn import_counting(
        &self,
        input: impl Read,
        options: ImportOptions,
        counts: &mut Vec<(String, usize)>,
    ) -> crate::Result<Summary> {
        let mut summary = Summary::default();
        let mut version = 0;
        let mut tags: Option<crate::json::Tags> = None;
        let mut current: Option<CollectionHeader> = None;
        let mut chunk = Chunk::default();

        let mut input = BufReader::new(input);
        let mut number = 0;
        while let Some(line) = read_line(&mut input, options.max_line_bytes, number + 1)? {
            number += 1;
            if line.trim().is_empty() {
                continue;
            }
            let fail = |message: String| Error::Import {
                line: number,
                message,
            };
            if summary.ended {
                return Err(fail("a line after the end line".into()));
            }
            let value: Value =
                serde_json::from_str(&line).map_err(|e| fail(format!("not JSON: {e}")))?;

            let Some(tags) = tags else {
                version = check_header(&value).map_err(fail)?;
                tags = Some(crate::json::Tags {
                    dates: version >= 2,
                    times: version >= 4,
                });
                continue;
            };
            if let Some(end) = end_counts(&value) {
                if version < ENDED_VERSION {
                    return Err(fail(format!(
                        "an end line in an export of version {version}, which has none"
                    )));
                }
                let (collections, documents) = end.map_err(fail)?;
                if (collections, documents) != (summary.collections, summary.documents) {
                    return Err(fail(format!(
                        "the end line says {collections} collections and {documents} documents, \
                         but {} and {} came before it",
                        summary.collections, summary.documents
                    )));
                }
                summary.ended = true;
                continue;
            }
            if let Some(header) = CollectionHeader::parse(&value).map_err(fail)? {
                chunk.write(self)?;
                if let Some(done) = current.take() {
                    done.build_indexes(self)?;
                }
                let name = header.name.clone();
                self.transact(|catalog, store| {
                    get_or_create_meta(catalog, store, &name).map(|_| ())
                })?;
                if !counts.iter().any(|(counted, _)| *counted == name) {
                    counts.push((name, 0));
                }
                summary.collections += 1;
                current = Some(header);
                continue;
            }

            let Some(collection) = &current else {
                return Err(fail(format!(
                    "a document before the first {{\"{COLLECTION_KEY}\": ...}} line"
                )));
            };
            let (id, doc) = parse_document_line(value, tags).map_err(|e| fail(e.to_string()))?;
            if !matches!(doc, crate::Document::Object(_)) {
                // An export from before SPEC §95 may hold one, as `$value`.
                return Err(fail(
                    "a document must be an object, not a plain value or an array (SPEC §95)".into(),
                ));
            }
            let id = id.unwrap_or_else(|| self.id_gen().generate());
            chunk.push(
                WriteOp::Insert(collection.name.clone(), id, doc),
                line.len(),
            );
            summary.documents += 1;
            if let Some((_, n)) = counts.iter_mut().find(|(name, _)| *name == collection.name) {
                *n += 1;
            }
            if chunk.is_full() {
                chunk.write(self)?;
            }
        }

        if tags.is_none() {
            return Err(Error::Import {
                line: 1,
                message: "empty input: no header line".into(),
            });
        }
        chunk.write(self)?;
        // Checked after the last chunk is written, as every other line's
        // mistake is found once those before it are (SPEC §30.3, §165.1).
        if version >= ENDED_VERSION && !summary.ended {
            return Err(Error::Import {
                line: number + 1,
                message: "the export ends before its end line: cut short?".into(),
            });
        }
        if let Some(done) = current {
            done.build_indexes(self)?;
        }
        Ok(summary)
    }
}

/// How `Database::import_with` reads. Made with `ImportOptions::default()`
/// and its setters; the type is `#[non_exhaustive]`, so a new option
/// breaks nobody.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ImportOptions {
    max_line_bytes: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        }
    }
}

/// 256 MiB: far above any line an export of ordinary documents writes,
/// and what stops an input without a newline from filling memory.
const DEFAULT_MAX_LINE_BYTES: usize = 256 << 20;

impl ImportOptions {
    /// The longest line an import reads, in bytes, newline excluded: a
    /// longer one fails the import with `Error::Import` before it is held
    /// in memory in full. A document takes about a third more as a line
    /// than it does stored, for its binary fields in base64, and more for
    /// its field names. `usize::MAX` for no limit, for an input you trust.
    pub fn max_line_bytes(mut self, bytes: usize) -> Self {
        self.max_line_bytes = bytes;
        self
    }
}

/// Whether an export restores (SPEC §165.2): it is imported into a new
/// database at `at`, as a restore would be, which is then `check`ed and
/// each collection's documents counted against the export's lines. `at`
/// and its WAL are created here, and deleted afterwards, whatever the
/// outcome; an `at` that exists, or its WAL, is refused before anything
/// is written, and left as it is (SPEC §182.2). The restore
/// takes about as much room as the database the export came from.
///
/// An export that doesn't import fails as `import` fails, with
/// `Error::Import` and its line. One that imports comes back as a
/// `Verified` report, as `check` gives a `CheckReport` (§39): what was
/// restored, and `problems`, empty where it restored whole.
///
/// A backup an application makes while it runs, and checks:
///
/// ```
/// use std::fs::File;
/// # let dir = tempfile::tempdir()?;
/// # let db = trunkdb::Database::open(dir.path().join("app.trunkdb"))?;
/// # db.collection::<trunkdb::Document>("users").insert(r#"{"name": "Ada"}"#.parse()?)?;
/// let backup = dir.path().join("backup.jsonl");
///
/// // A snapshot (SPEC §80): reads and writes go on meanwhile. Only a
/// // whole export takes the last one's place.
/// db.export_to_file(&backup)?;
///
/// let verified = trunkdb::verify_export(File::open(&backup)?, dir.path().join("verify.trunkdb"))?;
/// assert!(verified.is_ok() && verified.ended, "{verified:?}");
/// assert_eq!(verified.documents, 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn verify_export(input: impl Read, at: impl AsRef<Path>) -> crate::Result<Verified> {
    let at = at.as_ref();
    let wal = crate::durability::wal_path(at);
    // Both created here, each only if it isn't there, so that what is
    // removed afterwards is only ever what this made (SPEC §182.2): a
    // check that they don't exist, then an open, would let another
    // process make them in between, and lose them.
    let create = |path: &Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => Error::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "{}: exists; an export is verified by a restore into a new file",
                        path.display()
                    ),
                )),
                _ => Error::Io(e),
            })
    };
    create(at)?;
    // Declared before the database, so dropped after it: the files go
    // once nothing has them open.
    let mut remove = Remove(vec![at.to_path_buf()]);
    create(&wal)?;
    remove.0.push(wal);
    // The lock files too (SPEC §185.6), which the open would otherwise
    // make and leave: they are never removed where another process may
    // open them, but nobody else opens a database that is being made
    // here to be removed.
    for lock in crate::storage::lock_files::lock_paths(at) {
        create(&lock)?;
        remove.0.push(lock);
    }
    // An empty file opens as a new database (SPEC §22.1), an empty WAL
    // as one with nothing in it.
    let db = Database::open(at)?;
    let mut counts = Vec::new();
    let summary = db.import_counting(input, ImportOptions::default(), &mut counts)?;
    let (problems, indexes) = restored_problems(&db, &counts)?;
    Ok(Verified {
        collections: summary.collections,
        documents: summary.documents,
        indexes,
        ended: summary.ended,
        problems,
    })
}

/// What's wrong with `db`, restored from an export that held `counts`
/// documents in each collection: each collection whose count differs,
/// then what `check` finds. With the secondary indexes it has. An import
/// that succeeded leaves none: what an import refuses, an id twice or a
/// unique index broken, fails it first; this is the check that the
/// import did what it said.
fn restored_problems(
    db: &Database,
    counts: &[(String, usize)],
) -> crate::Result<(Vec<String>, usize)> {
    let mut problems = Vec::new();
    let mut indexes = 0;
    for (name, exported) in counts {
        let collection = db.collection::<crate::Document>(name);
        let restored = collection.count(crate::query::Filter::new())?;
        if restored != *exported {
            problems.push(format!(
                "collection {name:?}: {restored} documents restored, {exported} in the export"
            ));
        }
        indexes += collection.indexes()?.len();
    }
    problems.extend(db.check()?.problems);
    Ok((problems, indexes))
}

/// The `<n>` of the next name `new_beside` tries.
static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A new file beside `target`, named after it, `<target>.tmp<pid>-<n>`,
/// and opened for writing: created, never one that was there, nor
/// through a link under that name, and never the same as another
/// export's in this process at the same time (SPEC §182.1).
fn new_beside(target: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    loop {
        let n = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut temp = target.as_os_str().to_os_string();
        temp.push(format!(".tmp{}-{n}", std::process::id()));
        let temp = PathBuf::from(temp);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => return Ok((temp, file)),
            // Someone else's: left as it is, the next name tried.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Files removed when dropped, each if it's there.
struct Remove(Vec<PathBuf>);

impl Drop for Remove {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What `verify_export` found (SPEC §165.2).
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Verified {
    /// Collections restored.
    pub collections: usize,
    /// Documents restored, every collection's together.
    pub documents: usize,
    /// Secondary indexes built, every collection's together.
    pub indexes: usize,
    /// Whether the export ends with its end line, so that it is known to
    /// be whole (`Summary::ended`); an export of version 1 or 2 has none.
    pub ended: bool,
    /// What's wrong with the restored database, one entry each: what
    /// `check` found, and each collection whose documents differ in
    /// number from the export's. Empty for an export that restores whole.
    pub problems: Vec<String>,
}

impl Verified {
    /// Whether the export restored without a problem. An export without
    /// an end line can still be cut short: see `ended`.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// The next line of `input` without its `\n` (or `\r\n`), or `None` at
/// the end; fails as soon as the line is longer than `max` bytes, not
/// after reading all of it, which is what `BufRead::lines` would do.
fn read_line(input: &mut impl BufRead, max: usize, number: usize) -> crate::Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        let (take, found) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i, true),
            None => (available.len(), false),
        };
        if line.len() + take > max {
            return Err(Error::Import {
                line: number,
                message: format!(
                    "the line is longer than {max} bytes (ImportOptions::max_line_bytes)"
                ),
            });
        }
        line.extend_from_slice(&available[..take]);
        input.consume(take + usize::from(found));
        if found {
            break;
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

/// The documents an import has read but not yet written.
#[derive(Default)]
struct Chunk {
    ops: Vec<WriteOp>,
    bytes: usize,
}

impl Chunk {
    fn push(&mut self, op: WriteOp, bytes: usize) {
        self.ops.push(op);
        self.bytes += bytes;
    }

    fn is_full(&self) -> bool {
        self.ops.len() >= CHUNK_DOCUMENTS || self.bytes >= CHUNK_BYTES
    }

    /// Writes the chunk as one batch and empties it.
    fn write(&mut self, db: &Database) -> crate::Result<()> {
        self.bytes = 0;
        db.write_batch(std::mem::take(&mut self.ops))
    }
}

/// A `{"$collection": ..., "$indexes": [...]}` line. An index is its
/// field as a string, or `{"field": ..., "unique": true}` (SPEC §33.5),
/// more in `parse_index`.
struct CollectionHeader {
    name: String,
    indexes: Vec<(Vec<Field>, IndexOptions)>,
}

impl CollectionHeader {
    /// `None` if `value` is a document line instead: one without
    /// `$collection`, or with an `_id` (an exported document always has
    /// one, so a document with a `$collection` field isn't misread).
    fn parse(value: &Value) -> Result<Option<Self>, String> {
        let Value::Object(object) = value else {
            return Ok(None);
        };
        if !object.contains_key(COLLECTION_KEY) || object.contains_key("_id") {
            return Ok(None);
        }
        let Some(Value::String(name)) = object.get(COLLECTION_KEY) else {
            return Err(format!("`{COLLECTION_KEY}` must be a string"));
        };
        let indexes = match object.get(INDEXES_KEY) {
            None => Vec::new(),
            Some(Value::Array(indexes)) => {
                indexes.iter().map(parse_index).collect::<Result<_, _>>()?
            }
            Some(other) => return Err(format!("`{INDEXES_KEY}` must be an array, got {other}")),
        };
        if let Some(key) = object
            .keys()
            .find(|k| *k != COLLECTION_KEY && *k != INDEXES_KEY)
        {
            return Err(format!("unknown key {key:?} in a collection line"));
        }
        Ok(Some(CollectionHeader {
            name: name.clone(),
            indexes,
        }))
    }

    fn build_indexes(self, db: &Database) -> crate::Result<()> {
        let collection = db.collection::<crate::Document>(&self.name);
        for (fields, options) in &self.indexes {
            collection.ensure_index_with(fields.as_slice(), options.clone())?;
        }
        Ok(())
    }
}

/// An index's field in an `$indexes` entry: its path, or, in a fold,
/// `{"nocase": path}` (SPEC §215.5).
fn field_line(field: &Field) -> Value {
    match field.fold {
        None => field.path.as_str().into(),
        Some(fold) => object([(fold.name(), field.path.as_str().into())]),
    }
}

/// `field_line`'s field back; `None` for anything else.
fn parse_field(value: &Value) -> Option<Field> {
    match value {
        Value::String(path) => Some(path.into()),
        Value::Object(object) if object.len() == 1 => {
            let (name, path) = object.iter().next()?;
            Some(Field {
                path: path.as_str()?.to_string(),
                fold: Some(Fold::named(name)?),
            })
        }
        _ => None,
    }
}

/// One `$indexes` entry: a field (`parse_field`), an array of them for a
/// compound index (SPEC §43), or an object with `"field"` or `"fields"`,
/// and `"unique"` and `"sparse"` (SPEC §44) as bools, both optional.
fn parse_index(index: &Value) -> Result<(Vec<Field>, IndexOptions), String> {
    let wrong = || {
        format!(
            "an `{INDEXES_KEY}` entry must be a field (a name, or {{\"nocase\": name}}), an array of them, or \
             {{\"{FIELD_KEY}\" or \"{FIELDS_KEY}\": ..., \"{UNIQUE_KEY}\": true, \
             \"{SPARSE_KEY}\": true}}, got {index}"
        )
    };
    let names = |value: &Value| match value {
        Value::Array(values) => values
            .iter()
            .map(parse_field)
            .collect::<Option<Vec<Field>>>(),
        _ => None,
    };
    if let Some(field) = parse_field(index) {
        return Ok((vec![field], IndexOptions::default()));
    }
    match index {
        Value::Array(_) => Ok((names(index).ok_or_else(wrong)?, IndexOptions::default())),
        Value::Object(object) => {
            let fields = match (object.get(FIELD_KEY), object.get(FIELDS_KEY)) {
                (Some(field), None) => vec![parse_field(field).ok_or_else(wrong)?],
                (None, Some(fields)) => names(fields).ok_or_else(wrong)?,
                _ => return Err(wrong()),
            };
            let flag = |key| match object.get(key) {
                None => Ok(false),
                Some(Value::Bool(set)) => Ok(*set),
                Some(_) => Err(wrong()),
            };
            let options = IndexOptions {
                unique: flag(UNIQUE_KEY)?,
                sparse: flag(SPARSE_KEY)?,
            };
            let known = [FIELD_KEY, FIELDS_KEY, UNIQUE_KEY, SPARSE_KEY];
            if object.keys().any(|k| !known.contains(&k.as_str())) {
                return Err(wrong());
            }
            Ok((fields, options))
        }
        _ => Err(wrong()),
    }
}

/// The end line of an export (SPEC §165.1).
fn end_line(summary: &Summary) -> Value {
    let counts = object([
        (COLLECTIONS_KEY, summary.collections.into()),
        (DOCUMENTS_KEY, summary.documents.into()),
    ]);
    object([(END_KEY, counts)])
}

/// `None` unless `value` is an end line, `{"$end": …}` and nothing else;
/// then its counts, or what's wrong with them.
fn end_counts(value: &Value) -> Option<Result<(usize, usize), String>> {
    let Value::Object(object) = value else {
        return None;
    };
    let end = object.get(END_KEY).filter(|_| object.len() == 1)?;
    let wrong = || {
        format!(
            "an end line must be {{\"{END_KEY}\": {{\"{COLLECTIONS_KEY}\": n, \"{DOCUMENTS_KEY}\": n}}}}, got {value}"
        )
    };
    let Value::Object(counts) = end else {
        return Some(Err(wrong()));
    };
    let count = |key| counts.get(key).and_then(Value::as_u64).map(|n| n as usize);
    Some(
        match (count(COLLECTIONS_KEY), count(DOCUMENTS_KEY), counts.len()) {
            (Some(collections), Some(documents), 2) => Ok((collections, documents)),
            _ => Err(wrong()),
        },
    )
}

/// The export format version the header names, if this build reads it.
fn check_header(value: &Value) -> Result<u64, String> {
    let expected = format!("the first line must be {{\"{HEADER_KEY}\": {EXPORT_VERSION}}}");
    let Value::Object(object) = value else {
        return Err(expected);
    };
    match object.get(HEADER_KEY).and_then(Value::as_u64) {
        Some(version @ OLDEST_EXPORT_VERSION..=EXPORT_VERSION) if object.len() == 1 => Ok(version),
        Some(version) if object.len() == 1 => Err(format!(
            "export format version {version} is not supported (this trunkdb reads \
             {OLDEST_EXPORT_VERSION} to {EXPORT_VERSION})"
        )),
        _ => Err(expected),
    }
}

fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<Map<_, _>>(),
    )
}

fn write_line(out: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")
}

/// Whether `a` and `b` are one file, through links and other names.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_over_the_limit_fails_before_it_is_read_in_full() {
        let mut input: &[u8] = b"short\r\nlonger line\nlast";
        assert_eq!(read_line(&mut input, 11, 1).unwrap().unwrap(), "short");
        assert_eq!(
            read_line(&mut input, 11, 2).unwrap().unwrap(),
            "longer line"
        );
        assert_eq!(read_line(&mut input, 11, 3).unwrap().unwrap(), "last");
        assert!(read_line(&mut input, 11, 4).unwrap().is_none());

        let mut input: &[u8] = b"123456789012\nnext";
        let err = read_line(&mut input, 11, 7).unwrap_err().to_string();
        assert!(
            err.contains("line 7") && err.contains("longer than 11"),
            "{err}"
        );
        // An endless line is refused after max bytes, not read to its end.
        let mut endless = std::io::BufReader::new(std::io::repeat(b'a'));
        assert!(read_line(&mut endless, 1 << 20, 1).is_err());
    }

    /// An export to a file: the whole of it, renamed over what was there;
    /// never over the database or its WAL, by any name (SPEC §179.4).
    #[test]
    fn an_export_to_a_file_replaces_it_whole_and_never_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.trunkdb");
        let db = Database::open(&path).unwrap();
        let docs = db.collection::<Document>("docs");
        docs.insert("{\"n\": 1}".parse().unwrap()).unwrap();
        let out = dir.path().join("backup.jsonl");
        std::fs::write(&out, "old").unwrap();
        let summary = db.export_to_file(&out).unwrap();
        assert_eq!((summary.collections, summary.documents), (1, 1));
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("\"n\":1"), "{written}");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            !left
                .iter()
                .any(|name| name.to_string_lossy().contains(".tmp")),
            "{left:?}"
        );

        let wal = dir.path().join("app.trunkdb.wal");
        let mut protected = vec![path.clone(), wal.clone()];
        #[cfg(unix)]
        {
            let link = dir.path().join("link.trunkdb");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            protected.push(link);
        }
        for target in protected {
            let before = std::fs::read(&target).ok();
            match db.export_to_file(&target) {
                Err(Error::Io(e)) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{target:?}")
                }
                other => panic!("{target:?}: {other:?}"),
            }
            assert_eq!(std::fs::read(&target).ok(), before, "{target:?} as it was");
        }
        assert!(db.check().unwrap().is_ok());
        let missing = dir.path().join("no/such/dir/out.jsonl");
        assert!(matches!(db.export_to_file(&missing), Err(Error::Io(_))));
    }
    use crate::document::{DocId, Document};
    use crate::query::{Condition, Filter, Op};
    use crate::testing::XorShift;

    fn open(dir: &tempfile::TempDir, name: &str) -> Database {
        Database::open(dir.path().join(name)).unwrap()
    }

    fn export_text(db: &Database) -> String {
        let mut out = Vec::new();
        db.export(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn import_text(db: &Database, text: &str) -> crate::Result<Summary> {
        db.import(text.as_bytes())
    }

    fn object(fields: &[(&str, Document)]) -> Document {
        Document::Object(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// Every collection's documents with their ids, and its indexes —
    /// `NaN` compared by encoding, since `NaN != NaN`.
    /// A collection's name, indexed fields, and encoded documents by id.
    type Contents = (String, Vec<String>, Vec<(DocId, Vec<u8>)>);

    fn contents(db: &Database) -> Vec<Contents> {
        db.collections()
            .unwrap()
            .into_iter()
            .map(|name| {
                let collection = db.collection::<Document>(&name);
                let mut docs: Vec<_> = collection
                    .find_with_ids(Filter::default())
                    .unwrap()
                    .into_iter()
                    .map(|(id, doc)| (id, crate::document::encode_document(&doc)))
                    .collect();
                docs.sort();
                let mut indexes = collection.index_names().unwrap();
                let unique = collection.unique_indexes().unwrap();
                indexes.extend(unique.into_iter().map(|field| format!("unique: {field}")));
                let sparse = collection.sparse_indexes().unwrap();
                indexes.extend(sparse.into_iter().map(|field| format!("sparse: {field}")));
                (name, indexes, docs)
            })
            .collect()
    }

    /// Same collections, indexes, ids and documents — naming the first
    /// document that differs, decoded, instead of dumping two encodings.
    fn assert_same_contents(got: &Database, want: &Database) {
        for db in [got, want] {
            let report = db.check().unwrap();
            assert!(report.is_ok(), "{:#?}", report.problems);
        }
        let (got, want) = (contents(got), contents(want));
        let names = |c: &[Contents]| {
            c.iter()
                .map(|(n, i, d)| (n.clone(), i.clone(), d.len()))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&got), names(&want));
        for ((name, _, got), (_, _, want)) in got.iter().zip(&want) {
            for ((id, a), (want_id, b)) in got.iter().zip(want) {
                if (id, a) != (want_id, b) {
                    let decode = |bytes| crate::document::decode_document(bytes).unwrap().0;
                    panic!(
                        "{name} {id} (want {want_id}):\n got  {:?}\n want {:?}",
                        decode(a),
                        decode(b)
                    );
                }
            }
        }
    }

    /// A random value of any kind, nested up to `depth`.
    fn random_value(rng: &mut XorShift, depth: usize) -> Document {
        let kinds = if depth == 0 { 8 } else { 10 };
        match rng.below(kinds) {
            0 => Document::Null,
            1 => Document::Bool(rng.below(2) == 1),
            2 => Document::Int(rng.next() as i64),
            3 => Document::Float([f64::NAN, f64::INFINITY, -0.0, 0.1, 1e300, -2.5][rng.below(6)]),
            4 => Document::String(["", "ß", "a\"b\\c\n", "\0x", "$id"][rng.below(5)].into()),
            5 => Document::Binary((0..rng.below(20)).map(|i| (i * 37) as u8).collect()),
            6 => Document::Id(DocId(
                rng.next().to_le_bytes().repeat(2).try_into().unwrap(),
            )),
            7 if rng.below(2) == 0 => Document::Float(rng.next() as f64 / 3.0),
            // A date or a time of day (SPEC §173), anywhere in its range.
            7 if rng.below(2) == 0 => match rng.below(2) {
                0 => Document::Date(
                    crate::DateTime::from_unix(rng.next() as i64, 0)
                        .unwrap()
                        .date(),
                ),
                _ => Document::Time(
                    crate::Time::from_nanos_since_midnight(rng.next() % 86_400_000_000_000)
                        .unwrap(),
                ),
            },
            // Anywhere within ±3,000 years of 1970, to the nanosecond.
            7 => Document::DateTime(
                crate::DateTime::from_unix(
                    (rng.next() % 190_000_000_000) as i64 - 95_000_000_000,
                    (rng.next() % 1_000_000_000) as u32,
                )
                .unwrap(),
            ),
            8 => Document::Array(
                (0..rng.below(4))
                    .map(|_| random_value(rng, depth - 1))
                    .collect(),
            ),
            _ => {
                // Tag-looking keys on purpose.
                let keys = [
                    "a",
                    "$id",
                    "$object",
                    "$value",
                    "$binary",
                    "$date",
                    "_id",
                    "$collection",
                ];
                let n = rng.below(3);
                let fields: Vec<_> = (0..n)
                    .map(|_| (keys[rng.below(keys.len())], random_value(rng, depth - 1)))
                    .collect();
                object(&fields)
            }
        }
    }

    /// SPEC §56: a document as deep as a write allows, in the shapes that
    /// add the most JSON levels (an id at the bottom; every object
    /// tag-like, so wrapped), exports to lines an import reads back. The
    /// JSON parser refuses more than 127 levels.
    #[test]
    fn the_deepest_documents_survive_export_and_import() {
        let dir = tempfile::tempdir().unwrap();
        let source = open(&dir, "source.trunkdb");
        let id = Document::Id(DocId([7; 16]));
        let plain = (0..Document::MAX_NESTING - 1).fold(id.clone(), |inner, i| match i % 2 {
            0 => Document::Array(vec![inner]),
            _ => object(&[("x", inner)]),
        });
        let tag_like =
            (0..Document::MAX_NESTING / 2 - 1).fold(id, |inner, _| object(&[("$object", inner)]));
        let docs = source.collection::<Document>("deep");
        for doc in [object(&[("p", plain)]), object(&[("$object", tag_like)])] {
            assert!(!doc.nests_too_deep());
            docs.insert(doc).unwrap();
        }
        let text = export_text(&source);

        let target = open(&dir, "target.trunkdb");
        import_text(&target, &text).unwrap();
        assert_eq!(export_text(&target), text);
    }

    #[test]
    fn export_then_import_reproduces_every_document_id_and_index() {
        let dir = tempfile::tempdir().unwrap();
        let source = open(&dir, "source.trunkdb");
        let mut rng = XorShift(0x5eed);

        let users = source.collection::<Document>("users");
        users.ensure_index("age").unwrap();
        let mut batch = Vec::new();
        for i in 0..2500 {
            // Values of every kind, a whole document's worth: every
            // document is an object (SPEC §95), so in one field.
            let doc = if i % 10 == 0 {
                object(&[("value", random_value(&mut rng, 3))])
            } else {
                let mut fields = vec![
                    ("age", Document::Int(i % 90)),
                    ("x", random_value(&mut rng, 3)),
                ];
                if i % 7 == 0 {
                    fields = vec![("$collection", Document::String("not a header".into()))];
                }
                object(&fields)
            };
            batch.push(WriteOp::Insert(
                "users".into(),
                DocId((i as u128).to_be_bytes()),
                doc,
            ));
        }
        source.write_batch(batch).unwrap();
        // Large documents, stored in overflow pages.
        let big = source.collection::<Document>("big");
        big.insert(object(&[("text", Document::String("x".repeat(100_000)))]))
            .unwrap();
        big.ensure_index_with("text", crate::IndexOptions::new().unique())
            .unwrap();
        // A collection that exists but is empty, and one with only an
        // index, on a nested path.
        source
            .transact(|c, s| get_or_create_meta(c, s, "empty").map(|_| ()))
            .unwrap();
        source
            .collection::<Document>("indexed")
            .ensure_index("k.a")
            .unwrap();
        source
            .collection::<Document>("indexed")
            .ensure_index_with("u", crate::IndexOptions::new().unique())
            .unwrap();
        // Sparse ones (SPEC §44), one of them unique and compound.
        let sparse = crate::IndexOptions {
            unique: false,
            sparse: true,
        };
        users.ensure_index_with("x", sparse).unwrap();
        let both = crate::IndexOptions {
            unique: true,
            sparse: true,
        };
        source
            .collection::<Document>("indexed")
            .ensure_index_with(["p", "q"], both)
            .unwrap();

        let text = export_text(&source);
        let target = open(&dir, "target.trunkdb");
        let summary = import_text(&target, &text).unwrap();
        assert_eq!(
            summary,
            Summary {
                collections: 4,
                documents: 2501,
                ended: true,
            }
        );
        assert_same_contents(&target, &source);

        // The rebuilt index answers queries, and it all survives a reopen.
        drop(target);
        let target = open(&dir, "target.trunkdb");
        assert_same_contents(&target, &source);
        let filter = Filter {
            conditions: vec![Condition::Compare {
                field: "age".into(),
                op: Op::Eq,
                value: Document::Int(42),
            }],
            ..Filter::default()
        };
        let users = target.collection::<Document>("users");
        assert!(matches!(
            users.explain(&filter).unwrap(),
            crate::query::QueryPlan::Index { .. }
        ));
        assert_eq!(
            users.count(filter.clone()).unwrap(),
            source
                .collection::<Document>("users")
                .count(filter)
                .unwrap()
        );
        // Exporting the copy gives the same text again.
        assert_eq!(export_text(&target), text);
    }

    #[test]
    fn a_hand_written_file_imports() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir, "db.trunkdb");
        let text = r#"{"$trunkdb_export": 1}

{"$collection": "people", "$indexes": ["name", {"field": "born", "unique": true}, {"field": "nick", "sparse": true}]}
{"name": "Ada", "born": 1815, "tags": ["math"]}
{"name": "Grace", "born": 1906}
{"$collection": "notes"}
"#;
        let summary = import_text(&db, text).unwrap();
        assert_eq!(
            summary,
            Summary {
                collections: 2,
                documents: 2,
                ended: false,
            }
        );
        assert_eq!(db.collections().unwrap(), ["notes", "people"]);
        let people = db.collection::<Document>("people");
        assert_eq!(people.index_names().unwrap(), ["name", "born", "nick"]);
        assert_eq!(people.unique_indexes().unwrap(), ["born"]);
        assert_eq!(people.sparse_indexes().unwrap(), ["nick"]);
        let found = people
            .find_one(Filter {
                conditions: vec![Condition::Compare {
                    field: "name".into(),
                    op: Op::Eq,
                    value: Document::String("Grace".into()),
                }],
                ..Filter::default()
            })
            .unwrap()
            .unwrap();
        let Document::Object(map) = found else {
            panic!()
        };
        assert_eq!(map["born"], Document::Int(1906));
        assert!(matches!(map["_id"], Document::Id(_)), "got a new id");
    }

    /// The documents are in before the indexes are built (SPEC §30.3), so
    /// a duplicate for a unique index fails after them, and names both.
    #[test]
    fn an_import_that_breaks_a_unique_index_fails_after_its_documents() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir, "db.trunkdb");
        let text = r#"{"$trunkdb_export": 1}
{"$collection": "people", "$indexes": [{"field": "email", "unique": true}]}
{"email": "a@x"}
{"email": "a@x"}
"#;
        let Err(Error::DuplicateValue { field, .. }) = import_text(&db, text) else {
            panic!("expected DuplicateValue");
        };
        assert_eq!(field, "email");
        let people = db.collection::<Document>("people");
        assert_eq!(people.count(Filter::default()).unwrap(), 2);
        assert!(people.index_names().unwrap().is_empty());
    }

    /// SPEC §69: an export's version decides what `{"$date": ...}` is:
    /// in format 2 a date-time, which must be RFC 3339; in format 1,
    /// written before trunkdb had date-times, the object it was.
    #[test]
    fn the_export_version_decides_what_a_date_tag_is() {
        let dir = tempfile::tempdir().unwrap();
        let import = |name: &str, version: u64, value: &str| {
            let db = Database::open(dir.path().join(name)).unwrap();
            let text = format!(
                "{{\"$trunkdb_export\":{version}}}\n{{\"$collection\":\"c\"}}\n{{\"at\":{{\"$date\":{value}}}}}\n"
            );
            db.import(text.as_bytes())?;
            let doc = db
                .collection::<Document>("c")
                .find_one(Filter::new())?
                .unwrap();
            let Document::Object(mut fields) = doc else {
                panic!()
            };
            Ok::<_, crate::Error>(fields.remove("at").unwrap())
        };
        let time = crate::DateTime::from_unix(1_790_000_000, 0).unwrap();
        let date = r#""2026-09-21T14:13:20Z""#;
        assert_eq!(import("a", 2, date).unwrap(), Document::DateTime(time));
        let object = |value: Document| Document::Object([("$date".to_string(), value)].into());
        assert_eq!(
            import("b", 1, date).unwrap(),
            object(Document::String(date.trim_matches('"').into()))
        );
        assert_eq!(import("c", 1, "7").unwrap(), object(Document::Int(7)));
        let Err(Error::Import { line: 3, message }) = import("d", 2, r#""soon""#) else {
            panic!("a `$date` that isn't RFC 3339 must fail the import");
        };
        assert!(message.contains("RFC 3339"), "{message}");
    }

    #[test]
    fn bad_lines_name_their_line_number() {
        let dir = tempfile::tempdir().unwrap();
        let header = "{\"$trunkdb_export\":1}\n";
        let collection = "{\"$collection\":\"c\"}\n";
        let cases: Vec<(String, usize, &str)> = vec![
            (String::new(), 1, "empty input"),
            ("{\"$trunkdb_export\":6}\n".into(), 1, "version 6"),
            ("{\"a\":1}\n".into(), 1, "first line must be"),
            (format!("{header}{{\"a\":1}}\n"), 2, "before the first"),
            (format!("{header}{collection}not json\n"), 3, "not JSON"),
            (
                format!("{header}{collection}[1]\n"),
                3,
                "must be a JSON object",
            ),
            (
                format!("{header}{collection}{{\"_id\":\"x\"}}\n"),
                3,
                "`_id` must be",
            ),
            // How 0.19.0 exported a document that wasn't an object (§95).
            (
                format!("{header}{collection}{{\"$value\":5}}\n"),
                3,
                "must be an object",
            ),
            (
                format!("{header}{collection}{{\"n\":18446744073709551615}}\n"),
                3,
                "i64",
            ),
            (
                format!("{header}{{\"$collection\":1}}\n"),
                2,
                "must be a string",
            ),
            (
                format!("{header}{{\"$collection\":\"c\",\"$index\":[]}}\n"),
                2,
                "unknown key",
            ),
            (
                format!("{header}{{\"$collection\":\"c\",\"$indexes\":[{{\"unique\":true}}]}}\n"),
                2,
                "must be a field (a name",
            ),
            (
                format!(
                    "{header}{{\"$collection\":\"c\",\"$indexes\":[{{\"field\":\"a\",\"unique\":1}}]}}\n"
                ),
                2,
                "must be a field (a name",
            ),
            (
                format!(
                    "{header}{{\"$collection\":\"c\",\"$indexes\":[{{\"field\":\"a\",\"sparse\":\"yes\"}}]}}\n"
                ),
                2,
                "must be a field (a name",
            ),
        ];
        for (i, (text, line, needle)) in cases.iter().enumerate() {
            let db = open(&dir, &format!("{i}.trunkdb"));
            match import_text(&db, text) {
                Err(Error::Import { line: got, message }) => {
                    assert_eq!(got, *line, "{text:?}: {message}");
                    assert!(message.contains(needle), "{text:?}: {message}");
                }
                other => panic!("{text:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_existing_id_stops_the_import_after_the_earlier_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let source = open(&dir, "source.trunkdb");
        let ops = (0..2500u128)
            .map(|i| {
                let doc = object(&[("n", Document::Int(i as i64))]);
                WriteOp::Insert("c".into(), DocId(i.to_be_bytes()), doc)
            })
            .collect();
        source.write_batch(ops).unwrap();
        let text = export_text(&source);

        let target = open(&dir, "target.trunkdb");
        // Id 1500 is in the second chunk (documents 1000..2000).
        let id = DocId(1500u128.to_be_bytes());
        target
            .write_batch(vec![WriteOp::Insert("c".into(), id, object(&[]))])
            .unwrap();
        let err = import_text(&target, &text).unwrap_err();
        assert!(matches!(err, Error::DuplicateId { .. }), "{err:?}");
        // The first chunk is in, the failed one rolled back entirely.
        assert_eq!(
            target
                .collection::<Document>("c")
                .count(Filter::default())
                .unwrap(),
            1001
        );
    }

    /// An export is one snapshot, and a writer goes on beside it (SPEC
    /// §80): a document updated while the export runs is exported as it
    /// was, and the update is done before the export is.
    #[test]
    fn export_is_a_snapshot_writers_go_on_beside() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir, "db.trunkdb");
        let pad = Document::String("x".repeat(500));
        let ops = (0..200u128)
            .map(|i| {
                let doc = object(&[("v", Document::Int(0)), ("pad", pad.clone())]);
                WriteOp::Insert("c".into(), DocId(i.to_be_bytes()), doc)
            })
            .collect();
        db.write_batch(ops).unwrap();

        /// Collects the export. At its first write — `BufWriter` passes
        /// on 8 KB at a time, so that's early in the export — it updates
        /// the *last* document on another thread, and waits for that to
        /// be done: it is, though the export is still running, and the
        /// export goes on to write the document as it was.
        struct Meddler {
            db: Database,
            out: Vec<u8>,
            updated: bool,
        }
        impl Write for Meddler {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if !self.updated {
                    let db = self.db.clone();
                    let (sent, done) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let doc = object(&[("v", Document::Int(1))]);
                        let c = db.collection::<Document>("c");
                        assert!(c.update(&DocId(199u128.to_be_bytes()), doc).unwrap());
                        sent.send(()).unwrap();
                    });
                    done.recv_timeout(std::time::Duration::from_secs(10))
                        .expect("the update waited for the export");
                    self.updated = true;
                }
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut meddler = Meddler {
            db: db.clone(),
            out: Vec::new(),
            updated: false,
        };
        db.export(&mut meddler).unwrap();
        assert!(meddler.updated);
        let text = String::from_utf8(meddler.out).unwrap();
        // `_id` comes first in every object (SPEC §59), so `v` follows it.
        assert_eq!(text.matches(r#","v":0,"#).count(), 200, "the update got in");
        let now = db
            .collection::<Document>("c")
            .get(&DocId(199u128.to_be_bytes()));
        assert!(matches!(now.unwrap().unwrap(), Document::Object(m) if m["v"] == Document::Int(1)));
    }

    /// SPEC §165.2: what `verify_export` checks once an import succeeded,
    /// which a correct import never trips: a count that differs, and what
    /// `check` finds.
    #[test]
    fn a_restore_is_held_to_the_export_s_counts_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restored.trunkdb");
        let db = Database::open(&path).unwrap();
        let docs = db.collection::<Document>("c");
        for n in 0..300 {
            docs.insert(
                format!(r#"{{"n": {n}, "pad": "{}"}}"#, "x".repeat(200))
                    .parse()
                    .unwrap(),
            )
            .unwrap();
        }
        docs.ensure_index("n").unwrap();
        let counts = [("c".to_string(), 300)];
        assert_eq!(restored_problems(&db, &counts).unwrap(), (Vec::new(), 1));

        let more = [("c".to_string(), 301), ("gone".to_string(), 2)];
        let (problems, _) = restored_problems(&db, &more).unwrap();
        assert_eq!(
            problems,
            [
                "collection \"c\": 300 documents restored, 301 in the export",
                "collection \"gone\": 0 documents restored, 2 in the export",
            ]
        );

        // One byte changed in the last page, as a disk would leave it.
        drop(docs);
        drop(db);
        let mut bytes = std::fs::read(&path).unwrap();
        let page = bytes.len() / 8192 - 1;
        bytes[page * 8192 + 100] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let db = Database::open(&path).unwrap();
        let (problems, _) = restored_problems(&db, &counts).unwrap();
        assert!(
            problems.iter().any(|p| p.contains("damaged")),
            "{problems:?}"
        );
    }

    fn temps_left(dir: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect()
    }

    /// An export's temporary file is always a new one: a file or a link
    /// under the names it would try is left as it was, and so is what
    /// the link points to (SPEC §182.1).
    #[test]
    fn an_exports_temporary_file_is_never_one_that_was_there() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("app.trunkdb")).unwrap();
        let docs = db.collection::<Document>("docs");
        docs.insert("{\"n\": 1}".parse().unwrap()).unwrap();
        let out = dir.path().join("backup.jsonl");
        let target = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("backup.jsonl");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "victim").unwrap();
        // The next names this process tries; other tests may take some
        // first, which leaves these as they are all the same.
        let next = NEXT_TEMP.load(std::sync::atomic::Ordering::Relaxed);
        let mut there = Vec::new();
        for n in next..next + 4 {
            let mut name = target.as_os_str().to_os_string();
            name.push(format!(".tmp{}-{n}", std::process::id()));
            let name = PathBuf::from(name);
            #[cfg(unix)]
            if n % 2 == 1 {
                std::os::unix::fs::symlink(&victim, &name).unwrap();
                there.push(name);
                continue;
            }
            std::fs::write(&name, "mine").unwrap();
            there.push(name);
        }

        db.export_to_file(&out).unwrap();
        assert!(std::fs::read_to_string(&out).unwrap().contains("\"n\":1"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
        for name in &there {
            if name.is_symlink() {
                continue;
            }
            assert_eq!(std::fs::read_to_string(name).unwrap(), "mine", "{name:?}");
        }
        assert_eq!(temps_left(dir.path()).len(), there.len());
    }

    /// Exports from several threads to the same file at once: each its
    /// own temporary file, so each succeeds, and the file is one of them
    /// whole (SPEC §182.1).
    #[test]
    fn exports_to_the_same_file_at_once_each_write_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("app.trunkdb")).unwrap();
        let docs = db.collection::<Document>("docs");
        let mut batch = db.batch();
        for n in 0..2_000 {
            let doc = format!("{{\"n\": {n}, \"pad\": \"{}\"}}", "x".repeat(100));
            batch.insert(&docs, doc.parse().unwrap()).unwrap();
        }
        batch.commit().unwrap();
        let out = dir.path().join("backup.jsonl");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let summary = db.export_to_file(&out).unwrap();
                    assert_eq!(summary.documents, 2_000);
                });
            }
        });
        let written = std::fs::read_to_string(&out).unwrap();
        assert_eq!(written, export_text(&db));
        assert!(temps_left(dir.path()).is_empty());
    }

    /// A `verify_export` that finds its files already made by another
    /// leaves them be, even while the other is still at work in them: it
    /// removes only files it created (SPEC §182.2).
    #[test]
    fn a_verify_removes_only_the_files_it_made() {
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("app.trunkdb")).unwrap();
        db.collection::<Document>("docs")
            .insert("{\"n\": 1}".parse().unwrap())
            .unwrap();
        let text = export_text(&db);
        let at = dir.path().join("verify.trunkdb");
        let wal = crate::durability::wal_path(&at);

        /// The export's text, held back after its first line until told.
        struct Held<'a> {
            text: &'a [u8],
            go: mpsc::Receiver<()>,
            started: Option<mpsc::Sender<()>>,
        }
        impl Read for Held<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(started) = self.started.take() {
                    started.send(()).unwrap();
                    self.go.recv().unwrap();
                }
                self.text.read(buf)
            }
        }

        let (go, wait) = mpsc::channel();
        let (started, has_started) = mpsc::channel();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let held = Held {
                    text: text.as_bytes(),
                    go: wait,
                    started: Some(started),
                };
                verify_export(held, &at)
            });
            has_started.recv().unwrap();
            assert!(at.exists() && wal.exists());
            let second = verify_export(text.as_bytes(), &at);
            assert!(
                matches!(second, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
                "{second:?}"
            );
            assert!(at.exists() && wal.exists(), "the first's files kept");
            go.send(()).unwrap();
            let verified = first.join().unwrap().unwrap();
            assert!(verified.is_ok() && verified.documents == 1, "{verified:?}");
        });
        assert!(!at.exists() && !wal.exists());
        for lock in crate::storage::lock_files::lock_paths(&at) {
            assert!(!lock.exists(), "{} left", lock.display());
        }
    }

    /// A new database's file and WAL, and an export renamed into place,
    /// each have their directory synced; an open of a file that's there
    /// syncs none (SPEC §182.3).
    #[test]
    fn new_files_and_a_rename_sync_their_directory() {
        use crate::storage::DIR_SYNCS;
        let syncs = || DIR_SYNCS.with(|syncs| syncs.get());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.trunkdb");
        let before = syncs();
        let db = Database::open(&path).unwrap();
        assert_eq!(
            syncs() - before,
            6,
            "the file, its WAL, its three lock files and the request to let go"
        );
        drop(db);

        let before = syncs();
        let db = Database::open(&path).unwrap();
        assert_eq!(syncs() - before, 0, "both there");

        let before = syncs();
        db.export_to_file(dir.path().join("backup.jsonl")).unwrap();
        assert_eq!(syncs() - before, 1, "after the rename");
    }
}
