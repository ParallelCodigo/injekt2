//! Contract tests for public API behavior and error paths.
use injekt2::{
    file_manip::KnownFile,
    local::{Blob, BlobCollection, LocalFile, LocalFileCollection},
    shard::{Instance, Logger, LoggerActions, TErrors},
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
type Pair = (String, String);
fn p(k: &str, v: &str) -> Pair {
    (k.into(), v.into())
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "injekt-api-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().into()
    }
    fn open(&self, name: &str) -> Instance {
        Instance::init(self.path(name)).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn logger_routes_and_preserves_order() {
    let mut l = Logger::default();
    assert!(l.get_read().is_empty());
    assert!(l.get_added().is_empty());
    assert!(l.get_updated().is_empty());
    assert!(l.get_deleted().is_empty());
    l.add_read(p("k", "0"));
    l.add_add(p("k", "1"));
    l.add_updated(p("k", "2"));
    l.add_deleted(p("k", "3"));
    l.run_logger(LoggerActions::Read, p("r", "4"));
    l.run_logger(LoggerActions::Added, p("a", "5"));
    l.run_logger(LoggerActions::Updated, p("u", "6"));
    l.run_logger(LoggerActions::Deleted, p("d", "7"));
    assert_eq!(l.get_read(), &[p("k", "0"), p("r", "4")]);
    assert_eq!(l.get_added(), &[p("k", "1"), p("a", "5")]);
    assert_eq!(l.get_updated(), &[p("k", "2"), p("u", "6")]);
    assert_eq!(l.get_deleted(), &[p("k", "3"), p("d", "7")]);
}
#[test]
fn instance_logging_toggle_and_replacement() {
    let t = Temp::new();
    let mut d = t.open("log.dat");
    assert!(d.get_log());
    d.set_key_value("  a\t".into(), "\n one  ".into());
    assert_eq!(d.get_key(), "a");
    assert_eq!(d.get_value(), "one");
    d.write_pair().unwrap();
    d.write_pair().unwrap();
    assert_eq!(d.get_logger().get_added(), &[p("a", "one")]);
    d.set_log(false);
    d.set_value("two".into());
    d.update_pair().unwrap();
    assert!(d.get_logger().get_updated().is_empty());
    d.set_log(true);
    d.delete_pair().unwrap();
    assert_eq!(d.get_logger().get_deleted(), &[p("a", "two")]);
    d.set_logger(Logger::default());
    assert!(d.get_logger().get_added().is_empty());
}
#[test]
fn known_file_mutations_keep_index_and_order() {
    let mut f = KnownFile::new("relative.dat");
    assert_eq!(f.get_path(), "relative.dat");
    assert_eq!(f.get_path_path(), std::path::Path::new("relative.dat"));
    f.set_path("other.dat".into());
    assert_eq!(f.get_path(), "other.dat");
    f.set_contents(vec![p("x", "1"), p("y", "2"), p("x", "3")]);
    f.append_contents("z".into(), "4".into());
    f.extend_contents(&[p("z", "5"), p("a", "6")]);
    f.update_by_key("x".into(), "first".into()).unwrap();
    assert_eq!(f.get_contents()[2], p("x", "3"));
    assert!(matches!(
        f.update_by_key("absent".into(), "x".into()),
        Err(TErrors::IndexError)
    ));
    f.remove_contents("x");
    assert_eq!(
        f.get_contents(),
        &[p("y", "2"), p("z", "4"), p("z", "5"), p("a", "6")]
    );
    f.update_by_key("a".into(), "changed".into()).unwrap();
    assert_eq!(f.get_contents()[3], p("a", "changed"));
    f.truncate_contents();
    assert!(f.get_contents().is_empty());
    assert!(f.update_by_key("a".into(), "x".into()).is_err());
}
#[test]
fn instance_retarget_and_adopt_handle() {
    let t = Temp::new();
    let mut a = t.open("one.dat");
    a.set_key_value("x".into(), "one".into());
    a.kv_to_contents();
    assert_eq!(a.get_cached_value("x"), Some("one"));
    a.write_all().unwrap();
    assert_eq!(a.get_file_name().unwrap(), "one.dat");
    assert_eq!(a.get_file_path(), t.path("one.dat"));
    assert_eq!(
        a.get_file_path_as_path(),
        std::path::Path::new(&t.path("one.dat"))
    );
    a.set_file_path(t.path("two.dat"));
    a.write_all().unwrap();
    let mut b = t.open("two.dat");
    b.read_data().unwrap();
    assert_eq!(b.get_cached_value("x"), Some("one"));
    let mut f = KnownFile::new(t.path("three.dat"));
    f.append_contents("y".into(), "three".into());
    a.set_file(f);
    a.write_all().unwrap();
    assert_eq!(a.get_file().get_contents(), &[p("y", "three")]);
    let mut c = t.open("three.dat");
    c.read_data().unwrap();
    assert_eq!(c.get_cached_value("y"), Some("three"));
    assert!(fs::metadata(t.path("one.dat")).is_ok());
}
#[test]
fn blank_and_recreate_with_old_instance() {
    let t = Temp::new();
    let mut a = t.open("db.dat");
    a.set_key_value("x".into(), "old".into());
    a.write_pair().unwrap();
    let mut b = t.open("db.dat");
    b.read_data().unwrap();
    a.file_blank().unwrap();
    assert!(!std::path::Path::new(&t.path("db.dat")).exists());
    b.read_data().unwrap();
    assert!(b.get_file_content().is_empty());
    b.set_key_value("y".into(), "new".into());
    b.write_pair().unwrap();
    a.read_data().unwrap();
    assert_eq!(a.get_file_content(), &[p("y", "new")]);
}
#[test]
fn transaction_return_values_and_failed_edit() {
    let t = Temp::new();
    let mut d = t.open("db.dat");
    let n = d
        .transaction(|r| {
            r.extend([p("a", "1"), p("b", "2")]);
            Ok(r.len())
        })
        .unwrap();
    assert_eq!(n, 2);
    let old = fs::read(t.path("db.dat")).unwrap();
    let result: Result<usize, TErrors> = d.transaction(|r| {
        r.reverse();
        r.push(p("c", "3"));
        Err(TErrors::PairNotFound)
    });
    assert!(matches!(result, Err(TErrors::PairNotFound)));
    assert_eq!(fs::read(t.path("db.dat")).unwrap(), old);
    assert_eq!(d.get_file_content(), &[p("a", "1"), p("b", "2")]);
}
#[test]
fn invalid_paths_and_non_overwrite_exports() {
    let t = Temp::new();
    assert!(Instance::init(t.path("missing/child.dat")).is_err());
    fs::create_dir(t.path("directory")).unwrap();
    assert!(Instance::init(t.path("directory")).is_err());
    let mut d = t.open("source.dat");
    d.set_key_value("x".into(), "1".into());
    d.write_pair().unwrap();
    assert!(d.export_legacy(t.path("missing/export.dat")).is_err());
    fs::write(t.path("existing.dat"), b"untouched").unwrap();
    assert!(d.export_legacy(t.path("existing.dat")).is_err());
    assert_eq!(fs::read(t.path("existing.dat")).unwrap(), b"untouched");
    assert!(d.export_legacy(t.path("source.dat")).is_err());
    d.verify_and_refresh().unwrap();
    assert_eq!(d.get_cached_value("x"), Some("1"));
}
#[test]
fn local_file_and_collection_mutators() {
    let mut f = LocalFile {
        title: "old".into(),
        content: vec![p("x", "1"), p("x", "2")],
    };
    f.set_title("new".into());
    f.set_content(&[p("a", "1"), p("b", "2")]);
    f.append_content(p("a", "3"));
    f.extend_content(&[p("c", "4"), p("c", "5")]);
    f.update_content(p("a", "6"));
    assert_eq!(
        f.get_content(),
        &[p("b", "2"), p("c", "4"), p("c", "5"), p("a", "6")]
    );
    f.delete_content("c".into());
    assert_eq!(f.get_title(), "new");
    assert_eq!(f.get_content(), &[p("b", "2"), p("a", "6")]);
    let mut c = LocalFileCollection {
        label: "old".into(),
        files: vec![],
    };
    c.set_label("group".into());
    c.set_files(vec![f.clone()]);
    c.append_files(f.clone());
    c.extend_files(&[f]);
    assert_eq!(c.get_files().len(), 3);
    assert_eq!(c.get_label(), "group");
    let b = Blob::from_collection("all", &c);
    assert_eq!(b.get_title(), "all");
    assert_eq!(b.iter_pairs().count(), 6);
}
#[test]
fn local_file_conversion_and_dual_operations() {
    let t = Temp::new();
    let mut d = t.open("local.dat");
    d.set_key_value("x".into(), "1".into());
    d.write_pair().unwrap();
    let mut local = LocalFile::from(d);
    assert_eq!(local.get_title(), "local.dat");
    assert_eq!(local.get_content(), &[p("x", "1")]);
    local.dual_write(t.open("local.dat"), p("y", "2")).unwrap();
    let mut d = t.open("local.dat");
    d.read_data().unwrap();
    assert_eq!(
        local.dual_read(d),
        (
            vec![p("x", "1"), p("y", "2")],
            vec![p("x", "1"), p("y", "2")]
        )
    );
    let mut d = t.open("local.dat");
    d.read_data().unwrap();
    local.dual_update(d, p("x", "3")).unwrap();
    local.dual_delete(t.open("local.dat"), p("y", "2")).unwrap();
    let mut d = t.open("local.dat");
    d.read_data().unwrap();
    assert_eq!(d.get_file_content(), &[p("x", "3")]);
    assert_eq!(local.get_content(), &[p("x", "3")]);
}
#[test]
fn blob_metadata_and_borrowed_collection_mutation() {
    let a = [p("a", "1")];
    let b = [p("b", "2")];
    let mut blob = Blob::new("old", "title");
    blob.set_label("new".into());
    blob.set_title("changed".into());
    blob.set_content(vec![&a, &b]);
    assert_eq!(blob.get_label(), "new");
    assert_eq!(blob.get_title(), "changed");
    assert!(std::ptr::eq(blob.get_content()[0].as_ptr(), a.as_ptr()));
    let mut c = BlobCollection::new();
    c.push(blob);
    c.get_mut("changed").unwrap().set_title("renamed".into());
    assert!(c.get("changed").is_none());
    assert_eq!(c.by_label("new").count(), 1);
    assert_eq!(c.as_slice().len(), 1);
    assert_eq!(c.remove("renamed").unwrap().iter_pairs().count(), 2);
    assert!(c.is_empty());
}
