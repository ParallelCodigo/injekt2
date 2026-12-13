//! Real Windows sharing-mode contention, using isolated temporary databases.
#![cfg(windows)]
use injekt2::{
    database::{BatchEdit, Database, Error},
    shard::{Instance, TErrors},
};
use std::{
    fs::{self, File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-publish-{}-{}-{}",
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
    fn path(&self) -> PathBuf {
        self.0.join("db.dat")
    }
    fn open(&self) -> Instance {
        let mut d = Instance::init(self.path().to_str().unwrap()).unwrap();
        d.set_log(false);
        d
    }
    fn no_temps(&self) {
        assert!(fs::read_dir(&self.0).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".injekt-tmp-")
        }));
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn block_rename(path: &Path) -> File {
    // FILE_SHARE_READ | FILE_SHARE_WRITE, deliberately omit FILE_SHARE_DELETE.
    OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(path)
        .unwrap()
}
#[test]
fn legacy_checkpoint_survives_transient_external_handle() {
    let t = Temp::new();
    let mut db = t.open();
    db.set_key_value("k".into(), "old".into());
    db.write_pair().unwrap();
    db.set_file_content(vec![("k".into(), "new".into())]);
    let handle = block_rename(&t.path());
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(handle);
    });
    let result = db.write_all();
    release.join().unwrap();
    result.expect("checkpoint should survive temporary sharing denial");
    let mut cold = t.open();
    cold.verify_and_refresh().unwrap();
    assert_eq!(cold.get_cached_value("k"), Some("new"));
    t.no_temps();
}
#[test]
fn modern_batch_survives_transient_external_handle() {
    let t = Temp::new();
    let db = Database::open(t.path()).unwrap();
    db.put("k", "old").unwrap();
    let handle = block_rename(&t.path());
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(handle);
    });
    let result = db.batch([
        BatchEdit::Put("k".into(), "new".into()),
        BatchEdit::Put("other".into(), "both".into()),
    ]);
    release.join().unwrap();
    result.unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("new"));
    assert_eq!(db.get("other").unwrap().as_deref(), Some("both"));
    t.no_temps();
}
#[test]
fn persistent_denial_is_bounded_and_preserves_old_snapshot() {
    let t = Temp::new();
    let mut db = t.open();
    db.set_key_value("k".into(), "old".into());
    db.write_pair().unwrap();
    let before = fs::read(t.path()).unwrap();
    db.set_file_content(vec![("k".into(), "new".into())]);
    let handle = block_rename(&t.path());
    let start = Instant::now();
    assert!(matches!(db.write_all(), Err(TErrors::TempReplace)));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(fs::read(t.path()).unwrap(), before);
    assert_eq!(db.get_cached_value("k"), Some("new"));
    t.no_temps();
    drop(handle);
    db.write_all().unwrap();
    let mut cold = t.open();
    cold.verify_and_refresh().unwrap();
    assert_eq!(cold.get_cached_value("k"), Some("new"));
}
#[test]
fn modern_persistent_denial_preserves_original_os_error() {
    let t = Temp::new();
    let db = Database::open(t.path()).unwrap();
    db.put("k", "old").unwrap();
    let before = fs::read(t.path()).unwrap();
    let handle = block_rename(&t.path());
    let error = db
        .batch([BatchEdit::Put("k".into(), "new".into())])
        .unwrap_err();
    match error {
        Error::Io {
            operation, source, ..
        } => {
            assert_eq!(operation, "publish snapshot");
            assert!(matches!(source.raw_os_error(), Some(5 | 32 | 33)));
        }
        e => panic!("unexpected error: {e:?}"),
    }
    assert_eq!(fs::read(t.path()).unwrap(), before);
    t.no_temps();
    drop(handle);
    assert_eq!(db.get("k").unwrap().as_deref(), Some("old"));
}
