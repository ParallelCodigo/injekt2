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

#[test]
fn log_buckets_support_queries_transfer_and_reuse() {
    use LoggerActions::*;
    let mut a = Logger::new();
    let mut b = Logger::with_capacity(2);
    assert!(a.is_empty());
    for action in [Read, Added, Updated, Deleted] {
        a.run_logger(action, p("first", "1"));
        b.run_logger(action, p("second", "2"));
        b.run_logger(action, p("first", "3"));
    }
    a.append(&mut b);
    assert!(b.is_empty());
    assert_eq!(a.len(), 12);
    for action in [Read, Added, Updated, Deleted] {
        assert_eq!(a.count(action), 3);
        assert_eq!(
            a.values_for(action, "first").collect::<Vec<_>>(),
            ["1", "3"]
        );
        assert_eq!(a.values_for(action, "first").next_back(), Some("3"));
        let original = a.entries(action).as_ptr();
        let bucket = a.take(action);
        assert_eq!(original, bucket.as_ptr());
        assert_eq!(bucket[1], p("second", "2"));
        assert_eq!(a.count(action), 0);
    }
    assert!(a.is_empty());
    a.add_read(p("r", "x"));
    a.clear();
    assert_eq!(a.len(), 0);
}

#[test]
fn indexed_queries_and_edits_preserve_first_matches() {
    let t = Temp::new();
    let path = t.path("cache.dat");
    let mut file = KnownFile::from_entries(&path, [("a", "1"), ("b", "2"), ("a", "3")]);
    assert_eq!(file.distinct_keys(), 2);
    assert_eq!(file.len(), 3);
    assert!(!file.insert("a", "ignored"));
    assert!(file.insert("c", "4"));
    assert_eq!(file.put("a", "one").as_deref(), Some("1"));
    assert_eq!(file.put("d", "5"), None);
    assert!(!file.rename_key("a", "b"));
    assert!(file.rename_key("a", "é"));
    assert!(!file.contains_key("a"));
    file.get_mut("é").unwrap().push('!');
    assert_eq!(file.get("é"), Some("one!"));
    assert_eq!(file.values_for("é").collect::<Vec<_>>(), ["one!", "3"]);
    assert_eq!(file.keys().collect::<Vec<_>>(), ["é", "b", "é", "c", "d"]);
    assert_eq!(
        file.values().collect::<Vec<_>>(),
        ["one!", "2", "3", "4", "5"]
    );
    assert_eq!(file.prefix("é").count(), 2);
    assert_eq!(file.remove_prefix("é"), 2);
    assert_eq!(file.get("d"), Some("5"));
    assert_eq!(file.remove_prefix("missing"), 0);
    assert_eq!(
        file.take_contents(),
        [p("b", "2"), p("c", "4"), p("d", "5")]
    );
    assert!(file.is_empty());
    assert_eq!(file.distinct_keys(), 0);
    assert!(file.insert("b", "new"));
    assert_eq!(file.get("b"), Some("new"));
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn direct_writes_preserve_active_pair_and_only_log_changes() {
    let t = Temp::new();
    let mut db = Instance::open(t.path("direct.dat")).unwrap();
    assert!(db.is_empty().unwrap());
    db.set_key_value(" active ".into(), " pair ".into());
    assert!(db.insert(" a ", " 1 ").unwrap());
    assert!(!db.insert(" a ", "ignored").unwrap());
    assert!(!db.put(" a ", " 1 ").unwrap());
    assert!(db.put(" a ", "2").unwrap());
    assert!(db.put("b", "3").unwrap());
    assert_eq!(db.get("a").unwrap(), None);
    assert_eq!(db.get(" a ").unwrap(), Some("2"));
    assert!(db.contains_key("b").unwrap());
    assert_eq!(db.len().unwrap(), 2);
    assert_eq!(
        db.get_many(["b", "a", " a ", "b"]).unwrap(),
        [Some("3"), None, Some("2"), Some("3")]
    );
    assert!(db.remove("b").unwrap());
    assert!(!db.remove("b").unwrap());
    assert_eq!((db.get_key(), db.get_value()), ("active", "pair"));
    let history = db.take_logger();
    assert!(history.get_read().is_empty());
    assert_eq!(history.get_added(), [p(" a ", " 1 "), p("b", "3")]);
    assert_eq!(history.get_updated(), [p(" a ", "2")]);
    assert_eq!(history.get_deleted(), [p("b", "3")]);
    assert!(db.get_log() && db.get_logger().is_empty());
    db.set_log(false);
    assert!(db.put("b", "silent").unwrap());
    assert!(db.get_logger().is_empty());
    db.set_log(true);
    db.remove("b").unwrap();
    db.clear_log();
    assert!(db.get_log() && db.get_logger().is_empty());
    let other = Instance::open(t.path("direct.dat")).unwrap();
    assert_eq!(other.get_cached_value(" a "), Some("2"));
}

#[test]
fn stage_from_lazy_cache_commit_or_discard_after_conflict() {
    let t = Temp::new();
    let mut writer = t.open("stage.dat");
    writer
        .transaction(|rows| {
            rows.extend([p("x", "1"), p("x", "2"), p("y", "3")]);
            Ok(())
        })
        .unwrap();
    let mut db = t.open("stage.dat");
    assert!(!db.discard_pending().unwrap());
    assert_eq!(db.stage_remove("missing").unwrap(), 0);
    assert!(!db.has_pending_changes());
    assert_eq!(db.stage_put("x", "next").unwrap().as_deref(), Some("1"));
    assert!(db.has_pending_changes());
    assert_eq!(db.stage_remove("x").unwrap(), 2);
    assert_eq!(db.entries().unwrap(), [p("y", "3")]);
    assert_eq!(db.put("z", "4"), Err(TErrors::SnapshotConflict));
    assert_eq!(db.remove("y"), Err(TErrors::SnapshotConflict));
    assert_eq!(db.insert("z", "4"), Err(TErrors::SnapshotConflict));
    assert_eq!(writer.len().unwrap(), 3);
    db.write_all().unwrap();
    assert_eq!(writer.entries().unwrap(), [p("y", "3")]);
    db.stage_put("local", "pending").unwrap();
    writer.put("other", "external").unwrap();
    assert_eq!(db.write_all(), Err(TErrors::SnapshotConflict));
    assert!(matches!(
        LocalFile::from_instance(&mut db),
        Err(TErrors::SnapshotConflict)
    ));
    assert_eq!(db.get_cached_value("local"), Some("pending"));
    assert!(db.discard_pending().unwrap());
    assert!(!db.has_pending_changes());
    assert_eq!(db.get_cached_value("local"), None);
    assert_eq!(db.get_cached_value("other"), Some("external"));
    let mut lazy = t.open("stage.dat");
    let snapshot = LocalFile::from_instance(&mut lazy).unwrap();
    assert_eq!(snapshot.title, "stage.dat");
    assert_eq!(snapshot.get_content(), db.get_file_content());
}

#[test]
fn discard_failure_does_not_lose_pending_rows() {
    let t = Temp::new();
    let mut db = t.open("broken.dat");
    db.stage_put("k", "staged").unwrap();
    let mut bytes = fs::read(db.get_file_path()).unwrap();
    bytes[44] ^= 1;
    fs::write(db.get_file_path(), bytes).unwrap();
    assert!(db.discard_pending().is_err());
    assert!(db.has_pending_changes());
    assert_eq!(db.get_cached_value("k"), Some("staged"));
}

#[test]
fn local_file_edits_keep_duplicates_in_order() {
    let mut file = LocalFile::new("empty");
    assert!(file.is_empty());
    assert!(file.insert("a", "1"));
    assert!(!file.insert("a", "no"));
    assert_eq!(file.put("b", "2"), None);
    file.append_content(p("a", "3"));
    assert_eq!(file.put("a", "first").as_deref(), Some("1"));
    file.get_mut("a").unwrap().push('!');
    assert_eq!(file.get("a"), Some("first!"));
    assert!(!file.rename_key("a", "b"));
    assert!(file.rename_key("a", "name"));
    assert_eq!(file.keys().collect::<Vec<_>>(), ["name", "b", "name"]);
    assert_eq!(file.values().collect::<Vec<_>>(), ["first!", "2", "3"]);
    assert_eq!(file.values_for("name").collect::<Vec<_>>(), ["first!", "3"]);
    assert_eq!(file.prefix("na").count(), 2);
    assert_eq!(file.remove("b"), 1);
    assert_eq!(file.remove_prefix("na"), 2);
    assert!(file.is_empty());
    file.put("k", "v");
    file.clear();
    assert_eq!(file.len(), 0);
    assert_eq!(file.get_title(), "empty");
    let file = LocalFile::from_entries("file", [("x", "1"), ("x", "2")]);
    assert_eq!(file.into_entries(), [p("x", "1"), p("x", "2")]);
}

#[test]
fn owned_group_matches_first_title_and_preserves_other_files() {
    let mut group = LocalFileCollection::new("group");
    assert!(group.is_empty());
    group.append_files(LocalFile::from_entries("one", [("k", "a"), ("k", "b")]));
    group.append_files(LocalFile::from_entries("one", [("k", "c")]));
    group.append_files(LocalFile::new("empty"));
    assert_eq!(group.len(), 3);
    assert_eq!(group.pair_count(), 3);
    assert_eq!(group.by_title("one").count(), 2);
    assert_eq!(group.by_key("k").count(), 2);
    assert_eq!(group.iter_pairs().count(), 3);
    assert!(group.contains_title("empty"));
    assert!(group.get_mut("one").unwrap().insert("z", "4"));
    let previous = group.replace("one", LocalFile::new("new")).unwrap();
    assert_eq!(previous.get("z"), Some("4"));
    assert_eq!(group.remove("one").unwrap().get("k"), Some("c"));
    assert!(group.remove("unknown").is_none());
    assert_eq!(group.iter_mut().count(), 2);
    assert_eq!(group.as_blob("all").len(), 2);
    group.clear();
    assert!(group.is_empty());
    assert_eq!(group.get_label(), "group");
}

#[test]
fn blobs_search_every_row_and_borrow_from_the_source() {
    let files = LocalFileCollection::from_files(
        "group",
        [
            LocalFile::new("empty"),
            LocalFile::from_entries("file", [("first", "1"), ("inside", "2")]),
            LocalFile::from_entries("file", [("inside", "3")]),
        ],
    );
    let single = Blob::from_file("label", &files.files[1]);
    assert!(single.search_content("inside").is_none());
    assert_eq!(single.get("inside"), Some("2"));
    let mut view = Blob::from_slices("group", "all", files.iter().map(LocalFile::get_content));
    assert_eq!((view.len(), view.pair_count()), (3, 3));
    assert_eq!(
        view.keys().collect::<Vec<_>>(),
        ["first", "inside", "inside"]
    );
    assert_eq!(view.values().collect::<Vec<_>>(), ["1", "2", "3"]);
    assert_eq!(view.prefix("in").count(), 2);
    assert_eq!(view.values_for("inside").collect::<Vec<_>>(), ["2", "3"]);
    assert!(std::ptr::eq(
        view.get("inside").unwrap(),
        files.files[1].get("inside").unwrap()
    ));
    let mut owned = view.to_local_file();
    owned.put("inside", "changed");
    assert_eq!(view.get("inside"), Some("2"));
    assert_eq!(owned.get_title(), "all");
    view.clear();
    assert!(view.is_empty());
    let mut group = BlobCollection::from_files(&files);
    assert!(group.contains_title("empty"));
    assert!(!group.get("empty").unwrap().is_empty());
    assert_eq!(group.get("empty").unwrap().pair_count(), 0);
    assert_eq!(group.by_title("file").count(), 2);
    assert_eq!(group.by_key("inside").count(), 2);
    assert_eq!(group.values_for("inside").collect::<Vec<_>>(), ["2", "3"]);
    assert_eq!(group.pair_count(), 3);
    assert!(
        group
            .iter_pairs()
            .zip(files.iter_pairs())
            .all(|(a, b)| std::ptr::eq(a, b))
    );
    group.iter_mut().next().unwrap().set_label("keep".into());
    assert_eq!(group.remove_by_label("group"), 2);
    assert_eq!(group.len(), 1);
    group.clear();
    assert!(group.is_empty());
    assert_eq!(files.pair_count(), 3);
}
