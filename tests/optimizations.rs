use injekt2::shard::{Instance, TErrors};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "injekt-opt-{}-{}-{}",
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
    fn open(&self) -> Instance {
        let mut d = Instance::init(self.0.join("db.dat").to_str().unwrap()).unwrap();
        d.set_log(false);
        d
    }
    fn path(&self) -> PathBuf {
        self.0.join("db.dat")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn indexed_duplicate_order_and_mutation_paths() {
    let t = Temp::new();
    let mut a = t.open();
    a.set_file_content(vec![
        ("x".into(), "first".into()),
        ("x".into(), "second".into()),
        ("y".into(), "third".into()),
    ]);
    assert_eq!(a.get_cached_value("x"), Some("first"));
    a.write_all().unwrap();
    a.set_key_value("x".into(), "updated".into());
    a.update_pair().unwrap();
    assert_eq!(a.get_cached_value("x"), Some("updated"));
    assert_eq!(a.get_file_content()[1].1, "second");
    a.set_key("x".into());
    a.delete_pair().unwrap();
    assert_eq!(a.get_cached_value("x"), None);
    assert_eq!(a.get_cached_value("y"), Some("third"));
    a.append_file_content(("z".into(), "last".into()));
    a.extend_file_content(&[("z".into(), "duplicate".into())]);
    a.update_file_content(("z".into(), "new".into())).unwrap();
    assert_eq!(a.get_cached_value("z"), Some("new"));
    a.remove_file_content("z".into()).unwrap();
    assert_eq!(a.get_cached_value("z"), None);
    a.write_all().unwrap();
    a.transaction(|r| {
        r.insert(0, ("y".into(), "new first".into()));
        r.push(("a".into(), "last".into()));
        Ok(())
    })
    .unwrap();
    assert_eq!(a.get_cached_value("y"), Some("new first"));
    let mut b = t.open();
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("a"), Some("last"));
    a.file_blank().unwrap();
    assert_eq!(a.get_cached_value("y"), None);
}
#[test]
fn incremental_refresh_torn_tail_and_checkpoint() {
    let t = Temp::new();
    let mut a = t.open();
    a.transaction(|r| {
        r.push(("x".into(), "a".into()));
        r.push(("x".into(), "b".into()));
        Ok(())
    })
    .unwrap();
    let mut b = t.open();
    b.read_data().unwrap();
    a.set_key_value("x".into(), "updated".into());
    a.update_pair().unwrap();
    a.set_key_value("new".into(), "v".into());
    a.write_pair().unwrap();
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("x"), Some("updated"));
    assert_eq!(b.get_file_content()[1].1, "b");
    assert_eq!(b.get_cached_value("new"), Some("v"));
    let mut f = OpenOptions::new().append(true).open(t.path()).unwrap();
    f.write_all(&[0xfe, 0xff]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("new"), Some("v"));
    a.set_key("x".into());
    a.delete_pair().unwrap();
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("x"), None);
    a.transaction(|r| {
        r.clear();
        r.push(("replacement".into(), "yes".into()));
        Ok(())
    })
    .unwrap();
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("replacement"), Some("yes"));
    assert_eq!(b.get_cached_value("new"), None);
}
#[test]
fn corrupt_tail_does_not_partially_mutate_cache() {
    let t = Temp::new();
    let mut a = t.open();
    a.transaction(|r| {
        r.push(("x".into(), "old".into()));
        Ok(())
    })
    .unwrap();
    let mut b = t.open();
    b.read_data().unwrap();
    a.set_key_value("x".into(), "new".into());
    a.update_pair().unwrap();
    a.set_key_value("y".into(), "value".into());
    a.write_pair().unwrap();
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.path())
        .unwrap();
    f.seek(SeekFrom::End(-1)).unwrap();
    let mut byte = [0];
    f.read_exact(&mut byte).unwrap();
    f.seek(SeekFrom::End(-1)).unwrap();
    f.write_all(&[byte[0] ^ 1]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    assert!(matches!(b.read_data(), Err(TErrors::CorruptData)));
    assert_eq!(b.get_cached_value("x"), Some("old"));
    assert_eq!(b.get_cached_value("y"), None);
}
#[test]
fn full_verification_detects_modified_cached_snapshot() {
    let t = Temp::new();
    let mut a = t.open();
    a.transaction(|r| {
        r.push(("x".into(), "old".into()));
        Ok(())
    })
    .unwrap();
    a.read_data().unwrap();
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.path())
        .unwrap();
    f.seek(SeekFrom::Start(53)).unwrap();
    let mut b = [0];
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(53)).unwrap();
    f.write_all(&[b[0] ^ 1]).unwrap();
    f.sync_all().unwrap();
    assert!(matches!(a.verify_and_refresh(), Err(TErrors::CorruptData)));
    assert_eq!(a.get_cached_value("x"), Some("old"));
    drop(f);
    a.append_file_content(("staged".into(), "keep".into()));
    assert!(matches!(
        a.verify_and_refresh(),
        Err(TErrors::SnapshotConflict)
    ));
    assert_eq!(a.get_cached_value("staged"), Some("keep"));
}
