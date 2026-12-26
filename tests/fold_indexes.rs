//! Indexes on a field in a fold (SPEC §215): what they serve and what they
//! don't, what they keep unique, and how they go through the file, the
//! export and `compact`.

use trunkdb::query::{Aggregate, Condition, Filter, QueryPlan};
use trunkdb::{
    Collection, Database, Document, Error, Field, IndexFields, IndexOptions, OpenOptions, noaccent,
    nocase,
};

fn doc(text: &str) -> Document {
    text.parse().unwrap()
}

fn filter(text: &str) -> Filter {
    text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn unique(docs: &Collection<Document>, fields: impl IndexFields) -> trunkdb::Result<bool> {
    docs.ensure_index_with(fields, IndexOptions::new().unique())
}

/// 600 people of 30 names in several spellings, and values that aren't
/// text; `n` tells them apart.
fn open() -> (tempfile::TempDir, Database, Collection<Document>) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("folds.trunkdb")).unwrap();
    let people = db.collection::<Document>("people");
    let spellings = [
        "Ünal", "ünal", "UNAL", "unal", "Zoë", "zoe", "Straße", "STRASSE", "Ada",
    ];
    let long = ["y", "Y"].map(|y| y.repeat(1100));
    let mut batch = db.batch();
    for n in 0..600 {
        let name = match n % 13 {
            9 => "null".to_string(),
            10 => format!("{}", n % 3),
            11 => format!("\"{}{}\"", long[n % 2], n % 4),
            12 => r#"["Ada"]"#.to_string(),
            at => format!("\"{}\"", spellings[at]),
        };
        let name = match n % 50 {
            7 => String::new(),
            _ => format!(r#", "name": {name}"#),
        };
        let tags = format!(r#"["{}", "T{}"]"#, spellings[n % 9], n % 5);
        let text = format!(
            r#"{{"n": {n}, "kind": "k{}", "tags": {tags}{name}}}"#,
            n % 4
        );
        batch.insert(&people, doc(&text)).unwrap();
    }
    batch.commit().unwrap();
    (dir, db, people)
}

fn ns(found: &[Document]) -> Vec<i64> {
    let n = |doc: &Document| doc.get("n").and_then(Document::as_i64).unwrap();
    found.iter().map(n).collect()
}

/// The indexes most tests make, as each is named.
fn make_indexes(people: &Collection<Document>) {
    assert!(people.ensure_index(nocase("name")).unwrap());
    assert!(people.ensure_index(("kind", noaccent("name"))).unwrap());
    assert!(people.ensure_index(nocase("tags[*]")).unwrap());
    let sparse = IndexOptions::new().sparse();
    assert!(people.ensure_index_with(noaccent("name"), sparse).unwrap());
    let names: Vec<String> = people.indexes().unwrap().iter().map(|i| i.name()).collect();
    assert_eq!(
        names,
        [
            "nocase(name)",
            "(kind, noaccent(name))",
            "nocase(tags[*])",
            "noaccent(name)"
        ]
    );
}

fn plan(people: &Collection<Document>, text: &str) -> String {
    match people.explain(&filter(text)).unwrap() {
        QueryPlan::Scan => "scan".into(),
        QueryPlan::Index { field, .. } => field,
        QueryPlan::IndexOrder { field, .. } => format!("in order of {field}"),
        QueryPlan::IndexUnion { fields, .. } => fields.join(" + "),
        other => format!("{other:?}"),
    }
}

/// Every filter gives the same documents in the same order with the
/// indexes as without, by the plan it should.
#[test]
fn an_index_on_a_fold_serves_its_fold_and_changes_no_answer() {
    let (_dir, _db, people) = open();
    let long = "Y".repeat(1100);
    let cut = format!(r#"nocase(name) = "{long}1""#);
    let cases = [
        (r#"nocase(name) = "ÜNAL""#, "nocase(name)"),
        (r#"nocase(name) = 1"#, "nocase(name)"),
        (r#"nocase(name) = null"#, "nocase(name)"),
        // Longer than a key: the documents decide.
        (&cut, "nocase(name)"),
        (r#"nocase(name) starts with "ST""#, "nocase(name)"),
        (
            r#"nocase(name) >= "s" and nocase(name) < "V""#,
            "nocase(name)",
        ),
        (
            r#"nocase(name) in ("ADA", "Strasse")"#,
            "nocase(name) + nocase(name)",
        ),
        (r#"noaccent(name) = "Unal""#, "noaccent(name)"),
        (r#"nocase(tags[*]) = "UNAL""#, "nocase(tags[*])"),
        (r#"tags has (nocase(@) = "t3")"#, "nocase(tags[*])"),
        (
            r#"kind = "k1" and noaccent(name) = "zoe""#,
            "(kind, noaccent(name))",
        ),
        (
            r#"kind = "k1" and noaccent(name) in ("ZOË", "unal")"#,
            "(kind, noaccent(name)) + (kind, noaccent(name))",
        ),
        (
            r#"kind = "k1" order by noaccent(name) limit 9 offset 3"#,
            "in order of (kind, noaccent(name))",
        ),
        (
            r#"kind = "k1" order by noaccent(name) desc, n limit 40"#,
            "in order of (kind, noaccent(name))",
        ),
        ("order by nocase(name) limit 30", "in order of nocase(name)"),
        // Past the last key, to those left out of it.
        (
            "order by nocase(name), n limit 590",
            "in order of nocase(name)",
        ),
        (
            "order by nocase(name) desc limit 30",
            "in order of nocase(name)",
        ),
        // A sparse index gives an order where nulls are ruled out, by a
        // condition with the fold or without.
        (
            r#"noaccent(name) != null order by noaccent(name), n limit 20"#,
            "in order of noaccent(name)",
        ),
        (
            r#"name != null order by noaccent(name), n limit 20"#,
            "in order of noaccent(name)",
        ),
        ("order by noaccent(name), n limit 20", "scan"),
        // Neither the plain field nor the other fold.
        (r#"name = "Ada""#, "scan"),
        ("order by name, n limit 9", "scan"),
        (
            r#"name starts with "A" order by nocase(name), n limit 9"#,
            "in order of nocase(name)",
        ),
        (
            r#"kind = "k1" order by nocase(name), n limit 9"#,
            "(kind, noaccent(name))",
        ),
        (r#"kind = "k1" and name = "Ada""#, "(kind, noaccent(name))"),
        (
            r#"kind = "k2" and not noaccent(name) = "ada""#,
            "(kind, noaccent(name))",
        ),
        (
            r#"kind = "k2" and noaccent(name) contains "NA""#,
            "(kind, noaccent(name))",
        ),
        (
            r#"nocase(name) = "ada" or noaccent(name) = "zoe""#,
            "nocase(name) + noaccent(name)",
        ),
        (r#"nocase(name) != "ada""#, "scan"),
        // The values of another fold aren't this index's.
        (
            r#"kind = "k1" and nocase(name) in ("ÜNAL", "ZOË")"#,
            "(kind, noaccent(name))",
        ),
    ];
    let read = |text: &str| {
        let found = people.find(filter(text)).unwrap();
        let mut found_ns = ns(&found);
        if !text.contains("order by") {
            found_ns.sort_unstable();
        }
        let counted = people.count(filter(text)).unwrap();
        (found_ns, counted)
    };
    let before: Vec<_> = cases.iter().map(|(text, _)| read(text)).collect();
    make_indexes(&people);
    for ((text, by), before) in cases.iter().zip(before) {
        assert!(!before.0.is_empty(), "{text}: finds something");
        assert_eq!(read(text), before, "{text}");
        assert_eq!(plan(&people, text), *by, "{text}");
        // What is selected is the value as stored, never the folded one.
        let whole = people.find(filter(text)).unwrap();
        let names = people.find(filter(text).select(["name"])).unwrap();
        let part = |doc: &Document| doc.get("name").cloned();
        assert_eq!(
            names.iter().map(part).collect::<Vec<_>>(),
            whole.iter().map(part).collect::<Vec<_>>(),
            "{text}"
        );
    }
}

/// The entries decide a condition in their fold, and reject for a sort in
/// it, without a document; the value itself they never give.
#[test]
fn entries_decide_their_fold_and_never_give_the_value() {
    let (_dir, _db, people) = open();
    people.ensure_index(("kind", nocase("name"))).unwrap();
    let run = |text: &str| people.explain_run(filter(text)).unwrap().stats;
    // Rejected by the entry: `contains` needs the text, which it holds.
    let stats = run(r#"kind = "k1" and nocase(name) contains "TRASS""#);
    assert!(stats.documents_matched > 0);
    // Only the long names, cut in their keys, are read beside the matches.
    let long = people
        .count(filter(r#"kind = "k1" and nocase(name) starts with "yy""#))
        .unwrap() as u64;
    assert_eq!(
        stats.documents_examined,
        stats.documents_matched + long,
        "{stats:?}"
    );
    // The plain value, and the other fold, need the document.
    for text in [
        r#"kind = "k1" and name = "Ada""#,
        r#"kind = "k1" and noaccent(name) = "zoe""#,
        r#"kind = "k1" and nocase(name) >= "a" and name = "Ada""#,
    ] {
        let stats = run(text);
        assert!(
            stats.documents_examined > stats.documents_matched,
            "{text}: {stats:?}"
        );
    }
    // Rows by the value: from documents, spellings apart.
    let by_name = Aggregate::new().group_by("name").count().named("c");
    let rows = |hint: fn(Filter) -> Filter| {
        let some = hint(filter(r#"kind = "k1" and nocase(name) starts with "un""#));
        people.aggregate(some, &by_name).unwrap()
    };
    let names: Vec<_> = rows(|f| f).iter().map(|r| r.get("name").cloned()).collect();
    assert_eq!(names, [Some("UNAL".into()), Some("unal".into())]);
    assert_eq!(rows(|f| f), rows(Filter::no_index));
}

/// One path twice in an index: what asks for both is told by the plain
/// one, and by nothing where the index has only folds.
#[test]
fn a_path_twice_in_an_index() {
    let (_dir, _db, people) = open();
    let texts = [
        r#"kind = "k1" and nocase(name) = "ada" and name = "Ada""#,
        r#"kind = "k1" and nocase(name) >= "s" and noaccent(name) < "v""#,
        r#"kind = "k1" and name >= "S" order by nocase(name), name, n limit 20"#,
        r#"kind = "k1" and nocase(name) >= "y" and not name starts with "y""#,
        // Not told by the bytes of an entry, but by the value in it.
        r#"kind = "k1" and nocase(name) contains "TRASS" and name < "a""#,
        r#"kind >= "k1" order by nocase(name), name desc, _id limit 300"#,
        r#"kind = "k1" and nocase(name) < "b" and name < "a" order by name desc, n limit 9"#,
        // A set (§213) is of one field in one fold.
        &format!(
            r#"kind = "k1" and (name = "Zoë" or nocase(name) in ("ADA", "b", "c", "d", "e", "f", "g", "h"){})"#,
            (0..9)
                .map(|i| format!(r#" or nocase(name) = "UNAL{}""#, "x".repeat(i)))
                .collect::<String>()
        ),
    ];
    let read = |text: &str| {
        let mut found = ns(&people.find(filter(text)).unwrap());
        if !text.contains("order by") {
            found.sort_unstable();
        }
        found
    };
    let before: Vec<_> = texts.iter().map(|text| read(text)).collect();
    let set = Filter::new()
        .eq("kind", "k1")
        .any_of((0..9).map(|i| match i {
            0 => Condition::eq("name", "Zoë"),
            1 => Condition::eq(nocase("name"), "ADA"),
            _ => Condition::eq("name", format!("no {i}")),
        }));
    let set_before = people.count(set.clone()).unwrap();
    assert!(set_before > 0);
    let indexes = [
        ("kind", nocase("name"), "name".into()),
        ("kind", "name".into(), nocase("name")),
        ("kind", nocase("name"), noaccent("name")),
    ];
    for index in indexes {
        assert!(people.ensure_index(index.clone()).unwrap());
        for (text, before) in texts.iter().zip(&before) {
            assert!(!before.is_empty(), "{text}");
            assert_eq!(read(text), *before, "{text} by {index:?}");
        }
        assert_eq!(people.count(set.clone()).unwrap(), set_before, "{index:?}");
        assert_eq!(people.find(set.clone()).unwrap().len(), set_before);
        assert!(people.drop_index(index).unwrap());
    }
}

/// Marks go under `noaccent`, so a key can hold all of the folded text
/// and only the start of the value: two entries alike in the one, told
/// apart by the other.
#[test]
fn a_fold_shorter_than_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("short.trunkdb")).unwrap();
    let docs = db.collection::<Document>("docs");
    for end in ["a", "b", "a", "c"] {
        let name = "u\u{301}".repeat(200) + end;
        docs.insert(doc(&format!(r#"{{"kind": 1, "name": "{name}"}}"#)))
            .unwrap();
    }
    docs.ensure_index(("kind", "name", noaccent("name")))
        .unwrap();
    for (end, count) in [("a", 2), ("b", 1), ("c", 1), ("d", 0)] {
        let filter = Filter::new()
            .eq("kind", 1)
            .gte("name", "a")
            .eq(noaccent("name"), "U".repeat(200) + end);
        assert_eq!(docs.count(filter.clone()).unwrap(), count, "{end}");
        assert_eq!(docs.find(filter).unwrap().len(), count, "{end}");
    }
}

#[test]
fn a_unique_index_on_a_fold_keeps_spellings_apart() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("unique.trunkdb")).unwrap();
    let users = db.collection::<Document>("users");
    let user = |email: &str| doc(&format!(r#"{{"email": "{email}"}}"#));
    assert!(unique(&users, nocase("email")).unwrap());
    let ada = users.insert(user("Ada@Example.org")).unwrap();
    let refused = users.insert(user("ada@example.ORG")).unwrap_err();
    let Error::DuplicateValue {
        field, existing, ..
    } = refused
    else {
        panic!("{refused}");
    };
    assert_eq!((field.as_str(), existing), ("nocase(email)", ada));
    // Itself in another spelling is no duplicate.
    assert!(users.update(&ada, user("ADA@example.org")).unwrap());
    // Without its accent it is another name under `nocase`.
    users.insert(user("adá@example.org")).unwrap();
    // Nulls and what isn't text go by the rules without a fold.
    users.insert(doc(r#"{"email": null}"#)).unwrap();
    users.insert(doc("{}")).unwrap();
    users.insert(doc(r#"{"email": 5}"#)).unwrap();
    assert!(users.insert(doc(r#"{"email": 5.0}"#)).is_err());
    // Long ones that agree as far as a key goes, told apart by the document.
    let long = |end: &str| "x".repeat(1200) + end;
    users.insert(user(&long("a"))).unwrap();
    users.insert(user(&long("b"))).unwrap();
    assert!(users.insert(user(&long("A"))).is_err());

    // Built over documents that share a value: refused, and not made.
    let refused = unique(&users, noaccent("email")).unwrap_err();
    assert!(matches!(refused, Error::DuplicateValue { .. }), "{refused}");
    assert_eq!(users.indexes().unwrap().len(), 1);
    // In several fields, all of them.
    assert!(unique(&users, ("team", nocase("nick"))).unwrap());
    let nick = |team: u8, nick: &str| doc(&format!(r#"{{"team": {team}, "nick": "{nick}"}}"#));
    users.insert(nick(1, "Bo")).unwrap();
    users.insert(nick(2, "BO")).unwrap();
    assert!(users.insert(nick(1, "bO")).is_err());
    assert!(db.check().unwrap().is_ok());
}

/// The same index by any of the ways to name it, and none by a string
/// that reads like one.
#[test]
fn an_index_is_named_with_its_fold() {
    let (_dir, _db, people) = open();
    make_indexes(&people);
    assert!(!people.ensure_index([nocase("name")]).unwrap());
    assert!(!people.ensure_index(vec![nocase("name")]).unwrap());
    assert!(people.ensure_index("name").unwrap(), "beside the others");
    let infos = people.indexes().unwrap();
    assert!(!people.ensure_index(&infos[0].fields()[0]).unwrap());
    let two = &infos[1];
    let report = two.to_document();
    let fields = doc(r#"["kind", {"noaccent": "name"}]"#);
    assert_eq!(report.get("fields"), Some(&fields));
    assert_eq!(two.fields(), [Field::from("kind"), noaccent("name")]);
    assert_eq!(
        (&two.fields()[0], two.fields()[1].path()),
        (&"kind".into(), "name")
    );
    // The field without its fold is another one.
    assert!(two.fields()[0] == "kind" && two.fields()[1] != "name");
    assert!(!people.ensure_index(two.fields()).unwrap());
    assert!(
        !people.drop_index("nocase(name)").unwrap(),
        "a field's name"
    );
    assert!(people.drop_index(infos[0].fields()).unwrap());
    assert!(!people.drop_index(nocase("name")).unwrap());
    assert!(people.drop_index("name").unwrap());

    let refused = |fields: (Field, Field)| people.ensure_index(fields).unwrap_err().to_string();
    let twice = refused((nocase("a"), nocase("a")));
    assert!(
        twice.contains(r#""nocase(a)" is in the index twice"#),
        "{twice}"
    );
    assert!(refused((nocase("a"), noaccent("b[*]"))).contains("array elements"));
    for id in [nocase("_id"), noaccent("_id.x")] {
        assert!(people.ensure_index(&id).is_err());
        assert!(people.drop_index(id).is_err());
    }
    let options = unique(&people, noaccent("name")).unwrap_err();
    assert!(options.to_string().contains("noaccent(name)"), "{options}");
}

#[test]
fn a_hint_names_the_fold() {
    let (_dir, _db, people) = open();
    make_indexes(&people);
    people.ensure_index("name").unwrap();
    for (text, built) in [
        (
            r#"nocase(name) = "ada" use index nocase(name)"#,
            Filter::new()
                .eq(nocase("name"), "ada")
                .use_index(nocase("name")),
        ),
        (
            r#"kind = "k1" use index (kind, noaccent(name))"#,
            Filter::new()
                .eq("kind", "k1")
                .use_index(("kind", noaccent("name"))),
        ),
    ] {
        assert_eq!(built.to_string(), text);
        assert_eq!(filter(text).to_string(), text);
        assert!(people.explain_run(built).unwrap().hinted);
    }
    // An index on another fold, or none, can't be read for this one.
    for wrong in ["name", "noaccent(name)", "nocase(n)"] {
        let text = format!(r#"nocase(name) = "ada" use index {wrong}"#);
        let refused = people.find(filter(&text)).unwrap_err();
        assert!(matches!(refused, Error::Hint { .. }), "{wrong}: {refused}");
        assert!(refused.to_string().contains(wrong), "{refused}");
    }
}

/// Writes keep the entries right, and so do a reopen, `compact`, and an
/// export read back.
#[test]
fn it_goes_through_writes_and_files() {
    let (dir, db, people) = open();
    make_indexes(&people);
    people
        .update_many(filter(r#"nocase(name) = "ada""#), |doc: &mut Document| {
            if let Document::Object(map) = doc {
                map.insert("name".into(), "ÉMILE".into());
            }
        })
        .unwrap();
    assert!(
        people
            .delete_many(filter(r#"nocase(name) = "zoe""#))
            .unwrap()
            > 0
    );
    let texts = [
        r#"noaccent(name) = "emile" order by n"#,
        "order by nocase(name), n limit 40",
        r#"kind = "k3" order by noaccent(name), n limit 40"#,
    ];
    let read = |db: &Database| -> Vec<Vec<i64>> {
        let people = db.collection::<Document>("people");
        (texts.iter())
            .map(|text| ns(&people.find(filter(text)).unwrap()))
            .collect()
    };
    let expected = read(&db);
    assert!(expected.iter().all(|found| !found.is_empty()));
    let infos = people.indexes().unwrap();
    let holds = |db: &Database, what: &str| {
        let report = db.check().unwrap();
        assert!(report.is_ok(), "{what}: {:?}", report.problems);
        let people = db.collection::<Document>("people");
        assert_eq!(people.indexes().unwrap(), infos, "{what}");
        assert_eq!(read(db), expected, "{what}");
        assert_eq!(
            plan(&people, texts[1]),
            "in order of nocase(name)",
            "{what}"
        );
    };
    holds(&db, "as written");
    db.compact().unwrap();
    holds(&db, "compacted");
    let mut exported = Vec::new();
    db.export(&mut exported).unwrap();
    drop((people, db));
    let path = dir.path().join("folds.trunkdb");
    holds(&Database::open(&path).unwrap(), "opened again");
    let read_only = OpenOptions::default().read_only(true);
    holds(&Database::open_with(&path, read_only).unwrap(), "read-only");

    let text = String::from_utf8(exported.clone()).unwrap();
    let header = text.lines().nth(1).unwrap();
    assert_eq!(
        header,
        r#"{"$collection":"people","$indexes":[{"nocase":"name"},["kind",{"noaccent":"name"}],{"nocase":"tags[*]"},{"field":{"noaccent":"name"},"sparse":true}]}"#
    );
    let copy = Database::open(dir.path().join("copy.trunkdb")).unwrap();
    copy.import(&exported[..]).unwrap();
    holds(&copy, "imported");
}

#[test]
fn an_export_with_a_fold_it_does_not_know_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("new.trunkdb")).unwrap();
    for index in [
        r#"{"upper": "name"}"#,
        r#"{"nocase": 5}"#,
        r#"{"nocase": "a", "unique": true}"#,
        r#"{"field": {"nocase": "a", "noaccent": "b"}}"#,
        r#"["a", {"field": "b"}]"#,
    ] {
        let text = format!(
            "{{\"$trunkdb_export\":5}}\n{{\"$collection\":\"c\",\"$indexes\":[{index}]}}\n"
        );
        let refused = db.import(text.as_bytes()).unwrap_err().to_string();
        assert!(
            refused.contains("must be a field (a name"),
            "{index}: {refused}"
        );
    }
}

/// A live query's matches, and an order an index on a fold gives.
#[test]
fn an_or_and_a_live_query_read_by_it() {
    let (_dir, _db, people) = open();
    make_indexes(&people);
    let first = filter("kind = \"k1\" order by noaccent(name), n limit 5");
    let now = people.find(first.clone()).unwrap();
    let live = people.watch(first).unwrap();
    let mut entered = Vec::new();
    for _ in 0..5 {
        match live
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
        {
            Ok(trunkdb::Live::Entered { doc, .. }) => entered.push(doc),
            other => panic!("{other:?}"),
        }
    }
    entered.sort_by_key(|doc| ns(std::slice::from_ref(doc)));
    let mut now = now;
    now.sort_by_key(|doc| ns(std::slice::from_ref(doc)));
    assert_eq!(entered, now);
    // Few found by one fold, then sorted: not a walk of the other's order.
    people.ensure_index("name").unwrap();
    for by in ["name", "noaccent(name)"] {
        let text = format!(r#"nocase(name) = "ada" order by {by}, n limit 5"#);
        assert_eq!(plan(&people, &text), "nocase(name)", "{text}");
    }
    let many = (0..20).map(|i| Condition::eq(nocase("name"), ["ADA", "ünal", "q"][i % 3]));
    let many = Filter::new().any_of(many);
    let (by_index, scanned) = (many.clone(), many.no_index());
    let sorted = |f| {
        let mut found = ns(&people.find(f).unwrap());
        found.sort_unstable();
        found
    };
    assert_eq!(sorted(by_index), sorted(scanned));
}
