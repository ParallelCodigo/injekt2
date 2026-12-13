use injekt2::{
    database::{BatchEdit, Database, Error, Format, Integrity, Limits, Options},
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
