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
