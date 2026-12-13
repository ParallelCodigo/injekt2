//! Deterministic differential tests against an independent ordered-vector model.
use injekt2::shard::{Instance, TErrors};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
type Rows = Vec<(String, String)>;
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-model-{}-{}-{}",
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
    fn open(&self) -> Instance {
        let mut d = Instance::init(self.0.join("db.dat").to_str().unwrap()).unwrap();
        d.set_log(false);
        d
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
fn key(n: usize) -> String {
    match n {
        0 => "".into(),
        1 => "café".into(),
        2 => "日本語".into(),
        3 => "a\0b".into(),
        4 => "😀".into(),
        _ => format!("key-{n}"),
    }
}
fn value(r: &mut Rng) -> String {
    match r.pick(6) {
        0 => String::new(),
        1 => "nul\0inside".into(),
        2 => "😀漢字é".into(),
        3 => "line\nline\tend".into(),
        4 => "x".repeat(r.pick(2048)),
        _ => format!("v{}", r.next()),
    }
}
fn assert_state(db: &Instance, model: &Rows, seed: u64, step: usize) {
    assert_eq!(db.get_file_content(), model, "seed={seed} step={step}");
    for i in 0..32 {
        let k = key(i);
        assert_eq!(
            db.get_cached_value(&k),
            model.iter().find(|p| p.0 == k).map(|p| p.1.as_str()),
            "index seed={seed} step={step} key={k:?}"
        );
    }
    assert_eq!(db.get_cached_value("never-present"), None);
}
fn run(seed: u64, steps: usize) {
    let t = Scratch::new();
    let mut clients = [t.open(), t.open(), t.open()];
    for c in &mut clients {
        c.read_data().unwrap();
    }
    let mut model = Rows::new();
    let mut rng = Rng(seed);
    for step in 0..steps {
        let i = rng.pick(clients.len());
        let db = &mut clients[i];
        let k = key(rng.pick(32));
        let v = value(&mut rng);
        match rng.pick(12) {
            0 => {
                db.set_key_value(k.clone(), v.clone());
                db.write_pair().unwrap();
                if !model.iter().any(|p| p.0 == k) {
                    model.push((k, v));
                }
            }
            1 | 2 => {
                db.set_key_value(k.clone(), v.clone());
                db.update_pair().unwrap();
                if let Some(p) = model.iter_mut().find(|p| p.0 == k) {
                    p.1 = v;
                } else {
                    model.push((k, v));
                }
            }
            3 => {
                db.set_key(k.clone());
                db.delete_pair().unwrap();
                model.retain(|p| p.0 != k);
            }
            4 => {
                db.read_data().unwrap();
                db.append_file_content((k.clone(), v.clone()));
                model.push((k, v));
                db.write_all().unwrap();
            }
            5 => {
                db.read_data().unwrap();
                let expected = model.iter().position(|p| p.0 == k);
                let result = db.update_file_content((k, v.clone()));
                if let Some(j) = expected {
                    result.unwrap();
                    model[j].1 = v;
                    db.write_all().unwrap();
                } else {
                    assert!(matches!(result, Err(TErrors::IndexError)));
                }
            }
            6 => {
                db.transaction(|rows| {
                    rows.insert(0, (k.clone(), v.clone()));
                    if rows.len() > 70 {
                        rows.pop();
                    }
                    Ok(())
                })
                .unwrap();
                model.insert(0, (k, v));
                if model.len() > 70 {
                    model.pop();
                }
            }
            7 => {
                let result: Result<(), TErrors> = db.transaction(|rows| {
                    rows.clear();
                    Err(TErrors::PairNotFound)
                });
                assert!(matches!(result, Err(TErrors::PairNotFound)));
            }
            8 => {
                db.write_all().unwrap();
            }
            9 => {
                db.read_data().unwrap();
                let found = model.iter().any(|p| p.0 == k);
                let result = db.remove_file_content(k.clone());
                if found {
                    result.unwrap();
                    model.retain(|p| p.0 != k);
                    db.write_all().unwrap();
                } else {
                    assert!(matches!(result, Err(TErrors::PairNotFound)));
                }
            }
            10 => {
                *db = t.open();
                db.read_data().unwrap();
            }
            _ => {
                db.verify_and_refresh().unwrap();
            }
        }
        db.read_data().unwrap();
        assert_state(db, &model, seed, step);
        if step % 17 == 0 {
            for c in &mut clients {
                c.read_data().unwrap();
                assert_state(c, &model, seed, step);
            }
        }
        if step % 41 == 0 {
            let mut cold = t.open();
            cold.verify_and_refresh().unwrap();
            assert_state(&cold, &model, seed, step);
        }
    }
    for c in &mut clients {
        c.verify_and_refresh().unwrap();
        assert_state(c, &model, seed, steps);
    }
}
#[test]
fn seeded_mixed_operations_01() {
    run(0x123456789abcdef, 220);
}
#[test]
fn seeded_mixed_operations_02() {
    run(0xdeadbeef, 220);
}
#[test]
fn seeded_mixed_operations_03() {
    run(0x8877665544332211, 220);
}
#[test]
fn seeded_mixed_operations_04() {
    run(0x13579bdf, 220);
}
#[test]
fn seeded_mixed_operations_05() {
    run(0xcafebabe, 220);
}
#[test]
fn seeded_mixed_operations_06() {
    run(0x3141592653589793, 220);
}
#[test]
fn seeded_mixed_operations_07() {
    run(0xabcdef123456789, 220);
}
#[test]
fn seeded_mixed_operations_08() {
    run(0x999999999, 220);
}
#[test]
#[ignore = "long-running differential stress; run explicitly"]
fn extended_model_stress() {
    for s in 1..=32 {
        run(s * 0x1234567, 1000);
    }
}
