//! Text compared without case, or without case and accents (SPEC §214): conditions and sorts through `nocase` and
//! `noaccent`, in every read, the text, and live queries.

use std::time::Duration;
use trunkdb::query::{Aggregate, Condition, Filter, Op, Params, QueryPlan, Template, Update};
use trunkdb::{Collection, Database, Document, Live, noaccent, nocase};

const NAMES: [&str; 14] = [
    "Zelt", "erde", "Übung", "Ulm", "ulm", "ULM", "übung", "Uebung", "Straße", "STRASSE", "schön",
    "schon", "Ærø", "éclair",
];

fn doc(text: &str) -> Document {
    text.parse().unwrap()
}

fn open() -> (tempfile::TempDir, Database, Collection<Document>) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("folds.trunkdb")).unwrap();
    let names = db.collection::<Document>("names");
    for (n, name) in NAMES.iter().enumerate() {
        let tags = format!(r#"["{name}", "x"]"#);
        let text = format!(
            r#"{{"n": {n}, "name": "{name}", "kind": "k{}", "tags": {tags}}}"#,
            n % 2
        );
        names.insert(doc(&text)).unwrap();
    }
    for text in [
        r#"{"n": 14}"#,
        r#"{"n": 15, "name": null}"#,
        r#"{"n": 16, "name": 5}"#,
        r#"{"n": 17, "name": ["Ulm"]}"#,
    ] {
        names.insert(doc(text)).unwrap();
    }
    (dir, db, names)
}

fn ns(found: &[Document]) -> Vec<i64> {
    let n = |doc: &Document| doc.get("n").and_then(Document::as_i64).unwrap();
    found.iter().map(n).collect()
}

fn found(names: &Collection<Document>, text: &str) -> Vec<i64> {
    ns(&names.find(text.parse::<Filter>().unwrap()).unwrap())
}

#[test]
fn a_comparison_leaves_out_what_its_fold_does() {
    let (_dir, _db, names) = open();
    for (text, want) in [
        (r#"nocase(name) = "uLm""#, vec![3, 4, 5]),
        (r#"nocase(name) = "ÜBUNG""#, vec![2, 6]),
        (r#"noaccent(name) = "Ubung""#, vec![2, 6]),
        (r#"nocase(name) = "strasse""#, vec![8, 9]),
        (r#"nocase(name) = "SCHÖN""#, vec![10]),
        (r#"noaccent(name) = "schön""#, vec![10, 11]),
        (r#"noaccent(name) = "aero""#, vec![12]),
        (r#"nocase(name) starts with "U""#, vec![3, 4, 5, 7]),
        (r#"noaccent(name) starts with "u""#, vec![2, 3, 4, 5, 6, 7]),
        (r#"noaccent(name) contains "BUN""#, vec![2, 6, 7]),
        (r#"nocase(name) contains "ubun""#, vec![]),
        (r#"noaccent(name) contains "ubun""#, vec![2, 6]),
        (
            r#"nocase(name) in ("ULM", "Erde", 5)"#,
            vec![1, 3, 4, 5, 16],
        ),
        (
            r#"noaccent(name) >= "u" and noaccent(name) < "v""#,
            vec![2, 3, 4, 5, 6, 7],
        ),
        // Not text: as without the fold.
        ("nocase(name) = 5", vec![16]),
        ("nocase(name) = null", vec![14, 15]),
        (r#"nocase(name) = ["Ulm"]"#, vec![17]),
        (r#"nocase(name) = ["ulm"]"#, vec![]),
        // Elements; `!=` as none equal, as everywhere.
        (r#"nocase(tags[*]) = "ULM""#, vec![3, 4, 5]),
        (r#"tags has (nocase(@) = "ULM")"#, vec![3, 4, 5]),
        (r#"nocase(name) != "ulm" and n < 7"#, vec![0, 1, 2, 6]),
        (r#"nocase(tags[*]) != "ulm" and n < 7"#, vec![0, 1, 2, 6]),
        (
            r#"not nocase(name) in ("ulm", "zelt") and n < 7"#,
            vec![1, 2, 6],
        ),
    ] {
        let mut got = found(&names, text);
        got.sort_unstable();
        assert_eq!(got, want, "{text}");
        let count = names.count(text.parse::<Filter>().unwrap()).unwrap();
        assert_eq!(count, want.len(), "{text}");
    }
}

#[test]
fn a_sort_puts_names_where_a_person_looks() {
    let (_dir, _db, names) = open();
    let sorted = |filter: Filter| -> Vec<String> {
        let found = names
            .find(Filter::and(filter, Condition::lt("n", 14)))
            .unwrap();
        let name = |doc: &Document| doc.get("name").unwrap().as_str().unwrap().to_string();
        found.iter().map(name).collect()
    };
    let all = [
        "Ærø", "éclair", "erde", "schön", "schon", "Straße", "STRASSE", "Übung", "übung", "Uebung",
        "Ulm", "ulm", "ULM", "Zelt",
    ];
    let by_accent = || Filter::new().sort_asc(noaccent("name"));
    assert_eq!(sorted(by_accent()), all);
    // The first page of it, kept as it is read.
    assert_eq!(sorted(by_accent().skip(2).limit(4)), all[2..6]);
    // Equal ones by the next key, itself without a fold.
    let ulms = Condition::eq(nocase("name"), "ulm");
    assert_eq!(
        sorted(by_accent().then_asc("name").and(ulms)),
        ["ULM", "Ulm", "ulm"]
    );
    let no_case = sorted(Filter::new().sort_desc(nocase("name")).limit(3));
    assert_eq!(no_case, ["Übung", "übung", "éclair"]);
}

/// Indexes on the plain fields don't answer for a fold, and don't get in
/// its way: the same documents in the same order with them as without.
#[test]
fn indexes_on_the_plain_field_change_nothing() {
    let texts = [
        r#"nocase(name) = "ulm""#,
        r#"nocase(name) = "ulm" and kind = "k1""#,
        r#"kind = "k1" order by noaccent(name) limit 4"#,
        r#"kind = "k0" order by noaccent(name), n desc limit 4"#,
        r#"order by noaccent(name), n desc limit 30"#,
        r#"order by kind, noaccent(name), n limit 9"#,
        r#"order by kind desc, nocase(name) desc limit 9 offset 2"#,
        r#"name >= "S" order by nocase(name), n limit 5"#,
        r#"nocase(name) = "ulm" or name = "erde""#,
        r#"order by nocase(_id), n limit 3"#,
        r#"kind in ("k0", "k1") order by nocase(_id) limit 5"#,
        r#"not nocase(name) = "ulm" order by name limit 5"#,
    ];
    let (_dir, _db, names) = open();
    let before: Vec<_> = texts.iter().map(|text| found(&names, text)).collect();
    names.ensure_index("name").unwrap();
    names.ensure_index("kind").unwrap();
    names.ensure_index(["kind", "name"]).unwrap();
    names.ensure_index(["kind", "name", "n"]).unwrap();
    for (text, before) in texts.iter().zip(before) {
        assert_eq!(found(&names, text), before, "{text}");
        // An aggregate reads the same documents, from entries or not.
        let mut filter: Filter = text.parse().unwrap();
        filter = filter.skip(0).limit(None);
        let count = names.count(filter.clone()).unwrap() as i64;
        let rows = names.aggregate(filter, &Aggregate::new().count().named("c"));
        assert_eq!(rows.unwrap()[0].get("c").unwrap().as_i64(), Some(count));
    }
    let plan = |text: &str| names.explain(&text.parse().unwrap()).unwrap();
    assert!(
        matches!(plan(texts[0]), QueryPlan::Scan),
        "{:?}",
        plan(texts[0])
    );
    assert!(!matches!(plan(texts[1]), QueryPlan::Scan));
}

/// An index on the plain field holds the value itself, so its entries
/// answer a condition and a sort through a fold where another condition
/// has them read, and no document is.
#[test]
fn entries_of_the_plain_field_decide_a_fold() {
    let (_dir, _db, names) = open();
    names.ensure_index(["kind", "name"]).unwrap();
    let run = |text: &str| names.explain_run(text.parse::<Filter>().unwrap()).unwrap();
    let explained = run(r#"kind = "k1" and noaccent(name) >= "u" order by noaccent(name) limit 2"#);
    assert_eq!(explained.stats.documents_matched, 3);
    // Only the two handed out.
    assert_eq!(explained.stats.documents_examined, 2);
    // No walk of `name` in its own order for an order through a fold.
    names.ensure_index("name").unwrap();
    let plan = run("order by noaccent(name) limit 2").plan;
    assert!(matches!(plan, QueryPlan::Scan), "{plan:?}");
}

/// `_id` in a fold is no lookup, and is itself: an id isn't text. The
/// entries of the primary index, and of others, decide it.
#[test]
fn an_id_in_a_fold_is_the_id() {
    let (_dir, _db, names) = open();
    let id = names.find_one(Filter::new().eq("n", 3)).unwrap().unwrap();
    let id = id.get("_id").and_then(Document::as_id).unwrap();
    names.ensure_index("kind").unwrap();
    let at_most = || Filter::new().lte(nocase("_id"), id);
    for filter in [at_most(), at_most().starts_with("kind", "k")] {
        assert_eq!(names.count(filter.clone()).unwrap(), 4, "{filter}");
        assert_eq!(ns(&names.find(filter.sort_asc("n")).unwrap()), [0, 1, 2, 3]);
    }
    let one = names.find(Filter::new().eq(noaccent("_id"), id)).unwrap();
    assert_eq!(ns(&one), [3]);
}

/// An OR of many is a set only where every branch asks the same of the
/// same field.
#[test]
fn an_or_of_many_with_an_odd_one_out() {
    let (_dir, _db, names) = open();
    let odd = [
        (Condition::eq(noaccent("name"), "ubung"), vec![2, 6]),
        (
            Condition::eq(nocase("kind"), "K1"),
            vec![1, 3, 4, 5, 7, 9, 11, 13],
        ),
        (Condition::lt(nocase("name"), "f"), vec![1, 3, 4, 5]),
        (Condition::eq(nocase("name"), 5), vec![3, 4, 5, 16]),
        (Condition::eq("name", "Zelt"), vec![0, 3, 4, 5]),
    ];
    for (odd, mut want) in odd {
        let many = (0..9).map(|i| Condition::eq(nocase("name"), ["ULM", "x"][i.min(1)]));
        let filter = Filter::new().any_of(many.chain([odd.clone()]));
        want.extend([3, 4, 5]);
        want.sort_unstable();
        want.dedup();
        let mut got = ns(&names.find(filter).unwrap());
        got.sort_unstable();
        assert_eq!(got, want, "{odd:?}");
    }
}

#[test]
fn writes_find_by_a_fold() {
    let (_dir, _db, names) = open();
    let ulm = || Filter::new().eq(nocase("name"), "ulm");
    let update: Update = r#"{"$set": {"city": true}}"#.parse().unwrap();
    assert_eq!(names.update_fields(ulm(), &update).unwrap(), 3);
    assert_eq!(found(&names, "city = true"), [3, 4, 5]);
    assert_eq!(names.delete_many(ulm()).unwrap(), 3);
    assert_eq!(names.count(ulm()).unwrap(), 0);
}

#[test]
fn a_live_query_follows_a_fold() {
    let (_dir, _db, names) = open();
    let first = Filter::new()
        .gte(noaccent("name"), "u")
        .sort_asc(noaccent("name"))
        .limit(1);
    let live = names.watch(first).unwrap();
    let next = || live.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let Live::Entered { doc: first, .. } = next() else {
        panic!("the first enters");
    };
    assert_eq!(ns(&[first]), [2]);
    // Before `Übung` for a person, after it by its bytes.
    names.insert(doc(r#"{"n": 20, "name": "über"}"#)).unwrap();
    let mut events = [next(), next()];
    events.sort_by_key(|event| matches!(event, Live::Entered { .. }));
    assert!(matches!(&events[0], Live::Left { .. }), "{events:?}");
    let Live::Entered { doc, .. } = &events[1] else {
        panic!("{events:?}");
    };
    assert_eq!(ns(std::slice::from_ref(doc)), [20]);
}

#[test]
fn the_text_says_what_the_builder_does() {
    for (text, built) in [
        (
            r#"nocase(name) = "Ada" order by noaccent(name), name desc limit 3"#,
            Filter::new()
                .eq(nocase("name"), "Ada")
                .sort_asc(noaccent("name"))
                .then_desc("name")
                .limit(3),
        ),
        (
            r#"noaccent(a.b[*]) in ("x", "y")"#,
            Filter::new().is_in(noaccent("a.b[*]"), ["x", "y"]),
        ),
        (
            r#"nocase(name) not in ("x", "y") and nocase(`order`) starts with "z""#,
            Filter::new()
                .and(!Condition::is_in(nocase("name"), ["x", "y"]))
                .starts_with(nocase("order"), "z"),
        ),
        // Fields of those names stay fields.
        (
            r#"nocase = 1 and noaccent = 2 order by nocase"#,
            Filter::new()
                .eq("nocase", 1)
                .eq("noaccent", 2)
                .sort_asc("nocase"),
        ),
    ] {
        assert_eq!(built.to_string(), text);
        assert_eq!(text.parse::<Filter>().unwrap().to_string(), text);
    }
    let read: Condition = r#"NoCase ( name ) <> "x""#.parse().unwrap();
    assert_eq!(read, Condition::compare(nocase("name"), Op::Ne, "x"));
    let bound = r#"nocase(name) = :name or nocase(name) in :names"#
        .parse::<Template<Filter>>()
        .unwrap()
        .bind(
            &Params::new()
                .set("name", "ULM")
                .set("names", Document::Array(vec!["erde".into()])),
        )
        .unwrap();
    let (_dir, _db, names) = open();
    assert_eq!(ns(&names.find(bound).unwrap()), [1, 3, 4, 5]);
}

#[test]
fn what_asks_nothing_about_text_is_refused_in_a_fold() {
    for (text, part) in [
        (
            r#"nocase(a) matches "x""#,
            "`matches` takes the field without `nocase(…)`",
        ),
        (
            "noaccent(a) is null",
            "`is` takes the field without `noaccent(…)`",
        ),
        ("nocase(a) is not string", "`is` takes the field without"),
        ("nocase(a) has (b = 1)", "`has` takes the field without"),
        ("exists(nocase(a))", "expected `)`"),
        ("nocase(noaccent(a)) = 1", "expected `)`"),
        ("nocase() = 1", "expected a field"),
        ("nocase(a", "expected `)`"),
        ("nocase(a)", "expected a comparison"),
        ("nocase(a) not 5", "expected a comparison"),
        ("nocase(a) < now", "expected a value"),
        ("select nocase(a)", "expected `where`"),
    ] {
        let error = text.parse::<Filter>().unwrap_err().to_string();
        assert!(error.contains(part), "{text}: {error}");
    }
}

/// `contains` goes by the same table (SPEC §214.8): a Greek sigma is one
/// letter wherever it stands in a word.
#[test]
fn contains_finds_a_word_within_a_longer_one() {
    let word = doc(r#"{"name": "ΟΔΟΣΑ"}"#);
    for needle in ["ΟΔΟΣ", "οδος", "οδοσ"] {
        assert!(
            Filter::new().contains("name", needle).matches(&word),
            "{needle}"
        );
        assert!(
            Filter::new()
                .starts_with(nocase("name"), needle)
                .matches(&word)
        );
    }
    let street = doc(r#"{"name": "Hauptstraße"}"#);
    assert!(Filter::new().contains("name", "STRASS").matches(&street));
    assert!(!Filter::new().contains("name", "háupt").matches(&street));
}
