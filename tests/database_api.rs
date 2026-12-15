use injekt2::{
    database::{
        BatchEdit, Builder, Database, Error, Format, Integrity, Limits, Options, Statistics,
        TypedDatabase, Value,
    },
    shard::Instance,
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-api2-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn path(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
    fn open(&self) -> Database {
        Database::open(self.path("db.dat")).unwrap()
    }
    fn legacy(&self) -> Instance {
        let mut d = Instance::init(self.path("db.dat").to_str().unwrap()).unwrap();
        d.set_log(false);
        d
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn p(k: &str, v: &str) -> (String, String) {
    (k.into(), v.into())
}
#[test]
fn create_read_only_and_missing() {
    let t = Temp::new();
    let path = t.path("db.dat");
    assert!(matches!(
        Database::builder(&path).read_only(true).open(),
        Err(Error::Missing(_))
    ));
    assert!(!path.exists());
    assert!(matches!(
        Database::builder(&path).create_if_missing(false).open(),
        Err(Error::Missing(_))
    ));
    let db = t.open();
    assert!(db.is_empty().unwrap());
    db.put("x", "one").unwrap();
    let ro = Database::builder(&path).read_only(true).open().unwrap();
    assert_eq!(ro.get("x").unwrap(), Some("one".into()));
    assert!(matches!(ro.put("x", "two"), Err(Error::ReadOnly)));
    assert!(matches!(ro.insert("new", "v"), Err(Error::ReadOnly)));
    assert!(matches!(ro.remove("x"), Err(Error::ReadOnly)));
    assert!(matches!(ro.clear(), Err(Error::ReadOnly)));
    assert!(matches!(ro.checkpoint(), Err(Error::ReadOnly)));
    assert!(matches!(ro.recover_tail(), Err(Error::ReadOnly)));
    assert!(matches!(ro.put_bytes("x", b"test"), Err(Error::ReadOnly)));
    assert_eq!(db.get("x").unwrap(), Some("one".into()));
    ro.backup(t.path("ro-backup.dat")).unwrap();
}
#[test]
fn modern_crud_and_statistics() {
    let t = Temp::new();
    let db = t.open();
    assert!(db.insert(" x ", " a ").unwrap());
    assert!(!db.insert(" x ", "ignored").unwrap());
    assert_eq!(db.get(" x ").unwrap(), Some(" a ".into()));
    assert!(db.contains_key(" x ").unwrap());
    assert!(!db.contains_key("x").unwrap());
    assert!(db.put(" x ", "new").unwrap());
    assert!(!db.put(" x ", "new").unwrap());
    assert_eq!(db.len().unwrap(), 1);
    let s = db.inspect().unwrap();
    assert_eq!(s.format, Format::Native);
    assert_eq!(s.integrity, Integrity::Clean);
    assert_eq!(s.records, 2);
    assert_eq!(s.distinct_keys, 1);
    assert!(s.journal_bytes > 0);
    assert_eq!(s.file_bytes, s.snapshot_bytes + s.journal_bytes);
    assert!(db.remove(" x ").unwrap());
    assert!(!db.remove(" x ").unwrap());
    assert!(db.is_empty().unwrap());
    db.checkpoint().unwrap();
    assert_eq!(db.statistics().unwrap().journal_bytes, 0);
}
#[test]
fn duplicate_semantics_stream_and_legacy_interop() {
    let t = Temp::new();
    let mut old = t.legacy();
    old.transaction(|r| {
        r.extend([
            p("a", "first"),
            p("ab", "two"),
            p("a", "duplicate"),
            p("b", "three"),
            p("", ""),
        ]);
        Ok(())
    })
    .unwrap();
    let db = t.open();
    assert_eq!(db.get("a").unwrap(), Some("first".into()));
    let mut visited = vec![];
    db.for_each(|k, v| {
        visited.push(p(k, v));
        Ok(())
    })
    .unwrap();
    assert_eq!(visited, old.get_file_content());
    assert_eq!(
        db.prefix("a").unwrap(),
        vec![p("a", "first"), p("ab", "two"), p("a", "duplicate")]
    );
    assert_eq!(db.range("a", "b").unwrap(), db.prefix("a").unwrap());
    assert!(db.range("z", "a").is_err());
    db.put("a", "changed").unwrap();
    old.read_data().unwrap();
    assert_eq!(old.get_cached_value("a"), Some("changed"));
    assert_eq!(old.get_file_content()[2], p("a", "duplicate"));
    db.remove("a").unwrap();
    old.read_data().unwrap();
    assert_eq!(
        old.get_file_content(),
        &[p("ab", "two"), p("b", "three"), p("", "")]
    );
    assert_eq!(db.entries().unwrap(), old.get_file_content());
}
#[test]
fn native_backup_restore_no_overwrite() {
    let t = Temp::new();
    let db = t.open();
    db.put("a", "before").unwrap();
    db.put_bytes("b", &[0, 255, 128]).unwrap();
    let backup = t.path("backup.dat");
    db.backup(&backup).unwrap();
    db.put("a", "after").unwrap();
    assert!(matches!(db.backup(&backup), Err(Error::AlreadyExists(_))));
    assert!(matches!(db.backup(db.path()), Err(Error::AlreadyExists(_))));
    let restored = Database::restore(&backup, t.path("restored.dat"), Options::default()).unwrap();
    assert_eq!(restored.get("a").unwrap(), Some("before".into()));
    assert_eq!(restored.get_bytes("b").unwrap(), Some(vec![0, 255, 128]));
    assert_eq!(restored.inspect().unwrap().journal_bytes, 0);
    assert!(matches!(
        Database::restore(&backup, db.path(), Options::default()),
        Err(Error::AlreadyExists(_))
    ));
    assert_eq!(db.get("a").unwrap(), Some("after".into()));
}
#[test]
fn batch_is_atomic_under_resource_failure() {
    let t = Temp::new();
    let limits = Limits {
        max_value_bytes: 8,
        max_entries: 3,
        ..Limits::default()
    };
    let db = Database::builder(t.path("db.dat"))
        .limits(limits)
        .open()
        .unwrap();
    db.put("a", "one").unwrap();
    let before = fs::read(db.path()).unwrap();
    assert!(matches!(
        db.batch([
            BatchEdit::Put("a".into(), "two".into()),
            BatchEdit::Put("bad".into(), "123456789".into())
        ]),
        Err(Error::Limit {
            resource: "value bytes",
            ..
        })
    ));
    assert_eq!(fs::read(db.path()).unwrap(), before);
    db.batch([
        BatchEdit::Insert("a".into(), "ignored".into()),
        BatchEdit::Put("b".into(), "two".into()),
        BatchEdit::Remove("a".into()),
    ])
    .unwrap();
    assert_eq!(db.entries().unwrap(), vec![p("b", "two")]);
    db.clear().unwrap();
    assert!(db.is_empty().unwrap());
}
#[test]
fn resource_limits_on_existing_files_and_writes() {
    let t = Temp::new();
    let db = t.open();
    db.put("key", "12345678").unwrap();
    for limits in [
        Limits {
            max_value_bytes: 7,
            ..Limits::default()
        },
        Limits {
            max_key_bytes: 2,
            ..Limits::default()
        },
        Limits {
            max_entries: 0,
            ..Limits::default()
        },
        Limits {
            max_live_bytes: 10,
            ..Limits::default()
        },
        Limits {
            max_file_bytes: 48,
            ..Limits::default()
        },
        Limits {
            max_index_key_bytes: 2,
            ..Limits::default()
        },
    ] {
        assert!(matches!(
            Database::builder(db.path()).limits(limits).open(),
            Err(Error::Limit { .. })
        ));
    }
    let db = Database::builder(t.path("limited.dat"))
        .limits(Limits {
            max_key_bytes: 2,
            max_value_bytes: 3,
            max_live_bytes: 5,
            ..Limits::default()
        })
        .open()
        .unwrap();
    assert!(matches!(db.put("long", "v"), Err(Error::Limit { .. })));
    assert!(matches!(db.put("a", "long"), Err(Error::Limit { .. })));
    db.put("ab", "123").unwrap();
    assert!(matches!(db.put("x", "1"), Err(Error::Limit { .. })));
    assert_eq!(db.len().unwrap(), 1);
    assert!(matches!(
        Database::builder(t.path("invalid.dat"))
            .checkpoint_threshold(0)
            .open(),
        Err(Error::InvalidConfig(_))
    ));
}
#[test]
fn checkpoint_configuration_and_history_limit() {
    let t = Temp::new();
    let db = Database::builder(t.path("small.dat"))
        .checkpoint_threshold(1)
        .open()
        .unwrap();
    db.put("k", "v").unwrap();
    assert_eq!(db.inspect().unwrap().journal_bytes, 0);
    let db = Database::builder(t.path("no-auto.dat"))
        .auto_checkpoint(false)
        .checkpoint_threshold(0)
        .open()
        .unwrap();
    db.put("k", "v").unwrap();
    assert!(db.inspect().unwrap().journal_bytes > 0);
    let db = Database::builder(t.path("history.dat"))
        .auto_checkpoint(false)
        .limits(Limits {
            max_entries: 1,
            max_records: 2,
            max_index_key_bytes: 2,
            ..Limits::default()
        })
        .open()
        .unwrap();
    for i in 0..10 {
        db.put("k", i.to_string()).unwrap();
        assert!(db.inspect().unwrap().records <= 2);
    }
    assert_eq!(db.get("k").unwrap(), Some("9".into()));
}
#[test]
fn lock_timeout_uses_original_sidecar() {
    let t = Temp::new();
    let db = Database::builder(t.path("db.dat"))
        .lock_timeout(Duration::from_millis(20))
        .open()
        .unwrap();
    let mut side = db.path().as_os_str().to_os_string();
    side.push(".injekt-lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(Path::new(&side))
        .unwrap();
    lock.lock().unwrap();
    assert!(matches!(db.get("x"), Err(Error::LockTimeout { .. })));
    assert!(matches!(db.put("x", "1"), Err(Error::LockTimeout { .. })));
    drop(lock);
    db.put("x", "1").unwrap();
}
#[test]
fn recover_tail_and_detect_complete_corruption() {
    let t = Temp::new();
    let db = t.open();
    db.put("a", "first").unwrap();
    let valid = fs::read(db.path()).unwrap();
    let mut f = OpenOptions::new().append(true).open(db.path()).unwrap();
    f.write_all(&[0xfe, 0xff]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let s = db.inspect().unwrap();
    assert_eq!(s.integrity, Integrity::RecoverableTail);
    assert_eq!(s.recoverable_tail_bytes, 2);
    assert_eq!(db.get("a").unwrap(), Some("first".into()));
    assert_eq!(db.recover_tail().unwrap(), 2);
    assert_eq!(fs::read(db.path()).unwrap(), valid);
    let mut corrupt = valid;
    let i = corrupt.len() - 1;
    corrupt[i] ^= 1;
    fs::write(db.path(), &corrupt).unwrap();
    assert!(matches!(db.inspect(), Err(Error::Corrupt { .. })));
    assert!(matches!(db.recover_tail(), Err(Error::Corrupt { .. })));
    assert_eq!(fs::read(db.path()).unwrap(), corrupt);
}
#[test]
fn legacy_and_binary_roundtrip() {
    let t = Temp::new();
    let path = t.path("db.dat");
    fs::write(&path, b"\x01\0\0\0a\x01\0\0\0x\x01\0\0\0a\x01\0\0\0y").unwrap();
    let db = t.open();
    assert_eq!(db.inspect().unwrap().format, Format::Legacy);
    assert_eq!(db.entries().unwrap(), vec![p("a", "x"), p("a", "y")]);
    db.put("a", "changed").unwrap();
    assert_eq!(db.inspect().unwrap().format, Format::Native);
    let bytes: Vec<_> = (0..=255).collect();
    db.put_bytes("raw", &bytes).unwrap();
    assert_eq!(db.get_bytes("raw").unwrap(), Some(bytes));
    assert!(matches!(db.get_bytes("a"), Err(Error::InvalidBinary)));
    assert_eq!(db.get_bytes("missing").unwrap(), None);
    db.put_bytes("empty", &[]).unwrap();
    assert_eq!(db.get_bytes("empty").unwrap(), Some(vec![]));
}
#[test]
fn concurrent_new_and_old_api_share_lock_protocol() {
    let t = Temp::new();
    let db = Arc::new(t.open());
    let gate = Arc::new(Barrier::new(4));
    std::thread::scope(|s| {
        for id in 0..4 {
            let gate = gate.clone();
            let db = db.clone();
            let path = t.path("db.dat");
            s.spawn(move || {
                gate.wait();
                if id % 2 == 0 {
                    let mut old = Instance::init(path.to_str().unwrap()).unwrap();
                    old.set_log(false);
                    for n in 0..12 {
                        old.set_key_value(format!("{id}:{n}"), "v".into());
                        old.write_pair().unwrap();
                    }
                } else {
                    for n in 0..12 {
                        db.put(format!("{id}:{n}"), "v").unwrap();
                    }
                }
            });
        }
    });
    assert_eq!(db.len().unwrap(), 48);
    let mut old = t.legacy();
    old.verify_and_refresh().unwrap();
    assert_eq!(old.get_file_content(), db.entries().unwrap());
}
#[test]
fn streaming_visitor_error_stops_and_releases_lock() {
    let t = Temp::new();
    let db = t.open();
    db.put("a", "one").unwrap();
    db.put("b", "two").unwrap();
    let mut count = 0;
    assert!(matches!(
        db.for_each(|_, _| {
            count += 1;
            Err(Error::InvalidConfig("stop"))
        }),
        Err(Error::InvalidConfig("stop"))
    ));
    assert_eq!(count, 1);
    db.put("c", "three").unwrap();
}

#[test]
fn large_batch_and_batch_edit_budget() {
    let t = Temp::new();
    let db = t.open();
    db.batch((0..10000).map(|i| BatchEdit::Put(format!("k{i:05}"), format!("v{i}"))))
        .unwrap();
    assert_eq!(db.len().unwrap(), 10000);
    db.batch((0..5000).map(|i| BatchEdit::Remove(format!("k{i:05}"))))
        .unwrap();
    assert_eq!(db.len().unwrap(), 5000);
    assert_eq!(db.get("k09999").unwrap(), Some("v9999".into()));
    let small = Database::builder(t.path("budget.dat"))
        .limits(Limits {
            max_batch_edits: 2,
            ..Limits::default()
        })
        .open()
        .unwrap();
    let before = fs::read(small.path()).unwrap();
    assert!(matches!(
        small.batch((0..3).map(|i| BatchEdit::Put(i.to_string(), "v".into()))),
        Err(Error::Limit {
            resource: "batch edits",
            ..
        })
    ));
    assert_eq!(fs::read(small.path()).unwrap(), before);
}
#[test]
fn scanner_matches_legacy_parser_across_generated_operations() {
    let t = Temp::new();
    let db = t.open();
    let mut old = t.legacy();
    let mut state = 0xd17b9123u64;
    for i in 0..300 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let key = format!("k{}", state % 20);
        let val = format!("v{i}😀");
        match state % 6 {
            0 => {
                db.insert(&key, &val).unwrap();
            }
            1 => {
                db.put(&key, &val).unwrap();
            }
            2 => {
                db.remove(&key).unwrap();
            }
            3 => {
                old.set_key_value(key, val);
                old.update_pair().unwrap();
            }
            4 => {
                old.transaction(|r| {
                    r.push((key, val));
                    Ok(())
                })
                .unwrap();
            }
            _ => {
                db.checkpoint().unwrap();
            }
        }
        old.verify_and_refresh().unwrap();
        assert_eq!(db.entries().unwrap(), old.get_file_content(), "step {i}");
        assert_eq!(
            db.inspect().unwrap().entry_count,
            old.get_file_content().len() as u64
        );
    }
}
#[test]
fn scanner_checks_every_truncated_frame_and_complete_bit_flip() {
    let t = Temp::new();
    let db = t.open();
    db.put("a", "old").unwrap();
    db.checkpoint().unwrap();
    let base = fs::read(db.path()).unwrap();
    db.put("a", "new").unwrap();
    let all = fs::read(db.path()).unwrap();
    let tail = &all[base.len()..];
    for n in 0..tail.len() {
        let mut bytes = base.clone();
        bytes.extend_from_slice(&tail[..n]);
        fs::write(db.path(), bytes).unwrap();
        let report = db.inspect().unwrap();
        assert_eq!(report.valid_bytes, base.len() as u64);
        assert_eq!(report.recoverable_tail_bytes, n as u64);
        assert_eq!(db.get("a").unwrap(), Some("old".into()));
    }
    for n in 0..tail.len() {
        for bit in 0..8 {
            let mut bytes = all.clone();
            bytes[base.len() + n] ^= 1 << bit;
            fs::write(db.path(), bytes).unwrap();
            assert!(
                matches!(db.inspect(), Err(Error::Corrupt { .. })),
                "byte={n} bit={bit}"
            );
        }
    }
    fs::write(db.path(), all).unwrap();
    assert_eq!(db.get("a").unwrap(), Some("new".into()));
}

#[test]
fn configuration_and_snapshot_preflight_match_physical_sizes() {
    let t = Temp::new();
    let path = t.path("text.dat");
    let typed_path = t.path("typed.dat");
    let limits = Limits {
        max_key_bytes: 2,
        max_value_bytes: 4,
        ..Limits::for_file_bytes(100)
    };
    limits.validate().unwrap();
    assert!(matches!(
        Limits::for_file_bytes(47).validate(),
        Err(Error::InvalidConfig(_))
    ));
    assert!(matches!(
        limits.check_pair("éa", "a"),
        Err(Error::Limit {
            resource: "key bytes",
            ..
        })
    ));
    assert!(matches!(
        limits.check_pair("é", "🍏x"),
        Err(Error::Limit {
            resource: "value bytes",
            ..
        })
    ));
    limits.check_pair("é", "🍏").unwrap();
    let options = Options::existing().with_limits(limits.clone());
    assert!(!options.read_only && !options.create_if_missing);
    options.validate().unwrap();
    let builder = options.builder(&path);
    assert_eq!(builder.path(), path);
    assert_eq!(builder.configuration().limits.max_file_bytes, 100);
    builder.validate().unwrap();
    assert!(
        Builder::new(&path)
            .checkpoint_threshold(0)
            .validate()
            .is_err()
    );
    assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    assert!(matches!(
        Database::open_existing(&path),
        Err(Error::Missing(_))
    ));
    assert!(matches!(Statistics::read(&path), Err(Error::Missing(_))));
    assert!(matches!(
        Database::open_read_only(&path),
        Err(Error::Missing(_))
    ));
    assert!(!path.exists());
    let rows = vec![p("é", "🍏"), p("", "")];
    let text_size = limits.check_rows(&rows).unwrap();
    assert_eq!(text_size, 48 + 2 * 8 + 6);
    let db = builder.create_new(&rows).unwrap();
    assert_eq!(fs::metadata(db.path()).unwrap().len(), text_size);
    assert!(matches!(
        Builder::new(&path).create_new(&rows),
        Err(Error::AlreadyExists(_))
    ));
    let typed = vec![
        ("é".to_owned(), Value::Binary(vec![0, 255])),
        ("".into(), Value::Text("".into())),
    ];
    let typed_size = limits.check_typed_rows(&typed).unwrap();
    assert_eq!(typed_size, 48 + 2 * 9 + 4);
    assert!(Builder::new(&typed_path).open_typed().is_err());
    assert!(!typed_path.exists());
    let db = options.builder(&typed_path).create_typed(&typed).unwrap();
    assert_eq!(fs::metadata(db.path()).unwrap().len(), typed_size);
    assert_eq!(db.options().limits.max_key_bytes, 2);
    assert_eq!(
        Options::read_only()
            .builder(&typed_path)
            .open_typed()
            .unwrap()
            .entries()
            .unwrap(),
        typed
    );
    assert!(matches!(
        Options::read_only()
            .builder(t.path("blocked.dat"))
            .create_typed(&typed),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        Limits::for_file_bytes(typed_size - 1).check_typed_rows(&typed),
        Err(Error::Limit {
            resource: "file bytes",
            ..
        })
    ));
}

#[test]
fn indexed_reads_follow_journal_order_and_measure_checkpoint_savings() {
    let t = Temp::new();
    let path = t.path("indexed.dat");
    let db = Builder::new(&path)
        .create_new(&[p("k", "one"), p("remove", "later"), p("k", "two")])
        .unwrap();
    db.put("k", "new").unwrap();
    db.remove("remove").unwrap();
    db.put("", "empty").unwrap();
    assert_eq!(db.keys().unwrap(), ["k", "k", ""]);
    assert_eq!(db.values().unwrap(), ["new", "two", "empty"]);
    assert_eq!(db.get_all("k").unwrap(), ["new", "two"]);
    assert!(db.get_all("no").unwrap().is_empty());
    assert_eq!(
        db.get_many(["k", "absent", "", "k"]).unwrap(),
        [
            Some("new".into()),
            None,
            Some("empty".into()),
            Some("new".into())
        ]
    );
    assert!(db.get_many(std::iter::empty::<&str>()).unwrap().is_empty());
    let s = Statistics::read(&path).unwrap();
    assert!(s.is_clean());
    assert!(!s.has_recoverable_tail());
    assert_eq!(s.duplicate_count(), 1);
    assert!(s.reclaimable_bytes() > 0);
    db.checkpoint().unwrap();
    let compact = db.inspect().unwrap();
    assert_eq!(compact.file_bytes, s.checkpoint_bytes());
    assert_eq!(s.file_bytes - compact.file_bytes, s.reclaimable_bytes());
    assert_eq!(compact.reclaimable_bytes(), 0);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[0xfe, 0xff])
        .unwrap();
    let torn = Statistics::read(&path).unwrap();
    assert!(torn.has_recoverable_tail());
    assert!(!torn.is_clean());
    assert_eq!(torn.reclaimable_bytes(), 2);
    assert_eq!(db.recover_tail().unwrap(), 2);
}

#[test]
fn text_bulk_and_conditionals_observe_duplicates_and_skip_noops() {
    let t = Temp::new();
    let db = Builder::new(t.path("change.dat"))
        .create_new(&[p("x", "1"), p("x", "2")])
        .unwrap();
    db.insert_many([("x", "ignored"), ("y", "first"), ("y", "ignored")])
        .unwrap();
    db.put_many([("z", "3"), ("z", "4"), ("x", "start")])
        .unwrap();
    assert_eq!(db.get("y").unwrap().as_deref(), Some("first"));
    assert_eq!(db.get_all("x").unwrap(), ["start", "2"]);
    db.put("journal", "preserve").unwrap();
    let before = fs::read(db.path()).unwrap();
    assert!(!db.compare_exchange("x", None, "no").unwrap());
    assert!(!db.compare_exchange("x", Some("2"), "no").unwrap());
    assert!(!db.compare_exchange("missing", Some("value"), "no").unwrap());
    assert!(db.compare_exchange("x", Some("start"), "start").unwrap());
    assert!(!db.rename_key("x", "y").unwrap());
    assert!(!db.rename_key("x", "x").unwrap());
    assert!(!db.rename_key("unknown", "new").unwrap());
    assert_eq!(db.remove_prefix("none").unwrap(), 0);
    assert_eq!(fs::read(db.path()).unwrap(), before);
    assert!(db.compare_exchange("x", Some("start"), "next").unwrap());
    assert!(db.compare_exchange("new", None, "one").unwrap());
    assert!(db.rename_key("x", "grp/é").unwrap());
    assert_eq!(db.get_all("grp/é").unwrap(), ["next", "2"]);
    db.remove_many(["y", "journal", "none"]).unwrap();
    assert_eq!(
        Database::open_existing(db.path()).unwrap().keys().unwrap(),
        ["grp/é", "grp/é", "z", "new"]
    );
    assert_eq!(db.remove_prefix("grp/").unwrap(), 2);
    assert_eq!(db.values().unwrap(), ["4", "one"]);
    assert_eq!(db.remove_prefix("").unwrap(), 2);
    assert!(db.is_empty().unwrap());
}

#[test]
fn conditional_writes_serialize_competing_handles() {
    let t = Temp::new();
    let db = t.open();
    let typed = Builder::new(t.path("race.dat"))
        .create_typed(&vec![])
        .unwrap();
    db.put("state", "start").unwrap();
    let barrier = Arc::new(Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let db = Database::open_existing(db.path()).unwrap();
            let typed = TypedDatabase::open_existing(typed.path()).unwrap();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let value = i.to_string();
                let won_text = db.compare_exchange("state", Some("start"), &value).unwrap();
                let won_typed = typed
                    .compare_exchange("state", None, Value::Text(value.clone()))
                    .unwrap();
                (value, won_text, won_typed)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.1).count(), 1);
    assert_eq!(results.iter().filter(|r| r.2).count(), 1);
    assert_eq!(
        db.get("state").unwrap().unwrap(),
        results.iter().find(|r| r.1).unwrap().0
    );
    assert_eq!(
        typed.get_text("state").unwrap().unwrap(),
        results.iter().find(|r| r.2).unwrap().0
    );
}

#[test]
fn reusable_indexes_follow_other_handles_and_preserve_row_order() {
    let t = Temp::new();
    let a = Database::create_new(
        t.path("db.dat"),
        Options::default(),
        &[p("b2", "2"), p("a", "0"), p("b1", "1"), p("b1", "copy")],
    )
    .unwrap();
    let b = t.open();
    assert_eq!(a.get("b1").unwrap().unwrap(), "1");
    assert_eq!(
        a.prefix("b").unwrap(),
        vec![p("b2", "2"), p("b1", "1"), p("b1", "copy")]
    );
    assert_eq!(a.range("b", "c").unwrap(), a.prefix("b").unwrap());
    let clone = a.clone();
    b.put("b1", "new").unwrap();
    assert_eq!(clone.get("b1").unwrap().unwrap(), "new");
    b.checkpoint().unwrap();
    b.remove("b1").unwrap();
    assert_eq!(a.get("b1").unwrap(), None);
    a.clear_cache();
    assert_eq!(clone.len().unwrap(), 2);
    let typed = TypedDatabase::create_new(
        t.path("typed"),
        Options::default(),
        &vec![("x".into(), Value::Binary(vec![1]))],
    )
    .unwrap();
    let other = TypedDatabase::open_existing(typed.path()).unwrap();
    assert_eq!(typed.get_bytes("x").unwrap(), Some(vec![1]));
    other.put_bytes("x", vec![2]).unwrap();
    assert_eq!(typed.clone().get_bytes("x").unwrap(), Some(vec![2]));
    typed.clear_cache();
    other.remove("x").unwrap();
    assert!(!typed.contains_key("x").unwrap());
}
