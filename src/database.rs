use crate::aggregate::Aggregate;
use crate::batch::Batch;
use crate::catalog::Catalog;
use crate::changes::{self, Changes};
use crate::collection::{Collection, apply_write_op};
use crate::data;
use crate::document::Document;
use crate::durability::{self, Durability, WalDurability};
use crate::id::UuidV7Generator;
use crate::index::{BTreeIndex, Index};
use crate::live::{self, LiveAggregate, LiveQuery};
use crate::query::Filter;
use crate::storage::lock_files::{Exclusive, LET_GO_WAIT, ReaderLocks, ReadersHold, WriterLocks};
use crate::storage::{Commit, FileStore, PageId, Pages, SnapshotStore};
use crate::txn::{GlobalLockTxnManager, TransactionManager, WriteOp};
use crossbeam_utils::sync::{ShardedLock, ShardedLockReadGuard, ShardedLockWriteGuard};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant};

/// Opens the file and owns the whole stack — as a cheap, cloneable,
/// thread-safe handle (SPEC §27): every clone refers to the same open
/// database, and `Database`, `Collection` and `Batch` are all `Send +
/// Sync`, so they can go into an app's shared state, a thread, or a
/// `static`. The file stays open (and locked, §21.1) until the last clone
/// — including those inside `Collection`s and `Batch`es — is dropped. On
/// Unix, a process this one is starting at that moment can hold the lock
/// a little longer, until its exec (SPEC §98).
///
/// Reads (`get`, `find`) run together, each on the commit that was the
/// last when it began, to its end (SPEC §80). Write batches run one at a
/// time, beside the reads, and wait for none of them: a batch is staged,
/// logged and flushed where no reader sees it, and published at once,
/// so a read sees it entirely or not at all (SPEC §19.3, §79).
///
/// # Limits
/// Each where it belongs (SPEC §60), all of them listed here:
/// - [`Database::MAX_COLLECTION_NAME_LEN`]: a collection's name, in bytes.
/// - [`Database::MAX_FIELD_NAME_LEN`]: an indexed field's name, in bytes.
/// - [`Database::MAX_COMPOUND_FIELDS`]: fields in one compound index.
/// - [`Document::MAX_NESTING`](crate::Document::MAX_NESTING): how deeply a
///   document nests.
/// - A document's encoded size: `u32::MAX` bytes (4 GiB).
#[derive(Clone)]
pub struct Database {
    /// The application's, shared by its clones; `None` in a turn of one
    /// of trunkdb's threads. Before `inner`, so dropped first: the last
    /// handle waits for a turn under way to let go (SPEC §207).
    _handles: Option<Arc<Handles>>,
    inner: Arc<Shared>,
}

/// The application's handles to one open, apart from trunkdb's threads
/// (`trunkdb-clock`, `trunkdb-live`), which hold the database only for a
/// turn (SPEC §207). The last handle gone, no turn begins, and one under
/// way is waited for, so the file is closed, and its lock let go, when
/// the drop returns.
struct Handles {
    turns: Arc<Turns>,
}

impl Drop for Handles {
    fn drop(&mut self) {
        self.turns.close();
    }
}

/// The turns of trunkdb's threads under way (SPEC §207), by thread.
#[derive(Default)]
struct Turns {
    state: Mutex<TurnsState>,
    ended: std::sync::Condvar,
}

#[derive(Default)]
struct TurnsState {
    closed: bool,
    under_way: Vec<std::thread::ThreadId>,
}

impl Turns {
    fn lock(&self) -> MutexGuard<'_, TurnsState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The database for one turn, unless the application's last handle
    /// is gone.
    fn begin(&self, shared: &Weak<Shared>) -> Option<Database> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        let inner = shared.upgrade()?;
        state.under_way.push(std::thread::current().id());
        Some(Database {
            _handles: None,
            inner,
        })
    }

    /// The turn over: the database let go first, then counted as ended.
    fn end(&self, db: Database) {
        drop(db);
        let me = std::thread::current().id();
        self.lock().under_way.retain(|&thread| thread != me);
        self.ended.notify_all();
    }

    /// No turn begins after; one under way is waited for. Not one of
    /// this very thread: a custom condition that drops the last handle,
    /// in a turn, closes the file when the turn ends.
    fn close(&self) {
        let me = std::thread::current().id();
        let mut state = self.lock();
        state.closed = true;
        while state.under_way.iter().any(|&thread| thread != me) {
            state = self.ended.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// What every clone shares (SPEC §79). Readers and the writer meet in
/// two places only: `pages`, which locks itself, and `current`.
struct Shared {
    /// The committed pages: read by everyone, changed by the writer at
    /// commit and at a checkpoint.
    pages: Arc<Pages>,
    /// The last commit, as readers see it (SPEC §78): its pages and its
    /// catalog. Replaced by every commit, never changed. The lock is held
    /// only to take it, by a read, or to replace it, by a commit: a read
    /// keeps the snapshot, not the lock, and reads it whatever is
    /// committed meanwhile (SPEC §80). Each thread takes it through a
    /// lock of its own, as `gate` and the pages' lock (SPEC §193).
    current: ShardedLock<Revision>,
    /// Held shared by every read for as long as it reads, and alone by a
    /// batch that replaces the whole file (`compact`), from before its
    /// commit to after it: the one kind of batch that can't keep the
    /// pages as they were for the reads under way, so it waits for them
    /// (rule 6 of SPEC §57.3, §80.5). No other batch takes it.
    gate: ShardedLock<()>,
    /// The writer's own, and the lock that makes it one writer at a
    /// time. Held for a whole batch, from staging to its checkpoint;
    /// readers never take it.
    writer: Mutex<Writer>,
    /// Set when a batch was durably logged but couldn't be written to the
    /// main file, even on retry — see `transact`. From then on every call
    /// fails with `Error::Poisoned` until the database is reopened.
    ///
    /// Read and written `Relaxed`: the flag orders nothing else, so a
    /// thread that sees it set may not rely on any other write made
    /// before it was set. Whatever it should carry along, such as why it
    /// was set, needs `Release` on the store and `Acquire` on the loads.
    poisoned: AtomicBool,
    id_gen: UuidV7Generator,
    txn: GlobalLockTxnManager,
    /// Where the WAL is, for `stats` to measure (SPEC §93).
    wal_path: PathBuf,
    /// Where a compaction builds its image (SPEC §108).
    scratch_path: PathBuf,
    /// What the open restored from the WAL, for `stats`.
    recovered: Option<crate::Recovered>,
    /// A read-only open beside a writer in another process (SPEC §185):
    /// every read builds a snapshot of its own. `None` for a writer, and
    /// for a read-only open as §88 has it, which reads what it loaded.
    beside: Option<ReaderSide>,
    /// The checkpoints skipped for readers in other processes, for
    /// `snapshot_info` (SPEC §185.5).
    skipped: Arc<Skipped>,
    /// Wakes the clock's thread (SPEC §204) before its time, where a
    /// commit or a new live query brought a moment nearer.
    bell: Arc<Bell>,
    /// The turns of trunkdb's threads, which the last handle waits for
    /// (SPEC §207).
    turns: Arc<Turns>,
    /// The file, its symlinks followed (SPEC §127): set at the open,
    /// read without a lock (SPEC §208).
    path: PathBuf,
    /// How it was opened (SPEC §208).
    mode: crate::OpenMode,
    /// The options it was opened with, as it uses them (SPEC §208).
    settings: crate::OpenSettings,
}

/// What wakes the clock's thread (SPEC §204): rung, it wakes; else it
/// sleeps as long as it was told. Apart from `Shared`, so a sleeping
/// thread doesn't keep the database open.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    woken: std::sync::Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.woken.notify_one();
    }

    /// Sleeps for `wait`, or until rung.
    fn sleep(&self, wait: Duration) {
        let rung = self.rung.lock().unwrap_or_else(|p| p.into_inner());
        let mut rung = match self.woken.wait_timeout_while(rung, wait, |rung| !*rung) {
            Ok((rung, _)) => rung,
            Err(poisoned) => poisoned.into_inner().0,
        };
        *rung = false;
    }
}

/// How many checkpoints were skipped because a reader in another process
/// held the readers' lock, and the longest the WAL was left at one
/// (SPEC §185.5): what a long reader costs the writer.
#[derive(Default)]
pub(crate) struct Skipped {
    checkpoints: AtomicU64,
    largest_wal: AtomicU64,
    /// How many times a checkpoint asked the readers to let go (SPEC
    /// §189).
    asked: AtomicU64,
}

/// What a batch works with, and nobody else: the staged pages and the
/// WAL. Index and data-page code take `&mut dyn PageStore` / `&mut
/// Catalog` as plain parameters rather than holding handles of their own,
/// so the writer's lock is the one place they come from.
pub(crate) struct Writer {
    pub(crate) store: FileStore,
    /// `None` for a read-only open (SPEC §88), which has no WAL to write
    /// to: `Database::write` refuses before anything reaches for it.
    durability: Option<WalDurability>,
    /// `OpenOptions::checkpoint_pages`, as of `open_with`: how many
    /// committed pages may wait before a commit writes them back.
    checkpoint_pages: usize,
    /// `OpenOptions::checkpoint_wal_bytes`, with its default worked out:
    /// how long the WAL may grow before a commit writes back.
    checkpoint_wal_bytes: u64,
    /// The lock files (SPEC §185.6): `None` for a read-only open.
    locks: Option<WriterLocks>,
    /// `OpenOptions::checkpoint_wait`: how long a checkpoint waits for
    /// readers in other processes, through the gate.
    checkpoint_wait: Duration,
    /// `OpenOptions::let_go_wal_bytes`, with its default worked out: how
    /// long the WAL may grow beside readers before a checkpoint asks them
    /// to let go; `u64::MAX` for never.
    let_go_wal_bytes: u64,
    /// Whether the last checkpoint due was skipped for a reader: the
    /// next goes through the gate (SPEC §185.4).
    through_gate: bool,
    /// When a checkpoint last asked the readers to let go and still found
    /// one: the next asks again only `ASK_AGAIN_AFTER` later (SPEC §189).
    asked_in_vain: Option<Instant>,
    /// When a checkpoint last waited at the gate and still found a
    /// reader: the next due waits again only `GATE_AGAIN_AFTER` later.
    gate_waited: Option<Instant>,
    /// Shared with `Shared::skipped`.
    skipped: Arc<Skipped>,
    /// The snapshots before the last commit that were still held when
    /// they were replaced, oldest first: the ones a reader may still be
    /// reading (SPEC §80). Weak, so a snapshot ends when its last reader
    /// lets go, and is found gone here.
    past: Vec<Weak<RevisionInner>>,
    /// Where each commit's changes go (SPEC §135), one sender for each
    /// `Changes` handed out. A sender whose `Changes` is gone is dropped
    /// at the next report. While there is none, batches record nothing.
    subscribers: Vec<mpsc::Sender<changes::Commit>>,
    /// The live queries (SPEC §138), checked after each commit against
    /// the documents it changed. While there is one, batches record
    /// their changes, as for a subscriber.
    watchers: Vec<live::Watcher>,
    /// The live aggregates (SPEC §139), run again after each commit to
    /// their collection. Batches record their changes for them too.
    aggregates: Vec<live::AggregateWatcher>,
    /// `OpenOptions::watch_every`: how often a read-only open beside a
    /// writer reads its live queries and aggregates again (SPEC §195).
    watch_every: Duration,
    /// Whether the thread that does that runs: from the first live query
    /// or aggregate until a look finds none.
    watching: bool,
    /// The state it last read them on: the next look reads again only
    /// where the writer committed since.
    watched: Option<Watched>,
    /// `OpenOptions::clock_every` (SPEC §204).
    clock_every: Duration,
    /// Whether the clock's thread runs: from the first live query or
    /// aggregate that compares with the clock until it finds none.
    clocking: bool,
    /// When the clock's thread wakes next, unless rung.
    clock_wakes: Option<crate::DateTime>,
    /// Test-only: called once, by the next batch, when it is logged and
    /// flushed and not yet published — to see what goes on beside it.
    #[cfg(test)]
    after_log: Option<Box<dyn FnOnce() + Send>>,
}

/// One committed state of the database (SPEC §78): a commit of the
/// pages, and the catalog as that commit left it. Shared, not copied: a
/// clone is the same snapshot.
#[derive(Clone)]
pub(crate) struct Revision(Arc<RevisionInner>);

struct RevisionInner {
    commit: Commit,
    catalog: Catalog,
    /// A reader's beside a writer (SPEC §185): the pages it built for
    /// this snapshot from the file and the WAL. `None` where the
    /// snapshot reads the database's own (`Shared::pages`).
    own: Option<Arc<Pages>>,
    /// Its share of the readers' lock (SPEC §185.4), held for as long as
    /// the snapshot is: nothing writes the file meanwhile.
    _hold: Option<ReadersHold>,
}

impl Revision {
    fn new(commit: Commit, catalog: Catalog) -> Self {
        Revision(Arc::new(RevisionInner {
            commit,
            catalog,
            own: None,
            _hold: None,
        }))
    }

    /// A reader's snapshot beside a writer (SPEC §185): `store`'s last
    /// commit, read from its pages, under `hold`.
    fn beside(store: &FileStore, catalog: Catalog, hold: ReadersHold) -> Self {
        Revision(Arc::new(RevisionInner {
            commit: store.last_commit(),
            catalog,
            own: Some(store.pages.clone()),
            _hold: Some(hold),
        }))
    }

    /// The pages it reads: its own, or the database's.
    fn pages<'a>(&'a self, database: &'a Pages) -> &'a Pages {
        self.0.own.as_deref().unwrap_or(database)
    }

    pub(crate) fn catalog(&self) -> &Catalog {
        &self.0.catalog
    }

    /// Which state it is, to tell a later one from it without keeping it
    /// (SPEC §195): its pages and its commit. A reader beside a writer
    /// keeps its pages from one snapshot to the next and builds new ones
    /// after a checkpoint.
    fn watched(&self) -> Watched {
        Watched {
            pages: self.0.own.as_ref().map(Arc::downgrade),
            seq: self.0.commit.seq(),
        }
    }

    /// The snapshot, to read from `pages`: its catalog, and the pages as
    /// of its commit.
    pub(crate) fn reading<'a>(&'a self, pages: &'a Pages) -> Reading<'a> {
        Reading {
            catalog: self.catalog(),
            store: self.pages(pages).at(self.0.commit),
        }
    }
}

/// A state a read-only open beside a writer read its live queries on
/// (SPEC §195): `Revision::watched`. Weak, so the pages go when the
/// reader builds new ones, and aren't mistaken for any built later.
struct Watched {
    pages: Option<Weak<Pages>>,
    seq: u64,
}

impl Watched {
    fn is(&self, other: &Watched) -> bool {
        let pages = match (&self.pages, &other.pages) {
            (Some(a), Some(b)) => a.ptr_eq(b),
            (None, None) => true,
            _ => false,
        };
        pages && self.seq == other.seq
    }
}

/// What a read works with (SPEC §78): a snapshot's catalog, and the
/// pages as of its commit. Everything a reader sees comes through these
/// two (rule 4 of §57.3).
pub(crate) struct Reading<'a> {
    pub(crate) catalog: &'a Catalog,
    pub(crate) store: SnapshotStore<'a>,
}

impl Reading<'_> {
    /// One collection of this snapshot, to read.
    pub(crate) fn scope<'s>(&'s self, collection: &'s str) -> crate::collection::Scope<'s> {
        crate::collection::Scope::new(self.catalog, &self.store, collection)
    }
}

/// A read under way (SPEC §80): the snapshot it took when it began,
/// which it reads to its end whatever is committed meanwhile. The
/// writer's store isn't reachable from here, so no read path can go past
/// the snapshot by mistake (SPEC §78).
pub(crate) struct ReadGuard<'a> {
    pages: &'a Pages,
    snapshot: Revision,
    /// Keeps a batch that replaces the whole file from committing under
    /// this read (`Shared::gate`). Not held by a read of a snapshot
    /// somebody keeps (SPEC §82): that snapshot refuses such a batch
    /// altogether, for as long as it's kept.
    _gate: Option<ShardedLockReadGuard<'a, ()>>,
}

impl ReadGuard<'_> {
    /// The snapshot, to read: its catalog and its pages.
    pub(crate) fn snapshot(&self) -> Reading<'_> {
        self.snapshot.reading(self.pages)
    }

    /// The snapshot's catalog, for a read that needs no pages.
    pub(crate) fn catalog(&self) -> &Catalog {
        self.snapshot.catalog()
    }
}

/// How `Database::open_with` opens a database. Made with
/// `OpenOptions::default()` and its setters; the fields are private and the
/// type `#[non_exhaustive]`, so a new option breaks nobody.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OpenOptions {
    cache_size: usize,
    checkpoint_pages: usize,
    checkpoint_wal_bytes: Option<u64>,
    snapshot_memory: usize,
    read_only: bool,
    checkpoint_wait: Duration,
    wait_for_readers: Duration,
    let_go_wal_bytes: Option<u64>,
    watch_every: Duration,
    clock_every: Duration,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            cache_size: crate::storage::DEFAULT_CACHE_SIZE,
            checkpoint_pages: DEFAULT_CHECKPOINT_PAGES,
            checkpoint_wal_bytes: None,
            snapshot_memory: crate::storage::DEFAULT_VERSION_LIMIT * crate::storage::PAGE_SIZE,
            read_only: false,
            checkpoint_wait: DEFAULT_CHECKPOINT_WAIT,
            wait_for_readers: DEFAULT_WAIT_FOR_READERS,
            let_go_wal_bytes: None,
            watch_every: DEFAULT_WATCH_EVERY,
            clock_every: DEFAULT_CLOCK_EVERY,
        }
    }
}

impl OpenOptions {
    /// At most this many bytes of the file's pages kept in memory (SPEC
    /// §50); 0 keeps none. Default: `storage::DEFAULT_CACHE_SIZE`, 256 MiB.
    /// It fills only as pages are read.
    pub fn cache_size(mut self, bytes: usize) -> Self {
        self.cache_size = bytes;
        self
    }

    /// Once this many committed pages wait, a commit writes them back to
    /// the file (SPEC §51, §53); 0 or 1 writes them back after every
    /// commit. More: fewer writes, but more memory (8 KB a page) and a
    /// WAL that grows with every commit, not with this number (§53.3);
    /// `checkpoint_wal_bytes` bounds that. Default: 4,000 (SPEC §123).
    pub fn checkpoint_pages(mut self, pages: usize) -> Self {
        self.checkpoint_pages = pages;
        self
    }

    /// Once the WAL is this many bytes long, a commit writes the waiting
    /// pages back and empties it, even if fewer than `checkpoint_pages`
    /// wait (SPEC §76): commits that change the same few pages again and
    /// again add a page image to the WAL each time, and the next open
    /// after a crash reads all of it back. Checked after a commit, so one
    /// large commit can take the WAL past it. Default: twice the bytes of
    /// `checkpoint_pages` pages, 65.5 MB at the default 4,000, and no limit for a
    /// `checkpoint_pages` too large to count them; raise both together.
    pub fn checkpoint_wal_bytes(mut self, bytes: u64) -> Self {
        self.checkpoint_wal_bytes = Some(bytes);
        self
    }

    /// At most this many bytes of pages kept in memory as they were, for
    /// the snapshots open (SPEC §83). Default: 256 MiB, as much again as
    /// `cache_size`'s.
    ///
    /// A page changed while a snapshot is open stays as it was, once,
    /// until that snapshot is dropped. A snapshot left open beside a busy
    /// writer would take more and more. Past this limit the oldest open
    /// snapshot is ended instead, then the next, until the rest fit:
    /// their reads fail with `Error::SnapshotTooOld` from then on. Writes
    /// are never refused or slowed for it.
    ///
    /// It counts for every read, since each reads a snapshot of its own:
    /// an `export` that runs while more than this is rewritten fails the
    /// same way. `usize::MAX` for no limit; with 0, a read fails as soon
    /// as a page is changed beside it. `Database::snapshot_info` says how
    /// much is kept now.
    pub fn snapshot_memory(mut self, bytes: usize) -> Self {
        self.snapshot_memory = bytes;
        self
    }

    /// Opens the database without writing to it (SPEC §88, §185): for a
    /// tool that looks into a file, while an application has it open or
    /// not. Default: `false`.
    ///
    /// Nothing is written to the database or its WAL, not even what an
    /// open does by itself: the batches a crash left in the WAL are read
    /// into memory, not written back, and the WAL stays as it is for the
    /// next open that writes. A missing file is an error, not a new
    /// database; a missing WAL is none. The file only has to be readable.
    ///
    /// Every write fails with `Error::ReadOnly`, `checkpoint` and
    /// `compact` too. Reads, snapshots, `check` and `export` work as ever.
    ///
    /// **Beside a writer in another process** (SPEC §185): each call
    /// reads the database as it is when the call begins, built again
    /// from the file and the WAL, so it sees every batch committed
    /// before. A `Snapshot`, or a cursor, keeps the one it took. While a
    /// read is under way the writer doesn't write its pages back to the
    /// file: they wait in its WAL and its memory, which grow past their
    /// limits for a reader that reads long (`snapshot_info` counts it).
    /// So drop a snapshot when its reads are done. Past
    /// `let_go_wal_bytes` the writer asks the readers to let go, and a
    /// thread this open starts ends every snapshot it holds then: their
    /// reads fail with `Error::SnapshotTooOld`. A batch may be seen a
    /// moment before it is durable, if the writer's flush then fails.
    ///
    /// This needs the file at format 17 or later, which a writer of this
    /// release stamps at its open, and the lock files beside it: `<path>.readers`
    /// and `<path>.gate`, which are made here if they aren't there. Where
    /// neither holds, as for a file an older release wrote last, or in a
    /// directory the reader may not write before any writer has been
    /// there, the open takes the file's lock, shared, as before: other
    /// read-only opens go beside it, but an open that writes fails.
    ///
    /// On Windows a read is refused for a moment while a writer opens
    /// the file; it is tried again, for up to a second. A read still
    /// refused then, while that open waits for readers to finish, fails
    /// with `Error::SnapshotTooOld`; tried again, it waits for the open.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// How long a checkpoint waits for readers in other processes to
    /// finish (SPEC §185.4). Default: 50 ms.
    ///
    /// A checkpoint writes pages back to the file, which it can't do
    /// beneath a reader. One a commit finds due beside a reader is first
    /// left for later; the next commit shuts the gate, so that no new
    /// read begins, and waits up to this long for those under way. A
    /// reader that keeps its snapshot longer, the checkpoint is left again,
    /// and a commit waits at the gate at most once a second for it.
    pub fn checkpoint_wait(mut self, wait: Duration) -> Self {
        self.checkpoint_wait = wait;
        self
    }

    /// How long an open that has to write the file waits for readers in
    /// other processes to finish (SPEC §185.4). Default: 5 seconds.
    ///
    /// An open writes the file when the WAL holds batches, after a crash
    /// or after a close whose last checkpoint was left for a reader, and
    /// once after an update of trunkdb, to stamp a newer format. It shuts the gate, so
    /// that no new read begins, asks the readers under way to let go
    /// (SPEC §189), which ends their snapshots, and waits up to this
    /// long. Readers still there then, the open fails with an `Error::Io`
    /// of kind
    /// `WouldBlock`, having written nothing; it succeeds once they are
    /// done. An open with nothing to write waits for nobody.
    pub fn wait_for_readers(mut self, wait: Duration) -> Self {
        self.wait_for_readers = wait;
        self
    }

    /// Once the WAL has grown this long beside readers in other
    /// processes, a commit asks them to let go (SPEC §189); 0 never asks.
    /// Default: four times `checkpoint_wal_bytes`.
    ///
    /// A reader that keeps a snapshot keeps every checkpoint out, and
    /// the WAL and the writer's memory grow for as long as it does, a
    /// snapshot forgotten in a tool for good. Past this length the next
    /// checkpoint shuts the gate and asks: each reading process ends
    /// every snapshot it holds within a few milliseconds, and lets the
    /// checkpoint through. Their reads fail with `Error::SnapshotTooOld`
    /// from then on, and a new read takes the database as it is then.
    /// `snapshot_info` counts the times it asked.
    pub fn let_go_wal_bytes(mut self, bytes: u64) -> Self {
        self.let_go_wal_bytes = Some(bytes);
        self
    }

    /// How often a read-only open beside a writer in another process
    /// looks whether the writer committed, for its live queries and
    /// aggregates (SPEC §195). Default: 100 ms.
    ///
    /// Each look reads the few bytes the WAL gained; where it gained a
    /// commit, each live query and aggregate reads its matches again and
    /// reports what changed since the last look, several commits as one.
    /// A thread of trunkdb's (`trunkdb-live`) looks, while the open has
    /// one. Shorter reports sooner, longer reads less.
    pub fn watch_every(mut self, every: Duration) -> Self {
        self.watch_every = every;
        self
    }

    /// How often a live query or aggregate that compares with the clock
    /// is read again where no index tells when its result can next change
    /// (SPEC §204). Default: 1 s.
    ///
    /// `last_seen < now - 10m` changes for a document when the clock
    /// passes its `last_seen` and ten minutes. With an index on
    /// `last_seen`, one seek finds the soonest such moment, and a thread
    /// of trunkdb's (`trunkdb-clock`) reads the live query again then.
    /// Without one, or for a comparison inside `has` or in `having`, it
    /// reads it again this often. Shorter reports sooner, longer reads
    /// less.
    pub fn clock_every(mut self, every: Duration) -> Self {
        self.clock_every = every;
        self
    }
}

/// How often a live query against the clock that no index serves is
/// read again, unless `OpenOptions::clock_every` says otherwise (SPEC
/// §204).
const DEFAULT_CLOCK_EVERY: Duration = Duration::from_secs(1);

/// The longest the clock's thread sleeps at a time (SPEC §204): it reads
/// the clock again at least this often, so a clock set back or forward
/// is seen within it.
const CLOCK_SLEEPS_AT_MOST: Duration = Duration::from_secs(1);

/// The shortest it sleeps: moments closer than this are read for together.
const CLOCK_SLEEPS_AT_LEAST: Duration = Duration::from_millis(1);

/// How often a read-only open beside a writer looks for its live
/// queries, unless `OpenOptions::watch_every` says otherwise (SPEC
/// §195): a screen updated ten times a second.
const DEFAULT_WATCH_EVERY: Duration = Duration::from_millis(100);

/// How many committed pages may wait in memory, logged but not written
/// back, before a commit writes them back (SPEC §51): 4,000 pages of 8 KB
/// each, 32.8 MB. A commit of 1,000 documents into large indexes leaves
/// 800–1,250 pages waiting, so the 1,000 of SQLite's WAL mode, the
/// default until SPEC §123, made most such commits checkpoint.
const DEFAULT_CHECKPOINT_PAGES: usize = 4000;

/// How long a checkpoint waits at the gate for readers in other
/// processes, unless `OpenOptions::checkpoint_wait` says otherwise (SPEC
/// §185.4): a reader that reads per call is done within it.
const DEFAULT_CHECKPOINT_WAIT: Duration = Duration::from_millis(50);

/// How long an open that has to write the file waits for readers in
/// other processes, unless `OpenOptions::wait_for_readers` says otherwise
/// (SPEC §185.4).
const DEFAULT_WAIT_FOR_READERS: Duration = Duration::from_secs(5);

/// How long after a checkpoint asked readers to let go in vain the next
/// one asks again (SPEC §189): a reader that doesn't let go slows the
/// writer's commits by `LET_GO_WAIT` at most once in this time.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

/// How long after a checkpoint waited at the gate in vain the next one
/// waits there again (SPEC §185.4): until then, a due checkpoint only
/// tries, so that a reader that keeps its snapshot slows the writer's
/// commits by `checkpoint_wait` at most once in this time.
const GATE_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// How a checkpoint goes about readers in other processes (SPEC §185.4).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Turn {
    /// One a commit found due: tried at once, or through the gate after
    /// one was left for a reader; left again, quietly, if a reader stays.
    Due,
    /// `Database::checkpoint`, or the last handle's: through the gate at
    /// once; if a reader stays, left, and said so with `WouldBlock`.
    Asked,
    /// Whoever calls holds the readers' lock already: `compact`.
    Held,
}

/// The error of a checkpoint asked for, that a reader in another
/// process kept out (SPEC §185.4).
fn readers_kept_the_checkpoint_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "a reader in another process holds a snapshot: the pages wait in the WAL, and a later \
         checkpoint writes them back",
    )
}

/// The error of an open that has to write the file, and that readers in
/// other processes kept out for `OpenOptions::wait_for_readers` (SPEC
/// §185.4).
fn readers_kept_the_open_out() -> crate::Error {
    std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "the database has to be written as it opens, to recover what its WAL holds or to \
         stamp its format, and another process is reading it: try again once it is done",
    )
    .into()
}

/// The readers' lock, exclusively, through the gate, for an open that
/// writes the file: `held` once had, so it is taken once. The readers
/// are asked to let go (SPEC §189): an application that starts goes
/// before a tool that looks.
fn readers_gone(
    locks: &WriterLocks,
    held: &mut Option<Exclusive>,
    bound: Duration,
) -> crate::Result<()> {
    if held.is_none() {
        *held = Some(
            locks
                .readers_asked(bound)?
                .ok_or_else(readers_kept_the_open_out)?,
        );
    }
    Ok(())
}

impl Writer {
    /// The soonest moment a live query or aggregate against the clock
    /// can change with nothing written (SPEC §204): `None` where none
    /// compares with it.
    fn soonest(&self) -> Option<crate::DateTime> {
        (self.watchers.iter().filter_map(live::Watcher::due))
            .chain(
                self.aggregates
                    .iter()
                    .filter_map(live::AggregateWatcher::due),
            )
            .min()
    }

    /// Sends a commit's changes to every subscriber, dropping those
    /// whose `Changes` is gone. Nothing for a batch whose writes left
    /// every document as it was.
    fn report(&mut self, changes: Vec<changes::Change>) {
        if changes.is_empty() {
            return;
        }
        let commit = changes::Commit { changes };
        self.subscribers
            .retain(|subscriber| subscriber.send(commit.clone()).is_ok());
    }

    /// The WAL, for tests that look at it or make it fail.
    #[cfg(test)]
    pub(crate) fn wal(&mut self) -> &mut WalDurability {
        wal(&mut self.durability)
    }

    /// `Database::checkpoint`: the pages to the file, then the WAL
    /// emptied — only after they're durably in the file. If the WAL can't
    /// be emptied, its records are written back once more at the next
    /// open: harmless, page images are idempotent. One cut whose flush
    /// failed is empty all the same, and logged after as such (SPEC
    /// §128). Beside the readers in this process (`Pages::checkpoint`);
    /// left for later beside a reader in another one, as `turn` says
    /// (SPEC §185.4).
    fn checkpoint(&mut self, turn: Turn) -> std::io::Result<()> {
        let _readers = match self.readers_turn(turn)? {
            Some(readers) => readers,
            None => return self.skip(turn),
        };
        let live = self.live();
        self.store.checkpoint_beside(&live)?;
        let _ = wal(&mut self.durability).checkpoint();
        self.through_gate = false;
        Ok(())
    }

    /// The readers' lock for a checkpoint (SPEC §185.4): `Some` to go
    /// on, holding it if it was taken here; `None` where a reader in
    /// another process kept it.
    fn readers_turn(&mut self, turn: Turn) -> std::io::Result<Option<Option<Exclusive>>> {
        let Some(locks) = &self.locks else {
            return Ok(Some(None));
        };
        let gate_again = self
            .gate_waited
            .is_none_or(|at| at.elapsed() >= GATE_AGAIN_AFTER);
        let ask_again = self
            .asked_in_vain
            .is_none_or(|at| at.elapsed() >= ASK_AGAIN_AFTER);
        let over = wal(&mut self.durability).len() >= self.let_go_wal_bytes;
        let readers = match turn {
            Turn::Held => return Ok(Some(None)),
            Turn::Due if over && ask_again => {
                // Past the second limit: the readers asked to let go
                // (SPEC §189), waiting long enough for their watchers.
                self.skipped.asked.fetch_add(1, Ordering::Relaxed);
                let bound = self.checkpoint_wait.max(LET_GO_WAIT);
                let readers = locks.readers_asked(bound)?;
                self.asked_in_vain = readers.is_none().then(Instant::now);
                readers
            }
            Turn::Due if !(self.through_gate && gate_again) => {
                let readers = locks.try_readers()?;
                self.through_gate |= readers.is_none();
                readers
            }
            Turn::Due | Turn::Asked => {
                let readers = locks.readers_through_gate(self.checkpoint_wait)?;
                self.gate_waited = readers.is_none().then(Instant::now);
                readers
            }
        };
        Ok(readers.map(Some))
    }

    /// A checkpoint left for a reader in another process: counted, with
    /// the WAL it left (SPEC §185.5); an error where it was asked for.
    fn skip(&mut self, turn: Turn) -> std::io::Result<()> {
        let wal_len = wal(&mut self.durability).len();
        self.skipped.checkpoints.fetch_add(1, Ordering::Relaxed);
        self.skipped
            .largest_wal
            .fetch_max(wal_len, Ordering::Relaxed);
        match turn {
            Turn::Asked => Err(readers_kept_the_checkpoint_out()),
            _ => Ok(()),
        }
    }

    /// The commits of the snapshots still open among those replaced,
    /// ascending: what the pages have to keep older versions for (SPEC
    /// §80). Those that have ended are forgotten here. One that ends
    /// just now may still be counted, which keeps a version a little
    /// longer; none can open that isn't counted, since a snapshot is
    /// only ever taken from `Shared::current`.
    fn live(&mut self) -> Vec<u64> {
        self.past.retain(|snapshot| snapshot.strong_count() > 0);
        // Not those the memory limit has ended (SPEC §83): still held,
        // maybe, but of no more use, and nothing is kept for them.
        let ended_before = self.store.pages.ended_before();
        let open = self.past.iter().filter_map(Weak::upgrade);
        open.map(|snapshot| snapshot.commit.seq())
            .filter(|&seq| seq >= ended_before)
            .collect()
    }
}

/// The writer's WAL. Only a read-only open has none, and `Database::write`
/// refuses that one before a batch or a checkpoint gets here (SPEC §88).
fn wal(durability: &mut Option<WalDurability>) -> &mut WalDurability {
    durability
        .as_mut()
        .expect("a read-only database is never written to")
}

/// The last handle gone: what's committed goes to the main file, so it's
/// complete without its WAL. Best effort — if it fails, the next open
/// recovers the same pages from the WAL.
impl Drop for Shared {
    fn drop(&mut self) {
        if !*self.poisoned.get_mut()
            && let Ok(writer) = self.writer.get_mut()
            // Read-only (SPEC §88): what's in memory stays there.
            && writer.durability.is_some()
        {
            // Beside a reader in another process, the WAL is left as it
            // is, for the next open to write back (SPEC §185.4).
            let _ = writer.checkpoint(Turn::Asked);
        }
    }
}

impl Database {
    /// The longest collection name, in UTF-8 bytes (SPEC §22.3).
    pub const MAX_COLLECTION_NAME_LEN: usize = crate::catalog::MAX_COLLECTION_NAME_LEN;

    /// The longest indexed field name, in UTF-8 bytes (SPEC §28).
    pub const MAX_FIELD_NAME_LEN: usize = crate::catalog::MAX_FIELD_NAME_LEN;

    /// The most fields one compound index may have (SPEC §43).
    pub const MAX_COMPOUND_FIELDS: usize = crate::index::key::MAX_COMPOUND_FIELDS;

    /// Opens the file, then recovers: if a prior run logged a batch and
    /// crashed before checkpointing it (see `durability::WalDurability`),
    /// its page images are still in the WAL. They're written back to the
    /// main file before anything — including `Catalog::load` — reads it,
    /// which is what makes the durability promise real rather than just
    /// "nothing crashes while it's running."
    ///
    /// On a fresh file, `Catalog::load` bootstraps the catalog page. That
    /// runs through the same stage/log/write-back path as any batch, so a
    /// crash mid-bootstrap leaves either an empty file (fresh again next
    /// time) or a WAL record that completes it — never a file with a
    /// header but no catalog page.
    ///
    /// The writer's lock is taken first (`<path>.writer`, SPEC §185.6),
    /// so a second `open` of a database in use fails before it reads
    /// anything — not even the WAL, which the running instance may be
    /// halfway through writing. To share one database within a process,
    /// clone the handle instead of opening it again. Read-only opens in
    /// other processes may read beside it (`OpenOptions::read_only`).
    ///
    /// `path` may be a symlink: it is followed to the file it names, and
    /// the WAL is that file's, beside it, whichever name opened it (SPEC
    /// §127). A hard link to the file is not supported: the WAL is named
    /// after the path, and a second name for the file finds another WAL.
    ///
    /// # Errors
    /// How an open fails says why, for a program to match on (SPEC §92):
    /// - `Error::Format`: the file, or the WAL beside it, is not one this
    ///   build can read at all — another program's file, or a format it
    ///   doesn't read. Nothing was changed.
    /// - `Error::Io` of kind `WouldBlock`: another open that writes holds
    ///   the file, in this process or another one; or a read-only open of
    ///   a file at format 16 holds it; or the open has to write the file
    ///   and readers stayed longer than `OpenOptions::wait_for_readers`
    ///   (SPEC §185.4). On Unix, also for a moment after
    ///   the last handle was dropped, if another thread of this process
    ///   was starting a process then: the child holds a copy of the file,
    ///   and its lock, until its exec (SPEC §98). Keep or clone the
    ///   handle instead of reopening; where an application does reopen
    ///   while it starts processes, a brief retry tells that moment from
    ///   a real holder.
    /// - `Error::Io` of kind `InvalidData`: the file is trunkdb's but
    ///   damaged; the message says where.
    /// - `Error::Io` of kind `InvalidInput`: `path` is a symlink that
    ///   leads to itself, or through more than 40 links.
    /// - `Error::Io` of other kinds: the file system's, such as
    ///   `PermissionDenied`, or `NotFound` for a read-only open.
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        Self::open_with(path, OpenOptions::default())
    }

    /// `open`, with `options`: how much of the file to keep in memory,
    /// for now (SPEC §50).
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("app.trunkdb");
    /// use trunkdb::{Database, OpenOptions};
    ///
    /// let db = Database::open_with(&path, OpenOptions::default().cache_size(256 << 20))?;
    /// # Ok::<(), trunkdb::Error>(())
    /// ```
    pub fn open_with(path: impl AsRef<Path>, options: OpenOptions) -> crate::Result<Self> {
        // Before anything is opened: the WAL and the compaction's file are
        // named after it (SPEC §127).
        let path = &followed(path.as_ref())?;
        if options.read_only {
            return Self::open_read_only(path, options);
        }
        // The writer's lock first (SPEC §185.6): a second writer is
        // refused before it touches the database file. Then the file,
        // exclusively, as before 17: an older release is kept out, and a
        // reader of a file still at 16, which holds the file itself, keeps
        // this open out. Then the other two lock files.
        let writer_lock = WriterLocks::writer(path)?;
        let mut store = FileStore::open_before_recovery(path)?;
        let locks = WriterLocks::new(writer_lock, path)?;
        store.set_cache_size(options.cache_size);
        store.set_snapshot_memory(options.snapshot_memory);
        let (mut durability, pending) = WalDurability::open(path)?;
        // Before a page is written: a WAL of another file, or of another
        // copy of this one, is refused (SPEC §183).
        belongs(&store, &pending, path)?;
        let recovered = crate::Recovered::of(&pending, false);
        // Taken before the first write of the file, and held to the end
        // of the open: readers in other processes read the file and the
        // WAL as they are, so neither changes beneath them (SPEC §185.4).
        // A WAL with only a torn tail is cut without it: no reader read
        // anything from it.
        let mut readers = None;
        if !pending.is_empty() {
            readers_gone(&locks, &mut readers, options.wait_for_readers)?;
            store.restore_pages(&pending)?;
        }
        // After recovery, which rewrites a header a crash tore (SPEC
        // §40.4); a damaged one without a batch to restore is real damage.
        store.check_header()?;
        // Always, not just after a restore: a WAL whose only content is a
        // torn tail (a crash mid-`log`) yields nothing pending, but the
        // next batch must not be appended after that garbage.
        durability.checkpoint()?;

        let catalog = Self::load_catalog(&mut store)?;
        if store.dirty_pages().next().is_none() {
            store.rollback(); // an existing file: nothing was bootstrapped
        } else {
            // A fresh file's catalog, an old file's keys, or its format
            // stamped: written to the file, so not beneath a reader.
            if let Err(e) = readers_gone(&locks, &mut readers, options.wait_for_readers) {
                store.rollback();
                return Err(e);
            }
            // The WAL was just emptied: this batch starts a session
            // (SPEC §183).
            let binding = match store.start_session() {
                Ok(binding) => binding,
                Err(e) => {
                    store.rollback();
                    return Err(e.into());
                }
            };
            durability.bind(binding);
            let pages: Vec<(PageId, &[u8])> = store.dirty_pages().collect();
            // No retry or poisoning here, unlike `write_batch`: a failure
            // fails `open` itself, and the next `open` recovers from the WAL.
            durability.log(&pages)?;
            drop(pages);
            store.write_back()?;
            durability.checkpoint()?;
        }
        drop(readers);
        // Step 4 of SPEC §185.6: the file let go of, so readers on
        // Windows can read it; the lock files say who may from here.
        store.unlock_file()?;
        Ok(Self::from_parts(
            store,
            Some(locks),
            Some(durability),
            catalog,
            options,
            path,
            recovered,
            None,
        ))
    }

    /// `open_with` for `OpenOptions::read_only` (SPEC §88, §185.6): by
    /// the lock files, beside a writer, for a file from format 17 on whose
    /// lock files are there or can be made; else as §88 has it, holding
    /// the file shared. Having the file, it looks again: a writer that
    /// came in between has stamped the file and made the lock files first, and
    /// the open lets go and goes by them, at most once.
    fn open_read_only(path: &Path, options: OpenOptions) -> crate::Result<Self> {
        let mut looked_again = false;
        loop {
            if FileStore::peek_format(path)?.is_some_and(|f| f >= crate::storage::LOCK_FILES_FORMAT)
                && let Some(locks) = ReaderLocks::open(path)?
            {
                let side = ReaderSide {
                    path: path.to_path_buf(),
                    locks,
                    cache_size: options.cache_size,
                    snapshot_memory: options.snapshot_memory,
                    kept: Mutex::new(None),
                };
                // The first snapshot, to fail the open on what fails it,
                // and for what needs none; its share of the lock let go.
                let (store, catalog, recovered) = side.build()?;
                return Ok(Self::from_parts(
                    store,
                    None,
                    None,
                    catalog,
                    options,
                    path,
                    recovered,
                    Some(side),
                ));
            }
            let store = FileStore::open_read_only(path)?;
            if !looked_again
                && store.opened_format() >= crate::storage::LOCK_FILES_FORMAT
                && ReaderLocks::open(path)?.is_some()
            {
                looked_again = true;
                continue;
            }
            let (store, catalog, recovered, _) = read_only_state(store, &options, path)?;
            return Ok(Self::from_parts(
                store, None, None, catalog, options, path, recovered, None,
            ));
        }
    }

    /// The catalog, loaded in a batch begun here and left staged: on a
    /// fresh file it bootstraps the catalog page, and on an old one it
    /// makes sure every document is an object (SPEC §95), keys the ids
    /// and binary values its indexes lack (SPEC §62, §166), and stamps
    /// the current format. A read-only store keeps the file's: what it
    /// reports (`file_info`) is what the file says, though its reads see
    /// the indexes keyed (SPEC §166.3).
    /// Rolled back on error.
    fn load_catalog(store: &mut FileStore) -> crate::Result<Catalog> {
        store.begin();
        let loaded = Catalog::load(store)
            .map_err(crate::Error::from)
            .and_then(|catalog| {
                // Read before anything stamps the header, which §62 may.
                let format = store.format_version()?;
                crate::collection::only_objects_in_old_file(&catalog, store, format)?;
                crate::collection::rekey_old_indexes(&catalog, store)?;
                store.stamp_format_version()?;
                Ok(catalog)
            });
        if loaded.is_err() {
            store.rollback();
        }
        loaded
    }

    /// The handle, on a store recovered and loaded with `catalog`, all of
    /// it committed; `locks` and `durability` are `None` for a read-only
    /// open, and `beside` is `Some` for one beside a writer.
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        store: FileStore,
        locks: Option<WriterLocks>,
        durability: Option<WalDurability>,
        catalog: Catalog,
        options: OpenOptions,
        path: &Path,
        recovered: Option<crate::Recovered>,
        beside: Option<ReaderSide>,
    ) -> Self {
        let current = Revision::new(store.last_commit(), catalog);
        let skipped = Arc::new(Skipped::default());
        // Saturating: a `checkpoint_pages` past 2^50 would overflow, and
        // wrap to a limit of next to nothing (SPEC §89).
        let checkpoint_wal_bytes = options.checkpoint_wal_bytes.unwrap_or(
            (options.checkpoint_pages as u64).saturating_mul(2 * crate::storage::PAGE_SIZE as u64),
        );
        let let_go_wal_bytes = match options.let_go_wal_bytes {
            Some(0) => u64::MAX,
            Some(bytes) => bytes,
            None => checkpoint_wal_bytes.saturating_mul(4),
        };
        let mode = match (&durability, &beside) {
            (Some(_), _) => crate::OpenMode::Writer,
            (None, Some(_)) => crate::OpenMode::ReadOnlyBesideWriter,
            (None, None) => crate::OpenMode::ReadOnlyAlone,
        };
        let settings = crate::OpenSettings {
            cache_size: options.cache_size,
            checkpoint_pages: options.checkpoint_pages,
            checkpoint_wal_bytes,
            snapshot_memory: options.snapshot_memory,
            checkpoint_wait: options.checkpoint_wait,
            wait_for_readers: options.wait_for_readers,
            let_go_wal_bytes: (let_go_wal_bytes != u64::MAX).then_some(let_go_wal_bytes),
            watch_every: options.watch_every,
            clock_every: options.clock_every,
        };
        let turns = Arc::new(Turns::default());
        Self {
            _handles: Some(Arc::new(Handles {
                turns: turns.clone(),
            })),
            inner: Arc::new(Shared {
                pages: store.pages.clone(),
                current: ShardedLock::new(current),
                gate: ShardedLock::new(()),
                writer: Mutex::new(Writer {
                    store,
                    durability,
                    checkpoint_pages: options.checkpoint_pages,
                    checkpoint_wal_bytes,
                    locks,
                    checkpoint_wait: options.checkpoint_wait,
                    let_go_wal_bytes,
                    through_gate: false,
                    gate_waited: None,
                    asked_in_vain: None,
                    skipped: skipped.clone(),
                    past: Vec::new(),
                    subscribers: Vec::new(),
                    watchers: Vec::new(),
                    aggregates: Vec::new(),
                    watch_every: options.watch_every,
                    watching: false,
                    watched: None,
                    clock_every: options.clock_every,
                    clocking: false,
                    clock_wakes: None,
                    #[cfg(test)]
                    after_log: None,
                }),
                poisoned: AtomicBool::new(false),
                id_gen: UuidV7Generator,
                txn: GlobalLockTxnManager::default(),
                wal_path: durability::wal_path(path),
                scratch_path: crate::storage::scratch_path(path),
                recovered,
                beside,
                skipped,
                bell: Arc::default(),
                turns,
                path: path.to_path_buf(),
                mode,
                settings,
            }),
        }
    }

    pub(crate) fn wal_path(&self) -> &Path {
        &self.inner.wal_path
    }

    /// The file this database works on: the path given to the open, its
    /// symlinks followed to the file they lead to (SPEC §127, §208).
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Whether this database refuses writes: opened with
    /// `OpenOptions::read_only` (SPEC §88, §187, §208).
    pub fn is_read_only(&self) -> bool {
        self.inner.mode.is_read_only()
    }

    /// What this database says about itself (SPEC §208): the file it
    /// works on and its WAL, how it was opened, whether a failed write
    /// has stopped it, and the options it was opened with. All but
    /// `poisoned` are as they were at the open.
    pub fn open_info(&self) -> crate::OpenInfo {
        crate::OpenInfo {
            path: self.inner.path.clone(),
            wal_path: self.inner.wal_path.clone(),
            mode: self.inner.mode,
            poisoned: self.inner.poisoned.load(Ordering::Relaxed),
            options: self.inner.settings.clone(),
        }
    }

    pub(crate) fn scratch_path(&self) -> &Path {
        &self.inner.scratch_path
    }

    pub(crate) fn recovered(&self) -> Option<crate::Recovered> {
        self.inner.recovered.clone()
    }

    /// The collection `name`, its documents read and written as `T` —
    /// `Document` for any of them. A handle only: nothing is read here, and
    /// a collection that doesn't exist yet appears with its first write.
    pub fn collection<T>(&self, name: &str) -> Collection<T> {
        Collection::new(self.clone(), name)
    }

    /// Deletes the collection `name` — its documents, its indexes, its
    /// catalog entry — and frees all of their pages for reuse, in one
    /// atomic batch (SPEC §37). `false` if there was no such collection.
    /// `Collection` handles for it stay usable: the next write creates
    /// it again, empty.
    pub fn drop_collection(&self, name: &str) -> crate::Result<bool> {
        self.transact(|catalog, store| {
            let Some(meta) = catalog.get(name).copied() else {
                return Ok(false);
            };
            let primary = BTreeIndex::new(meta.index_root);
            let locs: Vec<_> = primary
                .scan(store)?
                .into_iter()
                .map(|(_key, loc)| loc)
                .collect();
            data::free_collection_pages(store, meta.current_data_page, locs)?;
            let (_meta, indexes) = catalog
                .drop_collection(store, name)?
                .expect("it was just there");
            primary.free_all(store)?;
            for index in indexes {
                BTreeIndex::new(index.root).free_all(store)?;
            }
            catalog.dropped(name);
            Ok(true)
        })
    }

    /// A subscription to what each commit changes (SPEC §135): a
    /// `Commit` for every batch committed from here on, with the
    /// documents it inserted, updated or deleted and the collections it
    /// dropped, sent once the batch is durable and new reads see it.
    /// See [`Changes`].
    ///
    /// It waits for a batch being committed to finish, so the first
    /// report is of the first batch after. A database opened read-only
    /// commits nothing, so reports nothing; beside a writer in another
    /// process neither, as the WAL doesn't say which documents a commit
    /// changed (SPEC §195), where a live query does. `Err(Error::Poisoned)` as
    /// for any other call.
    pub fn subscribe(&self) -> crate::Result<Changes> {
        let mut writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| crate::Error::Poisoned)?;
        if self.inner.poisoned.load(Ordering::Relaxed) {
            return Err(crate::Error::Poisoned);
        }
        let (sender, receiver) = mpsc::channel();
        writer.subscribers.push(sender);
        Ok(Changes::new(receiver))
    }

    /// `Collection::watch` (SPEC §138): under the writer's lock, so no
    /// commit falls between the first read and the first commit checked.
    pub(crate) fn watch<T>(
        &self,
        collection: &str,
        filter: Filter,
        convert: fn(Document) -> crate::Result<T>,
    ) -> crate::Result<LiveQuery<T>> {
        if let Some(reason) = live::refused(&filter) {
            return Err(crate::Error::NotLive { reason });
        }
        crate::query::refuse_against_now(&filter.conditions)?;
        let mut writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| crate::Error::Poisoned)?;
        if self.inner.poisoned.load(Ordering::Relaxed) {
            return Err(crate::Error::Poisoned);
        }
        let (sender, receiver) = mpsc::channel();
        // Against the clock, read once, the time kept (SPEC §204, §205).
        let read_at = filter.has_now().then(crate::DateTime::now);
        let watcher = match &self.inner.beside {
            None => {
                let first = live::first_read(&filter);
                let first = match read_at {
                    Some(now) => first.now_is(now),
                    None => first,
                };
                let now = Collection::<Document>::new(self.clone(), collection)
                    .matches_with_ids(&first)?;
                let mut watcher =
                    live::Watcher::start(collection.to_string(), filter, now, sender, read_at)?;
                if read_at.is_some() {
                    let current = self.current();
                    watcher.schedule(&current.reading(&self.inner.pages), writer.clock_every)?;
                }
                watcher
            }
            // Beside a writer in another process, read again as it
            // commits, and as time passes (SPEC §195, §205): the first
            // matches whole, to compare, the hint steering this read as
            // it does the first anywhere.
            Some(side) => {
                let current = side.snapshot()?;
                let at = current.reading(&self.inner.pages);
                let first = Filter {
                    hint: filter.hint.clone(),
                    ..live::whole_read(&filter)
                };
                let first = match read_at {
                    Some(now) => first.now_is(now),
                    None => first,
                };
                let now = crate::collection::find_at(&at, collection, &first)?;
                let seen = live::seen(&now);
                let mut watcher =
                    live::Watcher::start(collection.to_string(), filter, now, sender, read_at)?
                        .polled(seen);
                watcher.schedule(&at, writer.clock_every)?;
                watcher
            }
        };
        self.watch_beside(&mut writer)?;
        let due = watcher.due();
        writer.watchers.push(watcher);
        self.keep_time(&mut writer, due)?;
        Ok(LiveQuery::new(receiver, convert))
    }

    /// `Collection::watch_aggregate` (SPEC §139): under the writer's
    /// lock, as `watch`.
    pub(crate) fn watch_aggregate<R>(
        &self,
        collection: &str,
        filter: Filter,
        aggregate: &Aggregate,
        convert: fn(Document) -> crate::Result<R>,
    ) -> crate::Result<LiveAggregate<R>> {
        crate::query::refuse_against_now(&filter.conditions)?;
        let mut writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| crate::Error::Poisoned)?;
        if self.inner.poisoned.load(Ordering::Relaxed) {
            return Err(crate::Error::Poisoned);
        }
        // Beside a writer in another process, the database as it is now,
        // not as the open found it (SPEC §185).
        let current = match &self.inner.beside {
            Some(side) => side.snapshot()?,
            None => self.current(),
        };
        let (watcher, receiver) = live::AggregateWatcher::start(
            &current.reading(&self.inner.pages),
            collection,
            filter,
            aggregate.clone(),
            writer.clock_every,
        )?;
        self.watch_beside(&mut writer)?;
        let due = watcher.due();
        writer.aggregates.push(watcher);
        self.keep_time(&mut writer, due)?;
        Ok(LiveAggregate::new(receiver, convert))
    }

    /// A read-only open beside a writer (SPEC §195): starts the thread
    /// that reads its live queries and aggregates again, unless it runs.
    /// It holds the database weakly, and ends with it, or at the first
    /// look that finds none left. Nothing for any other open, whose
    /// commits say what changed.
    fn watch_beside(&self, writer: &mut Writer) -> crate::Result<()> {
        if self.inner.beside.is_none() || writer.watching {
            return Ok(());
        }
        let shared = Arc::downgrade(&self.inner);
        let turns = self.inner.turns.clone();
        let every = writer.watch_every;
        std::thread::Builder::new()
            .name("trunkdb-live".to_string())
            .spawn(move || {
                loop {
                    std::thread::sleep(every);
                    let Some(db) = turns.begin(&shared) else {
                        return;
                    };
                    let looking = db.look();
                    turns.end(db);
                    if !looking {
                        return;
                    }
                }
            })?;
        writer.watching = true;
        Ok(())
    }

    /// Where a live query or aggregate compares with the clock, its
    /// moment `due` (SPEC §204): starts the thread that reads them again
    /// as time passes, unless it runs, or wakes it where `due` is sooner
    /// than it would wake. It holds the database weakly, and ends with
    /// it, or once it finds none left. A read-only open with no writer
    /// has it too (SPEC §205); one beside a writer, whose look keeps
    /// time, doesn't.
    fn keep_time(&self, writer: &mut Writer, due: Option<crate::DateTime>) -> crate::Result<()> {
        // Beside a writer, the look keeps time (SPEC §205).
        let Some(due) = due.filter(|_| self.inner.beside.is_none()) else {
            return Ok(());
        };
        if writer.clocking {
            if writer.clock_wakes.is_none_or(|wakes| due < wakes) {
                self.inner.bell.ring();
            }
            return Ok(());
        }
        let shared = Arc::downgrade(&self.inner);
        let turns = self.inner.turns.clone();
        let bell = self.inner.bell.clone();
        std::thread::Builder::new()
            .name("trunkdb-clock".to_string())
            .spawn(move || {
                loop {
                    let Some(db) = turns.begin(&shared) else {
                        return;
                    };
                    let wait = db.tick();
                    turns.end(db);
                    let Some(wait) = wait else {
                        return;
                    };
                    bell.sleep(wait);
                }
            })?;
        writer.clocking = true;
        Ok(())
    }

    /// One turn of `keep_time`'s thread: each live query and aggregate
    /// whose moment has come read again, under the writer's lock, so in
    /// order with the commits. How long to sleep until the next; `None`,
    /// the thread to end, once none compares with the clock.
    fn tick(&self) -> Option<Duration> {
        let Ok(mut writer) = self.inner.writer.lock() else {
            return None;
        };
        let writer = &mut *writer;
        let now = crate::DateTime::now();
        let current = self.current();
        let at = current.reading(&self.inner.pages);
        live::tick(
            &mut writer.watchers,
            &mut writer.aggregates,
            &at,
            now,
            writer.clock_every,
        );
        let Some(soonest) = writer.soonest() else {
            writer.clocking = false;
            writer.clock_wakes = None;
            return None;
        };
        let wait = soonest
            .since(now)
            .clamp(CLOCK_SLEEPS_AT_LEAST, CLOCK_SLEEPS_AT_MOST);
        writer.clock_wakes = Some(now.forward(wait));
        Some(wait)
    }

    /// One look of `watch_beside`'s thread: where the writer committed
    /// since the last, each live query and aggregate read again, and what
    /// changed reported; else each against the clock whose moment has
    /// come (SPEC §205). `false`, the thread to end, once none is left.
    fn look(&self) -> bool {
        let Some(side) = &self.inner.beside else {
            return false;
        };
        let Ok(mut writer) = self.inner.writer.lock() else {
            return false;
        };
        let writer = &mut *writer;
        if writer.watchers.is_empty() && writer.aggregates.is_empty() {
            writer.watching = false;
            writer.watched = None;
            return false;
        }
        let current = match side.snapshot() {
            Ok(current) => current,
            // Let go when asked, or a writer's open at work: the next
            // look reads again.
            Err(crate::Error::SnapshotTooOld) => return true,
            Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(e) => {
                live::end_all(&mut writer.watchers, &mut writer.aggregates, &e);
                return true;
            }
        };
        let watched = current.watched();
        let committed = !(writer.watched.as_ref()).is_some_and(|last| last.is(&watched));
        // Against the clock, the time read once for the look (SPEC §205).
        let now = writer.soonest().map(|_| crate::DateTime::now());
        let due = now.is_some_and(|now| live::any_due(&writer.watchers, &writer.aggregates, now));
        if !committed && !due {
            return true;
        }
        let at = current.reading(&self.inner.pages);
        let every = writer.clock_every;
        if live::poll(
            &mut writer.watchers,
            &mut writer.aggregates,
            &at,
            now,
            every,
            committed,
        ) {
            writer.watched = Some(watched);
        }
        true
    }

    /// Starts a typed, atomic multi-op write — see `Batch`.
    pub fn batch(&self) -> Batch {
        Batch::new(self.clone())
    }

    pub(crate) fn id_gen(&self) -> &UuidV7Generator {
        &self.inner.id_gen
    }

    /// Whether `self` and `other` are handles to the same open database.
    pub(crate) fn same_as(&self, other: &Database) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Whether the database refuses every call until it's reopened:
    /// a failed write has left a batch's fate unknown (see `transact`),
    /// or a thread panicked in the middle of a batch, which poisons the
    /// writer's lock and may have left the store staging (SPEC §27.3).
    /// The committed state a reader sees is whole even then; reads are
    /// refused all the same, as they always were.
    fn is_poisoned(&self) -> bool {
        self.inner.poisoned.load(Ordering::Relaxed) || self.inner.writer.is_poisoned()
    }

    /// Access for a read: the last commit, taken now and kept for as
    /// long as the guard lives (SPEC §80). It waits for nothing but a
    /// `compact`: commits go on beside it, and it goes on reading its own
    /// commit. `Err(Error::Poisoned)` as `is_poisoned` says. Every public
    /// entry point goes through this or `write`.
    ///
    /// What comes back is that commit and nothing else (SPEC §78): a
    /// read can't reach the store, where a batch may be staged.
    pub(crate) fn read(&self) -> crate::Result<ReadGuard<'_>> {
        if self.is_poisoned() {
            return Err(crate::Error::Poisoned);
        }
        if let Some(side) = &self.inner.beside {
            return Ok(ReadGuard {
                pages: &self.inner.pages,
                snapshot: side.snapshot()?,
                _gate: None,
            });
        }
        let gate = self.inner.gate.read().map_err(|_| crate::Error::Poisoned)?;
        Ok(ReadGuard {
            pages: &self.inner.pages,
            snapshot: self.current(),
            _gate: Some(gate),
        })
    }

    /// Access for a read of `kept`, a commit somebody keeps (`pin`): the
    /// same commit every time, whatever has been committed since (SPEC
    /// §82). It waits for nothing. Poisoned as for `read`.
    pub(crate) fn read_at(&self, kept: &Revision) -> crate::Result<ReadGuard<'_>> {
        if self.is_poisoned() {
            return Err(crate::Error::Poisoned);
        }
        // Ended by the memory limit (SPEC §83): said here, before a read
        // that needs no page, or only the catalog, goes through.
        // Or by a writer that asked readers in other processes to let go
        // (SPEC §189).
        let pages = kept.pages(&self.inner.pages);
        if kept.0.commit.seq() < pages.ended_before() || pages.let_go() {
            return Err(crate::Error::SnapshotTooOld);
        }
        Ok(ReadGuard {
            pages: &self.inner.pages,
            snapshot: kept.clone(),
            _gate: None,
        })
    }

    /// The last commit, to keep (SPEC §82): for a `Snapshot`, or a
    /// cursor. For as long as it, or a clone of it, is around, the pages
    /// keep the versions it reads, and `compact` is refused. Taken under
    /// the gate, so a `compact` that has found no snapshot kept doesn't
    /// get one before it has committed. Poisoned as for `read`.
    pub(crate) fn pin(&self) -> crate::Result<Revision> {
        if self.is_poisoned() {
            return Err(crate::Error::Poisoned);
        }
        if let Some(side) = &self.inner.beside {
            return side.snapshot();
        }
        let _gate = self.inner.gate.read().map_err(|_| crate::Error::Poisoned)?;
        Ok(self.current())
    }

    /// Access for a write batch, one at a time; poisoned as for `read`.
    /// Readers go on. `Err(Error::ReadOnly)` on a database opened
    /// read-only (SPEC §88), before anything else: every write, and
    /// `checkpoint`, comes through here.
    fn write(&self) -> crate::Result<MutexGuard<'_, Writer>> {
        let writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| crate::Error::Poisoned)?;
        if writer.durability.is_none() {
            return Err(crate::Error::ReadOnly);
        }
        if self.inner.poisoned.load(Ordering::Relaxed) {
            return Err(crate::Error::Poisoned);
        }
        Ok(writer)
    }

    /// Applies every op in `ops` as one atomic, durable unit. Ops may name
    /// different collections (each `WriteOp` carries its own) — that's the
    /// actual point: a multi-entity update (SPEC §4.4) needs exactly
    /// this, which a sequence of separate `Collection::insert`/`update`/
    /// `delete` calls can't give you, since each of those is its own batch.
    /// The engine under `Batch`, `upsert` and import; outside the crate,
    /// `Batch` is the way in (SPEC §60).
    pub(crate) fn write_batch(&self, ops: Vec<WriteOp>) -> crate::Result<()> {
        if ops.is_empty() {
            drop(self.write()?); // still reports a poisoned database
            return Ok(());
        }
        self.transact(|catalog, store| {
            self.inner
                .txn
                .apply_batch(ops, &mut |op| apply_write_op(catalog, store, &op))
        })
    }

    /// Runs `apply` — any change to the catalog and the pages — as one
    /// atomic, durable unit, one batch at a time. `write_batch` is one
    /// use; building or dropping an index (SPEC §28) is another.
    ///
    /// The protocol (SPEC §19.3, §79, §80), all of it under the writer's
    /// lock, with the reads going on beside it:
    /// 1. **stage** — `FileStore::begin`; every page write from here on
    ///    stays in memory, the writer's alone.
    /// 2. **apply**, to the staged pages and a catalog of the batch's
    ///    own. On error: drop both, and return the error — nothing of it
    ///    ever reached the file or a reader, so there's nothing to undo.
    /// 3. **log** every changed page to the WAL as one record, `fsync` —
    ///    the one flush a commit waits for (SPEC §51).
    /// 4. **publish**: the pages become the newest committed ones, read
    ///    from memory, and with the batch's catalog the snapshot new
    ///    reads get (SPEC §78). It takes as long as putting the pages
    ///    into a map, and waits for no read: the reads under way keep
    ///    their snapshot, and the pages as they were stay in memory for
    ///    them. The main file isn't touched.
    /// 5. **checkpoint**, once `OpenOptions::checkpoint_pages` or more are
    ///    waiting (default 1,000) or the WAL has reached
    ///    `OpenOptions::checkpoint_wal_bytes` (SPEC §76): write them back
    ///    to the main file, `fsync`, truncate the WAL.
    ///
    /// A batch that replaces the whole file (`compact`) is the exception:
    /// it waits for the reads under way before 3, lets none begin until
    /// after 4, and fails with `Error::SnapshotOpen` if a snapshot is
    /// kept open beyond a read (SPEC §80.5).
    ///
    /// A crash before 3 completes leaves the state before; a crash after
    /// it leaves complete WAL records that `open` writes back, giving the
    /// state after. Never anything in between.
    /// `apply` run as `transact` runs it, under the writer's lock on a
    /// copy of the catalog, and rolled back whatever it returns: nothing
    /// staged is logged or written, and no one hears of it (SPEC §168.4).
    pub(crate) fn rehearse<R>(
        &self,
        apply: impl FnOnce(&mut Catalog, &mut FileStore) -> crate::Result<R>,
    ) -> crate::Result<R> {
        let mut guard = self.write()?;
        let writer = &mut *guard;
        let mut catalog = self.current().catalog().clone();
        writer.store.begin();
        let result = apply(&mut catalog, &mut writer.store);
        writer.store.rollback();
        result
    }

    pub(crate) fn transact<R>(
        &self,
        apply: impl FnOnce(&mut Catalog, &mut FileStore) -> crate::Result<R>,
    ) -> crate::Result<R> {
        let mut guard = self.write()?;
        // Reborrow the guard as a plain `&mut Writer` once, so the borrow
        // checker can see that `store` and `durability` below are
        // separate fields, each borrowable on its own.
        let writer = &mut *guard;
        // The batch's own catalog, as the staged pages are its own: the
        // snapshot's becomes this one at commit, and stays as it is if
        // the batch fails (SPEC §19.5, §78). No commit can come between
        // this and ours: we hold the writer's lock.
        let mut catalog = self.current().catalog().clone();
        if !writer.subscribers.is_empty()
            || !writer.watchers.is_empty()
            || !writer.aggregates.is_empty()
        {
            catalog.record_changes();
        }

        writer.store.begin();
        let result = match apply(&mut catalog, &mut writer.store) {
            Ok(result) => result,
            Err(e) => {
                writer.store.rollback();
                return Err(e);
            }
        };
        // Out of the catalog before it is published: what the batch did
        // is for this one report (SPEC §135).
        let changes = catalog.take_changes();

        if writer.store.staged_count() == 0 {
            // Nothing changed (e.g. an index that already existed):
            // nothing to log or write, just end staging.
            writer.store.rollback();
            return Ok(result);
        }

        // Alone, for a batch that replaces the whole file: the reads
        // under way are waited for, and none begins before the commit.
        // Before the log, so a batch refused here was never durable.
        let alone = if writer.store.replaces_all() {
            let gate = self
                .inner
                .gate
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // No read is under way now. A snapshot may still be open:
            // one that somebody keeps.
            let kept = Arc::strong_count(&self.current_locked().0) > 1;
            if kept || !writer.live().is_empty() {
                writer.store.rollback();
                return Err(crate::Error::SnapshotOpen);
            }
            // Nor a reader in another process (SPEC §185.4): refused at
            // once too, and kept out until the image is in the file.
            let readers = match writer.locks.as_ref().map(WriterLocks::try_readers) {
                None => None,
                Some(Ok(Some(readers))) => Some(readers),
                Some(Ok(None)) => {
                    writer.store.rollback();
                    return Err(crate::Error::SnapshotOpen);
                }
                Some(Err(e)) => {
                    writer.store.rollback();
                    return Err(e.into());
                }
            };
            Some((gate, readers))
        } else {
            None
        };
        let (alone, readers) = match alone {
            Some((gate, readers)) => (Some(gate), readers),
            None => (None, None),
        };

        // The first batch since the WAL was empty starts a session: the
        // header, with a new one, among its pages, and the WAL's header
        // to name the file and both sessions (SPEC §183).
        if wal(&mut writer.durability).len() == 0 {
            match writer.store.start_session() {
                Ok(binding) => wal(&mut writer.durability).bind(binding),
                Err(e) => {
                    writer.store.rollback();
                    return Err(e.into());
                }
            }
        }
        // A record's pages at a time: a compaction's image is in a file
        // (SPEC §108).
        let logged = wal(&mut writer.durability)
            .log_each(writer.store.staged_count(), writer.store.staged_pages());
        if let Err(e) = logged {
            writer.store.rollback();
            // A failed `log` may still have left a complete record behind
            // (say the write landed but the fsync failed), which the next
            // `open` would restore — for a batch this call reports as
            // failed. Cutting the log back to where it was rules that
            // out, and keeps the batches committed before it, which are
            // nowhere else on disk yet (SPEC §81); if even that fails,
            // the batch's fate is genuinely unknown.
            if wal(&mut writer.durability).undo_failed_log().is_err() {
                self.inner.poisoned.store(true, Ordering::Relaxed);
            }
            return Err(e.into());
        }

        // The batch is durable from here on: the WAL holds all its pages.
        #[cfg(test)]
        if let Some(hook) = writer.after_log.take() {
            hook();
        }
        // Before the lock, what needs none: the pages' layout checked.
        writer.store.check_staged();
        let before = {
            // New reads wait here, for as long as it takes to put the
            // pages in. A panic while it was held was a panic here, which
            // poisoned the writer's lock too: nobody gets this far.
            let mut current = self.current_locked();
            // The snapshot about to be replaced stays open if a read
            // holds it: no read can take it once it's replaced, so who
            // holds it now is everyone who ever will.
            if Arc::strong_count(&current.0) > 1 {
                writer.past.push(Arc::downgrade(&current.0));
            }
            let live = writer.live();
            writer.store.commit_beside(&live);
            let snapshot = Revision::new(writer.store.last_commit(), catalog);
            std::mem::replace(&mut *current, snapshot)
        };
        drop(alone);
        // The catalog before, if no read holds it, freed outside the lock.
        drop(before);

        // Reported now that it is durable and new reads see it, still
        // under the writer's lock, so in the order of the commits (SPEC
        // §135). A send never waits.
        if let Some(changes) = changes {
            let changes = changes.finish();
            // The live queries first, against the state this commit left
            // (SPEC §138.2): the snapshot just published, the writer's
            // lock still held, so no commit comes between.
            let live = !writer.watchers.is_empty() || !writer.aggregates.is_empty();
            if live && !changes.is_empty() {
                let current = self.current();
                let at = current.reading(&self.inner.pages);
                // One time for every comparison with the clock (SPEC §204).
                let now = writer.soonest().map(|_| crate::DateTime::now());
                let every = writer.clock_every;
                live::check(&mut writer.watchers, &changes, &at, now, every);
                live::check_aggregates(&mut writer.aggregates, &changes, &at, now, every);
                if let (Some(soonest), Some(wakes)) = (writer.soonest(), writer.clock_wakes)
                    && soonest < wakes
                {
                    self.inner.bell.ring();
                }
            }
            writer.report(changes);
        }

        // A compaction's image is written back at once, however small:
        // the file shrinks when `compact` returns (SPEC §108.3, §123.3).
        if writer.store.unwritten_pages() >= writer.checkpoint_pages
            || wal(&mut writer.durability).len() >= writer.checkpoint_wal_bytes
            || writer.store.replacement_waits()
        {
            // Not an error for this batch if it fails: it's durable, and
            // reads find its pages in memory. The next one tries again.
            let turn = match readers {
                Some(_) => Turn::Held,
                None => Turn::Due,
            };
            let _ = writer.checkpoint(turn);
        }
        drop(readers);
        Ok(result)
    }

    /// The last commit, shared: the lock is held only to take it.
    fn current(&self) -> Revision {
        self.inner
            .current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `Pages::versions_kept`, for `snapshot_info`.
    pub(crate) fn versions_kept(&self) -> (usize, usize, u64) {
        self.inner.pages.versions_kept()
    }

    /// How many checkpoints readers in other processes kept out, and the
    /// longest WAL one left, for `snapshot_info` (SPEC §185.5).
    pub(crate) fn checkpoints_skipped(&self) -> (u64, u64, u64) {
        let skipped = &self.inner.skipped;
        (
            skipped.checkpoints.load(Ordering::Relaxed),
            skipped.largest_wal.load(Ordering::Relaxed),
            skipped.asked.load(Ordering::Relaxed),
        )
    }

    /// The last commit, to replace, with no read taking it meanwhile.
    fn current_locked(&self) -> ShardedLockWriteGuard<'_, Revision> {
        self.inner
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes every committed page back to the main file and empties the
    /// WAL (SPEC §51) — which a commit does by itself once enough pages
    /// wait, and dropping the last handle does too. For a file that is
    /// complete on its own: before copying it, say.
    ///
    /// Beside a reader in another process (SPEC §185.4) it waits up to
    /// `OpenOptions::checkpoint_wait` for the reader to finish, and fails
    /// with an `Error::Io` of kind `WouldBlock` if it doesn't: the pages
    /// stay in the WAL, safe, and a later checkpoint writes them back.
    pub fn checkpoint(&self) -> crate::Result<()> {
        Ok(self.write()?.checkpoint(Turn::Asked)?)
    }

    /// Direct access to the writer for tests, bypassing the poisoned
    /// checks — e.g. to inject write-back faults, or inspect the catalog.
    /// With the last commit as of this call.
    #[cfg(test)]
    pub(crate) fn state(&self) -> TestState<'_> {
        TestState {
            writer: self.inner.writer.lock().unwrap(),
            current: self.current(),
            pages: &self.inner.pages,
        }
    }
}

/// `Database::state`: the writer, held, and the last commit.
#[cfg(test)]
pub(crate) struct TestState<'a> {
    writer: MutexGuard<'a, Writer>,
    current: Revision,
    pages: &'a Pages,
}

#[cfg(test)]
impl TestState<'_> {
    /// The last commit, to read: its catalog and its pages. A batch being
    /// staged is not in it.
    pub(crate) fn snapshot(&self) -> Reading<'_> {
        self.current.reading(self.pages)
    }

    /// The catalog as of the last commit.
    pub(crate) fn catalog(&self) -> &Catalog {
        self.current.catalog()
    }
}

#[cfg(test)]
impl std::ops::Deref for TestState<'_> {
    type Target = Writer;

    fn deref(&self) -> &Writer {
        &self.writer
    }
}

#[cfg(test)]
impl std::ops::DerefMut for TestState<'_> {
    fn deref_mut(&mut self) -> &mut Writer {
        &mut self.writer
    }
}

/// How many symlinks `followed` goes through, as Linux's `open` does.
const MAX_LINKS: usize = 40;

/// A read-only open's store loaded: the batches the WAL beside `path`
/// holds read into memory over the file (SPEC §88.2), the header checked,
/// and the catalog loaded, all of it committed in memory and none of it
/// written. With what was read from the WAL, for `stats`, and where the
/// reading stopped, for a reader beside a writer to read on (SPEC §188).
fn read_only_state(
    mut store: FileStore,
    options: &OpenOptions,
    path: &Path,
) -> crate::Result<(
    FileStore,
    Catalog,
    Option<crate::Recovered>,
    durability::WalPlace,
)> {
    store.set_cache_size(options.cache_size);
    store.set_snapshot_memory(options.snapshot_memory);
    let pending = durability::read_pending(path)?;
    belongs(&store, &pending, path)?;
    let recovered = crate::Recovered::of(&pending, true);
    if !pending.is_empty() {
        store.restore_in_memory(&pending)?;
    }
    store.check_header()?;
    let catalog = read_only_catalog(&mut store, &[])?;
    Ok((store, catalog, recovered, pending.place()))
}

/// A read-only store's catalog, loaded as `Database::load_catalog` loads
/// it. What the loading stages, a fresh file's catalog page or the index
/// keys an old file lacks, is committed in memory beside the snapshots
/// open at `live`, never logged nor written back, like the WAL's pages.
fn read_only_catalog(store: &mut FileStore, live: &[u64]) -> crate::Result<Catalog> {
    let catalog = Database::load_catalog(store)?;
    if store.dirty_pages().next().is_some() {
        store.check_staged();
        store.commit_beside(live);
    } else {
        store.rollback();
    }
    Ok(catalog)
}

/// A read-only open beside a writer (SPEC §185): how it builds a snapshot
/// for each read, from the file and the WAL as they are, under the
/// readers' lock.
struct ReaderSide {
    path: PathBuf,
    locks: Arc<ReaderLocks>,
    cache_size: usize,
    snapshot_memory: usize,
    /// The store the last snapshot was built on, for the next to catch
    /// up from (SPEC §188): `None` before the first, and after a try
    /// that failed.
    kept: Mutex<Option<Kept>>,
}

/// A reader's store beside a writer, kept from one snapshot to the next
/// (SPEC §188): the file, the cache of what was read of it, and the
/// WAL's batches read so far, as commits in memory.
struct Kept {
    store: FileStore,
    catalog: Catalog,
    /// Where it stopped in the WAL.
    place: durability::WalPlace,
    /// `ReadersHold::ended_at` of the hold it was built under: the store
    /// is ended with its snapshots once the process lets go as asked
    /// (SPEC §189).
    at: u64,
    /// The file's id and session, as its header on disk said when the
    /// store was built (SPEC §183). Every checkpoint writes the header
    /// first, with the session of the batches it writes back: from then
    /// on the file isn't what the store read of it.
    disk: ([u8; 16], u64),
    /// The snapshots handed out, as `Writer::past`: the pages keep the
    /// older versions those still open read. Those ended are dropped
    /// each time one is handed out, so a reader that polls a WAL that
    /// doesn't change keeps one or two here, not one a call.
    past: Vec<Weak<RevisionInner>>,
    /// Whether a snapshot has ended since the pages last forgot the
    /// versions kept for it (`FileStore::forget`).
    ended: bool,
}

impl Kept {
    /// The commits of the snapshots still open, ascending, as
    /// `Writer::live`; and whether any has ended since the last call.
    fn live(&mut self) -> (Vec<u64>, bool) {
        self.prune();
        let ended_before = self.store.pages.ended_before();
        let open = self.past.iter().filter_map(Weak::upgrade);
        let mut live: Vec<u64> = open
            .map(|snapshot| snapshot.commit.seq())
            .filter(|&seq| seq >= ended_before)
            .collect();
        live.sort_unstable();
        live.dedup();
        (live, std::mem::take(&mut self.ended))
    }

    /// Drops the snapshots ended from `past`, and says so in `ended`.
    fn prune(&mut self) {
        let before = self.past.len();
        self.past.retain(|snapshot| snapshot.strong_count() > 0);
        self.ended |= self.past.len() < before;
    }

    /// Reads on in the WAL beside `path` from where the store stopped,
    /// the new batches the next commit (SPEC §188). `false`, having read
    /// nothing in, where the store can't go on: a checkpoint has written
    /// the file, or the WAL isn't the one it read.
    fn catch_up(&mut self, path: &Path) -> crate::Result<bool> {
        if self.store.disk_binding()? != self.disk {
            return Ok(false);
        }
        let Some(pending) = durability::read_pending_since(path, &self.place)? else {
            return Ok(false);
        };
        if !pending.is_empty() {
            belongs(&self.store, &pending, path)?;
            let (live, ended) = self.live();
            if ended {
                self.store.forget(&live);
            }
            self.store.catch_up_in_memory(&pending, &live)?;
            self.catalog = read_only_catalog(&mut self.store, &live)?;
        }
        self.place = pending.place();
        Ok(true)
    }
}

/// How many times a reader beside a writer reads the WAL again before it
/// reports damage (SPEC §185.4): the writer may be at work at its end, or
/// have cut it back.
const READ_AGAIN: usize = 3;

/// How long a reader beside a writer goes on beginning its snapshot
/// again while a writer's open on Windows refuses its reads (SPEC
/// §185.6): more than any `wait_for_readers` it lets win.
const BUILD_REFUSED_FOR: Duration = Duration::from_secs(30);

impl ReaderSide {
    /// A snapshot of the database as it is now, holding the readers'
    /// lock for as long as it lives: the store kept from the last one,
    /// caught up, or a new one where it can't be (SPEC §188).
    fn snapshot(&self) -> crate::Result<Revision> {
        let mut kept = self
            .kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ((), hold) = self.holding(|hold| {
            let caught_up = match kept.as_mut() {
                // A store built before the process let go when asked is
                // ended with its snapshots (SPEC §189).
                Some(kept) if kept.at == hold.ended_at() => kept.catch_up(&self.path),
                _ => Ok(false),
            };
            let result = caught_up.and_then(|caught_up| {
                if !caught_up {
                    *kept = Some(self.kept_anew(hold)?);
                }
                Ok(())
            });
            // Half caught up, maybe: the next try starts again.
            if result.is_err() {
                *kept = None;
            }
            result
        })?;
        let kept = kept.as_mut().expect("a snapshot built has its store kept");
        let snapshot = Revision::beside(&kept.store, kept.catalog.clone(), hold);
        kept.prune();
        kept.past.push(Arc::downgrade(&snapshot.0));
        Ok(snapshot)
    }

    /// `snapshot`'s parts, the share of the lock let go: for the open.
    fn build(&self) -> crate::Result<(FileStore, Catalog, Option<crate::Recovered>)> {
        let ((store, catalog, recovered, _), _hold) = self.holding(|hold| self.build_once(hold))?;
        Ok((store, catalog, recovered))
    }

    /// A store to keep, built anew from the file and the whole WAL.
    fn kept_anew(&self, hold: &ReadersHold) -> crate::Result<Kept> {
        let (store, catalog, _, place) = self.build_once(hold)?;
        let disk = store.disk_binding()?;
        Ok(Kept {
            store,
            catalog,
            place,
            disk,
            at: hold.ended_at(),
            past: Vec::new(),
            ended: false,
        })
    }

    /// The gate passed, the readers' lock held, and `once` done; done
    /// again where the writer may have been at work (SPEC §185.4), and
    /// begun again through the gate where a writer's open on Windows
    /// refuses it (SPEC §185.6), or where the process let go of the lock
    /// meanwhile, as asked: what was read may be the writer's (SPEC
    /// §189).
    fn holding<T>(
        &self,
        mut once: impl FnMut(&ReadersHold) -> crate::Result<T>,
    ) -> crate::Result<(T, ReadersHold)> {
        let since = Instant::now();
        let mut again = 0;
        loop {
            let hold = self.locks.hold()?;
            let done = once(&hold);
            if hold.is_ended() && since.elapsed() < BUILD_REFUSED_FOR {
                drop(hold);
                continue;
            }
            match done {
                Ok(done) => return Ok((done, hold)),
                Err(e) if refused(&e) && since.elapsed() < BUILD_REFUSED_FOR => {
                    // Let go, and wait at the gate the open has shut.
                    drop(hold);
                    std::thread::sleep(crate::storage::lock_files::REFUSED_PAUSE);
                }
                Err(e) if !refused(&e) && again < READ_AGAIN => {
                    again += 1;
                    drop(hold);
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One try at a store: the file opened without a lock, as it was
    /// stamped (17, or the reader would have gone as §88 has it), and
    /// the WAL's whole batches read over it.
    fn build_once(
        &self,
        hold: &ReadersHold,
    ) -> crate::Result<(
        FileStore,
        Catalog,
        Option<crate::Recovered>,
        durability::WalPlace,
    )> {
        let ended = Arc::clone(self.locks.ended());
        let store = FileStore::open_beside_writer(&self.path, ended, hold.ended_at())?;
        let format = store.opened_format();
        if format < crate::storage::LOCK_FILES_FORMAT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "the database file says format {format} now, before {}: it was replaced; open it \
                     again",
                    crate::storage::LOCK_FILES_FORMAT
                ),
            )
            .into());
        }
        let options = OpenOptions::default()
            .cache_size(self.cache_size)
            .snapshot_memory(self.snapshot_memory);
        read_only_state(store, &options, &self.path)
    }
}

/// Whether a reader's read failed because a writer's open on Windows has
/// the file locked (SPEC §185.6): refused for longer than a page read
/// tries again, which says so as a snapshot ended, or at once, where the
/// header is read.
fn refused(error: &crate::Error) -> bool {
    match error {
        crate::Error::SnapshotTooOld => true,
        crate::Error::Io(e) => crate::storage::lock_files::is_lock_violation(e),
        _ => false,
    }
}

/// Whether what the WAL beside the file at `path` holds may be replayed
/// into it (SPEC §183): `FormatError::WalNotThisFiles` if it belongs to
/// another file, or to another copy of this one. Before anything is
/// written.
fn belongs(store: &FileStore, pending: &durability::Pending, path: &Path) -> crate::Result<()> {
    let (file_id, session) = store.disk_binding()?;
    if pending.belongs_to(file_id, session) {
        return Ok(());
    }
    Err(crate::Error::Format(crate::FormatError::WalNotThisFiles {
        wal: durability::wal_path(path),
        file: path.to_path_buf(),
    }))
}

/// `path`, or the file its symlinks lead to, so the WAL and the
/// compaction's file beside it are the same for every name that reaches
/// the database through a symlink (SPEC §127). Only the last part is
/// followed: one directory reached by two names keeps one WAL already.
/// A path that isn't there is left as it is, and so is a symlink's
/// target that isn't there: the open creates it, and the WAL beside it.
fn followed(given: &Path) -> std::io::Result<PathBuf> {
    let mut path = given.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // A relative target is relative to the link's directory;
                // `join` keeps an absolute one as it is.
                let target = std::fs::read_link(&path)?;
                path = match path.parent() {
                    Some(dir) => dir.join(target),
                    None => target,
                };
            }
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "{}: more than {MAX_LINKS} symlinks, or one that leads to itself",
            given.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{DocId, Document};
    use crate::query::Filter;
    use crate::storage::{PAGE_SIZE, PageType};
    use crate::testing::fresh_db;
    use crate::testing::{Num, num};
    use crate::txn::WriteOp;
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct Dummy;

    // --- Dropping a collection (SPEC §37) ---

    /// Fills `name` with the same documents every time — same ids, same
    /// sizes — so two collections filled this way take the same pages:
    /// 300 documents of very different sizes (so a few pages empty out
    /// when some are deleted, the current one among them), one in
    /// overflow pages, and a plain and a unique index.
    fn fill(db: &Database, name: &str) {
        let docs = db.collection::<Document>(name);
        docs.ensure_index("n").unwrap();
        docs.ensure_index_with("u", crate::IndexOptions::new().unique())
            .unwrap();
        let doc = |i: usize| {
            let pad = if i == 7 { 100_000 } else { i * 37 % 3000 };
            let fields = [
                ("n", Document::Int((i % 7) as i64)),
                ("u", Document::Int(i as i64)),
                ("pad", Document::String("p".repeat(pad))),
            ];
            Document::Object(
                fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            )
        };
        let id = |i: usize| DocId((i as u128).to_be_bytes());
        let ops = (0..300).map(|i| WriteOp::Insert(name.into(), id(i), doc(i)));
        db.write_batch(ops.collect()).unwrap();
        // The last 20 too: that empties the current data page, which
        // stays (inserts go there) though no document points to it.
        let deletes = (0..300).filter(|i| i % 5 == 0 || (40..80).contains(i) || *i >= 280);
        db.write_batch(
            deletes
                .map(|i| WriteOp::Delete(name.into(), id(i)))
                .collect(),
        )
        .unwrap();
    }

    fn contents(db: &Database, name: &str) -> Vec<(DocId, Document)> {
        let mut all = db
            .collection::<Document>(name)
            .find_with_ids(Filter::new())
            .unwrap();
        all.sort_by_key(|(id, _)| *id);
        all
    }

    /// The cache's size is an option; any size, none included, gives
    /// the same data (SPEC §50).
    #[test]
    fn open_with_any_cache_size_reads_the_same() {
        assert_eq!(OpenOptions::default().cache_size, 256 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let ids: Vec<_> = {
            let db = Database::open(&path).unwrap();
            let docs = db.collection::<crate::Document>("docs");
            use crate::id::IdGenerator;
            let ids: Vec<_> = (0..500).map(|_| db.id_gen().generate()).collect();
            let ops = ids
                .iter()
                .enumerate()
                .map(|(i, id)| WriteOp::Insert("docs".into(), *id, value_doc(i as i64)))
                .collect();
            db.write_batch(ops).unwrap();
            drop(docs);
            ids
        };
        for size in [0, 8192 * 3, 1 << 20] {
            let options = OpenOptions::default().cache_size(size);
            let db = Database::open_with(&path, options).unwrap();
            let docs = db.collection::<crate::Document>("docs");
            for _ in 0..2 {
                for (i, id) in ids.iter().enumerate() {
                    let want = crate::document::with_id(value_doc(i as i64), *id);
                    assert_eq!(docs.get(id).unwrap(), Some(want));
                }
            }
            assert_eq!(db.state().store.cache_size(), size / 8192);
        }
    }

    #[test]
    fn dropping_a_collection_frees_every_page_it_had() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let file_len = || std::fs::metadata(&path).unwrap().len();
        let (keep1, keep2) = {
            let db = Database::open(&path).unwrap();
            // Interleaved in the file: the kept ones' pages sit among the
            // dropped one's.
            fill(&db, "keep1");
            fill(&db, "gone");
            fill(&db, "keep2");
            let kept = (contents(&db, "keep1"), contents(&db, "keep2"));
            let len = file_len();

            assert!(db.drop_collection("gone").unwrap());
            assert!(!db.drop_collection("gone").unwrap());
            assert_eq!(db.collections().unwrap(), ["keep1", "keep2"]);
            assert!(contents(&db, "gone").is_empty());

            // Everything it had comes back: the same collection again
            // takes no new page.
            fill(&db, "again");
            assert_eq!(file_len(), len);
            assert!(db.check().unwrap().is_ok(), "{:#?}", db.check().unwrap());
            assert_eq!(contents(&db, "again").len(), 192);
            assert_eq!((contents(&db, "keep1"), contents(&db, "keep2")), kept);
            kept
        };

        let db = Database::open(&path).unwrap();
        assert_eq!(db.collections().unwrap(), ["again", "keep1", "keep2"]);
        assert_eq!(
            (contents(&db, "keep1"), contents(&db, "keep2")),
            (keep1, keep2)
        );
        let again = db.collection::<Document>("again");
        assert_eq!(again.index_names().unwrap(), ["n", "u"]);
        assert_eq!(again.unique_indexes().unwrap(), ["u"]);
        let n_is_3 = Filter::new().eq("n", 3);
        assert_eq!(again.find(n_is_3).unwrap().len(), 28);

        assert!(db.check().unwrap().is_ok(), "{:#?}", db.check().unwrap());
        // A handle to a dropped collection still works: it starts over.
        let gone = db.collection::<Document>("gone");
        assert_eq!(gone.count(Filter::new()).unwrap(), 0);
        gone.insert(value_doc(1)).unwrap();
        assert_eq!(gone.count(Filter::new()).unwrap(), 1);
        assert!(gone.index_names().unwrap().is_empty());
    }

    /// `{"v": value}`: a document holding a number, as every document is
    /// an object (SPEC §95).
    fn value_doc(value: i64) -> Document {
        obj(Document::Int(value))
    }

    /// Document `id` (all 16 bytes `id`) as `insert` stores it and a
    /// read returns it: `{"_id": ..., "v": value}`.
    fn stored(id: u8, value: i64) -> (DocId, Document) {
        let id = DocId([id; 16]);
        (id, crate::document::with_id(value_doc(value), id))
    }

    /// `{"v": value}`, for any value.
    fn obj(value: Document) -> Document {
        Document::Object([("v".to_string(), value)].into_iter().collect())
    }

    fn insert(collection: &str, id: u8, value: i64) -> WriteOp {
        WriteOp::Insert(collection.to_string(), DocId([id; 16]), value_doc(value))
    }

    /// The value `insert` stored in document `id`, under `v`.
    fn get(db: &Database, collection: &str, id: u8) -> Option<Document> {
        let doc = db
            .collection::<Document>(collection)
            .get(&DocId([id; 16]))
            .unwrap()?;
        let Document::Object(mut fields) = doc else {
            panic!("every document is an object");
        };
        fields.remove("v")
    }

    /// Where `log_batch_then_crash` stops, mirroring `write_batch`'s steps.
    #[derive(Debug, Clone, Copy)]
    enum CrashPoint {
        /// Ops applied to staged pages, nothing logged yet.
        DuringApply,
        /// Logged, but no page written to the main file yet.
        AfterLog,
        /// Logged, and the write-back got this many pages (ascending id
        /// order) into the main file.
        MidWriteBack { pages_written: usize },
        /// Logged and fully written back, but never checkpointed.
        BeforeCheckpoint,
    }

    /// Runs `ops` through `write_batch`'s protocol by hand, against its
    /// own `FileStore`/`Catalog`/WAL on `path`, and stops at `crash` — as
    /// if the process died there. `path` must already be a database.
    /// Returns how many pages the batch changed.
    fn log_batch_then_crash(path: &Path, ops: &[WriteOp], crash: CrashPoint) -> usize {
        let (mut wal, pending) = WalDurability::open(path).unwrap();
        assert!(pending.is_empty());
        let mut store = FileStore::open(path).unwrap();
        let mut catalog = Catalog::load(&mut store).unwrap();

        store.begin();
        for op in ops {
            apply_write_op(&mut catalog, &mut store, op).unwrap();
        }
        // As `write_batch` does, the WAL being empty (SPEC §183).
        wal.bind(store.start_session().unwrap());
        let pages: Vec<(PageId, &[u8])> = store.dirty_pages().collect();
        let page_count = pages.len();
        if matches!(crash, CrashPoint::DuringApply) {
            return page_count;
        }
        wal.log(&pages).unwrap();
        drop(pages);

        match crash {
            CrashPoint::DuringApply | CrashPoint::AfterLog => {}
            CrashPoint::MidWriteBack { pages_written } => {
                assert!(pages_written < page_count, "that's not mid-write-back");
                store.pages.fail_write_backs(1, pages_written);
                store.write_back().unwrap_err();
            }
            CrashPoint::BeforeCheckpoint => store.write_back().unwrap(),
        }
        page_count
    }

    fn two_collection_batch() -> Vec<WriteOp> {
        vec![insert("posts", 1, 10), insert("authors", 2, 20)]
    }

    fn assert_two_collection_batch_present(db: &Database) {
        assert_eq!(get(db, "posts", 1), Some(Document::Int(10)));
        assert_eq!(get(db, "authors", 2), Some(Document::Int(20)));
    }

    #[test]
    fn two_collections_coexist() {
        let (_dir, db) = fresh_db();

        let users = db.collection::<Dummy>("users");
        let posts = db.collection::<Dummy>("posts");

        // The point of this test: it wouldn't compile if `collection()`
        // required `&mut self` instead of `&self`.
        let _ = (&users, &posts);
    }

    /// A second `open` of a database in use fails, and leaves the first
    /// instance's WAL alone — here a logged, not yet checkpointed record,
    /// as if the first instance were between `log` and `checkpoint`.
    #[test]
    fn a_database_in_use_cannot_be_opened_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        let catalog_page = crate::storage::PageStore::read_page(&db.state().store, 1).unwrap();
        db.state().wal().log(&[(1, &catalog_page)]).unwrap();
        let wal_path = dir.path().join("test.trunkdb.wal");
        let wal_len = std::fs::metadata(&wal_path).unwrap().len();

        let Err(crate::Error::Io(err)) = Database::open(&path) else {
            panic!("a second open must fail with an I/O error");
        };
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), wal_len);

        drop(db);
        Database::open(&path).unwrap();
    }

    // --- A read-only open (SPEC §88) ---

    fn open_read_only(path: &Path) -> crate::Result<Database> {
        Database::open_with(path, OpenOptions::default().read_only(true))
    }

    /// The database file's bytes and its WAL's, `None` for one missing.
    fn files(path: &Path) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        let wal = path.with_extension("trunkdb.wal");
        (std::fs::read(path).ok(), std::fs::read(wal).ok())
    }

    /// Opens `path` read-only and reads it every way there is, then drops
    /// it: the bytes of the file and the WAL are what they were.
    fn read_everything_read_only(path: &Path) -> Database {
        let before = files(path);
        let db = open_read_only(path).unwrap();
        db.file_info().unwrap();
        assert!(db.check().unwrap().is_ok());
        db.export(std::io::sink()).unwrap();
        for name in db.collections().unwrap() {
            db.collection::<Document>(&name)
                .find(Filter::new())
                .unwrap();
        }
        drop(db.snapshot().unwrap());
        drop(db.clone());
        assert_eq!(files(path), before, "an open handle wrote");
        let kept = open_read_only(path).unwrap();
        drop(db);
        assert_eq!(files(path), before, "the last handle's drop wrote");
        kept
    }

    #[test]
    fn a_read_only_open_writes_nothing_to_a_clean_file() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        let db = read_everything_read_only(&path);
        assert_two_collection_batch_present(&db);
    }

    /// The WAL's batches are read into memory and not written back: the
    /// read-only open reads them, and the WAL stays for the next open
    /// that writes, which recovers them as it would have.
    #[test]
    fn a_read_only_open_reads_the_wal_and_leaves_it() {
        for crash in [
            CrashPoint::AfterLog,
            CrashPoint::MidWriteBack { pages_written: 1 },
            CrashPoint::BeforeCheckpoint,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.trunkdb");
            drop(Database::open(&path).unwrap());
            log_batch_then_crash(&path, &two_collection_batch(), crash);
            let wal = files(&path).1.unwrap();
            assert!(!wal.is_empty());

            let db = read_everything_read_only(&path);
            assert_two_collection_batch_present(&db);
            drop(db);
            assert_eq!(files(&path).1.unwrap(), wal);

            let db = Database::open(&path).unwrap();
            assert_two_collection_batch_present(&db);
            assert!(db.check().unwrap().is_ok());
            drop(db);
            assert_eq!(
                files(&path).1.unwrap(),
                b"",
                "recovered by the open that writes"
            );
        }
    }

    /// `stats` says what the open restored after a crash, and nothing
    /// after a clean one (SPEC §93): in memory for a read-only open, then
    /// written back by the open that writes.
    #[test]
    fn stats_say_what_the_open_recovered() {
        for crash in [
            CrashPoint::AfterLog,
            CrashPoint::MidWriteBack { pages_written: 1 },
            CrashPoint::BeforeCheckpoint,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.trunkdb");
            assert_eq!(
                Database::open(&path).unwrap().stats().unwrap().recovered,
                None
            );
            log_batch_then_crash(&path, &two_collection_batch(), crash);
            let pages =
                crate::storage::PendingPages::count(&durability::read_pending(&path).unwrap());
            assert!(pages > 0);

            let recovered = |db: &Database| {
                db.stats()
                    .unwrap()
                    .recovered
                    .map(|r| (r.pages, r.in_memory))
            };
            assert_eq!(
                recovered(&open_read_only(&path).unwrap()),
                Some((pages, true)),
                "{crash:?}"
            );
            assert_eq!(
                recovered(&Database::open(&path).unwrap()),
                Some((pages, false)),
                "{crash:?}"
            );
            assert_eq!(
                recovered(&Database::open(&path).unwrap()),
                None,
                "{crash:?}"
            );
        }
    }

    /// A torn tail is left where it is: cutting it off is a write.
    #[test]
    fn a_read_only_open_leaves_a_torn_wal_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let wal_path = dir.path().join("test.trunkdb.wal");
        let len = std::fs::metadata(&wal_path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        let db = read_everything_read_only(&path);
        assert_eq!(get(&db, "posts", 1), None);
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), len - 3);
    }

    /// Damaged header fields are replaced from the WAL's header image in
    /// memory, as an open that writes replaces them in the file (SPEC
    /// §85); without one they are damage here too.
    #[test]
    fn a_read_only_open_takes_damaged_header_fields_from_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::BeforeCheckpoint);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12..20].copy_from_slice(&0u64.to_le_bytes()); // page count
        std::fs::write(&path, &bytes).unwrap();

        let db = read_everything_read_only(&path);
        assert_two_collection_batch_present(&db);
        drop(db);

        std::fs::remove_file(dir.path().join("test.trunkdb.wal")).unwrap();
        let err = open_read_only(&path).err().expect("damage");
        assert!(err.to_string().contains("header counts 0 pages"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// A missing file isn't created, nor its WAL: it is an error. An
    /// empty one, which an open that writes would bootstrap, is an empty
    /// database, and stays an empty file.
    #[test]
    fn a_read_only_open_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let Err(crate::Error::Io(err)) = open_read_only(&path) else {
            panic!("a missing file must fail with an I/O error");
        };
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        std::fs::write(&path, b"").unwrap();
        let db = read_everything_read_only(&path);
        assert!(db.collections().unwrap().is_empty());
        assert_eq!(get(&db, "posts", 1), None);
        drop(db);
        assert_eq!(files(&path), (Some(Vec::new()), None));
    }

    #[test]
    fn every_write_to_a_read_only_database_is_refused() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        db.collection::<Document>("posts")
            .ensure_index("a")
            .unwrap();
        drop(db);
        let before = files(&path);
        let db = open_read_only(&path).unwrap();
        let posts = db.collection::<Document>("posts");
        let id = DocId([1; 16]);
        let export = {
            let mut out = Vec::new();
            db.export(&mut out).unwrap();
            out
        };

        let mut batch = db.batch();
        batch.insert(&posts, value_doc(1)).unwrap();
        let results: Vec<(&str, crate::Result<()>)> = vec![
            ("write_batch", db.write_batch(vec![insert("posts", 7, 7)])),
            ("an empty write_batch", db.write_batch(Vec::new())),
            ("insert", posts.insert(value_doc(1)).map(drop)),
            ("update", posts.update(&id, value_doc(2)).map(drop)),
            ("delete", posts.delete(&id).map(drop)),
            ("delete_many", posts.delete_many(Filter::new()).map(drop)),
            ("an index that exists", posts.ensure_index("a").map(drop)),
            ("drop_index", posts.drop_index("a").map(drop)),
            ("drop_collection", db.drop_collection("posts").map(drop)),
            ("batch", batch.commit().map(drop)),
            ("import", db.import(&export[..]).map(drop)),
            ("compact", db.compact().map(drop)),
            ("checkpoint", db.checkpoint()),
        ];
        for (what, result) in results {
            assert!(
                matches!(result, Err(crate::Error::ReadOnly)),
                "{what}: {result:?}"
            );
        }
        assert_two_collection_batch_present(&db);
        drop((posts, db));
        assert_eq!(files(&path), before);
    }

    /// A database opened through a symlink reads and writes the WAL of
    /// the file it names (SPEC §127): after a crash, an open through the
    /// link finds the batches the file's WAL holds, read-only or not, and
    /// no WAL is made beside the link.
    #[cfg(unix)]
    #[test]
    fn an_open_through_a_symlink_recovers_from_the_files_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let link = dir.path().join("link.trunkdb");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        drop(Database::open(&path).unwrap());
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);

        let db = open_read_only(&link).unwrap();
        assert_two_collection_batch_present(&db);
        drop(db);
        let db = Database::open(&link).unwrap();
        assert_two_collection_batch_present(&db);
        assert_eq!(db.wal_path(), durability::wal_path(&path));
        db.collection::<Document>("posts")
            .insert(value_doc(30))
            .unwrap();
        drop(db);

        let link_wal = durability::wal_path(&link);
        assert!(!link_wal.exists(), "a WAL beside the link");
        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        assert_eq!(
            db.collection::<Document>("posts")
                .count(Filter::new())
                .unwrap(),
            2
        );
        assert!(db.check().unwrap().is_ok());
    }

    /// Links to links are followed, a relative target from the link's
    /// directory; a link to a file that isn't there creates the file, and
    /// its WAL beside it; a loop of links is refused, nothing created.
    #[cfg(unix)]
    #[test]
    fn symlinks_are_followed_to_the_file_or_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let links = dir.path().join("links");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(&links).unwrap();
        let path = data.join("test.trunkdb");
        symlink("../data/test.trunkdb", links.join("first")).unwrap();
        symlink("first", links.join("second")).unwrap();

        let db = Database::open(links.join("second")).unwrap();
        assert!(path.is_file(), "the target created");
        assert!(durability::wal_path(&path).is_file());
        // The same place, spelled through `links/..`.
        let scratch = db.scratch_path();
        assert_eq!(
            scratch.parent().unwrap().canonicalize().unwrap(),
            data.canonicalize().unwrap()
        );
        assert_eq!(scratch.file_name().unwrap(), "test.trunkdb.compact");
        drop(db);
        let in_links: Vec<_> = std::fs::read_dir(&links).unwrap().collect();
        assert_eq!(in_links.len(), 2, "only the two links");

        symlink("loop_b", links.join("loop_a")).unwrap();
        symlink("loop_a", links.join("loop_b")).unwrap();
        let Err(crate::Error::Io(err)) = Database::open(links.join("loop_a")) else {
            panic!("a loop of links opened");
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("symlinks"), "{err}");
        assert_eq!(std::fs::read_dir(&links).unwrap().count(), 4);
    }

    /// A catalog page whose slot directory runs past the page's end,
    /// behind a checksum that matches: the open says the file is damaged,
    /// read-only or not, where it panicked (SPEC §129).
    #[test]
    fn a_page_whose_directory_runs_past_its_end_fails_the_open() {
        use crate::storage::{USABLE_PAGE_SIZE, checksum};
        let (_dir, path, db) = open_temp();
        db.collection::<Document>("posts")
            .insert(value_doc(1))
            .unwrap();
        drop(db);
        let mut file = std::fs::read(&path).unwrap();
        let page = &mut file[PAGE_SIZE..2 * PAGE_SIZE]; // the catalog's
        page[9..11].copy_from_slice(&2048u16.to_le_bytes());
        page[11..13].copy_from_slice(&9000u16.to_le_bytes());
        // Every slot empty, so none is refused before the last ones,
        // past the page's end, are read.
        page[13..USABLE_PAGE_SIZE].fill(0);
        let sum = checksum(1, &page[..USABLE_PAGE_SIZE]);
        page[USABLE_PAGE_SIZE..].copy_from_slice(&sum);
        std::fs::write(&path, file).unwrap();

        for opened in [open_read_only(&path), Database::open(&path)] {
            let Err(crate::Error::Io(err)) = opened else {
                panic!("opened, or not as damage");
            };
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
        }
    }

    /// Whether `result` is an open refused for one that holds the file.
    fn in_use(result: crate::Result<Database>) -> bool {
        matches!(result, Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock)
    }

    /// The documents in `name`, counted by a read of its own.
    fn count(db: &Database, name: &str) -> usize {
        db.collection::<Document>(name)
            .count(Filter::new())
            .unwrap()
    }

    /// A file still at 16 (SPEC §185.6): a reader holds the file itself,
    /// as §88 has it, read-only opens go together, and a writer's open
    /// fails beside them. Alone, a writer stamps the file, and
    /// readers go beside it from then on.
    #[test]
    fn a_file_at_16_is_read_as_before_until_a_writer_stamps_it() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        crate::storage::rewrite_format_version(&path, 16);

        let first = open_read_only(&path).unwrap();
        let second = open_read_only(&path).unwrap();
        assert!(in_use(Database::open(&path)), "a writer beside read-only");
        drop(first);
        assert!(in_use(Database::open(&path)), "a writer beside the other");
        assert_two_collection_batch_present(&second);
        drop(second);

        let db = Database::open(&path).unwrap();
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk[28..32], 18u32.to_le_bytes(), "in the file itself");
        let reader = open_read_only(&path).unwrap();
        assert_two_collection_batch_present(&reader);
        drop(db);
        assert_two_collection_batch_present(&reader);
    }

    /// A file at 17 has lock files, so a reader goes by them at once, and
    /// reads on while a writer comes and stamps the file 18 (SPEC §215.5).
    #[test]
    fn a_reader_of_a_file_at_17_reads_on_as_a_writer_stamps_it() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        crate::storage::rewrite_format_version(&path, 17);

        let reader = open_read_only(&path).unwrap();
        assert_two_collection_batch_present(&reader);
        let mode = reader.open_info().mode;
        assert_eq!(mode, crate::OpenMode::ReadOnlyBesideWriter);
        assert_eq!(reader.file_info().unwrap().format_version, 17);
        let db = Database::open(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap()[28], 18, "in the file itself");
        db.write_batch(vec![insert("more", 1, 10)]).unwrap();
        assert_two_collection_batch_present(&reader);
        assert_eq!(get(&reader, "more", 1), Some(Document::Int(10)));
        assert_eq!(reader.file_info().unwrap().format_version, 18);
    }

    /// A read-only open beside a writer reads, call by call, what the
    /// writer committed before the call: from the WAL, and from the file
    /// after a checkpoint. A second writer is refused at the writer's
    /// lock, and the reader reads on after the writer is gone.
    #[test]
    fn a_reader_beside_a_writer_reads_what_was_committed_before_each_call() {
        let (dir, path, db) = open_temp();
        for lock in crate::storage::lock_files::lock_paths(&path) {
            assert!(lock.exists(), "{} made at the open", lock.display());
        }
        let reader = open_read_only(&path).unwrap();
        assert_eq!(get(&reader, "posts", 1), None);
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        assert!(wal_len(&path) > 0);
        assert_eq!(
            get(&reader, "posts", 1),
            Some(Document::Int(10)),
            "from the WAL"
        );
        db.checkpoint().unwrap();
        assert_eq!(wal_len(&path), 0);
        db.write_batch(vec![insert("posts", 2, 20)]).unwrap();
        assert_eq!(
            get(&reader, "posts", 1),
            Some(Document::Int(10)),
            "from the file"
        );
        assert_eq!(get(&reader, "posts", 2), Some(Document::Int(20)));

        assert!(in_use(Database::open(&path)), "a second writer");
        let other = open_read_only(&path).unwrap();
        drop(db);
        assert_eq!(count(&reader, "posts"), 2, "after the writer is gone");
        assert_eq!(count(&other, "posts"), 2);
        let _ = dir;
    }

    /// The pages a reader beside a writer keeps from one snapshot to the
    /// next (SPEC §188): the same as before where it caught up, others
    /// where it started again.
    fn kept_pages(reader: &Database) -> Arc<Pages> {
        let side = reader.inner.beside.as_ref().expect("a reader beside");
        let kept = side.kept.lock().unwrap();
        kept.as_ref().expect("a store kept").store.pages.clone()
    }

    /// A reader catches up (SPEC §188): call by call it reads only the
    /// batches new in the WAL, into the store it kept, from an empty WAL
    /// on too. A snapshot it keeps reads its own state meanwhile, a page
    /// the file holds and a batch changes included. After a checkpoint
    /// it starts again from the file.
    #[test]
    fn a_reader_catches_up_with_the_new_batches_only() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        db.checkpoint().unwrap();
        let reader = open_read_only(&path).unwrap();
        assert_eq!(get(&reader, "posts", 1), Some(Document::Int(10)));
        let kept_store = kept_pages(&reader);

        // Another collection: the posts' page stays as the file has it.
        db.write_batch(vec![insert("tags", 2, 20)]).unwrap();
        assert_eq!(get(&reader, "tags", 2), Some(Document::Int(20)));
        assert!(
            Arc::ptr_eq(&kept_pages(&reader), &kept_store),
            "caught up from an empty WAL"
        );

        let kept = reader.snapshot().unwrap();
        let update = WriteOp::Update("posts".into(), DocId([1; 16]), value_doc(11));
        db.write_batch(vec![update, insert("tags", 3, 30)]).unwrap();
        assert_eq!(get(&reader, "posts", 1), Some(Document::Int(11)));
        assert_eq!(get(&reader, "tags", 3), Some(Document::Int(30)));
        assert!(Arc::ptr_eq(&kept_pages(&reader), &kept_store));
        let posts = kept.collection::<Document>("posts");
        let Some(Document::Object(mut fields)) = posts.get(&DocId([1; 16])).unwrap() else {
            panic!("the kept snapshot's document");
        };
        assert_eq!(fields.remove("v"), Some(Document::Int(10)), "as it was");
        let tags = kept.collection::<Document>("tags");
        assert_eq!(tags.count(Filter::new()).unwrap(), 1);
        assert_eq!(count(&reader, "tags"), 2);

        drop((posts, tags, kept));
        db.checkpoint().unwrap();
        db.write_batch(vec![insert("posts", 4, 40)]).unwrap();
        assert_eq!(count(&reader, "posts"), 2);
        assert!(
            !Arc::ptr_eq(&kept_pages(&reader), &kept_store),
            "started again after the checkpoint"
        );
    }

    /// A reader that polls a WAL that doesn't change keeps no more of its
    /// ended snapshots than it did after the first call (SPEC §188.1).
    #[test]
    fn a_reader_polling_an_unchanged_wal_keeps_no_more_with_each_call() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        let reader = open_read_only(&path).unwrap();
        let kept_past = || {
            let side = reader.inner.beside.as_ref().unwrap();
            side.kept.lock().unwrap().as_ref().unwrap().past.len()
        };
        assert_eq!(count(&reader, "posts"), 1);
        let after_one = kept_past();
        for _ in 0..100 {
            assert_eq!(count(&reader, "posts"), 1);
        }
        assert_eq!(kept_past(), after_one);
    }

    /// The versions a reader's pages kept for a snapshot are forgotten
    /// once it has ended, at the next batch the reader catches up with,
    /// though the reads in between dropped it from `past` (SPEC §188.5).
    #[test]
    fn a_readers_versions_for_an_ended_snapshot_are_forgotten() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();
        for value in 11..14 {
            let update = WriteOp::Update("posts".into(), DocId([1; 16]), value_doc(value));
            db.write_batch(vec![update]).unwrap();
            assert_eq!(get(&reader, "posts", 1), Some(Document::Int(value)));
        }
        let (older, _, _) = kept_pages(&reader).versions_kept();
        assert!(older > 0, "older versions kept for the snapshot");
        drop(kept);
        assert_eq!(count(&reader, "posts"), 1, "nothing new: dropped from past");
        db.write_batch(vec![insert("tags", 2, 20)]).unwrap();
        assert_eq!(count(&reader, "tags"), 1);
        assert_eq!(
            kept_pages(&reader).versions_kept().0,
            0,
            "the kept snapshot's versions forgotten"
        );
    }

    /// A reader whose WAL was empty when it built its store reads the
    /// WAL whole the next time; a checkpoint meanwhile has written the
    /// file, and the reader starts again rather than read the pages it
    /// kept of the file before (SPEC §188).
    #[test]
    fn a_reader_starts_again_after_a_checkpoint_it_could_not_see_in_the_wal() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        db.checkpoint().unwrap();
        let reader = open_read_only(&path).unwrap();
        // The document's page, read from the file into the reader's cache.
        assert_eq!(get(&reader, "posts", 1), Some(Document::Int(10)));

        let update = WriteOp::Update("posts".into(), DocId([1; 16]), value_doc(11));
        db.write_batch(vec![update]).unwrap();
        db.checkpoint().unwrap();
        db.write_batch(vec![insert("tags", 2, 20)]).unwrap();
        assert!(wal_len(&path) > 0, "a WAL after the checkpoint");
        assert_eq!(get(&reader, "posts", 1), Some(Document::Int(11)));
        assert_eq!(get(&reader, "tags", 2), Some(Document::Int(20)));
    }

    /// A snapshot a reader keeps keeps the writer's checkpoints out: they
    /// are left, and counted, and the WAL grows; the snapshot reads what
    /// it took, a new read what is committed. Once it is dropped, the
    /// next commit checkpoints.
    #[test]
    fn a_kept_snapshot_keeps_checkpoints_out_and_the_wal_grows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let options = OpenOptions::default()
            .checkpoint_pages(1)
            .checkpoint_wait(Duration::from_millis(5))
            // Never asked to let go (SPEC §189).
            .let_go_wal_bytes(0);
        let db = Database::open_with(&path, options).unwrap();
        db.write_batch(vec![insert("posts", 1, 1)]).unwrap();
        assert_eq!(wal_len(&path), 0, "checkpointed at once");

        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();
        for n in 2..10 {
            db.write_batch(vec![insert("posts", n, i64::from(n))])
                .unwrap();
        }
        let info = db.snapshot_info();
        assert_eq!(info.checkpoints_skipped, 8);
        assert!(wal_len(&path) > 0);
        assert_eq!(info.largest_wal_skipped, wal_len(&path));
        assert_eq!(
            kept.collection::<Document>("posts")
                .count(Filter::new())
                .unwrap(),
            1
        );
        assert_eq!(count(&reader, "posts"), 9);

        drop(kept);
        db.write_batch(vec![insert("posts", 10, 10)]).unwrap();
        assert_eq!(wal_len(&path), 0, "the next commit checkpoints");
        assert_eq!(db.snapshot_info().checkpoints_skipped, 8);
        assert_eq!(count(&reader, "posts"), 10);
    }

    /// A snapshot a reader keeps, forgotten, keeps checkpoints out until
    /// the WAL passes `let_go_wal_bytes`: then a commit asks the readers
    /// to let go (SPEC §189). The snapshot is ended, the checkpoint goes
    /// through, and the reader reads on, the newest. With 0, never.
    #[test]
    fn a_forgotten_snapshot_is_ended_past_the_second_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let options = OpenOptions::default()
            .checkpoint_pages(1)
            .checkpoint_wait(Duration::from_millis(5));
        let db = Database::open_with(&path, options.clone().let_go_wal_bytes(0)).unwrap();
        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();
        for n in 1..6 {
            db.write_batch(vec![insert("posts", n, i64::from(n))])
                .unwrap();
        }
        assert_eq!(db.snapshot_info().readers_asked, 0, "never, with 0");
        let first_wal = wal_len(&path);
        assert!(first_wal > 0);
        drop((kept, db));

        let db = Database::open_with(&path, options.let_go_wal_bytes(2 * first_wal)).unwrap();
        let kept = reader.snapshot().unwrap();
        let mut n = 6;
        while db.snapshot_info().readers_asked == 0 {
            assert!(n < 100, "asked at last");
            db.write_batch(vec![insert("posts", n, i64::from(n))])
                .unwrap();
            n += 1;
        }
        assert_eq!(wal_len(&path), 0, "checkpointed when asked");
        assert!(matches!(
            kept.collection::<Document>("posts").count(Filter::new()),
            Err(crate::Error::SnapshotTooOld)
        ));
        assert_eq!(count(&reader, "posts"), usize::from(n - 1));
    }

    /// A check whose reader is asked to let go while it reads fails as too
    /// old (SPEC §189.7), not a report of the reads that failed, nor of
    /// pages the writer wrote meanwhile called damaged.
    #[test]
    fn a_check_whose_reader_lets_go_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let options = OpenOptions::default()
            .checkpoint_pages(1)
            .checkpoint_wait(Duration::from_millis(5))
            .let_go_wal_bytes(1);
        let db = Database::open_with(&path, options).unwrap();
        fill(&db, "posts");
        let reader = open_read_only(&path).unwrap();
        drop(reader.snapshot().unwrap());

        let writer = db.clone();
        let asked_before = db.snapshot_info().readers_asked;
        kept_pages(&reader).before_next_file_read(move || {
            for n in 0..100 {
                if writer.snapshot_info().readers_asked > asked_before {
                    return;
                }
                writer
                    .write_batch(vec![insert("other", n, i64::from(n))])
                    .unwrap();
            }
            panic!("never asked");
        });
        assert!(matches!(reader.check(), Err(crate::Error::SnapshotTooOld)));
        assert!(db.snapshot_info().readers_asked > asked_before);
        assert!(reader.check().unwrap().is_ok(), "the next check reads on");
    }

    /// The same for a snapshot the memory limit ends while it is checked
    /// (SPEC §83): too old, not a report of the reads that failed.
    #[test]
    fn a_check_whose_snapshot_the_memory_limit_ends_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let options = OpenOptions::default()
            .cache_size(0)
            .snapshot_memory(4 * PAGE_SIZE);
        let db = Database::open_with(dir.path().join("test.trunkdb"), options).unwrap();
        fill(&db, "posts");
        db.checkpoint().unwrap();
        let kept = db.snapshot().unwrap();

        let writer = db.clone();
        db.inner.pages.before_next_file_read(move || {
            writer.drop_collection("posts").unwrap();
        });
        assert!(matches!(kept.check(), Err(crate::Error::SnapshotTooOld)));
        assert!(db.check().unwrap().is_ok());
    }

    /// Beside a kept snapshot, a checkpoint asked for fails with
    /// `WouldBlock` after its wait, and `compact` is refused at once, as
    /// beside a snapshot in the writer's own process (SPEC §185.4).
    #[test]
    fn a_checkpoint_asked_for_and_compact_are_refused_beside_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let wait = Duration::from_millis(30);
        let db = Database::open_with(&path, OpenOptions::default().checkpoint_wait(wait)).unwrap();
        // Pages freed, for a compaction that changes the file.
        fill(&db, "gone");
        db.drop_collection("gone").unwrap();
        db.write_batch(two_collection_batch()).unwrap();
        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();

        let start = Instant::now();
        let Err(crate::Error::Io(e)) = db.checkpoint() else {
            panic!("a checkpoint beneath a reader");
        };
        assert!(start.elapsed() >= wait);
        assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}");
        assert!(wal_len(&path) > 0, "the pages wait in the WAL");
        assert!(matches!(db.compact(), Err(crate::Error::SnapshotOpen)));
        assert_two_collection_batch_present(&reader);

        drop(kept);
        db.checkpoint().unwrap();
        assert_eq!(wal_len(&path), 0);
        db.compact().unwrap();
        assert_two_collection_batch_present(&reader);
    }

    /// The readers' lock held shared the way a reader of another kind
    /// would hold it, one that never looks at the request to let go (SPEC
    /// §189): a release of this format whose watcher is stuck, say.
    fn a_reader_that_does_not_let_go(path: &Path) -> std::fs::File {
        let [_, readers, _, _] = crate::storage::lock_files::lock_paths(path);
        let file = std::fs::File::open(readers).unwrap();
        file.lock_shared().unwrap();
        file
    }

    /// The last handle's checkpoint left for a reader leaves the WAL; the
    /// next open has to write it back, so it asks the readers to let go
    /// and waits `wait_for_readers`. A reader that doesn't, the open
    /// fails with `WouldBlock`, having written nothing; once it is done
    /// the open recovers.
    #[test]
    fn an_open_that_has_to_write_waits_for_readers_then_fails() {
        let (_dir, path, db) = open_temp();
        let reader = open_read_only(&path).unwrap();
        let stuck = a_reader_that_does_not_let_go(&path);
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        assert_two_collection_batch_present(&reader);
        let kept = reader.snapshot().unwrap();
        assert!(
            wal_len(&path) > 0,
            "the last checkpoint left for the reader"
        );

        let before = files(&path);
        // Long enough for the watcher to look many times, on a busy machine
        // too: the `LET_GO_WAIT` a checkpoint's ask has.
        let wait = crate::storage::lock_files::LET_GO_WAIT;
        let options = OpenOptions::default().wait_for_readers(wait);
        let start = Instant::now();
        let Err(crate::Error::Io(e)) = Database::open_with(&path, options.clone()) else {
            panic!("an open that recovers beneath a reader");
        };
        assert!(start.elapsed() >= wait);
        assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
        assert!(
            e.to_string().contains("another process is reading it"),
            "{e}"
        );
        assert_eq!(files(&path), before, "nothing written");
        // The reader that let go when the open asked reads on, with
        // nothing new to read: a store built anew (SPEC §189).
        assert!(matches!(
            kept.collection::<Document>("posts").count(Filter::new()),
            Err(crate::Error::SnapshotTooOld)
        ));
        drop(kept);
        assert_two_collection_batch_present(&reader);

        drop(stuck);
        let db = Database::open_with(&path, options).unwrap();
        assert_eq!(wal_len(&path), 0, "written back");
        assert_two_collection_batch_present(&db);
    }

    /// Beside a reader that doesn't let go, a commit asks in vain, and
    /// asks again only `ASK_AGAIN_AFTER` later; a reader that did let go
    /// reads on all the same, with a store built anew (SPEC §189).
    #[test]
    fn a_reader_that_does_not_let_go_is_asked_once_in_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let options = OpenOptions::default()
            .checkpoint_pages(1)
            .checkpoint_wait(Duration::from_millis(5))
            .let_go_wal_bytes(1);
        let db = Database::open_with(&path, options).unwrap();
        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();
        let stuck = a_reader_that_does_not_let_go(&path);
        for n in 1..5 {
            db.write_batch(vec![insert("posts", n, i64::from(n))])
                .unwrap();
        }
        assert_eq!(db.snapshot_info().readers_asked, 1, "once in ten seconds");
        assert!(wal_len(&path) > 0, "left for the reader that stays");
        assert!(matches!(
            kept.collection::<Document>("posts").count(Filter::new()),
            Err(crate::Error::SnapshotTooOld)
        ));
        assert_eq!(
            count(&reader, "posts"),
            4,
            "read on, though nothing was written"
        );
        drop(stuck);
    }

    /// An open that has to write asks the readers to let go (SPEC §189):
    /// a snapshot a reader keeps is ended, the open recovers, and the
    /// reader's next read sees what it recovered.
    #[test]
    fn an_open_that_has_to_write_asks_readers_to_let_go() {
        let (_dir, path, db) = open_temp();
        let reader = open_read_only(&path).unwrap();
        let kept = reader.snapshot().unwrap();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        assert!(wal_len(&path) > 0);

        let db = Database::open(&path).unwrap();
        assert_eq!(wal_len(&path), 0, "written back");
        let posts = kept.collection::<Document>("posts");
        assert!(matches!(
            posts.count(Filter::new()),
            Err(crate::Error::SnapshotTooOld)
        ));
        assert_two_collection_batch_present(&reader);
        assert_two_collection_batch_present(&db);
    }

    /// Readers that each read for a moment, one overlapping the next,
    /// don't keep the checkpoint out: the gate gives it a turn, so no two
    /// commits in a row leave it. Every read sees a whole commit, and
    /// none an older one than the read before it.
    #[test]
    fn readers_in_turn_let_the_checkpoint_through_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let options = OpenOptions::default()
            .checkpoint_pages(1)
            .checkpoint_wait(Duration::from_secs(10));
        let db = Database::open_with(&path, options).unwrap();
        db.write_batch(vec![insert("posts", 0, 0)]).unwrap();
        let reader = open_read_only(&path).unwrap();
        let stop = AtomicBool::new(false);
        let commits = 20;
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let mut last = 0;
                        while !stop.load(Ordering::Relaxed) {
                            let seen = count(&reader, "posts");
                            assert!(seen >= last, "{seen} after {last}");
                            last = seen;
                        }
                    })
                })
                .collect();
            for n in 1..=commits {
                db.write_batch(vec![insert("posts", n, i64::from(n))])
                    .unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            for reader in readers {
                reader.join().unwrap();
            }
        });
        let skipped = db.snapshot_info().checkpoints_skipped;
        assert!(skipped <= u64::from(commits) / 2, "{skipped} skipped");
        assert_eq!(count(&reader, "posts"), commits as usize + 1);
    }

    /// A reader in a directory it may not write, where no writer has made
    /// the lock files, holds the file itself, as §88 has it: a writer's
    /// open fails beside it (SPEC §185.6).
    #[cfg(unix)]
    #[test]
    fn a_reader_without_lock_files_it_can_make_holds_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        // A file that came without them: copied, say.
        for lock in crate::storage::lock_files::lock_paths(&path) {
            std::fs::remove_file(lock).unwrap();
        }
        let set = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set(0o555);
        let root = std::fs::File::create(dir.path().join("probe")).is_ok();
        let reader = open_read_only(&path);
        set(0o755);
        if root {
            return;
        }
        let reader = reader.unwrap();
        assert!(in_use(Database::open(&path)), "the writer's step 2");
        assert_two_collection_batch_present(&reader);
        drop(reader);
        Database::open(&path).unwrap();
    }

    /// The file only has to be readable.
    #[cfg(unix)]
    #[test]
    fn a_read_only_open_opens_a_file_it_may_not_write() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        std::fs::remove_file(dir.path().join("test.trunkdb.wal")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

        let opened = open_read_only(&path);
        let read_write = Database::open(&path);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_write.is_err(), "the test can't take write access away");
        assert_two_collection_batch_present(&opened.unwrap());
    }

    /// Pointing `open` at someone else's small file must neither
    /// overwrite it nor leave a WAL file behind.
    #[test]
    fn opening_a_foreign_file_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"my notes").unwrap();

        assert!(matches!(
            Database::open(&path),
            Err(crate::Error::Format(crate::FormatError::NotTrunkdb))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"my notes");
        assert!(!dir.path().join("notes.txt.wal").exists());
    }

    /// Both opens: `open` and a read-only one.
    fn both_opens(path: &Path) -> [crate::Result<Database>; 2] {
        [Database::open(path), open_read_only(path)]
    }

    /// The format error an open of `path` met, both opens agreeing, with
    /// its message; the file's bytes are what they were.
    fn format_error_of(path: &Path) -> (crate::FormatError, String) {
        let before = std::fs::read(path).unwrap();
        let [writing, read_only] = both_opens(path).map(|result| match result {
            Err(crate::Error::Format(format)) => format,
            other => panic!("expected a format error, got {:?}", other.err()),
        });
        assert_eq!(writing, read_only);
        assert_eq!(std::fs::read(path).unwrap(), before, "nothing changed");
        let message = crate::Error::Format(writing.clone()).to_string();
        (writing, message)
    }

    /// The header's format version, replaced in place; its checksum no
    /// longer matches, which an unreadable format is reported before.
    fn set_format_version(path: &Path, version: u32) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[28..32].copy_from_slice(&version.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    /// A file an open can't read at all comes back as `Error::Format`,
    /// saying which case, with the same words as before it was typed
    /// (SPEC §92).
    #[test]
    fn an_open_says_which_file_it_cannot_read() {
        let (dir, path, db) = open_temp();
        drop(db);
        let database = std::fs::read(&path).unwrap();

        let foreign = dir.path().join("foreign.bin");
        for bytes in [vec![b'x'; PAGE_SIZE * 2], b"my notes".to_vec()] {
            std::fs::write(&foreign, &bytes).unwrap();
            assert_eq!(
                format_error_of(&foreign),
                (
                    crate::FormatError::NotTrunkdb,
                    "not a trunkdb file (bad magic)".to_string()
                )
            );
        }

        for (version, expected, message) in [
            (
                0,
                crate::FormatError::Unversioned,
                "file was written before format versioning (trunkdb 0.1.0 or an early \
                 development build), which this build can't read",
            ),
            (
                19,
                crate::FormatError::Newer {
                    found: 19,
                    current: 18,
                },
                "file has format 19, newer than this build's 18 — open it with a newer trunkdb",
            ),
            (
                5,
                crate::FormatError::Older {
                    found: 5,
                    oldest: 6,
                    current: 18,
                },
                "file has format 5, older than this build's 18: export it with the trunkdb \
                 version that wrote it (`trunkdb export`), and import the export into a new \
                 file with this one",
            ),
        ] {
            std::fs::write(&path, &database).unwrap();
            set_format_version(&path, version);
            assert_eq!(
                format_error_of(&path),
                (expected, message.to_string()),
                "format {version}"
            );
        }
    }

    /// The WAL beside the file is checked the same way: another
    /// program's bytes, or a version this build doesn't read.
    #[test]
    fn an_open_says_which_wal_it_cannot_read() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        let wal = path.with_extension("trunkdb.wal");

        let mut newer = b"TRUNKWAL".to_vec();
        newer.extend_from_slice(&5u32.to_le_bytes());
        for (bytes, expected, message) in [
            (
                b"some other program's log".to_vec(),
                crate::FormatError::WalNotTrunkdb,
                "not a trunkdb page-image WAL (bad magic) — possibly one written by an older trunkdb",
            ),
            (
                newer,
                crate::FormatError::WalVersion { found: 5 },
                "unsupported WAL version 5, this build reads 2 to 4",
            ),
        ] {
            std::fs::write(&wal, &bytes).unwrap();
            assert_eq!(format_error_of(&path), (expected, message.to_string()));
            assert_eq!(
                std::fs::read(&wal).unwrap(),
                bytes,
                "the WAL is left as it is"
            );
        }
        std::fs::remove_file(&wal).unwrap();
        assert_two_collection_batch_present(&Database::open(&path).unwrap());
    }

    /// A batch records its changes only while somebody subscribes, and a
    /// subscription dropped is forgotten at the next report (SPEC §135).
    #[test]
    fn changes_are_recorded_only_for_a_subscriber() {
        let (_dir, _path, db) = open_temp();
        let records = |db: &Database| {
            db.transact(|catalog, store| {
                let recording = catalog.records_changes();
                apply_write_op(catalog, store, &insert("posts", 9, 9))?;
                apply_write_op(
                    catalog,
                    store,
                    &WriteOp::Delete("posts".into(), DocId([9; 16])),
                )?;
                Ok(recording)
            })
            .unwrap()
        };
        let subscribers = |db: &Database| db.inner.writer.lock().unwrap().subscribers.len();
        assert!(!records(&db));
        let changes = db.subscribe().unwrap();
        assert!(records(&db));
        // The published catalog holds nothing of it.
        assert!(!db.current().catalog().records_changes());
        assert_eq!(changes.try_recv(), None, "a batch that changed nothing");
        drop(changes);
        assert_eq!(subscribers(&db), 1, "not noticed before a report");
        db.write_batch(vec![insert("posts", 1, 1)]).unwrap();
        assert_eq!(subscribers(&db), 0);
        assert!(!records(&db));
    }

    #[test]
    fn a_live_query_records_changes_until_it_is_dropped() {
        let (_dir, _path, db) = open_temp();
        let records = |db: &Database| {
            db.transact(|catalog, _| Ok(catalog.records_changes()))
                .unwrap()
        };
        let watchers = |db: &Database| db.inner.writer.lock().unwrap().watchers.len();
        assert!(!records(&db));
        let live = Collection::<Document>::new(db.clone(), "posts")
            .watch(Filter::new())
            .unwrap();
        assert!(records(&db), "a watcher alone records");
        assert!(!db.current().catalog().records_changes());
        db.write_batch(vec![insert("posts", 1, 1)]).unwrap();
        assert!(live.try_recv().is_some());
        drop(live);
        // Noticed at the next change to its collection, not before.
        db.write_batch(vec![insert("other", 2, 2)]).unwrap();
        assert_eq!(watchers(&db), 1);
        db.write_batch(vec![insert("posts", 3, 3)]).unwrap();
        assert_eq!(watchers(&db), 0);
        assert!(!records(&db));
    }

    #[test]
    fn a_live_aggregate_records_changes_until_it_is_dropped() {
        let (_dir, _path, db) = open_temp();
        let records = |db: &Database| {
            db.transact(|catalog, _| Ok(catalog.records_changes()))
                .unwrap()
        };
        let aggregates = |db: &Database| db.inner.writer.lock().unwrap().aggregates.len();
        let count = crate::query::Aggregate::new().count().named("n");
        let live = Collection::<Document>::new(db.clone(), "posts")
            .watch_aggregate(Filter::new(), &count)
            .unwrap();
        assert!(records(&db), "a live aggregate alone records");
        assert!(live.try_recv().is_some(), "the first row");
        db.write_batch(vec![insert("posts", 1, 1)]).unwrap();
        assert!(live.try_recv().is_some());
        drop(live);
        db.write_batch(vec![insert("other", 2, 2)]).unwrap();
        assert_eq!(
            aggregates(&db),
            1,
            "not noticed before its collection changes"
        );
        db.write_batch(vec![insert("posts", 3, 3)]).unwrap();
        assert_eq!(aggregates(&db), 0);
        assert!(!records(&db));
    }

    /// What isn't a format question stays `Error::Io`: damage is
    /// `InvalidData` — a page size not this build's among it, as trunkdb
    /// has only ever had one — and a file held by a writer is
    /// `WouldBlock` for another writer; a reader opens beside it (SPEC
    /// §185).
    #[test]
    fn damage_and_a_held_file_are_not_format_errors() {
        let (_dir, path, db) = open_temp();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        let database = std::fs::read(&path).unwrap();

        let mut other_page_size = database.clone();
        other_page_size[8..12].copy_from_slice(&4096u32.to_le_bytes());
        let mut bad_checksum = database.clone();
        bad_checksum[100] ^= 0xff;
        for (bytes, words) in [
            (other_page_size, "page size mismatch"),
            (bad_checksum, "damaged"),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            for result in both_opens(&path) {
                match result {
                    Err(crate::Error::Io(e)) => {
                        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
                        assert!(e.to_string().contains(words), "{e}");
                    }
                    other => panic!("expected damage, got {:?}", other.err()),
                }
            }
        }

        std::fs::write(&path, &database).unwrap();
        let _held = Database::open(&path).unwrap();
        let [writing, reading] = both_opens(&path);
        assert!(
            matches!(&writing, Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock),
            "{:?}",
            writing.err()
        );
        assert_two_collection_batch_present(&reading.unwrap());
    }

    #[test]
    fn empty_batch_is_a_harmless_no_op() {
        let (_dir, db) = fresh_db();
        db.write_batch(Vec::new()).unwrap();
    }

    /// An op that can't apply as asked — inserting an id that exists,
    /// updating or deleting one that doesn't — fails the whole batch
    /// with a matchable error, instead of being silently skipped while
    /// the batch reports success.
    #[test]
    fn ops_on_duplicate_or_missing_ids_fail_the_whole_batch() {
        let (_dir, db) = fresh_db();
        db.write_batch(vec![insert("users", 1, 1)]).unwrap();
        let missing = DocId([9; 16]);

        let cases = [
            (insert("users", 1, 2), "duplicate insert"),
            (
                WriteOp::Update("users".to_string(), missing, value_doc(3)),
                "update of a missing id",
            ),
            (
                WriteOp::Delete("users".to_string(), missing),
                "delete of a missing id",
            ),
            (
                WriteOp::Update("nowhere".to_string(), missing, value_doc(3)),
                "update in a missing collection",
            ),
        ];
        for (op, case) in cases {
            // A valid op first, so the test also proves it's rolled back.
            let result = db.write_batch(vec![insert("posts", 5, 5), op]);
            match (case, result) {
                ("duplicate insert", Err(crate::Error::DuplicateId { collection, id })) => {
                    assert_eq!((collection.as_str(), id), ("users", DocId([1; 16])));
                }
                (_, Err(crate::Error::NotFound { id, .. })) if case != "duplicate insert" => {
                    assert_eq!(id, missing);
                }
                (_, other) => panic!("{case}: unexpected {other:?}"),
            }
            assert_eq!(get(&db, "posts", 5), None, "{case}: batch not rolled back");
        }
        assert_eq!(get(&db, "users", 1), Some(Document::Int(1)));
    }

    /// The actual point of a batch: ops can target different collections
    /// and still land as one atomic, durable unit.
    #[test]
    fn write_batch_applies_ops_across_different_collections() {
        let (_dir, db) = fresh_db();

        db.write_batch(two_collection_batch()).unwrap();
        assert_two_collection_batch_present(&db);
    }

    #[test]
    fn recovers_a_batch_that_was_logged_but_never_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);

        assert_two_collection_batch_present(&Database::open(&path).unwrap());
    }

    /// The case the op-level WAL couldn't handle (SPEC §19.1): some of the
    /// batch's pages are in the main file, others aren't — a structurally
    /// half-written file. Writing back every logged page repairs it.
    #[test]
    fn recovers_a_batch_whose_write_back_was_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        let pages = log_batch_then_crash(
            &path,
            &two_collection_batch(),
            CrashPoint::MidWriteBack { pages_written: 1 },
        );
        assert!(pages > 1);

        assert_two_collection_batch_present(&Database::open(&path).unwrap());
    }

    /// A crash mid-write of the header page can leave its first bytes new
    /// and its last ones old: fields and checksum disagree. The batch is
    /// in the WAL, so that's recovered, not reported as damage (SPEC
    /// §40.4). The same mismatch with nothing to recover is damage.
    #[test]
    fn a_header_torn_by_a_crash_is_recovered_from_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        let before = std::fs::read(&path).unwrap();

        log_batch_then_crash(
            &path,
            &two_collection_batch(),
            CrashPoint::MidWriteBack { pages_written: 1 },
        );
        let last_sector = PAGE_SIZE - 512..PAGE_SIZE;
        let mut bytes = std::fs::read(&path).unwrap();
        assert_ne!(bytes[last_sector.clone()], before[last_sector.clone()]);
        bytes[last_sector.clone()].copy_from_slice(&before[last_sector]);
        std::fs::write(&path, &bytes).unwrap();

        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        assert!(db.check().unwrap().is_ok());
        drop(db);

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[PAGE_SIZE - 100] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let err = Database::open(&path).err().expect("damage, not a crash");
        assert!(err.to_string().contains("page 0 is damaged"), "{err}");
    }

    /// `file_info` names the releases that created and last wrote the
    /// file (SPEC §125): this build's for a new one; another's as the
    /// header has them, kept by a read-only open and by an open that
    /// writes nothing; "written by" stamped by the first write, and by a
    /// compaction, which keeps "created by"; an import's new file this
    /// build's alone.
    #[test]
    fn file_info_names_the_releases_that_created_and_wrote_the_file() {
        use crate::release::{RELEASE, Release};
        let releases = |db: &Database| {
            let info = db.file_info().unwrap();
            (info.created_by, info.written_by)
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        assert_eq!(releases(&db), (Some(RELEASE), Some(RELEASE)), "new");
        let tasks = db.collection::<Document>("tasks");
        let pad = "x".repeat(1000);
        for n in 0..200 {
            let task = format!(r#"{{"n": {n}, "pad": "{pad}"}}"#);
            tasks.insert(task.parse::<Document>().unwrap()).unwrap();
        }
        let mut export = Vec::new();
        db.export(&mut export).unwrap();
        drop((tasks, db));

        let created = Release::new(0, 20, 0);
        let written = Release::new(0, 21, 0);
        crate::storage::rewrite_releases(&path, Some(created), Some(written));
        let read_only = Database::open_with(&path, OpenOptions::default().read_only(true)).unwrap();
        assert_eq!(releases(&read_only), (Some(created), Some(written)));
        drop(read_only);
        drop(Database::open(&path).unwrap());
        let db = Database::open_with(&path, OpenOptions::default().read_only(true)).unwrap();
        assert_eq!(
            releases(&db),
            (Some(created), Some(written)),
            "an open that writes nothing stamps nothing"
        );
        drop(db);

        let db = Database::open(&path).unwrap();
        db.collection::<Document>("tasks")
            .insert(r#"{"n": 20}"#.parse::<Document>().unwrap())
            .unwrap();
        assert_eq!(releases(&db), (Some(created), Some(RELEASE)));
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(releases(&db), (Some(created), Some(RELEASE)), "reopened");
        drop(db);

        crate::storage::rewrite_releases(&path, Some(created), Some(written));
        let db = Database::open(&path).unwrap();
        db.collection::<Document>("tasks")
            .delete_many(Filter::new().lt("n", 150))
            .unwrap();
        drop(db);
        crate::storage::rewrite_releases(&path, Some(created), Some(written));
        let db = Database::open(&path).unwrap();
        let compacted = db.compact().unwrap();
        assert!(
            compacted.pages_after < compacted.pages_before,
            "{compacted:?}"
        );
        assert_eq!(releases(&db), (Some(created), Some(RELEASE)), "compacted");
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(releases(&db), (Some(created), Some(RELEASE)));
        drop(db);

        let imported = Database::open(dir.path().join("imported.trunkdb")).unwrap();
        imported.import(&export[..]).unwrap();
        assert_eq!(releases(&imported), (Some(RELEASE), Some(RELEASE)));
    }

    /// The stamp is in the batch's header image, so a crash after the
    /// batch was logged restores it with the rest of the header (SPEC
    /// §125.2, §85).
    #[test]
    fn a_crash_after_the_stamp_was_logged_restores_it() {
        use crate::release::{RELEASE, Release};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        let created = Release::new(0, 20, 0);
        crate::storage::rewrite_releases(&path, Some(created), Some(Release::new(0, 21, 0)));

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        let info = db.file_info().unwrap();
        assert_eq!(
            (info.created_by, info.written_by),
            (Some(created), Some(RELEASE))
        );
        assert!(db.check().unwrap().is_ok());
    }

    /// Damaged header fields (a page count of 0) in a file that is ours
    /// are replaced from the WAL's header image, and are damage when the
    /// WAL has none (SPEC §85).
    #[test]
    fn damaged_header_fields_are_recovered_from_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::BeforeCheckpoint);

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12..20].copy_from_slice(&0u64.to_le_bytes()); // page count
        std::fs::write(&path, &bytes).unwrap();
        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        assert!(db.check().unwrap().is_ok());
        drop(db);

        // Nothing in the WAL now: the same damage is reported.
        bytes = std::fs::read(&path).unwrap();
        bytes[12..20].copy_from_slice(&0u64.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let err = Database::open(&path).err().expect("damage");
        assert!(err.to_string().contains("header counts 0 pages"), "{err}");
    }

    /// A batch logged in several records (SPEC §91) — here a compaction,
    /// two pages a record — is recovered whole from the whole WAL, and
    /// not at all from one cut anywhere before its end: then the file is
    /// as it was before the batch, and sound.
    #[test]
    fn a_batch_in_several_records_is_recovered_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let never = OpenOptions::default().checkpoint_pages(usize::MAX);
        let db = Database::open_with(&path, never).unwrap();
        fill(&db, "kept");
        fill(&db, "dropped");
        db.drop_collection("dropped").unwrap();
        db.checkpoint().unwrap();
        let before = (db.state().store.file_bytes(), contents(&db, "kept"));
        let pages_before = db.file_info().unwrap().pages;

        db.state().wal().set_record_pages(2);
        // A compaction's commit writes it back at once (SPEC §123.3):
        // that write-back fails before its first page, so the compaction
        // is in the WAL alone.
        db.state().store.pages.fail_write_backs(1, 0);
        let compacted = db.compact().unwrap();
        assert!(compacted.pages_after < pages_before);
        assert_eq!(db.state().store.file_bytes(), before.0, "not written back");
        let wal = std::fs::read(dir.path().join("test.trunkdb.wal")).unwrap();
        let record = 16 + 2 * (8 + crate::storage::USABLE_PAGE_SIZE);
        let records = (wal.len() - 12).div_ceil(record);
        assert!(records > 20, "{records} records");

        // As a crash leaves them: the file, and so much of the WAL.
        let crashed = |name: &str, wal: &[u8]| {
            let copy = dir.path().join(name);
            std::fs::write(&copy, &before.0).unwrap();
            std::fs::write(dir.path().join(format!("{name}.wal")), wal).unwrap();
            Database::open(&copy).unwrap()
        };
        let whole = crashed("whole.trunkdb", &wal);
        assert_eq!(whole.file_info().unwrap().pages, compacted.pages_after);
        assert_eq!(contents(&whole, "kept"), before.1);
        assert!(whole.check().unwrap().is_ok());

        let cuts = [
            12 + record,                 // its first record alone
            12 + (records / 2) * record, // half of them
            12 + (records / 2) * record + 99,
            12 + (records - 1) * record, // all but the last
            wal.len() - 1,
        ];
        for (i, cut) in cuts.into_iter().enumerate() {
            let torn = crashed(&format!("torn{i}.trunkdb"), &wal[..cut]);
            assert_eq!(torn.file_info().unwrap().pages, pages_before, "cut {i}");
            assert_eq!(contents(&torn, "kept"), before.1, "cut {i}");
            assert!(torn.check().unwrap().is_ok(), "cut {i}");
        }
    }

    /// Writing back pages that are already in the main file changes
    /// nothing — no duplicate documents, no error.
    #[test]
    fn recovering_an_already_written_back_batch_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::BeforeCheckpoint);

        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        assert_eq!(
            db.collection::<Document>("posts")
                .find(Filter::default())
                .unwrap()
                .len(),
            1
        );
    }

    /// A crash during `log` that got only part of a batch onto disk must
    /// leave the database showing none of it after recovery.
    #[test]
    fn a_batch_torn_while_being_logged_is_not_recovered_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let wal_path = dir.path().join("test.trunkdb.wal");
        let len = std::fs::metadata(&wal_path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        let db = Database::open(&path).unwrap();
        assert_eq!(get(&db, "posts", 1), None);
        assert_eq!(get(&db, "authors", 2), None);
    }

    /// `open` must clear a torn tail even when nothing was recovered from
    /// it — otherwise the next batch would be appended after the garbage,
    /// and the open after that would find a bad checksum mid-file.
    #[test]
    fn a_torn_wal_tail_does_not_break_later_batches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let wal_path = dir.path().join("test.trunkdb.wal");
        let len = std::fs::metadata(&wal_path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        {
            let db = Database::open(&path).unwrap();
            db.write_batch(vec![insert("users", 3, 30)]).unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(get(&db, "users", 3), Some(Document::Int(30)));
    }

    /// Real rollback (formerly SPEC §17.3's known gap): op 1 succeeds and
    /// even creates a new collection, op 2 writes a document large enough
    /// for overflow pages; op 3 is a duplicate id. Nothing of the batch
    /// may remain — not the documents, not the collection op 1 created
    /// (neither in the file nor in the catalog cache), and not the pages
    /// they took.
    #[test]
    fn a_failed_batch_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("users", 1, 1)]).unwrap();
        let file_len = std::fs::metadata(&path).unwrap().len();

        let large = obj(Document::Binary(vec![0u8; 20_000])); // needs overflow pages
        let result = db.write_batch(vec![
            insert("posts", 2, 2),
            WriteOp::Insert("posts".to_string(), DocId([3; 16]), large),
            insert("users", 1, 5),
        ]);

        assert!(matches!(result, Err(crate::Error::DuplicateId { .. })));
        assert_eq!(get(&db, "posts", 3), None);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), file_len);
        assert!(result.is_err());
        assert_eq!(get(&db, "posts", 2), None);
        assert!(db.state().catalog().get("posts").is_none());

        // The database keeps working, and the next batch that does create
        // "posts" gets a consistent collection, also after a reopen.
        db.write_batch(vec![insert("posts", 4, 4)]).unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(get(&db, "users", 1), Some(Document::Int(1)));
        assert_eq!(get(&db, "posts", 4), Some(Document::Int(4)));
        assert_eq!(
            db.collection::<Document>("posts")
                .find(Filter::default())
                .unwrap()
                .len(),
            1
        );
    }

    fn wal_len(path: &Path) -> u64 {
        let mut wal = path.as_os_str().to_os_string();
        wal.push(".wal");
        std::fs::metadata(wal).unwrap().len()
    }

    /// A commit only logs (SPEC §51): the batch is in the WAL, not the
    /// main file, until a checkpoint — and readable all along.
    #[test]
    fn a_commit_logs_and_a_checkpoint_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        // Through the store's handle: Windows won't let a second one read
        // a locked file.
        let file = || db.state().store.file_bytes();
        let empty = file();

        db.write_batch(two_collection_batch()).unwrap();
        assert_two_collection_batch_present(&db);
        assert_eq!(file(), empty, "the main file waits");
        assert!(wal_len(&path) > 0);

        db.checkpoint().unwrap();
        assert_ne!(file(), empty);
        assert_eq!(wal_len(&path), 0);
        assert_two_collection_batch_present(&db);
    }

    /// How many committed pages wait for a checkpoint after one small
    /// commit, in a database opened with `options`.
    fn pages_waiting_after_one_commit(options: OpenOptions) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with(dir.path().join("test.trunkdb"), options).unwrap();
        let doc = obj(Document::String("x".into()));
        db.write_batch(vec![WriteOp::Insert("docs".into(), DocId([1; 16]), doc)])
            .unwrap();
        db.state().store.unwritten_pages()
    }

    /// `OpenOptions::checkpoint_pages` decides when a commit writes its
    /// pages back: at 0 or 1 right away, at the default only once 4,000
    /// wait — which one small commit doesn't reach — and exactly when
    /// as many as it says are waiting.
    #[test]
    fn checkpoint_pages_sets_when_a_commit_writes_back() {
        let options = OpenOptions::default();
        assert_eq!(
            pages_waiting_after_one_commit(options.clone().checkpoint_pages(0)),
            0
        );
        assert_eq!(
            pages_waiting_after_one_commit(options.clone().checkpoint_pages(1)),
            0
        );
        let waiting = pages_waiting_after_one_commit(options.clone());
        assert!(waiting > 1);

        let just_enough = options.clone().checkpoint_pages(waiting);
        assert_eq!(pages_waiting_after_one_commit(just_enough), 0);
        let one_short = options.checkpoint_pages(waiting + 1);
        assert_eq!(pages_waiting_after_one_commit(one_short), waiting);
    }

    /// Commits that keep changing the same few pages leave few distinct
    /// pages waiting but a WAL that grows with every commit. Returns the
    /// WAL's longest length over 200 such commits, and how many pages
    /// waited at the end.
    fn hot_page_wal_peak(options: OpenOptions) -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open_with(&path, options).unwrap();
        let first = obj(Document::String("first".into()));
        db.write_batch(vec![WriteOp::Insert("docs".into(), DocId([1; 16]), first)])
            .unwrap();
        let mut peak = 0;
        for i in 0..200u32 {
            let doc = obj(Document::String(format!("value {i}")));
            db.write_batch(vec![WriteOp::Update("docs".into(), DocId([1; 16]), doc)])
                .unwrap();
            peak = peak.max(wal_len(&path));
        }
        let waiting = db.state().store.unwritten_pages();
        (peak, waiting)
    }

    /// `OpenOptions::checkpoint_wal_bytes` bounds the WAL when the page
    /// threshold never fires (SPEC §76).
    #[test]
    fn checkpoint_wal_bytes_bounds_the_wal_when_few_pages_change() {
        let many_pages = OpenOptions::default().checkpoint_pages(1_000_000);
        // Without the guard, 200 commits of the same page: 200 images.
        let (unbounded, waiting) =
            hot_page_wal_peak(many_pages.clone().checkpoint_wal_bytes(u64::MAX));
        assert!(unbounded > 200 * PAGE_SIZE as u64, "{unbounded}");
        assert!(waiting > 0);

        // A limit of 20 page images: the commit that reaches it empties
        // the WAL, so it is seen only just under the limit.
        let limit = 20 * PAGE_SIZE as u64;
        let (peak, _) = hot_page_wal_peak(many_pages.checkpoint_wal_bytes(limit));
        assert!(peak < limit, "{peak}");
        assert!(peak > limit / 2, "{peak}");
    }

    /// The defaults: 4,000 pages, and a WAL of twice their bytes, 65.5 MB
    /// (SPEC §123).
    #[test]
    fn the_defaults_are_4000_pages_and_a_wal_of_twice_their_bytes() {
        let (_dir, db) = fresh_db();
        let state = db.state();
        assert_eq!(state.checkpoint_pages, 4000);
        assert_eq!(state.checkpoint_wal_bytes, 2 * 4000 * 8192);
    }

    /// Unset, the limit is twice the bytes of `checkpoint_pages` pages: at
    /// 5 pages, 10 page images, so 200 commits of one page checkpoint.
    #[test]
    fn checkpoint_wal_bytes_defaults_to_twice_the_page_threshold() {
        let options = OpenOptions::default().checkpoint_pages(5);
        let (peak, _) = hot_page_wal_peak(options.clone());
        assert!(peak < 40 * PAGE_SIZE as u64, "{peak}");
        let explicit = options.checkpoint_wal_bytes(u64::MAX);
        assert!(hot_page_wal_peak(explicit).0 > 200 * PAGE_SIZE as u64);
    }

    /// A `checkpoint_pages` too large for the default WAL limit's bytes
    /// leaves that limit at its largest, not wrapped round to a small one
    /// (SPEC §89): `usize::MAX` checkpoints neither by pages nor by WAL.
    #[test]
    fn a_huge_checkpoint_pages_leaves_the_default_wal_limit_at_its_largest() {
        let pages = 1usize << 50; // times 16 KB is 2^64: one past u64::MAX
        for huge in [usize::MAX, pages] {
            let options = OpenOptions::default().checkpoint_pages(huge);
            let (peak, waiting) = hot_page_wal_peak(options);
            assert!(peak > 200 * PAGE_SIZE as u64, "{huge}: {peak}");
            assert!(waiting > 0, "{huge}");
        }
    }

    /// Enough waiting pages, and the commit writes them back itself: at
    /// the default, the commit that brings 4,000 to wait, not one before
    /// it (SPEC §123).
    #[test]
    fn a_commit_checkpoints_once_enough_pages_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        let big = obj(Document::String("x".repeat(6000)));
        // The default, as a number: the test pins it (SPEC §123).
        let checkpoint_pages = 4000;
        let mut waiting = 0;
        for commit in 0..100u8 {
            let ops = (0..50u8)
                .map(|i| {
                    let id = DocId([commit, i, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7]);
                    WriteOp::Insert("big".into(), id, big.clone())
                })
                .collect();
            db.write_batch(ops).unwrap();
            let now = db.state().store.unwritten_pages();
            if now < waiting {
                // This commit's pages brought it over the line: some 50
                // pages of big documents, and the pages above them.
                assert_eq!(now, 0);
                assert!(waiting < checkpoint_pages, "{waiting}");
                assert!(waiting + 60 >= checkpoint_pages, "{waiting}");
                assert!(commit > 5, "{commit}");
                assert_eq!(wal_len(&path), 0);
                return;
            }
            assert!(wal_len(&path) > 0);
            waiting = now;
        }
        panic!("no checkpoint after {waiting} pages");
    }

    /// Dropping the last handle writes back what's committed: the main
    /// file is complete without its WAL.
    #[test]
    fn dropping_the_last_handle_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        let other = db.clone();
        db.write_batch(two_collection_batch()).unwrap();
        drop(db);
        assert!(wal_len(&path) > 0, "a handle is left");
        drop(other);
        assert_eq!(wal_len(&path), 0);
        std::fs::remove_file(dir.path().join("test.trunkdb.wal")).unwrap();
        assert_two_collection_batch_present(&Database::open(&path).unwrap());
    }

    /// A checkpoint that fails leaves the batch committed and readable;
    /// the next one writes it back.
    #[test]
    fn a_failed_checkpoint_is_retried_by_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();

        db.write_batch(two_collection_batch()).unwrap();
        db.state().store.pages.fail_write_backs(1, 1);
        assert!(db.checkpoint().is_err());
        assert_two_collection_batch_present(&db);
        assert!(wal_len(&path) > 0, "the WAL still holds the batch");
        db.checkpoint().unwrap();
        assert_eq!(wal_len(&path), 0);
        assert_two_collection_batch_present(&db);
    }

    /// Several committed batches wait, each rewriting the same documents;
    /// the checkpoint writing them back is cut short after any number of
    /// pages, and so is the one at drop — as if the process died there.
    /// The next open restores all of them in order: the last batch's
    /// values everywhere (SPEC §51).
    #[test]
    fn batches_cut_short_mid_checkpoint_are_recovered_in_order() {
        // A page each: the batches span dozens of pages.
        let big =
            |round: i64, id: u8| Document::String(format!("{round}-{id}-{}", "x".repeat(5000)));
        for fails_after in [0, 1, 3, 7, 20] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.trunkdb");
            let db = Database::open(&path).unwrap();
            for round in 0..3i64 {
                let ops = (1..=30u8)
                    .map(|id| {
                        let (id, value) = (DocId([id; 16]), obj(big(round, id)));
                        match round {
                            0 => WriteOp::Insert("docs".into(), id, value),
                            _ => WriteOp::Update("docs".into(), id, value),
                        }
                    })
                    .collect();
                db.write_batch(ops).unwrap();
            }
            {
                let state = db.state();
                assert!(state.store.unwritten_pages() > fails_after);
                state.store.pages.fail_write_backs(2, fails_after);
            }
            assert!(db.checkpoint().is_err());
            drop(db);

            let db = Database::open(&path).unwrap();
            for id in 1..=30u8 {
                assert_eq!(
                    get(&db, "docs", id),
                    Some(big(2, id)),
                    "{fails_after}: {id}"
                );
            }
            assert!(db.check().unwrap().is_ok(), "{fails_after}");
        }
    }

    /// Checkpoints that keep failing, the one at drop included, lose
    /// nothing: the next open writes the batch back from the WAL.
    #[test]
    fn checkpoints_that_keep_failing_leave_it_to_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();

        db.write_batch(two_collection_batch()).unwrap();
        db.state().store.pages.fail_write_backs(2, 1);
        assert!(db.checkpoint().is_err());
        assert_two_collection_batch_present(&db);
        drop(db);
        assert!(wal_len(&path) > 0);

        assert_two_collection_batch_present(&Database::open(&path).unwrap());
    }

    #[test]
    fn a_crash_during_apply_leaves_the_pre_batch_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());

        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::DuringApply);

        let db = Database::open(&path).unwrap();
        assert_eq!(get(&db, "posts", 1), None);
        assert!(db.state().catalog().get("posts").is_none());
    }

    /// A fresh file's first write is the catalog bootstrap. A crash at any
    /// point of it must leave a file that opens cleanly — either fresh
    /// again, or completed from the WAL — never "header but no catalog".
    #[test]
    fn a_crash_at_any_point_of_the_catalog_bootstrap_leaves_an_openable_file() {
        let dir = tempfile::tempdir().unwrap();

        // Crash before anything was logged: the file stays empty.
        let path = dir.path().join("unlogged.trunkdb");
        {
            let mut store = FileStore::open(&path).unwrap();
            store.begin();
            Catalog::load(&mut store).unwrap();
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        Database::open(&path).unwrap();

        // Crash after the log, with 0..all of its pages written back.
        let page_count = 2; // header + catalog page
        for pages_written in 0..=page_count {
            let path = dir.path().join(format!("cut{pages_written}.trunkdb"));
            {
                let (mut wal, _) = WalDurability::open(&path).unwrap();
                let mut store = FileStore::open(&path).unwrap();
                store.begin();
                Catalog::load(&mut store).unwrap();
                let pages: Vec<(PageId, &[u8])> = store.dirty_pages().collect();
                assert_eq!(pages.len(), page_count);
                wal.log(&pages).unwrap();
                drop(pages);
                if pages_written < page_count {
                    store.pages.fail_write_backs(1, pages_written);
                    store.write_back().unwrap_err();
                } else {
                    store.write_back().unwrap();
                }
            }

            let db = Database::open(&path).unwrap();
            db.write_batch(vec![insert("users", 1, 1)]).unwrap();
            drop(db);
            assert_eq!(
                get(&Database::open(&path).unwrap(), "users", 1),
                Some(Document::Int(1)),
                "cut after {pages_written} pages"
            );
        }
    }

    /// The regression test for the bug that motivated the page-image WAL
    /// (SPEC §19.1, §19.8): with the op-level WAL, a crash between a B-tree
    /// split's page writes permanently lost committed entries — replaying
    /// the op couldn't repair the broken structure. Here the splitting
    /// insert is cut off after every possible number of written pages;
    /// every committed document must survive every cut, and at least one
    /// cut must actually damage the tree when recovery is skipped (proof
    /// the test reproduces the original failure, not just a no-op).
    #[test]
    fn a_crash_mid_b_tree_split_loses_nothing() {
        use crate::index::{BTreeIndex, Index};

        // Ascending ids, so every insert lands in the rightmost leaf.
        fn key(i: u32) -> DocId {
            let mut bytes = [0u8; 16];
            bytes[12..].copy_from_slice(&i.to_be_bytes());
            DocId(bytes)
        }
        fn op(i: u32) -> WriteOp {
            WriteOp::Insert("pings".to_string(), key(i), value_doc(i as i64))
        }

        /// Stages inserts from `from` on, one by one, until one splits a
        /// leaf — recognizable as a new `IndexLeaf` page in the dirty set
        /// (ascending ids only ever touch the rightmost leaf otherwise).
        /// Rolls everything back — the pages and, like `write_batch`, the
        /// catalog cache (the inserts may have moved `current_data_page`)
        /// — and returns that insert's `i`.
        fn first_splitting_insert(db: &Database, from: u32) -> u32 {
            let mut state = db.state();
            // Destructuring borrows both fields mutably at once, which
            // two separate `state.catalog()`/`state.store` borrows through
            // the guard couldn't.
            let mut catalog = state.catalog().clone();
            let (catalog, store) = (&mut catalog, &mut state.store);
            store.begin();
            let mut leaves = None;
            for i in from..from + 1000 {
                apply_write_op(catalog, store, &op(i)).unwrap();
                let now = store
                    .dirty_pages()
                    .filter(|(_id, page)| page[0] == PageType::IndexLeafPacked as u8)
                    .count();
                if leaves.is_some_and(|before| now > before) {
                    store.rollback();
                    return i;
                }
                leaves = Some(now);
            }
            panic!("no split within 1000 inserts");
        }

        /// Whether every one of `count` entries is reachable in the
        /// `pings` index, reading the file raw — no WAL recovery.
        fn intact_without_recovery(path: &Path, count: u32) -> bool {
            let check = || -> crate::Result<bool> {
                let mut store = FileStore::open(path)?;
                let catalog = Catalog::load(&mut store)?;
                let Some(meta) = catalog.get("pings") else {
                    return Ok(false);
                };
                let index = BTreeIndex::new(meta.index_root);
                if index.scan(&store)?.len() != count as usize {
                    return Ok(false);
                }
                for i in 0..count {
                    if index.lookup(&store, &key(i).0)?.is_none() {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            check().unwrap_or(false)
        }

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.trunkdb");
        let committed = {
            let db = Database::open(&base).unwrap();
            db.write_batch((0..1000).map(op).collect()).unwrap();
            let split_at = first_splitting_insert(&db, 1000);
            db.write_batch((1000..split_at).map(op).collect()).unwrap();
            split_at // documents 0..split_at are committed
        };
        let splitting = op(committed);

        // How many pages the splitting insert changes — more than the
        // two of a plain insert (data page, leaf), or three when the data
        // page is new (plus the header).
        let probe = dir.path().join("probe.trunkdb");
        std::fs::copy(&base, &probe).unwrap();
        let page_count = log_batch_then_crash(
            &probe,
            std::slice::from_ref(&splitting),
            CrashPoint::DuringApply,
        );
        assert!(page_count > 3, "expected a split, got {page_count} pages");

        let mut damaged_cuts = 0;
        for pages_written in 1..page_count {
            let path = dir.path().join(format!("cut{pages_written}.trunkdb"));
            std::fs::copy(&base, &path).unwrap();
            log_batch_then_crash(
                &path,
                std::slice::from_ref(&splitting),
                CrashPoint::MidWriteBack { pages_written },
            );
            if !intact_without_recovery(&path, committed) {
                damaged_cuts += 1;
            }

            let db = Database::open(&path).unwrap();
            let pings = db.collection::<Document>("pings");
            for i in 0..=committed {
                assert_eq!(
                    pings.get(&key(i)).unwrap(),
                    Some(crate::document::with_id(value_doc(i as i64), key(i))),
                    "document {i} after a cut at {pages_written} of {page_count} pages"
                );
            }
            assert_eq!(
                pings.find(Filter::default()).unwrap().len(),
                committed as usize + 1
            );
        }
        assert!(
            damaged_cuts > 0,
            "no cut damaged the tree without recovery — the test doesn't reproduce the bug"
        );
    }

    // --- The thread-safe handle (SPEC §27) ---

    fn open_temp() -> (tempfile::TempDir, std::path::PathBuf, Database) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        (dir, path, db)
    }

    /// Compile-time: if any of these weren't `Send + Sync + 'static`, this
    /// test wouldn't build. `Rc` is neither `Send` nor `Sync`, yet a
    /// collection *of* it still is — the handle holds no `Rc`.
    #[test]
    fn handles_are_send_sync_and_static() {
        fn thread_safe<T: Send + Sync + 'static>() {}
        thread_safe::<Database>();
        thread_safe::<Collection<Document>>();
        thread_safe::<Collection<std::rc::Rc<i64>>>();
        thread_safe::<Batch>();
    }

    #[test]
    fn a_collection_handle_keeps_the_database_open() {
        let (_dir, _path, db) = open_temp();
        let numbers = db.collection::<Num>("numbers");
        drop(db);

        let id = numbers.insert(num(7)).unwrap();
        assert_eq!(numbers.get(&id).unwrap(), Some(num(7)));
    }

    /// Clones are one open database: the file stays locked until the last
    /// handle, wherever it is, is gone.
    #[test]
    fn the_file_is_released_when_the_last_handle_drops() {
        let (_dir, path, db) = open_temp();
        let clone = db.clone();
        let users = db.collection::<Num>("users");
        let id = clone.collection::<Num>("users").insert(num(1)).unwrap();
        assert_eq!(
            users.get(&id).unwrap(),
            Some(num(1)),
            "one database, not two"
        );

        drop(db);
        drop(clone);
        assert!(Database::open(&path).is_err(), "`users` still holds it");
        drop(users);
        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.collection::<Num>("users").get(&id).unwrap(),
            Some(num(1))
        );
    }

    #[test]
    fn writers_on_several_threads_lose_nothing() {
        let (_dir, path, db) = open_temp();
        let threads: Vec<_> = (0..4)
            .map(|t| {
                // Moved into the thread — possible only because the handle
                // borrows nothing (`thread::spawn` needs `'static`).
                let numbers = db.collection::<Num>("numbers");
                std::thread::spawn(move || {
                    for i in 0..10 {
                        numbers.insert(num(t * 100 + i)).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        let mut all = db
            .collection::<Num>("numbers")
            .find(Filter::default())
            .unwrap();
        all.sort();
        let expected: Vec<i64> = (0..4)
            .flat_map(|t| (0..10).map(move |i| t * 100 + i))
            .collect();
        assert_eq!(all, expected);
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.collection::<Num>("numbers")
                .find(Filter::default())
                .unwrap()
                .len(),
            40
        );
    }

    /// Each batch inserts two documents; a reader running alongside must
    /// never count an odd number — a batch holds the write lock from
    /// staging to checkpoint.
    #[test]
    fn readers_never_see_half_a_batch() {
        let (_dir, _path, db) = open_temp();
        let pairs = db.collection::<Num>("pairs");
        let done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..30 {
                    let mut batch = db.batch();
                    batch.insert(&pairs, num(i)).unwrap();
                    batch.insert(&pairs, num(-i)).unwrap();
                    batch.commit().unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            });
            loop {
                let finished = done.load(std::sync::atomic::Ordering::Acquire);
                let count = pairs.find(Filter::default()).unwrap().len();
                assert_eq!(count % 2, 0, "saw {count} documents");
                if finished {
                    break;
                }
            }
        });
        assert_eq!(pairs.find(Filter::default()).unwrap().len(), 60);
    }

    /// A thread that panics mid-write may leave the store staging (SPEC
    /// §22.4); the lock it held is poisoned, and every handle reports
    /// `Error::Poisoned` instead of reading or writing half a batch.
    /// Reopening — once all handles are gone — gets the committed state.
    #[test]
    fn a_panic_mid_write_poisons_every_handle() {
        let (_dir, path, db) = open_temp();
        let numbers = db.collection::<Num>("numbers");
        let id = numbers.insert(num(1)).unwrap();

        let panicked = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut state = db.state();
                    state.store.begin();
                    panic!("simulated bug mid-batch");
                })
                .join()
        });
        assert!(panicked.is_err());

        assert!(matches!(numbers.get(&id), Err(crate::Error::Poisoned)));
        assert!(matches!(
            numbers.insert(num(2)),
            Err(crate::Error::Poisoned)
        ));
        drop((db, numbers));
        let db = Database::open(&path).unwrap();
        let numbers = db.collection::<Num>("numbers");
        assert_eq!(numbers.find(Filter::default()).unwrap(), vec![1]);
    }

    // --- Reads through a snapshot (SPEC §78) ---

    /// While a batch is staged, the snapshot is the commit before it:
    /// a read finds none of the batch, not its documents and not the
    /// collection it made. What the write lock hides today (§27), and
    /// what §79 relies on.
    #[test]
    fn a_snapshot_shows_nothing_of_a_staged_batch() {
        let (_dir, db) = fresh_db();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();

        let mut state = db.state();
        let mut catalog = state.catalog().clone();
        state.store.begin();
        for op in [insert("posts", 2, 20), insert("authors", 3, 30)] {
            apply_write_op(&mut catalog, &mut state.store, &op).unwrap();
        }
        assert!(catalog.get("authors").is_some(), "the batch's own catalog");

        let at = state.snapshot();
        assert!(at.catalog.get("authors").is_none());
        let posts = at.catalog.get("posts").unwrap();
        let entries = BTreeIndex::new(posts.index_root).scan(&at.store).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, DocId([1; 16]).0);
        // The writer's own view has both.
        let staged = catalog.get("posts").unwrap();
        let entries = BTreeIndex::new(staged.index_root).scan(&state.store);
        assert_eq!(entries.unwrap().len(), 2);
        state.store.rollback();
    }

    /// A commit replaces the snapshot; a batch that fails, or changes
    /// nothing, leaves the one there was.
    #[test]
    fn only_a_commit_replaces_the_snapshot() {
        let (_dir, db) = fresh_db();
        let current = |db: &Database| db.state().current.clone();
        let same = |a: &Revision, b: &Revision| Arc::ptr_eq(&a.0, &b.0);
        let opened = current(&db);

        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        let first = current(&db);
        assert!(!same(&opened, &first));
        assert_eq!(first.0.commit.seq(), opened.0.commit.seq() + 1);
        // The one from before is as it was: no such collection.
        assert!(opened.catalog().get("posts").is_none());
        assert!(first.catalog().get("posts").is_some());

        db.write_batch(vec![insert("authors", 2, 20), insert("posts", 1, 11)])
            .unwrap_err();
        assert!(same(&first, &current(&db)), "a failed batch");

        let docs = db.collection::<Document>("posts");
        docs.ensure_index("n").unwrap();
        let indexed = current(&db);
        assert!(!same(&first, &indexed));
        assert!(!docs.ensure_index("n").unwrap(), "it exists");
        assert!(same(&indexed, &current(&db)), "a batch changing nothing");
    }

    // --- A failed log, and the batches committed before it (SPEC §81) ---

    /// The database as a crash right now would leave it: its file and
    /// its WAL as they are on disk, copied, and the copy opened. (The
    /// handle itself can't be dropped for this: that checkpoints.)
    fn as_after_a_crash(db: &Database, path: &Path) -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("crashed.trunkdb");
        std::fs::write(&copy, db.state().store.file_bytes()).unwrap();
        let wal = |path: &Path| {
            let mut wal = path.as_os_str().to_os_string();
            wal.push(".wal");
            std::path::PathBuf::from(wal)
        };
        std::fs::copy(wal(path), wal(&copy)).unwrap();
        let crashed = Database::open(&copy).unwrap();
        (dir, crashed)
    }

    /// A batch whose log fails is taken back, and only it: the batches
    /// committed before it and not yet written back are still in the
    /// WAL, the one durable place they are in. A crash afterwards loses
    /// none of them — it did, when the whole WAL was emptied.
    #[test]
    fn a_failed_log_loses_no_batch_committed_before_it() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        db.write_batch(vec![insert("posts", 2, 20)]).unwrap();
        assert!(db.state().store.unwritten_pages() > 0, "not written back");
        let logged = wal_len(&path);

        db.state().wal().failing_logs = 1;
        let failed = db.write_batch(vec![insert("posts", 3, 30)]);
        assert!(matches!(failed, Err(crate::Error::Io(_))), "{failed:?}");
        assert_eq!(wal_len(&path), logged, "cut back to before the failed log");
        // Rolled back, and the database goes on.
        assert_eq!(get(&db, "posts", 3), None);
        assert_eq!(get(&db, "posts", 2), Some(Document::Int(20)));

        let (_copy, crashed) = as_after_a_crash(&db, &path);
        assert_eq!(get(&crashed, "posts", 1), Some(Document::Int(10)));
        assert_eq!(get(&crashed, "posts", 2), Some(Document::Int(20)));
        assert_eq!(
            get(&crashed, "posts", 3),
            None,
            "the failed batch came back"
        );
        assert!(crashed.check().unwrap().is_ok());
        drop(crashed);

        // A batch after it is logged behind the last good one.
        db.write_batch(vec![insert("posts", 4, 40)]).unwrap();
        let (_copy, crashed) = as_after_a_crash(&db, &path);
        for (id, value) in [(1, Some(10)), (2, Some(20)), (3, None), (4, Some(40))] {
            assert_eq!(get(&crashed, "posts", id), value.map(Document::Int), "{id}");
        }
    }

    /// A checkpoint whose flush fails after it cut the WAL, then a batch
    /// whose log fails: taken back to the empty WAL, so the next batch is
    /// recovered after a crash, where the undo had grown the WAL with
    /// zeros and the open failed (SPEC §128).
    #[test]
    fn a_failed_log_after_a_failed_checkpoint_loses_no_batch() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        db.state().wal().failing_checkpoints = 1;
        db.checkpoint().unwrap(); // the pages are in the file: not an error
        assert_eq!(wal_len(&path), 0);

        db.state().wal().failing_logs = 1;
        assert!(db.write_batch(vec![insert("posts", 2, 20)]).is_err());
        assert_eq!(wal_len(&path), 0, "grown back");
        db.write_batch(vec![insert("posts", 3, 30)]).unwrap();

        let (_copy, crashed) = as_after_a_crash(&db, &path);
        for (id, value) in [(1, Some(10)), (2, None), (3, Some(30))] {
            assert_eq!(get(&crashed, "posts", id), value.map(Document::Int), "{id}");
        }
        assert!(crashed.check().unwrap().is_ok());
    }

    /// If the failed log can't be taken back either, nobody knows
    /// whether the batch is in the WAL: every call is refused until the
    /// database is reopened (SPEC §19.6).
    #[test]
    fn a_failed_log_that_cannot_be_taken_back_poisons() {
        let (_dir, _path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        assert!(!db.open_info().poisoned);
        {
            let mut state = db.state();
            state.wal().failing_logs = 1;
            state.wal().failing_undos = 1;
        }
        let failed = db.write_batch(vec![insert("posts", 2, 20)]);
        assert!(matches!(failed, Err(crate::Error::Io(_))), "{failed:?}");
        assert!(matches!(
            db.write_batch(vec![insert("posts", 3, 30)]),
            Err(crate::Error::Poisoned)
        ));
        let posts = db.collection::<Document>("posts");
        assert!(matches!(
            posts.get(&DocId([1; 16])),
            Err(crate::Error::Poisoned)
        ));
        // It says so, where every other call refuses (SPEC §208).
        assert!(db.open_info().poisoned);
        assert!(
            db.clone().open_info().to_document().get("poisoned") == Some(&Document::Bool(true))
        );
    }

    // --- Writers beside the readers (SPEC §79) ---

    /// How long a test waits for something that must happen, before it
    /// calls it a deadlock.
    const SOON: std::time::Duration = std::time::Duration::from_secs(10);
    /// How long a test waits to see that something doesn't happen.
    const A_WHILE: std::time::Duration = std::time::Duration::from_millis(200);

    /// A batch being staged, and then logged and flushed, holds the
    /// writer's lock, which no reader takes: reads go on, on the commit
    /// before it. Until §79 they waited for all of it.
    #[test]
    fn reads_go_on_while_a_batch_is_staged_and_flushed() {
        let (_dir, _path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();

        /// What a reader on another thread gets, or an error if it
        /// isn't back soon.
        fn read_beside(db: &Database) -> Result<(usize, Option<Document>), String> {
            let (sent, received) = std::sync::mpsc::channel();
            let db = db.clone();
            std::thread::spawn(move || {
                let posts = db.collection::<Document>("posts");
                let all = posts.find(Filter::new()).unwrap().len();
                let _ = sent.send((all, get(&db, "posts", 2)));
            });
            received
                .recv_timeout(SOON)
                .map_err(|_| "the read waited for the writer".to_string())
        }

        let (sent, flushed) = std::sync::mpsc::channel();
        let beside = db.clone();
        db.state().after_log = Some(Box::new(move || {
            let _ = sent.send(read_beside(&beside));
        }));
        let staged = db
            .transact(|catalog, store| {
                apply_write_op(catalog, store, &insert("posts", 2, 20))?;
                Ok(read_beside(&db))
            })
            .unwrap();

        assert_eq!(staged, Ok((1, None)), "while staged");
        assert_eq!(flushed.try_recv().unwrap(), Ok((1, None)), "while flushed");
        assert_eq!(get(&db, "posts", 2), Some(Document::Int(20)));
    }

    /// Every document of `collection` as the reading has it, by id:
    /// through the primary index, each read from its data page.
    fn contents_at(at: &Reading<'_>, collection: &str) -> Vec<(DocId, Document)> {
        let Some(meta) = at.catalog.get(collection) else {
            return Vec::new();
        };
        let entries = BTreeIndex::new(meta.index_root).scan(&at.store).unwrap();
        let read = |(_key, loc)| data::get_record(&at.store, at.catalog.names(), loc).unwrap();
        entries.into_iter().map(read).collect()
    }

    /// A commit waits for no read, and a read under way goes on reading
    /// its own commit: through commits that change the very pages it
    /// reads, make a collection and drop one, and through a checkpoint
    /// that puts all of it into the file. Until §80 the commit waited.
    #[test]
    fn a_read_keeps_its_commit_while_commits_go_on() {
        let (_dir, _path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10), insert("drafts", 5, 50)])
            .unwrap();
        let before = [stored(1, 10)];

        let reading = db.read().unwrap();
        assert_eq!(contents_at(&reading.snapshot(), "posts"), before);

        // On this very thread, with the read still open.
        let update = WriteOp::Update("posts".into(), DocId([1; 16]), value_doc(11));
        db.write_batch(vec![update, insert("posts", 2, 20)])
            .unwrap();
        db.write_batch(vec![insert("authors", 3, 30)]).unwrap();
        assert!(db.drop_collection("drafts").unwrap());
        db.collection::<Document>("posts")
            .ensure_index("n")
            .unwrap();
        db.checkpoint().unwrap();
        let big = obj(Document::Binary(vec![7; 30_000]));
        db.collection::<Document>("authors").insert(big).unwrap();

        let at = reading.snapshot();
        assert_eq!(contents_at(&at, "posts"), before);
        assert!(at.catalog.get("authors").is_none());
        assert!(at.catalog.indexes("posts").is_empty());
        let drafts = contents_at(&at, "drafts");
        assert_eq!(drafts, [stored(5, 50)]);
        // The pages as they were, their count and the free list too.
        let pages = at.store.page_count();
        assert!(pages < db.file_info().unwrap().pages);
        assert_eq!(at.store.free_pages().unwrap().len(), 0);

        // A read begun now has all of it.
        assert_eq!(get(&db, "posts", 1), Some(Document::Int(11)));
        assert_eq!(get(&db, "posts", 2), Some(Document::Int(20)));
        assert_eq!(get(&db, "drafts", 5), None);
        assert!(db.check().unwrap().is_ok());
    }

    /// The versions kept for a read go once it has ended: the next
    /// checkpoint leaves no version in memory, and a commit after it
    /// keeps only its own pages, as before §80.
    #[test]
    fn versions_kept_for_a_read_go_when_it_ends() {
        let (_dir, _path, db) = open_temp();
        let numbers = db.collection::<Num>("numbers");
        let id = numbers.insert(num(0)).unwrap();
        db.checkpoint().unwrap();
        let held = |db: &Database| db.inner.pages.versions_held();
        assert_eq!(held(&db), 0);

        let reading = db.read().unwrap();
        for n in 1..=20 {
            assert!(numbers.update(&id, num(n)).unwrap());
        }
        let waiting = db.state().store.unwritten_pages();
        // One older version of each page changed, however many commits.
        assert_eq!(held(&db), 2 * waiting);
        db.checkpoint().unwrap();
        assert_eq!(held(&db), 2 * waiting, "the read is still open");
        let at = reading.snapshot();
        let zero = crate::serde_bridge::to_document(&num(0)).unwrap();
        assert_eq!(
            contents_at(&at, "numbers"),
            [(id, crate::document::with_id(zero, id))]
        );

        drop(reading);
        assert!(numbers.update(&id, num(21)).unwrap());
        // The commit drops them from the pages it changes.
        assert_eq!(held(&db), db.state().store.unwritten_pages());
        db.checkpoint().unwrap();
        assert_eq!(held(&db), 0);
        assert_eq!(numbers.get(&id).unwrap(), Some(num(21)));
    }

    /// `compact` rewrites every page, so it can't keep them as they were
    /// for a snapshot: one that is kept open refuses it, at once, with
    /// nothing changed; and it waits for a read under way, as every
    /// commit did until §80.
    #[test]
    fn compact_is_refused_by_a_kept_snapshot_and_waits_for_a_read() {
        let (_dir, _path, db) = open_temp();
        let docs = db.collection::<Document>("docs");
        let ids: Vec<DocId> = (0..300)
            .map(|i| {
                docs.insert(obj(Document::String("x".repeat(i * 13 % 900))))
                    .unwrap()
            })
            .collect();
        for id in &ids[..250] {
            assert!(docs.delete(id).unwrap());
        }
        let pages = db.file_info().unwrap().pages;

        // Kept from before a later commit, and kept at the last one.
        for commits_after in [1, 0] {
            let kept = db.current();
            let count = docs.count(Filter::new()).unwrap();
            for _ in 0..commits_after {
                docs.insert(value_doc(1)).unwrap();
            }
            assert!(matches!(db.compact(), Err(crate::Error::SnapshotOpen)));
            assert_eq!(db.file_info().unwrap().pages, pages);
            let at = kept.reading(&db.inner.pages);
            assert_eq!(contents_at(&at, "docs").len(), count);
            // Refused, not poisoned: writes go on.
            docs.insert(value_doc(2)).unwrap();
        }

        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reading = db.read().unwrap();
            let compacting = scope.spawn(|| {
                let compacted = db.compact().unwrap();
                done.store(true, std::sync::atomic::Ordering::Release);
                compacted
            });
            std::thread::sleep(A_WHILE);
            assert!(
                !done.load(std::sync::atomic::Ordering::Acquire),
                "compacted under a read"
            );
            assert_eq!(contents_at(&reading.snapshot(), "docs").len(), 53);
            drop(reading);
            let compacted = compacting.join().unwrap();
            assert!(compacted.pages_after < compacted.pages_before);
        });
        assert_eq!(docs.count(Filter::new()).unwrap(), 53);
        assert!(db.check().unwrap().is_ok());
    }

    /// Once a batch's fate is unknown (its log failed, and so did taking
    /// the log back), reads and writes are refused alike; reopening
    /// recovers what the WAL holds.
    #[test]
    fn a_batch_of_unknown_fate_refuses_every_call() {
        let (_dir, path, db) = open_temp();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        db.inner.poisoned.store(true, Ordering::Relaxed);

        let posts = db.collection::<Document>("posts");
        assert!(matches!(
            posts.get(&DocId([1; 16])),
            Err(crate::Error::Poisoned)
        ));
        assert!(matches!(
            db.write_batch(vec![insert("posts", 2, 20)]),
            Err(crate::Error::Poisoned)
        ));
        assert!(matches!(
            db.write_batch(vec![]),
            Err(crate::Error::Poisoned)
        ));
        assert!(matches!(db.checkpoint(), Err(crate::Error::Poisoned)));
        drop((db, posts));
        assert_eq!(
            get(&Database::open(&path).unwrap(), "posts", 1),
            Some(Document::Int(10))
        );
    }

    /// Two threads writing at once take turns: every batch lands whole.
    #[test]
    fn writers_take_turns() {
        let (_dir, _path, db) = open_temp();
        let numbers = db.collection::<Num>("numbers");
        std::thread::scope(|scope| {
            for thread in 0..4i64 {
                let (db, numbers) = (&db, &numbers);
                scope.spawn(move || {
                    for i in 0..25 {
                        let mut batch = db.batch();
                        batch.insert(numbers, num(thread * 100 + i)).unwrap();
                        batch.insert(numbers, num(-(thread * 100 + i))).unwrap();
                        batch.commit().unwrap();
                    }
                });
            }
        });
        let mut all = numbers.find(Filter::new()).unwrap();
        assert_eq!(all.len(), 200);
        assert_eq!(all.iter().map(|x| x.n).sum::<i64>(), 0);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 199, "each number once, 0 twice");
        assert!(db.check().unwrap().is_ok());
    }

    /// Readers beside a writer that commits back to back and checkpoints
    /// after every commit, with a cache too small to keep a page: every
    /// read meets a checkpoint writing the file, and reads the file
    /// itself. Each batch moves an amount between two documents, updates
    /// an indexed field and now and then deletes, inserts or compacts,
    /// so a reader that saw half a batch, or a page half written, would
    /// see a sum that's off, an index that disagrees, or a damaged page.
    #[test]
    fn readers_see_whole_commits_beside_checkpoints() {
        #[derive(Serialize, Deserialize, Clone)]
        struct Account {
            n: i64,
            amount: i64,
            pad: String,
        }
        const ACCOUNTS: i64 = 40;
        const TOTAL: i64 = ACCOUNTS * 100;

        for cache_pages in [0, 3, 1 << 15] {
            let dir = tempfile::tempdir().unwrap();
            let options = OpenOptions::default()
                .checkpoint_pages(1)
                .cache_size(cache_pages * PAGE_SIZE);
            let db = Database::open_with(dir.path().join("test.trunkdb"), options).unwrap();
            let accounts = db.collection::<Account>("accounts");
            accounts.ensure_index("n").unwrap();
            let mut batch = db.batch();
            let ids: Vec<DocId> = (0..ACCOUNTS)
                .map(|n| {
                    // Of different sizes, so pages fill unevenly.
                    let pad = "x".repeat(n as usize * 97 % 1500);
                    let account = Account {
                        n,
                        amount: 100,
                        pad,
                    };
                    batch.insert(&accounts, account).unwrap()
                })
                .collect();
            batch.commit().unwrap();
            let done = std::sync::atomic::AtomicBool::new(false);
            // Set when the writer ends, a panic included: the readers
            // stop, and the test fails instead of waiting for ever.
            struct Done<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for Done<'_> {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::Release);
                }
            }

            std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    let _done = Done(&done);
                    let mut rng = crate::testing::XorShift(7 + cache_pages as u64);
                    let extras = db.collection::<Document>("extras");
                    let mut extra_ids = Vec::new();
                    for round in 0..150 {
                        let (from, to) = (rng.below(ids.len()), rng.below(ids.len()));
                        if from != to {
                            let mut a = accounts.get(&ids[from]).unwrap().unwrap();
                            let mut b = accounts.get(&ids[to]).unwrap().unwrap();
                            let amount = rng.below(50) as i64;
                            a.amount -= amount;
                            b.amount += amount;
                            // The pad changes size, so documents move.
                            b.pad = "y".repeat(rng.below(2000));
                            let mut batch = db.batch();
                            batch.update(&accounts, &ids[from], a).unwrap();
                            batch.update(&accounts, &ids[to], b).unwrap();
                            batch.commit().unwrap();
                        }
                        // Pages freed and taken again, and a file that
                        // shrinks under the readers.
                        match round % 10 {
                            3 => {
                                let big = obj(Document::String("z".repeat(20_000)));
                                extra_ids.push(extras.insert(big).unwrap());
                            }
                            7 => {
                                for id in extra_ids.drain(..) {
                                    assert!(extras.delete(&id).unwrap());
                                }
                            }
                            9 => {
                                db.compact().unwrap();
                            }
                            _ => {}
                        }
                    }
                });

                let mut readers = Vec::new();
                for reader in 0..3 {
                    let (db, accounts, ids, done) = (&db, &accounts, &ids, &done);
                    readers.push(scope.spawn(move || {
                        let mut reads = 0;
                        while !done.load(std::sync::atomic::Ordering::Acquire) {
                            let all = accounts.find(Filter::new()).unwrap();
                            assert_eq!(all.len(), ACCOUNTS as usize);
                            assert_eq!(all.iter().map(|a| a.amount).sum::<i64>(), TOTAL);
                            // Through the index, and by id.
                            let n = (reads + reader) % ACCOUNTS;
                            let by_index = accounts.find(Filter::new().eq("n", n)).unwrap();
                            assert_eq!(by_index.len(), 1, "n = {n}");
                            let by_id = accounts.get(&ids[n as usize]).unwrap().unwrap();
                            assert_eq!(by_id.n, n);
                            if reads % 7 == 0 {
                                let report = db.check().unwrap();
                                assert!(report.is_ok(), "{report:#?}");
                            }
                            // One read kept open over many commits: the
                            // same documents at its end as at its start
                            // (SPEC §80).
                            if reads % 3 == 0 {
                                let reading = db.read().unwrap();
                                let first = contents_at(&reading.snapshot(), "accounts");
                                std::thread::sleep(std::time::Duration::from_millis(2));
                                let again = contents_at(&reading.snapshot(), "accounts");
                                assert!(first == again, "a kept read changed");
                                let amounts = first.iter().map(|(_id, doc)| match doc {
                                    Document::Object(fields) => match fields["amount"] {
                                        Document::Int(amount) => amount,
                                        _ => panic!("not an amount"),
                                    },
                                    _ => panic!("not an account"),
                                });
                                assert_eq!(amounts.sum::<i64>(), TOTAL);
                            }
                            reads += 1;
                        }
                        reads
                    }));
                }
                writer.join().unwrap();
                for reader in readers {
                    assert!(reader.join().unwrap() > 0);
                }
            });
            let all = accounts.find(Filter::new()).unwrap();
            assert_eq!(all.iter().map(|a| a.amount).sum::<i64>(), TOTAL);
            assert!(db.check().unwrap().is_ok());
        }
    }

    /// Random batches, snapshots taken and let go, checkpoints and
    /// compactions, in any order, against a model: a copy of the whole
    /// database's contents per snapshot taken. Every open snapshot reads
    /// exactly its copy, after every step, through the primary index and
    /// a secondary one; a read begun now reads the newest. With a cache
    /// of no pages, a few, and many, and checkpoints after every commit,
    /// after a few, and at the default.
    #[test]
    fn every_open_snapshot_reads_its_commit_through_random_writes() {
        type Model = std::collections::BTreeMap<&'static str, Vec<(DocId, Document)>>;
        const NAMES: [&str; 2] = ["a", "b"];

        fn doc(n: i64, pad: usize) -> Document {
            let fields = [
                ("n", Document::Int(n)),
                ("pad", Document::String("p".repeat(pad))),
            ];
            Document::Object(
                fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            )
        }

        /// What the reading has, against the model's copy.
        fn assert_reads(at: &Reading<'_>, expected: &Model, what: &str) {
            for name in NAMES {
                let mut docs = contents_at(at, name);
                // The stored document has its id in it (SPEC §59).
                for (id, doc) in &mut docs {
                    if let Document::Object(fields) = doc {
                        assert_eq!(fields.remove("_id"), Some(Document::Id(*id)));
                    }
                }
                assert!(docs == expected[name], "{what}: {name}");
                // The index on `n` has an entry for each, no more.
                if let Some(index) = at.catalog.indexes(name).first() {
                    let entries = BTreeIndex::new(index.root).scan(&at.store).unwrap();
                    assert_eq!(entries.len(), docs.len(), "{what}: {name}'s index");
                }
            }
        }

        // The cache's pages, the checkpoint threshold, and how many
        // pages of older versions may be kept (SPEC §83).
        const NO_LIMIT: usize = usize::MAX / PAGE_SIZE;
        let settings = [
            (0, 1, NO_LIMIT),
            (3, 1, NO_LIMIT),
            (3, 8, NO_LIMIT),
            (1 << 15, 1000, NO_LIMIT),
            (8, 3, NO_LIMIT),
            (8, 3, 30),
            (1 << 15, 1000, 12),
        ];
        for (seed, (cache_pages, checkpoint_pages, limit)) in settings.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let options = OpenOptions::default()
                .checkpoint_pages(checkpoint_pages)
                .cache_size(cache_pages * PAGE_SIZE)
                .snapshot_memory(limit * PAGE_SIZE);
            let db = Database::open_with(dir.path().join("test.trunkdb"), options).unwrap();
            for name in NAMES {
                db.collection::<Document>(name).ensure_index("n").unwrap();
            }
            let mut rng = crate::testing::XorShift(0x9E3779B97F4A7C15 ^ (seed as u64 + 1));
            let mut model: Model = NAMES.into_iter().map(|name| (name, Vec::new())).collect();
            let mut open: Vec<(Revision, Model)> = Vec::new();
            let mut next_id = 0u128;
            let (mut refused, mut compacted, mut most_open) = (0, 0, 0);
            let mut too_old = 0;

            for step in 0..300 {
                let what = format!("seed {seed}, step {step}");
                match rng.below(12) {
                    0..=6 => {
                        let mut ops = Vec::new();
                        for _ in 0..1 + rng.below(6) {
                            let name = NAMES[rng.below(2)];
                            let docs = model.get_mut(name).unwrap();
                            // Sizes from a few bytes to several pages.
                            let pad = match rng.below(12) {
                                0 => 9_000 + rng.below(20_000),
                                1..=4 => rng.below(3_000),
                                _ => rng.below(200),
                            };
                            let new = doc(rng.below(50) as i64, pad);
                            let at = rng.below(docs.len().max(1));
                            match rng.below(4) {
                                0 if !docs.is_empty() => {
                                    let (id, _doc) = docs.remove(at);
                                    ops.push(WriteOp::Delete(name.into(), id));
                                }
                                1 if !docs.is_empty() => {
                                    docs[at].1 = new.clone();
                                    ops.push(WriteOp::Update(name.into(), docs[at].0, new));
                                }
                                _ => {
                                    next_id += 1;
                                    let id = DocId(next_id.to_be_bytes());
                                    // Ids ascend, so the model stays in id order.
                                    docs.push((id, new.clone()));
                                    ops.push(WriteOp::Insert(name.into(), id, new));
                                }
                            }
                        }
                        db.write_batch(ops).expect(&what);
                    }
                    7 | 8 if open.len() < 4 => open.push((db.current(), model.clone())),
                    7..=9 if !open.is_empty() => {
                        open.swap_remove(rng.below(open.len()));
                    }
                    10 => db.checkpoint().expect(&what),
                    _ => match db.compact() {
                        Ok(_) => compacted += 1,
                        Err(crate::Error::SnapshotOpen) => {
                            assert!(!open.is_empty(), "{what}: refused with none open");
                            refused += 1;
                        }
                        Err(e) => panic!("{what}: {e}"),
                    },
                }
                most_open = most_open.max(open.len());
                // Each open snapshot reads its copy, all of it, or has
                // been ended by the limit and reads nothing: never
                // something else. And the limit ends the oldest first.
                let (mut ended, mut read) = (Vec::new(), Vec::new());
                for (at, (snapshot, expected)) in open.iter().enumerate() {
                    let seq = snapshot.0.commit.seq();
                    match db.read_at(snapshot) {
                        Ok(reading) => {
                            let what = format!("{what}, snapshot {at}");
                            assert_reads(&reading.snapshot(), expected, &what);
                            read.push(seq);
                        }
                        Err(crate::Error::SnapshotTooOld) => ended.push(seq),
                        Err(e) => panic!("{what}: {e}"),
                    }
                }
                let oldest_read = read.iter().min().copied().unwrap_or(u64::MAX);
                assert!(ended.iter().all(|&seq| seq < oldest_read), "{what}");
                too_old += ended.len();
                let info = db.snapshot_info();
                assert!(info.kept_pages <= limit, "{what}: {info:?}");
                assert_eq!(info.ended > 0, too_old > 0, "{what}: {info:?}");
                let now = db.current();
                assert_reads(&now.reading(&db.inner.pages), &model, &what);
                if step % 40 == 0 {
                    assert!(db.check().unwrap().is_ok(), "{what}");
                }
            }
            assert!(most_open >= 3 && refused > 0 && compacted > 0, "{seed}");
            assert_eq!(too_old > 0, limit != NO_LIMIT, "seed {seed}: {too_old}");

            // With all of them closed, nothing older stays.
            open.clear();
            db.checkpoint().unwrap();
            assert_eq!(db.inner.pages.versions_held(), 0, "seed {seed}");
            assert!(db.check().unwrap().is_ok());
            drop(db);
            let db = Database::open(dir.path().join("test.trunkdb")).unwrap();
            let now = db.current();
            assert_reads(&now.reading(&db.inner.pages), &model, "reopened");
        }
    }

    /// The file at `path` copied into `dir`, while it is closed: on
    /// Windows its lock keeps any other reader out while it is open.
    fn copy_closed(path: &Path, dir: &Path) -> PathBuf {
        let copy = dir.join("copy.trunkdb");
        std::fs::copy(path, &copy).unwrap();
        copy
    }

    /// The WAL of `path`, open, copied beside `copy`: with a copy of the
    /// file taken since its last checkpoint, what a crash would leave
    /// (SPEC §183). The WAL isn't locked.
    fn copy_wal(path: &Path, copy: &Path) {
        std::fs::copy(durability::wal_path(path), durability::wal_path(copy)).unwrap();
    }

    fn pending_wal_bytes(path: &Path) -> u64 {
        std::fs::metadata(durability::wal_path(path)).unwrap().len()
    }

    /// Batches committed through `write_batch`, in the session after a
    /// checkpoint as in the first, are recovered from a crash image: the
    /// WAL names its file and both sessions as the file's header has
    /// them (SPEC §183). The image: the file as its last checkpoint left
    /// it, copied while closed, and the WAL as the batches since left it.
    #[test]
    fn a_crash_image_recovers_in_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        let first = tempfile::tempdir().unwrap();
        let copy = copy_closed(&path, first.path());
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("posts", 1, 10)]).unwrap();
        assert!(pending_wal_bytes(&path) > 0);
        copy_wal(&path, &copy);
        let recovered = Database::open(&copy).unwrap();
        assert_eq!(get(&recovered, "posts", 1), Some(Document::Int(10)));
        drop(recovered);

        // A clean close checkpoints; the next session starts from it.
        drop(db);
        assert_eq!(pending_wal_bytes(&path), 0);
        let second = tempfile::tempdir().unwrap();
        let copy = copy_closed(&path, second.path());
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("posts", 2, 20)]).unwrap();
        db.write_batch(vec![insert("posts", 3, 30)]).unwrap();
        copy_wal(&path, &copy);
        let recovered = Database::open(&copy).unwrap();
        for (id, v) in [(1, 10), (2, 20), (3, 30)] {
            assert_eq!(get(&recovered, "posts", id), Some(Document::Int(v)));
        }
    }

    /// A WAL a crash left, beside an older copy of its file, is refused
    /// by either open, and nothing is written; the message says what to
    /// do. Moved aside, the copy opens as it was; beside the file it
    /// belongs to, it is recovered (SPEC §183).
    #[test]
    fn a_wal_beside_an_older_copy_of_its_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("posts", 11, 10)]).unwrap();
        drop(db);
        let older = std::fs::read(&path).unwrap();
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("posts", 12, 20)]).unwrap();
        drop(db);
        let newer = std::fs::read(&path).unwrap();
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let wal = durability::wal_path(&path);
        let logged = std::fs::read(&wal).unwrap();

        std::fs::write(&path, &older).unwrap();
        let (error, message) = format_error_of(&path);
        assert_eq!(
            error,
            crate::FormatError::WalNotThisFiles {
                wal: wal.clone(),
                file: path.clone()
            }
        );
        for says in [
            "this WAL holds writes of another database file, or of another copy of this one",
            "Nothing was changed",
            &format!("rename it to {}.stale", wal.display()),
            "put that copy back beside it",
        ] {
            assert!(message.contains(says), "{says:?} in {message}");
        }
        assert_eq!(std::fs::read(&wal).unwrap(), logged, "the WAL as it was");

        // Beside the file it belongs to, it is replayed.
        std::fs::write(&path, &newer).unwrap();
        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        assert_eq!(get(&db, "posts", 12), Some(Document::Int(20)));
        drop(db);

        // Moved aside, the older copy opens as it was.
        std::fs::write(&path, &older).unwrap();
        std::fs::write(&wal, &logged).unwrap();
        assert!(Database::open(&path).is_err());
        std::fs::rename(&wal, dir.path().join("test.trunkdb.wal.stale")).unwrap();
        let db = Database::open(&path).unwrap();
        assert_eq!(get(&db, "posts", 11), Some(Document::Int(10)));
        assert_eq!(get(&db, "posts", 12), None);
        assert_eq!(get(&db, "authors", 2), None);
        assert!(db.check().unwrap().is_ok());
    }

    /// Nor is another database's WAL replayed, nor one left beside a
    /// file made new where the old one was deleted (SPEC §183).
    #[test]
    fn a_wal_of_another_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        let other = dir.path().join("other.trunkdb");
        drop(Database::open(&path).unwrap());
        drop(Database::open(&other).unwrap());
        log_batch_then_crash(&other, &two_collection_batch(), CrashPoint::AfterLog);
        let wal = durability::wal_path(&other);
        std::fs::copy(&wal, durability::wal_path(&path)).unwrap();
        assert!(matches!(
            format_error_of(&path).0,
            crate::FormatError::WalNotThisFiles { .. }
        ));

        // The file deleted, its WAL kept: the open makes a new file, and
        // replays nothing into it.
        std::fs::remove_file(&other).unwrap();
        match Database::open(&other) {
            Err(crate::Error::Format(crate::FormatError::WalNotThisFiles { .. })) => {}
            other => panic!("{:?}", other.err()),
        }
        assert_eq!(
            std::fs::metadata(&other).unwrap().len(),
            0,
            "nothing written"
        );
    }

    /// A file from before §183, without an id, takes a WAL that started
    /// on it; its first session gives it one, kept from then on.
    #[test]
    fn a_file_without_an_id_gets_one_with_its_first_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.trunkdb");
        drop(Database::open(&path).unwrap());
        // As an older release leaves the header: no id, no session.
        crate::storage::clear_binding(&path);
        let id_of = |path: &Path| std::fs::read(path).unwrap()[44..60].to_vec();
        assert_eq!(id_of(&path), vec![0; 16]);
        log_batch_then_crash(&path, &two_collection_batch(), CrashPoint::AfterLog);
        let db = Database::open(&path).unwrap();
        assert_two_collection_batch_present(&db);
        drop(db);
        let id = id_of(&path);
        assert_ne!(id, vec![0; 16]);
        let db = Database::open(&path).unwrap();
        db.write_batch(vec![insert("posts", 7, 70)]).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        assert_eq!(id_of(&path), id, "kept");
    }
}
