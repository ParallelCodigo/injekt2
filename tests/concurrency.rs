//! Concurrent use of independent instances. All databases are temporary.
use injekt2::shard::{Instance, TErrors};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-concurrent-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn open(&self, name: &str) -> Instance {
        let mut d = Instance::init(self.0.join(name).to_str().unwrap()).unwrap();
        d.set_log(false);
        d
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn eight_writers_append_and_checkpoint() {
    let t = Arc::new(Scratch::new());
    let _initial = t.open("db.dat");
    let gate = Arc::new(Barrier::new(8));
    thread::scope(|s| {
        for id in 0..8 {
            let t = t.clone();
            let gate = gate.clone();
            s.spawn(move || {
                let mut db = t.open("db.dat");
                gate.wait();
                for n in 0..50 {
                    db.set_key_value(format!("{id}:{n}"), format!("value {n}"));
                    db.write_pair().unwrap();
                    if n % 13 == 0 {
                        db.write_all().unwrap();
                    }
                }
            });
        }
    });
    let mut db = t.open("db.dat");
    db.verify_and_refresh().unwrap();
    assert_eq!(db.get_file_content().len(), 400);
    for id in 0..8 {
        for n in 0..50 {
            assert_eq!(
                db.get_cached_value(&format!("{id}:{n}")),
                Some(format!("value {n}").as_str())
            );
        }
    }
}
#[test]
fn transactions_are_serializable_under_contention() {
    let t = Arc::new(Scratch::new());
    let mut initial = t.open("counter.dat");
    initial
        .transaction(|r| {
            r.push(("counter".into(), "0".into()));
            Ok(())
        })
        .unwrap();
    let gate = Arc::new(Barrier::new(6));
    thread::scope(|s| {
        for _ in 0..6 {
            let t = t.clone();
            let gate = gate.clone();
            s.spawn(move || {
                let mut db = t.open("counter.dat");
                gate.wait();
                for _ in 0..30 {
                    db.transaction(|r| {
                        let n = r[0].1.parse::<usize>().unwrap();
                        r[0].1 = (n + 1).to_string();
                        Ok(())
                    })
                    .unwrap();
                }
            });
        }
    });
    initial.read_data().unwrap();
    assert_eq!(initial.get_cached_value("counter"), Some("180"));
    assert_eq!(initial.get_file_content().len(), 1);
}
#[test]
fn readers_never_observe_half_transaction() {
    let t = Arc::new(Scratch::new());
    let mut a = t.open("atomic.dat");
    a.transaction(|r| {
        r.extend([("a".into(), "0".into()), ("b".into(), "0".into())]);
        Ok(())
    })
    .unwrap();
    let gate = Arc::new(Barrier::new(5));
    let checks = AtomicUsize::new(0);
    thread::scope(|s| {
        let t2 = t.clone();
        let g = gate.clone();
        s.spawn(move || {
            let mut db = t2.open("atomic.dat");
            g.wait();
            for i in 1..=50 {
                db.transaction(|r| {
                    r[0].1 = i.to_string();
                    thread::yield_now();
                    r[1].1 = i.to_string();
                    Ok(())
                })
                .unwrap();
            }
        });
        for _ in 0..4 {
            let t = t.clone();
            let g = gate.clone();
            let checks = &checks;
            s.spawn(move || {
                let mut db = t.open("atomic.dat");
                g.wait();
                let mut last = 0;
                for _ in 0..100 {
                    db.read_data().unwrap();
                    let a = db.get_cached_value("a").unwrap().parse::<usize>().unwrap();
                    let b = db.get_cached_value("b").unwrap().parse::<usize>().unwrap();
                    assert_eq!(a, b);
                    assert!(a >= last);
                    last = a;
                    checks.fetch_add(1, Ordering::Relaxed);
                    thread::yield_now();
                }
            });
        }
    });
    assert_eq!(checks.load(Ordering::Relaxed), 400);
    a.verify_and_refresh().unwrap();
    assert_eq!(a.get_cached_value("a"), Some("50"));
}
#[test]
fn stale_staged_edits_rejected_without_losing_local_data() {
    let t = Scratch::new();
    let mut a = t.open("conflict.dat");
    let mut b = t.open("conflict.dat");
    a.read_data().unwrap();
    b.read_data().unwrap();
    a.append_file_content(("local".into(), "staged".into()));
    b.set_key_value("remote".into(), "committed".into());
    b.write_pair().unwrap();
    assert!(matches!(a.read_data(), Err(TErrors::SnapshotConflict)));
    assert!(matches!(a.write_all(), Err(TErrors::SnapshotConflict)));
    assert_eq!(a.get_cached_value("local"), Some("staged"));
    let mut c = t.open("conflict.dat");
    c.verify_and_refresh().unwrap();
    assert_eq!(c.get_cached_value("remote"), Some("committed"));
    assert_eq!(c.get_cached_value("local"), None);
}
#[test]
fn panic_in_transaction_does_not_publish_or_poison_lock() {
    let t = Scratch::new();
    let mut a = t.open("panic.dat");
    a.set_key_value("x".into(), "safe".into());
    a.write_pair().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<(), TErrors> = a.transaction(|r| {
            r.clear();
            panic!("injected panic before publish")
        });
    }));
    assert!(result.is_err());
    let mut b = t.open("panic.dat");
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("x"), Some("safe"));
    b.set_key_value("x".into(), "still writable".into());
    b.update_pair().unwrap();
    a.read_data().unwrap();
    assert_eq!(a.get_cached_value("x"), Some("still writable"));
}
#[test]
fn independent_databases_do_not_share_a_lock_domain() {
    let t = Scratch::new();
    let mut a = t.open("one.dat");
    let mut b = t.open("two.dat");
    a.transaction(|r| {
        b.set_key_value("x".into(), "two".into());
        b.write_pair()?;
        r.push(("x".into(), "one".into()));
        Ok(())
    })
    .unwrap();
    assert_eq!(a.get_cached_value("x"), Some("one"));
    assert_eq!(b.get_cached_value("x"), Some("two"));
}
