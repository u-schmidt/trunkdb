//! An OR of many ids, or of many values of an indexed field (SPEC
//! §213): checked as a set, it finds what the same OR finds branch by
//! branch, sorted or not, counted and aggregated, and reads each
//! document it looks up once.

use trunkdb::query::{Aggregate, Condition, Filter, QueryPlan};
use trunkdb::{Collection, Database, DocId, Document};

fn open() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("many_ids.trunkdb")).unwrap();
    (dir, db)
}

/// `n` documents and their ids in order of `n`: `n` the number, `from`
/// "f" and half of it (two documents each), `score` a whole float for
/// the even ones and a fraction for the odd, `tags` with `n % 5`. Indexes
/// on `from` and `tags[*]`.
fn make_docs(db: &Database, n: i64) -> (Collection<Document>, Vec<DocId>) {
    let docs = db.collection::<Document>("docs");
    let mut ids = Vec::new();
    let mut batch = db.batch();
    for i in 0..n {
        let score = match i % 2 {
            0 => format!("{}.0", i / 2),
            _ => format!("{}.5", i / 2),
        };
        let doc: Document = format!(
            r#"{{"n": {i}, "from": "f{}", "score": {score}, "tags": [{}, "t"]}}"#,
            i / 2,
            i % 5
        )
        .parse()
        .unwrap();
        ids.push(batch.insert(&docs, doc).unwrap());
    }
    batch.commit().unwrap();
    docs.ensure_index("from").unwrap();
    docs.ensure_index("tags[*]").unwrap();
    (docs, ids)
}

/// The same OR as `Condition::is_in(field, values)`, in ORs of 7 or
/// fewer: checked branch by branch, as before SPEC §213.
fn in_chunks<V: Into<Document> + Clone>(field: &str, values: &[V]) -> Condition {
    Condition::any(
        values
            .chunks(7)
            .map(|chunk| Condition::is_in(field, chunk.iter().cloned())),
    )
}

/// The `n` of every document `filter` finds, in the order found.
fn ns(docs: &Collection<Document>, filter: Filter) -> Vec<i64> {
    (docs.find(filter).unwrap().iter())
        .map(|doc| doc.get("n").and_then(Document::as_i64).unwrap())
        .collect()
}

/// A filter made into one of the shapes `finds_alike` reads.
type Shape = fn(Filter) -> Filter;

/// What `set` finds, unsorted, sorted by `n` both ways, with a limit and
/// a skip, counted: what `one_by_one` finds scanned.
fn finds_alike(docs: &Collection<Document>, set: Condition, one_by_one: Condition) {
    // Each shape, and whether it sorts: `n` and `score` are unique.
    let shapes: [(Shape, bool); 4] = [
        (|f| f, false),
        (|f| f.sort_desc("n").limit(10), true),
        (|f| f.sort_asc("n"), true),
        (|f| f.sort_asc("score").skip(3).limit(25), true),
    ];
    for (shape, sorted) in shapes {
        let set = shape(Filter::new().and(set.clone()));
        let scanned = shape(Filter::new().and(one_by_one.clone()).no_index());
        let (mut got, mut want) = (ns(docs, set.clone()), ns(docs, scanned.clone()));
        if !sorted {
            got.sort();
            want.sort();
        }
        assert_eq!(got, want, "{set}");
        assert_eq!(docs.count(set).unwrap(), docs.count(scanned).unwrap());
    }
}

/// SPEC §213.1: ids found by id, every one, some, ones that don't exist
/// and the same id twice — as the OR branch by branch finds them, and
/// each read once.
#[test]
fn an_or_of_many_ids_finds_what_it_did() {
    let (_dir, db) = open();
    let (docs, ids) = make_docs(&db, 600);
    let gone = [DocId([0; 16]), DocId([0xff; 16])];
    let some: Vec<DocId> = ids.iter().step_by(3).copied().chain(gone).collect();
    let twice: Vec<DocId> = ids[..40].iter().chain(&ids[20..60]).copied().collect();
    for list in [ids.clone(), some.clone(), twice] {
        let set = Condition::is_in("_id", list.iter().copied());
        assert_eq!(
            docs.explain(&Filter::new().and(set.clone())).unwrap(),
            QueryPlan::ById
        );
        finds_alike(&docs, set, in_chunks("_id", &list));
    }
    for filter in [
        Filter::new().and(Condition::is_in("_id", some.iter().copied())),
        Filter::new()
            .and(Condition::is_in("_id", some.iter().copied()))
            .sort_desc("n")
            .limit(10),
    ] {
        let run = docs.explain_run(filter.clone()).unwrap();
        assert_eq!(run.stats.documents_examined, 200, "{filter}: {run:?}");
        assert_eq!(run.stats.documents_matched, 200, "{filter}: {run:?}");
    }
    // Beside another condition, which still decides.
    let filter = Filter::new()
        .and(Condition::is_in("_id", ids.iter().copied()))
        .lt("n", 50);
    assert_eq!(ns(&docs, filter.sort_asc("n")), (0..50).collect::<Vec<_>>());
}

/// SPEC §213.1: values of an indexed field, a multikey one and one not
/// indexed, numbers of either kind among them — as the OR branch by
/// branch finds them.
#[test]
fn an_or_of_many_values_finds_what_it_did() {
    let (_dir, db) = open();
    let (docs, _ids) = make_docs(&db, 600);
    let froms: Vec<String> = (0..400).step_by(2).map(|i| format!("f{i}")).collect();
    finds_alike(
        &docs,
        Condition::is_in("from", froms.iter().cloned()),
        in_chunks("from", &froms),
    );
    let tags: Vec<Document> = vec![1.into(), 3.0.into(), "x".into(), Document::Null, 9.into()]
        .into_iter()
        .cycle()
        .take(12)
        .collect();
    finds_alike(
        &docs,
        Condition::is_in("tags[*]", tags.iter().cloned()),
        in_chunks("tags[*]", &tags),
    );
    // A whole float finds the int and the float; a fraction only itself.
    let scores: Vec<Document> = (0..30)
        .map(|i| match i % 3 {
            0 => Document::Int(i),
            1 => Document::Float(i as f64),
            _ => Document::Float(i as f64 + 0.5),
        })
        .collect();
    finds_alike(
        &docs,
        Condition::is_in("score", scores.iter().cloned()),
        in_chunks("score", &scores),
    );
    let count = |values: &[Document]| {
        docs.count(Filter::new().is_in("score", values.iter().cloned()))
            .unwrap()
    };
    let wholes: Vec<Document> = (0..10).map(|i| Document::Float(i as f64)).collect();
    assert_eq!(count(&wholes), 10);
    // And in an aggregate, which checks the same way: f0 to f298 exist.
    let aggregate = Aggregate::new().count().named("c");
    let grouped = docs
        .aggregate(
            Filter::new().and(Condition::is_in("from", froms.iter().cloned())),
            &aggregate,
        )
        .unwrap();
    assert_eq!(grouped[0].get("c").and_then(Document::as_i64), Some(300));
}
