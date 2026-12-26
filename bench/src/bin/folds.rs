//! Conditions and sorts through a fold (SPEC §214.12): each beside the same
//! one without, read from documents, then by an index each (§215.8), with
//! what the indexes take. `cargo run --release --bin folds [documents]`.
use std::hint::black_box;
use std::time::{Duration, Instant};
use trunkdb::query::{Condition, Filter};
use trunkdb::{Database, Document, noaccent, nocase};

const FIRST: [&str; 8] = [
    "Ada", "Björn", "Chloé", "David", "Émile", "Jörg", "Maria", "Zoë",
];
const LAST: [&str; 8] = [
    "Müller",
    "Smith",
    "Østergaard",
    "Weiß",
    "Novák",
    "Garcia",
    "Übel",
    "Young",
];

/// The median time of `f`, run 9 times after one warm-up.
fn median<T>(mut f: impl FnMut() -> T) -> Duration {
    black_box(f());
    let mut times: Vec<Duration> = (0..9)
        .map(|_| {
            let started = Instant::now();
            black_box(f());
            started.elapsed()
        })
        .collect();
    times.sort();
    times[4]
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .map(|arg| arg.parse().expect("the number of documents"))
        .unwrap_or(100_000);
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("folds.trunkdb")).unwrap();
    let docs = db.collection::<Document>("docs");
    // `name` has letters past ASCII in most, `plain` in none.
    let mut at = 7u64;
    for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
        let mut batch = db.batch();
        for &i in chunk {
            at = at
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = (at >> 33) as usize;
            let doc = Document::from_value(&serde_json::json!({
                "n": i as i64,
                "name": format!("{} {} {}", LAST[r % 8], FIRST[r / 8 % 8], r / 64 % 5000),
                "plain": format!("Person {} Of {}", r / 64 % 5000, r % 64),
                "body": "x".repeat(200),
            }))
            .unwrap();
            batch.insert(&docs, doc).unwrap();
        }
        batch.commit().unwrap();
    }
    db.checkpoint().unwrap();
    type Make = fn(trunkdb::Field) -> Filter;
    let rows: [(&str, &str, Make); 7] = [
        ("`plain = …`", "plain", |f| {
            Filter::new().eq(f, "Person 7 Of 7")
        }),
        ("`name = …`", "name", |f| {
            Filter::new().eq(f, "Müller Jörg 7")
        }),
        ("`name starts with …`", "name", |f| {
            Filter::new().starts_with(f, "Müller J")
        }),
        ("`name contains …`", "name", |f| {
            Filter::new().contains(f, "müller j")
        }),
        ("`name in` 100 values", "name", |f| {
            let values = (0..100).map(|i| format!("Müller Jörg {i}"));
            Filter::new().and(Condition::is_in(f, values))
        }),
        ("`order by name limit 20`", "name", |f| {
            Filter::new().sort_asc(f).limit(20)
        }),
        ("`order by name`", "name", |f| Filter::new().sort_asc(f)),
    ];
    let table = |title: &str| {
        println!("{n} documents, {title}; the median of 9\n");
        println!("| read | results | no fold | `nocase` | `noaccent` |");
        println!("|---|---:|---:|---:|---:|");
        for (what, path, make) in rows {
            let time = |field: trunkdb::Field| {
                let filter = make(field);
                let took = median(|| docs.find(filter.clone()).unwrap().len());
                format!("{:.3} ms", took.as_secs_f64() * 1e3)
            };
            let results = docs.find(make(path.into())).unwrap().len();
            println!(
                "| {what} | {results} | {} | {} | {} |",
                time(path.into()),
                time(nocase(path)),
                time(noaccent(path)),
            );
        }
    };
    table("no index");
    println!();
    for path in ["name", "plain"] {
        for field in [path.into(), nocase(path), noaccent(path)] {
            let started = Instant::now();
            docs.ensure_index(&field).unwrap();
            println!(
                "index on {field}: made in {:.0} ms",
                started.elapsed().as_secs_f64() * 1e3
            );
        }
    }
    for index in &db.stats().unwrap().collections[0].indexes {
        println!("{}: {} pages", index.fields[0], index.pages);
    }
    println!();
    table("an index on each");
}
