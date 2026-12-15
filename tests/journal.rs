mod common;
use common::Temp;
use injekt2::database::{
    Database, Error, JournalDatabase as Db, JournalEdit::*, Options, TypedDatabase, Value::*,
};
use std::fs;
#[test]
fn incremental_mixed_edits_and_legacy_rejection() {
    let t = Temp::new();
    let path = t.path();
    let db = Db::create_new(
        &path,
        Options::default(),
        vec![
            ("large".into(), Binary(vec![0xff; 32768])),
            ("gone".into(), Text("v".into())),
        ],
    )
    .unwrap();
    let other = Db::open(&path).unwrap();
    let before = fs::read(&path).unwrap();
    db.batch([
        Put("k".into(), Text("v".into())),
        Put("k".into(), Binary(vec![255, 0])),
        Remove("gone".into()),
    ])
    .unwrap();
    let after = fs::read(&path).unwrap();
    assert!(after.starts_with(&before) && after.len() - before.len() < 100);
    assert_eq!(other.get("gone").unwrap(), None);
    assert_eq!(other.get("k").unwrap(), Some(Binary(vec![255, 0])));
    assert!(Database::open(&path).is_err());
    assert!(TypedDatabase::open_existing(&path).is_err());
    assert_eq!(after, fs::read(&path).unwrap());
    let expected = other.entries().unwrap();
    db.checkpoint().unwrap();
    assert_eq!(other.entries().unwrap(), expected);
    assert!(fs::metadata(&path).unwrap().len() < after.len() as u64);
    assert!(Db::create_new(&path, Options::default(), vec![]).is_err());
}
#[test]
fn every_partial_commit_is_atomic_and_repairable() {
    let t = Temp::new();
    let p = t.path();
    let db = Db::open(&p).unwrap();
    db.put("a", Text("old".into())).unwrap();
    let n = fs::read(&p).unwrap().len();
    db.batch([
        Remove("a".into()),
        Put("b".into(), Binary(vec![0, 1, 255])),
        Put("c".into(), Text("é".into())),
    ])
    .unwrap();
    let bytes = fs::read(&p).unwrap();
    for i in n..bytes.len() {
        fs::write(&p, &bytes[..i]).unwrap();
        let db = Db::open(&p).unwrap();
        assert_eq!(
            db.entries().unwrap(),
            vec![("a".into(), Text("old".into()))],
            "cut {i}"
        );
        db.put("ok", Binary(vec![])).unwrap();
        assert_eq!(Db::open(&p).unwrap().len().unwrap(), 2);
    }
    for i in 0..bytes.len() {
        let mut corrupt = bytes.clone();
        corrupt[i] ^= 1;
        fs::write(&p, &corrupt).unwrap();
        assert!(
            matches!(Db::open(&p), Err(Error::Corrupt { .. })),
            "byte {i}"
        );
        assert_eq!(fs::read(&p).unwrap(), corrupt);
    }
    fs::write(&p, &bytes).unwrap();
    assert_eq!(
        Db::open(&p).unwrap().entries().unwrap(),
        vec![
            ("b".into(), Binary(vec![0, 1, 255])),
            ("c".into(), Text("é".into()))
        ]
    );
}
#[test]
fn limits_and_read_only_never_publish_partial_batches() {
    let t = Temp::new();
    let mut o = Options::default();
    o.limits.max_value_bytes = 3;
    o.limits.max_batch_edits = 2;
    let d = Db::open_with(t.path(), o).unwrap();
    let before = fs::read(t.path()).unwrap();
    assert!(
        d.batch([
            Put("a".into(), Text("a".into())),
            Put("b".into(), Binary(vec![0; 4]))
        ])
        .is_err()
    );
    assert!(d.batch((0..3).map(|_| Remove("k".into()))).is_err());
    assert!(
        Db::open_with(t.path(), Options::read_only())
            .unwrap()
            .checkpoint()
            .is_err()
    );
    assert_eq!(fs::read(t.path()).unwrap(), before);
}
#[test]
fn cooperating_handles_and_repeated_checkpoints() {
    let t = Temp::new();
    let mut o = Options::default();
    o.checkpoint_threshold = 128;
    let db = Db::open_with(t.path(), o.clone()).unwrap();
    std::thread::scope(|s| {
        for i in 0..4 {
            let d = Db::open_with(t.path(), o.clone()).unwrap();
            s.spawn(move || {
                for j in 0..20 {
                    d.put(format!("{i}-{j}"), Text(j.to_string())).unwrap()
                }
            });
        }
    });
    assert_eq!(db.len().unwrap(), 80);
    assert_eq!(
        Db::open(t.path()).unwrap().entries().unwrap(),
        db.entries().unwrap()
    );
}

#[test]
fn inspect_repair_full_check_and_read_only() {
    use std::io::Write;
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    d.put("k", Binary(vec![12; 500])).unwrap();
    let original = fs::read(t.path()).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(t.path())
        .unwrap()
        .write_all(b"TX01")
        .unwrap();
    let ro = Db::open_with(t.path(), Options::read_only()).unwrap();
    let report = ro.inspect().unwrap();
    assert_eq!(report.recoverable_tail_bytes, 4);
    assert_eq!(report.valid_bytes, original.len() as u64);
    assert_eq!(report.live_bytes, 501);
    assert!(matches!(ro.recover_tail(), Err(Error::ReadOnly)));
    assert!(matches!(ro.sync(), Err(Error::ReadOnly)));
    assert_eq!(d.recover_tail().unwrap(), 4);
    assert_eq!(d.recover_tail().unwrap(), 0);
    assert_eq!(fs::read(t.path()).unwrap(), original);
    let mut corrupt = original;
    let i = corrupt.len() - 10;
    corrupt[i] ^= 64;
    fs::write(t.path(), &corrupt).unwrap();
    assert!(matches!(d.recover_tail(), Err(Error::Corrupt { .. })));
    assert_eq!(fs::read(t.path()).unwrap(), corrupt);
}
#[test]
fn durability_and_retention_controls() {
    use injekt2::database::Durability::*;
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    assert_eq!(d.durability(), Immediate);
    for policy in [Deferred, DataOnly, Immediate] {
        let b = d.clone().with_durability(policy).with_cache_budget(1);
        b.put("key", Text(format!("{policy:?}"))).unwrap();
        b.sync().unwrap();
        assert_eq!(b.cached_index_bytes(), 0);
        assert_eq!(d.get("key").unwrap(), Some(Text(format!("{policy:?}"))));
        assert!(d.cached_index_bytes() > 0);
        d.clear_cache();
        assert_eq!(d.cached_index_bytes(), 0);
    }
}
#[test]
fn streaming_rewrite_preserves_mixed_edits_and_callback_errors() {
    let t = Temp::new();
    let mut opts = Options::default();
    opts.limits.max_records = 100;
    opts.limits.max_entries = 100;
    let d = Db::open_with(t.path(), opts).unwrap();
    d.batch((0..100).map(|i| Put(format!("{i:03}"), Binary(vec![i; 4096]))))
        .unwrap();
    d.batch([
        Put("003".into(), Text("updated".into())),
        Remove("000".into()),
    ])
    .unwrap();
    let report = d.inspect().unwrap();
    assert_eq!(report.records, 99);
    let mut count = 0;
    d.for_each(|k, v| {
        count += 1;
        if k == "003" {
            assert_eq!(v, &Text("updated".into()))
        } else {
            assert_eq!(v, &Binary(vec![k.parse().unwrap(); 4096]))
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 99);
    assert!(
        d.for_each(|_, _| Err(Error::InvalidConfig("stop")))
            .is_err()
    );
    d.checkpoint().unwrap();
    assert_eq!(d.inspect().unwrap().entries, 99);
}
