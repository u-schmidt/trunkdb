//! A find whose OR names many ids, or many values of an indexed field
//! (SPEC §213): one find of all of them, beside the same ids in finds of
//! 50, a custom condition checking a set over a scan, and reading every
//! document. `cargo run --release --bin many_ids [documents]`.
use std::collections::HashSet;
use std::hint::black_box;
use std::time::{Duration, Instant};
use trunkdb::query::{Condition, Filter};
use trunkdb::{Database, DocId, Document};

/// The time per call of `f`, run `n` times after one warm-up.
fn per_call<T>(n: usize, mut f: impl FnMut() -> T) -> Duration {
    black_box(f());
    let started = Instant::now();
    for _ in 0..n {
        black_box(f());
    }
    started.elapsed() / n as u32
}

fn show(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    match ms {
        ms if ms >= 10.0 => format!("{ms:.0} ms"),
        ms => format!("{ms:.1} ms"),
    }
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .map(|arg| arg.parse().expect("the number of documents"))
        .unwrap_or(10_000);
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("many.trunkdb")).unwrap();
    let docs = db.collection::<Document>("docs");
    docs.ensure_index("from").unwrap();
    let mut ids: Vec<DocId> = Vec::with_capacity(n);
    for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
        let mut batch = db.batch();
        for &i in chunk {
            let doc = Document::from_value(&serde_json::json!({
                "n": i as i64,
                "from": format!("f{}", i / 2),
                "title": format!("document {i}"),
                "body": "x".repeat(200),
            }))
            .unwrap();
            ids.push(batch.insert(&docs, doc).unwrap());
        }
        batch.commit().unwrap();
    }
    db.checkpoint().unwrap();
    let froms: Vec<String> = (0..n / 2).map(|i| format!("f{i}")).collect();
    let runs = 3;
    let by_ids = || Filter::new().and(Condition::is_in("_id", ids.iter().copied()));
    let by_froms = || Filter::new().and(Condition::is_in("from", froms.iter().cloned()));
    let chunked = |sorted: bool| {
        let mut all = Vec::new();
        for chunk in ids.chunks(50) {
            let filter = Filter::new().and(Condition::is_in("_id", chunk.iter().copied()));
            all.extend(docs.find(filter).unwrap());
        }
        if sorted {
            all.sort_by_key(|d| std::cmp::Reverse(d.get("n").and_then(Document::as_i64)));
            all.truncate(10);
        }
        all.len()
    };
    let set: HashSet<DocId> = ids.iter().copied().collect();
    let custom = move || {
        let set = set.clone();
        Filter::new().and(Condition::custom(["_id"], move |doc: &Document| {
            doc.get("_id")
                .and_then(Document::as_id)
                .is_some_and(|id| set.contains(&id))
        }))
    };

    println!(
        "{n} documents, an index on `from`, {} ids, {} `from` values\n",
        ids.len(),
        froms.len()
    );
    println!("| read | results | time |");
    println!("|---|---:|---:|");
    let row = |what: &str, results: usize, time: Duration| {
        println!("| {what} | {results} | {} |", show(time));
    };
    row(
        "every document, no filter",
        n,
        per_call(runs, || docs.find(Filter::new()).unwrap().len()),
    );
    row(
        "an OR of every id",
        n,
        per_call(runs, || docs.find(by_ids()).unwrap().len()),
    );
    row(
        "an OR of every id, sorted by `n` descending, limit 10",
        10,
        per_call(runs, || {
            docs.find(by_ids().sort_desc("n").limit(10)).unwrap().len()
        }),
    );
    row(
        "an OR of every id, sorted by `n`, no limit",
        n,
        per_call(runs, || docs.find(by_ids().sort_asc("n")).unwrap().len()),
    );
    row(
        "the same ids in finds of 50",
        n,
        per_call(runs, || chunked(false)),
    );
    row(
        "the same, sorted and cut to 10 after",
        10,
        per_call(runs, || chunked(true)),
    );
    row(
        "a custom condition on a set of the ids",
        n,
        per_call(runs, || docs.find(custom()).unwrap().len()),
    );
    row(
        &format!("an OR of {} `from` values (indexed)", froms.len()),
        n,
        per_call(runs, || docs.find(by_froms()).unwrap().len()),
    );
    row(
        "the same, sorted by `n` descending, limit 10",
        10,
        per_call(runs, || {
            docs.find(by_froms().sort_desc("n").limit(10))
                .unwrap()
                .len()
        }),
    );
}
