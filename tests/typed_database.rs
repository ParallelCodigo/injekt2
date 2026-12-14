use injekt2::database::{Database, Error, Limits, Options, TypedDatabase, Value};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-typed-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn p(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn raw_values_and_old_reader_rejection() {
    let t = Temp::new();
    let p = t.p("a.dat");
    let b: Vec<_> = (0..=255).collect();
    let rows = vec![
        ("raw".into(), Value::Binary(b.clone())),
        ("text".into(), Value::Text("injekt:hex:v1:ff".into())),
        ("empty".into(), Value::Binary(vec![])),
    ];
    let d = TypedDatabase::create_new(&p, Options::default(), &rows).unwrap();
    assert_eq!(d.entries().unwrap(), rows);
    assert_eq!(d.get("raw").unwrap(), Some(Value::Binary(b.clone())));
    let bytes = fs::read(&p).unwrap();
    assert_eq!(
        bytes.len(),
        48 + 27 + 3 + 4 + 5 + 256 + "injekt:hex:v1:ff".len()
    );
    assert!(bytes.windows(b.len()).any(|w| w == b));
    assert!(Database::open(&p).is_err());
    let mut old = injekt2::shard::Instance::init(p.to_str().unwrap()).unwrap();
    assert!(old.read_data().is_err());
    assert!(old.write_all().is_err());
    assert_eq!(fs::read(&p).unwrap(), bytes);
    d.put("raw", Value::Text("now text".into())).unwrap();
    assert_eq!(d.get("raw").unwrap(), Some(Value::Text("now text".into())));
}
#[test]
fn migration_and_backup() {
    let t = Temp::new();
    let d = Database::open(t.p("text.dat")).unwrap();
    d.put("text", "injekt:hex:v1:ff").unwrap();
    d.put_bytes("raw", &[0, 255]).unwrap();
    let a = TypedDatabase::migrate_text(&d, t.p("literal.dat"), Options::default(), false).unwrap();
    assert_eq!(
        a.get("text").unwrap(),
        Some(Value::Text("injekt:hex:v1:ff".into()))
    );
    let b = TypedDatabase::migrate_text(&d, t.p("decode.dat"), Options::default(), true).unwrap();
    assert_eq!(b.get("raw").unwrap(), Some(Value::Binary(vec![0, 255])));
    assert_eq!(b.get("text").unwrap(), Some(Value::Binary(vec![255])));
    b.backup(t.p("backup.dat")).unwrap();
    assert!(b.backup(t.p("backup.dat")).is_err());
    assert_eq!(
        TypedDatabase::open(t.p("backup.dat"), Options::default())
            .unwrap()
            .entries()
            .unwrap(),
        b.entries().unwrap()
    );
}
#[test]
fn typed_limits_rollback_and_read_only() {
    let t = Temp::new();
    let p = t.p("a.dat");
    let mut o = Options::default();
    o.limits = Limits {
        max_value_bytes: 4,
        ..Default::default()
    };
    let d = TypedDatabase::create_new(&p, o.clone(), &vec![]).unwrap();
    d.put("k", Value::Binary(vec![1, 2])).unwrap();
    let before = fs::read(&p).unwrap();
    assert!(matches!(
        d.put("k", Value::Binary(vec![0; 5])),
        Err(Error::Limit { .. })
    ));
    assert_eq!(fs::read(&p).unwrap(), before);
    o.read_only = true;
    let ro = TypedDatabase::open(&p, o).unwrap();
    assert!(matches!(ro.remove("k"), Err(Error::ReadOnly)));
    assert!(
        d.transaction::<()>(|r| {
            r.clear();
            Err(Error::InvalidConfig("cancel"))
        })
        .is_err()
    );
    assert_eq!(fs::read(&p).unwrap(), before);
}
#[test]
fn typed_corruption_and_truncation() {
    let t = Temp::new();
    let p = t.p("a.dat");
    let d = TypedDatabase::create_new(
        &p,
        Options::default(),
        &vec![("k".into(), Value::Binary(vec![0, 255, 9]))],
    )
    .unwrap();
    let original = fs::read(&p).unwrap();
    for i in 0..original.len() {
        let mut b = original.clone();
        b[i] ^= 1;
        fs::write(&p, b).unwrap();
        assert!(d.entries().is_err(), "byte {i}");
    }
    for n in 0..original.len() {
        fs::write(&p, &original[..n]).unwrap();
        assert!(d.entries().is_err(), "cut {n}");
    }
    fs::write(&p, original).unwrap();
    assert_eq!(d.get("k").unwrap(), Some(Value::Binary(vec![0, 255, 9])));
}
#[test]
fn configured_transactions_and_create_new() {
    let t = Temp::new();
    let p = t.p("text.dat");
    let mut o = Options::default();
    o.limits.max_value_bytes = 3;
    o.lock_timeout = Some(Duration::from_millis(15));
    let d = Database::create_new(&p, o.clone(), &[("k".into(), "old".into())]).unwrap();
    assert!(Database::create_new(&p, o.clone(), &[]).is_err());
    let before = fs::read(&p).unwrap();
    assert!(matches!(
        d.transaction(|r| {
            r[0].1 = "long".into();
            Ok(())
        }),
        Err(Error::Limit { .. })
    ));
    assert_eq!(fs::read(&p).unwrap(), before);
    let mut side = p.as_os_str().to_os_string();
    side.push(".injekt-lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(side)
        .unwrap();
    lock.lock().unwrap();
    assert!(matches!(
        d.transaction(|_| Ok(())),
        Err(Error::LockTimeout { .. })
    ));
    drop(lock);
    d.transaction(|r| {
        r[0].1 = "new".into();
        Ok(())
    })
    .unwrap();
    assert_eq!(d.get("k").unwrap().as_deref(), Some("new"));
}

fn text(value: &str) -> Value {
    Value::Text(value.into())
}

#[test]
fn typed_bulk_reads_preserve_order_types_and_first_matches() {
    let t = Temp::new();
    let raw = Value::Binary(vec![0, 255]);
    let db = TypedDatabase::create_new(
        t.p("bulk.dat"),
        Options::default(),
        &vec![
            ("k".into(), text("one")),
            ("other".into(), text("two")),
            ("k".into(), raw.clone()),
        ],
    )
    .unwrap();
    assert!(db.contains_key("k").unwrap());
    assert_eq!(db.len().unwrap(), 3);
    assert_eq!(
        db.get_many(["k", "missing", "other", "k"]).unwrap(),
        [
            Some(text("one")),
            None,
            Some(text("two")),
            Some(text("one"))
        ]
    );
    assert_eq!(db.get_all("k").unwrap(), [text("one"), raw.clone()]);
    assert_eq!(db.keys().unwrap(), ["k", "other", "k"]);
    assert_eq!(
        db.values().unwrap(),
        [text("one"), text("two"), raw.clone()]
    );
    assert_eq!(db.prefix("k").unwrap(), db.range("k", "l").unwrap());
    assert!(db.range("k", "k").unwrap().is_empty());
    assert!(matches!(db.range("z", "a"), Err(Error::InvalidConfig(_))));
    db.insert_many([
        ("k", text("ignored")),
        ("p/a", text("first")),
        ("p/a", raw.clone()),
    ])
    .unwrap();
    assert_eq!(db.get_text("p/a").unwrap().as_deref(), Some("first"));
    db.put_many([
        ("k", text("new")),
        ("p/b", text("once")),
        ("p/b", raw.clone()),
    ])
    .unwrap();
    assert_eq!(db.get_bytes("p/b").unwrap(), Some(vec![0, 255]));
    assert_eq!(db.get_all("k").unwrap(), [text("new"), raw]);
    assert!(db.rename_key("k", "p/k").unwrap());
    assert_eq!(db.prefix("p/").unwrap().len(), 4);
    db.remove_many(["p/a", "other", "other"]).unwrap();
    assert_eq!(db.keys().unwrap(), ["p/k", "p/k", "p/b"]);
    assert_eq!(db.remove_prefix("p/k").unwrap(), 2);
    assert_eq!(db.keys().unwrap(), ["p/b"]);
    db.clear().unwrap();
    assert!(
        TypedDatabase::open_existing(db.path())
            .unwrap()
            .is_empty()
            .unwrap()
    );
}

#[test]
fn typed_accessors_and_conditional_changes_never_coerce_values() {
    let t = Temp::new();
    let db = TypedDatabase::create_new(t.p("typed.dat"), Options::default(), &vec![]).unwrap();
    db.put_bytes("bytes", [65u8]).unwrap();
    db.put_text("text", "injekt:hex:v1:41").unwrap();
    assert!(matches!(
        db.get_bytes("text"),
        Err(Error::TypeMismatch {
            expected: "binary",
            actual: "text"
        })
    ));
    assert!(matches!(
        db.get_text("bytes"),
        Err(Error::TypeMismatch {
            expected: "text",
            actual: "binary"
        })
    ));
    assert_eq!(db.get_bytes("none").unwrap(), None);
    assert_eq!(db.get_text("none").unwrap(), None);
    let before = fs::read(db.path()).unwrap();
    assert!(!db.insert("text", text("ignored")).unwrap());
    assert!(
        !db.compare_exchange("bytes", Some(&text("A")), text("wrong"))
            .unwrap()
    );
    assert!(!db.rename_key("bytes", "text").unwrap());
    assert_eq!(db.remove_prefix("missing").unwrap(), 0);
    assert_eq!(fs::read(db.path()).unwrap(), before);
    assert!(
        db.compare_exchange("bytes", Some(&Value::Binary(vec![65])), text("A"))
            .unwrap()
    );
    assert_eq!(db.get_text("bytes").unwrap().as_deref(), Some("A"));
    assert!(db.insert("empty", Value::Binary(Vec::new())).unwrap());
    assert_eq!(db.get_bytes("empty").unwrap(), Some(vec![]));
}

#[test]
fn new_writes_fail_read_only_and_roll_back_across_both_formats() {
    let t = Temp::new();
    let options = Options::default().with_limits(Limits {
        max_batch_edits: 2,
        max_value_bytes: 3,
        max_key_bytes: 3,
        max_entries: 2,
        ..Limits::default()
    });
    let db = options
        .builder(t.p("text.dat"))
        .create_new(&[("k".into(), "v".into())])
        .unwrap();
    let typed = options
        .builder(t.p("typed.dat"))
        .create_typed(&vec![("k".into(), text("v"))])
        .unwrap();
    let a = fs::read(db.path()).unwrap();
    let b = fs::read(typed.path()).unwrap();
    let ro = Database::open_read_only(db.path()).unwrap();
    let tro = TypedDatabase::open_read_only(typed.path()).unwrap();
    for result in [
        ro.put_many([("a", "b")]),
        ro.insert_many([("a", "b")]),
        ro.remove_many(["k"]),
        ro.compare_exchange("k", None, "v").map(drop),
        ro.rename_key("k", "z").map(drop),
        ro.remove_prefix("").map(drop),
        tro.put_many([("a", text("b"))]),
        tro.insert_many([("a", text("b"))]),
        tro.remove_many(["k"]),
        tro.compare_exchange("k", None, text("v")).map(drop),
        tro.rename_key("k", "z").map(drop),
        tro.remove_prefix("").map(drop),
        tro.put_text("k", "new"),
        tro.put_bytes("b", [1]),
        tro.insert("k", text("v")).map(drop),
        tro.clear(),
    ] {
        assert!(matches!(result, Err(Error::ReadOnly)));
    }
    for result in [
        db.put_many([("k", "new"), ("z", "long")]),
        typed.put_many([("k", text("new")), ("z", Value::Binary(vec![1; 4]))]),
        db.insert_many([("a", "1"), ("b", "2")]),
        typed.insert_many([("a", text("1")), ("b", text("2"))]),
        db.remove_many(["k", "a", "b"]),
        typed.remove_many(["k", "a", "b"]),
        db.compare_exchange("k", Some("v"), "long").map(drop),
        typed
            .compare_exchange("k", Some(&text("v")), text("long"))
            .map(drop),
        db.rename_key("k", "long").map(drop),
        typed.rename_key("k", "long").map(drop),
    ] {
        assert!(matches!(result, Err(Error::Limit { .. })));
    }
    assert_eq!(fs::read(db.path()).unwrap(), a);
    assert_eq!(fs::read(typed.path()).unwrap(), b);
}

#[test]
fn typed_batches_check_intermediate_size_and_rebuild_after_large_removals() {
    let t = Temp::new();
    let db = Options::default()
        .with_limits(Limits::for_file_bytes(59))
        .builder(t.p("budget.dat"))
        .create_typed(&vec![])
        .unwrap();
    // 48 header bytes, 9 metadata bytes, 1 key byte, 1 value byte.
    assert!(matches!(
        db.put_many([("k", text("12")), ("k", text("1"))]),
        Err(Error::Limit {
            resource: "file bytes",
            actual: 60,
            ..
        })
    ));
    assert!(db.is_empty().unwrap());
    db.put_many([("k", text("1"))]).unwrap();
    assert_eq!(fs::metadata(db.path()).unwrap().len(), 59);
    let db = TypedDatabase::create_new(t.p("many.dat"), Options::default(), &vec![]).unwrap();
    db.put_many((0..2500).map(|i| (i.to_string(), Value::Binary(i.to_string().into_bytes()))))
        .unwrap();
    db.remove_many((0..2498).map(|i| i.to_string())).unwrap();
    assert_eq!(db.keys().unwrap(), ["2498", "2499"]);
    assert_eq!(db.get_bytes("2499").unwrap().unwrap(), b"2499");
}

#[test]
fn renaming_duplicate_keys_respects_the_combined_index_budget() {
    let t = Temp::new();
    let options = Options::default().with_limits(Limits {
        max_index_key_bytes: 12,
        ..Limits::default()
    });
    let text_rows: Vec<_> = (0..4).map(|i| ("a".to_string(), i.to_string())).collect();
    let typed_rows: Vec<_> = text_rows
        .iter()
        .map(|(k, v)| (k.clone(), text(v)))
        .collect();
    let db = options
        .builder(t.p("a.dat"))
        .create_new(&text_rows)
        .unwrap();
    let typed = options
        .builder(t.p("b.dat"))
        .create_typed(&typed_rows)
        .unwrap();
    for result in [db.rename_key("a", "long"), typed.rename_key("a", "long")] {
        assert!(matches!(
            result,
            Err(Error::Limit {
                resource: "index key bytes",
                actual: 16,
                limit: 12
            })
        ));
    }
    assert_eq!(db.entries().unwrap(), text_rows);
    assert_eq!(typed.entries().unwrap(), typed_rows);
    assert!(db.rename_key("a", "123").unwrap());
    assert!(typed.rename_key("a", "123").unwrap());
    assert_eq!(db.get_all("123").unwrap().len(), 4);
    assert_eq!(typed.get_all("123").unwrap().len(), 4);
}

#[test]
fn new_queries_and_bulk_operations_validate_corruption_before_editing() {
    let t = Temp::new();
    let db = Database::open(t.p("bad.dat")).unwrap();
    let typed =
        TypedDatabase::create_new(t.p("bad-typed.dat"), Options::default(), &vec![]).unwrap();
    db.put_many([("a", "first"), ("b", "last")]).unwrap();
    typed
        .put_many([("a", text("first")), ("b", text("last"))])
        .unwrap();
    for path in [db.path(), typed.path()] {
        let mut bytes = fs::read(path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(path, bytes).unwrap();
    }
    let a = fs::read(db.path()).unwrap();
    let b = fs::read(typed.path()).unwrap();
    for result in [
        db.get_many(["a"]).map(drop),
        typed.get_many(["a"]).map(drop),
        db.keys().map(drop),
        typed.keys().map(drop),
        db.rename_key("a", "x").map(drop),
        typed.rename_key("a", "x").map(drop),
        db.put_many([("a", "x")]),
        typed.put_many([("a", text("x"))]),
    ] {
        assert!(matches!(result, Err(Error::Corrupt { .. })));
    }
    assert_eq!(fs::read(db.path()).unwrap(), a);
    assert_eq!(fs::read(typed.path()).unwrap(), b);
}
