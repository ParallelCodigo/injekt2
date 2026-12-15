mod common;
use common::Temp;
use injekt2::database::{
    Database, Error, JournalDatabase, Options,
    PageEdit::*,
    PagedDatabase as Db, PagedOptions as Opt, TypedDatabase,
    Value::{self, *},
};
use std::{collections::BTreeMap, fs};
fn key(i: usize) -> String {
    format!("{i:06}-{}", "k".repeat(110))
}
fn bin(i: usize) -> Value {
    Binary(vec![i as u8; 300])
}
#[test]
fn multi_level_splits_ranges_and_deletion_collapse() {
    let t = Temp::new();
    let d = Db::open_with(
        t.path(),
        Opt {
            cache_bytes: 8192,
            ..Opt::default()
        },
    )
    .unwrap();
    d.batch((0..600).rev().map(|i| Put(key(i), bin(i))))
        .unwrap();
    let r = d.inspect().unwrap();
    assert!(r.height >= 3 && r.branches > 1 && r.leaves > 20);
    assert_eq!(r.entries, 600);
    assert!(d.cached_pages() <= 2);
    let other = Db::open(t.path()).unwrap();
    assert_eq!(other.get(&key(350)).unwrap(), Some(bin(350)));
    assert_eq!(
        d.range(&key(99), &key(103)).unwrap(),
        (99..103).map(|i| (key(i), bin(i))).collect::<Vec<_>>()
    );
    assert_eq!(d.prefix("0005").unwrap().len(), 100);
    let mut calls = 0;
    d.visit_range("000095", None, |k, _| {
        assert_eq!(k, key(95 + calls));
        calls += 1;
        Ok(calls < 9)
    })
    .unwrap();
    assert_eq!(calls, 9);
    d.batch((0..599).map(|i| Remove(key(i)))).unwrap();
    assert_eq!(d.inspect().unwrap().height, 1);
    assert_eq!(other.get(&key(350)).unwrap(), None);
    assert_eq!(other.get(&key(599)).unwrap(), Some(bin(599)));
    other.remove(key(599)).unwrap();
    assert!(d.is_empty().unwrap());
    assert_eq!(d.inspect().unwrap().height, 0);
}
#[test]
fn roundtrip_boundaries_page_sizes_and_limits() {
    for size in [4096, 8192, 16384] {
        let t = Temp::new();
        let db = Db::open_with(
            t.path(),
            Opt {
                page_size: size,
                cache_bytes: 0,
                ..Opt::default()
            },
        )
        .unwrap();
        let mut expected = vec![];
        let mut sizes = vec![
            0,
            1,
            size / 8 - 1,
            size / 8,
            size / 8 + 1,
            size - 40,
            size - 39,
            2 * (size - 40),
            size * 5 + 1,
        ];
        for (i, n) in sizes.drain(..).enumerate() {
            expected.push((i.to_string(), Binary(vec![i as u8; n])))
        }
        expected.push(("🌎".into(), Text("Ñà".repeat(size))));
        db.batch(expected.iter().cloned().map(|(k, v)| Put(k, v)))
            .unwrap();
        assert_eq!(db.cached_pages(), 0);
        let other = Db::open(t.path()).unwrap();
        assert_eq!(other.page_size().unwrap(), size);
        assert_eq!(other.prefix("").unwrap(), expected);
        assert!(other.inspect().unwrap().overflow_pages > 8);
        let k = "z".repeat(db.max_key_bytes().unwrap());
        db.put(&k, Text("full".into())).unwrap();
        assert!(matches!(
            db.put(format!("{k}x"), bin(1)),
            Err(Error::Limit { .. })
        ));
        assert_eq!(other.get(&k).unwrap(), Some(Text("full".into())));
        db.put("🌎", Binary(vec![])).unwrap();
        assert!(db.inspect().unwrap().free_pages > 0);
        let restricted = Db::open_with(
            t.path(),
            Opt {
                max_value_bytes: 12,
                ..Opt::default()
            },
        )
        .unwrap();
        assert!(matches!(restricted.get("8"), Err(Error::Limit { .. })));
    }
}
#[test]
fn file_budget_failure_rolls_back_full_batch_even_after_free_page_writes() {
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    for i in 0..10 {
        d.put("a", bin(i)).unwrap();
    }
    let before = d.inspect().unwrap();
    let limited = Db::open_with(
        t.path(),
        Opt {
            cache_bytes: 0,
            max_file_bytes: before.committed_bytes,
            ..Opt::default()
        },
    )
    .unwrap();
    assert!(matches!(
        limited.batch([
            Put("a".into(), bin(50)),
            Put("b".into(), Binary(vec![0; 50000]))
        ]),
        Err(Error::Limit { .. })
    ));
    assert_eq!(limited.get("a").unwrap(), Some(bin(9)));
    assert_eq!(Db::open(t.path()).unwrap().inspect().unwrap(), before);
    assert!(limited.get("b").unwrap().is_none());
    assert!(
        d.batch([Put("a".into(), bin(3)), Put("z".repeat(1024), bin(42))])
            .is_err()
    );
    assert_eq!(d.get("a").unwrap(), Some(bin(9)));
}
#[test]
fn retired_pages_are_reused_and_large_free_lists_survive_reopen() {
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    for i in 0..50 {
        d.put("hot", bin(i)).unwrap();
    }
    assert!(d.inspect().unwrap().pages < 10);
    let big = Binary(vec![123; 2_400_000]);
    d.put("large", big.clone()).unwrap();
    d.remove("large").unwrap();
    let peak = d.inspect().unwrap();
    assert!(peak.free_pages > 505 && peak.free_list_pages > 1);
    let newer = Db::open(t.path()).unwrap();
    newer.put("large", big.clone()).unwrap();
    assert_eq!(newer.get("large").unwrap(), Some(big));
    assert!(d.inspect().unwrap().pages <= peak.pages + 3);
}
#[test]
fn interrupted_root_publication_and_corrupt_pages() {
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    d.put("k", bin(1)).unwrap();
    let before = fs::read(t.path()).unwrap();
    d.batch([
        Put("k".into(), bin(2)),
        Put("v".into(), Binary(vec![0; 5000])),
    ])
    .unwrap();
    let after = fs::read(t.path()).unwrap();
    let r = d.inspect().unwrap();
    let slot = (r.generation % 2) as usize * 4096;
    for cut in [0, 1, 32, 33, 40, 48, 64, 512, 4092, 4095, 4096] {
        let mut torn = after.clone();
        torn[slot + cut..slot + 4096].copy_from_slice(&before[slot + cut..slot + 4096]);
        fs::write(t.path(), torn).unwrap();
        let o = Db::open(t.path()).unwrap();
        let actual = o.get_many(&["k", "v"]).unwrap();
        if o.inspect().unwrap().generation == r.generation {
            assert_eq!(actual, vec![Some(bin(2)), Some(Binary(vec![0; 5000]))])
        } else {
            assert_eq!(actual, vec![Some(bin(1)), None]);
        }
    }
    let mut corrupt = after.clone();
    let root = u64::from_le_bytes(corrupt[slot + 40..slot + 48].try_into().unwrap()) as usize;
    corrupt[8192 + (root - 1) * 4096 + 105] ^= 1;
    fs::write(t.path(), &corrupt).unwrap();
    assert!(matches!(Db::open(t.path()), Err(Error::Corrupt { .. })));
    assert!(matches!(d.inspect(), Err(Error::Corrupt { .. })));
    fs::write(t.path(), &after[..after.len() - 1]).unwrap();
    assert!(Db::open(t.path()).is_err());
    fs::write(t.path(), vec![0; 8192]).unwrap();
    assert!(Db::open(t.path()).is_err());
}
#[test]
fn copy_migration_and_legacy_rejection() {
    let t = Temp::new();
    let old = TypedDatabase::create_new(
        t.0.join("old.dat"),
        Options::default(),
        &vec![("a".into(), bin(3))],
    )
    .unwrap();
    let before = fs::read(old.path()).unwrap();
    assert!(Db::open(old.path()).is_err());
    let duplicate = vec![("x".into(), bin(1)), ("x".into(), bin(2))];
    assert!(Db::create_new(t.path(), Opt::default(), duplicate).is_err());
    assert!(!t.path().exists());
    let d = Db::create_new(t.path(), Opt::default(), old.entries().unwrap()).unwrap();
    assert_eq!(fs::read(old.path()).unwrap(), before);
    assert_eq!(d.get("a").unwrap(), Some(bin(3)));
    assert!(Db::create_new(t.path(), Opt::default(), vec![]).is_err());
    assert!(Database::open(t.path()).is_err());
    assert!(TypedDatabase::open_existing(t.path()).is_err());
    assert!(JournalDatabase::open(t.path()).is_err());
    let r = Db::open_with(t.path(), Opt::read_only()).unwrap();
    assert!(matches!(r.remove("a"), Err(Error::ReadOnly)));
    assert_eq!(r.inspect().unwrap().entries, 1);
}
#[test]
fn randomized_cross_handle_reopen_model() {
    let t = Temp::new();
    let mut d = Db::open(t.path()).unwrap();
    let mut expected = BTreeMap::new();
    let mut seed = 43u64;
    for step in 0..100 {
        let mut batch = vec![];
        for _ in 0..12 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let k = format!("k-{:03}", (seed >> 32) % 187);
            if seed % 4 == 0 {
                expected.remove(&k);
                batch.push(Remove(k));
            } else {
                let v = if seed % 3 == 0 {
                    Text(format!("é-{seed}"))
                } else {
                    Binary(vec![step as u8; ((seed >> 18) % 1000) as usize])
                };
                expected.insert(k.clone(), v.clone());
                batch.push(Put(k, v));
            }
        }
        d.batch(batch).unwrap();
        if step % 7 == 0 {
            d = Db::open(t.path()).unwrap();
        }
        assert_eq!(d.inspect().unwrap().entries, expected.len() as u64);
        assert_eq!(
            d.prefix("").unwrap(),
            expected.clone().into_iter().collect::<Vec<_>>()
        );
    }
}
#[test]
fn concurrent_independent_writers_and_readers_see_whole_batches() {
    let t = Temp::new();
    let d = Db::open(t.path()).unwrap();
    std::thread::scope(|s| {
        for n in 0..3 {
            let db = Db::open(t.path()).unwrap();
            s.spawn(move || {
                for i in 0..20 {
                    db.batch([
                        Put("x".into(), bin(i)),
                        Put("y".into(), bin(i)),
                        Put(format!("{n}-{i}"), bin(n)),
                    ])
                    .unwrap();
                }
            });
        }
        for _ in 0..80 {
            let values = d.get_many(&["x", "y"]).unwrap();
            assert_eq!(values[0], values[1]);
        }
    });
    assert_eq!(d.inspect().unwrap().entries, 62);
}

#[test]
fn recovery_does_not_confuse_two_commits_with_the_same_generation() {
    let t = Temp::new();
    let cached = Db::open(t.path()).unwrap();
    cached.put("k", bin(7)).unwrap();
    let mut data = fs::read(t.path()).unwrap();
    data[4096 + 32] ^= 1;
    fs::write(t.path(), &data).unwrap();
    let recovered = Db::open(t.path()).unwrap();
    assert!(recovered.is_empty().unwrap());
    recovered.put("k", bin(10)).unwrap();
    assert_eq!(cached.get("k").unwrap(), Some(bin(10)));
    assert_eq!(cached.inspect().unwrap().generation, 1);
}
#[test]
fn randomized_wide_keys_force_repeated_branch_splits() {
    let t = Temp::new();
    let db = Db::open_with(
        t.path(),
        Opt {
            cache_bytes: 4096,
            ..Default::default()
        },
    )
    .unwrap();
    let mut expected = BTreeMap::new();
    let mut seed = 2026u64;
    for _ in 0..15 {
        let mut ops = vec![];
        for _ in 0..40 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let j = (seed >> 24) % 199;
            let k = format!("{j:03}{}", "a".repeat((j as usize * 409) % 990));
            if seed % 5 == 0 {
                expected.remove(&k);
                ops.push(Remove(k));
            } else {
                let v = Binary(vec![j as u8; (seed % 513) as usize]);
                expected.insert(k.clone(), v.clone());
                ops.push(Put(k, v));
            }
        }
        db.batch(ops).unwrap();
        assert_eq!(db.inspect().unwrap().entries, expected.len() as u64);
        assert_eq!(
            db.prefix("").unwrap(),
            expected.clone().into_iter().collect::<Vec<_>>()
        );
    }
    assert!(db.inspect().unwrap().height >= 3);
}
#[test]
fn invalid_options_and_range_boundaries() {
    let t = Temp::new();
    assert!(
        Db::open_with(
            t.path(),
            Opt {
                page_size: 1024,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(Db::open_with(t.path(), Opt::read_only()).is_err());
    assert!(!t.path().exists());
    let d = Db::open(t.path()).unwrap();
    d.batch([
        Put("".into(), Text("".into())),
        Put("a".into(), bin(2)),
        Remove("a".into()),
        Put("a".into(), bin(3)),
    ])
    .unwrap();
    assert_eq!(
        d.get_many(&["a", "a", "unknown", ""]).unwrap(),
        vec![Some(bin(3)), Some(bin(3)), None, Some(Text("".into()))]
    );
    assert!(d.range("b", "a").is_err());
    assert!(d.range("a", "a").unwrap().is_empty());
    assert_eq!(d.range("", "a").unwrap().len(), 1);
}

#[test]
fn process_termination_keeps_whole_generations() {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    const ENV_KEY: &str = "INJEKT_TEST_PAGED_CRASH_DIR";
    if let Some(root) = std::env::var_os(ENV_KEY) {
        let root = std::path::PathBuf::from(root);
        let db = Db::open_with(
            root.join("store.dat"),
            Opt {
                cache_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        for i in 1..=10000usize {
            db.batch((0..16).map(|n| Put(format!("key-{n}"), Binary(vec![(i % 251) as u8; 8192]))))
                .unwrap();
            if i == 1 {
                fs::write(root.join("ready"), b"1").unwrap();
            }
        }
        return;
    }
    let temp = Temp::new();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_termination_keeps_whole_generations",
            "--nocapture",
        ])
        .env(ENV_KEY, &temp.0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !temp.0.join("ready").exists() {
        if start.elapsed() > Duration::from_secs(30) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child failed to publish a first batch")
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(18));
    child.kill().unwrap();
    child.wait().unwrap();
    let db = Db::open(temp.path()).unwrap();
    let report = db.inspect().unwrap();
    assert_eq!(report.entries, 16);
    let value = Binary(vec![(report.generation % 251) as u8; 8192]);
    assert!(db.prefix("").unwrap().into_iter().all(|(_, v)| v == value));
    db.put("after", Text("safe".into())).unwrap();
    assert_eq!(db.inspect().unwrap().entries, 17);
}
