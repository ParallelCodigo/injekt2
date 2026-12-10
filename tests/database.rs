use injekt2::shard::Instance;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "injekt-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Instance {
        Instance::init(self.0.join("test.dat").to_str().unwrap()).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn duplicate_write_update_and_delete_persist_across_reopens() {
    let temp = TempDb::new();
    let mut db = temp.open();
    db.set_key_value("  name  ".into(), "  Alice  ".into());
    db.write_pair().unwrap();
    db.set_value("duplicate".into());
    db.write_pair().unwrap();
    assert_eq!(db.get_logger().get_added().len(), 1);

    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(db.get_file_content(), [("name".into(), "Alice".into())]);
    db.set_key_value("name".into(), "Bob".into());
    db.update_pair().unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(db.get_file_content(), [("name".into(), "Bob".into())]);
    db.set_key("name".into());
    db.delete_pair().unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    assert!(db.get_file_content().is_empty());
}

#[test]
fn write_all_round_trips_unicode_and_empty_values() {
    let temp = TempDb::new();
    let pairs = vec![
        ("caf\u{e9}".into(), "Bogot\u{e1}".into()),
        ("empty".into(), String::new()),
    ];
    let mut db = temp.open();
    db.set_file_content(pairs.clone());
    db.write_all().unwrap();

    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(reopened.get_file_content(), pairs);
}

#[test]
fn normal_mutations_only_append_and_replay_after_reopen() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    let large = "x".repeat(256 * 1024);
    db.set_file_content(vec![
        ("large".into(), large.clone()),
        ("small".into(), "old".into()),
    ]);
    db.write_all().unwrap();

    let original = std::fs::read(&path).unwrap();
    db.set_key_value("extra".into(), "1".into());
    db.write_pair().unwrap();
    let after_insert = std::fs::read(&path).unwrap();
    assert!(after_insert.starts_with(&original));
    assert_eq!(after_insert.len() - original.len(), 31);

    db.set_key_value("small".into(), "new".into());
    db.update_pair().unwrap();
    let after_update = std::fs::read(&path).unwrap();
    assert!(after_update.starts_with(&after_insert));
    assert_eq!(after_update.len() - after_insert.len(), 33);

    db.set_key("extra".into());
    db.delete_pair().unwrap();
    let after_delete = std::fs::read(&path).unwrap();
    assert!(after_delete.starts_with(&after_update));
    assert_eq!(after_delete.len() - after_update.len(), 26);
    db.delete_pair().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), after_delete);

    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(
        reopened.get_file_content(),
        [("large".into(), large), ("small".into(), "new".into())]
    );
    reopened.write_all().unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len() as usize,
        original.len()
    );

    let mut compacted = temp.open();
    compacted.read_data().unwrap();
    assert_eq!(compacted.get_file_content(), reopened.get_file_content());
}

#[test]
fn replays_legacy_duplicates_updates_and_removals_in_order() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    // An independently constructed legacy snapshot, with no journal markers.
    std::fs::write(
        &path,
        b"\x03\0\0\0dup\x01\0\0\0a\x04\0\0\0keep\x01\0\0\0b\x03\0\0\0dup\x01\0\0\0c",
    )
    .unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    db.set_key_value("dup".into(), "updated".into());
    db.update_pair().unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(
        db.get_file_content(),
        [
            ("dup".into(), "updated".into()),
            ("keep".into(), "b".into()),
            ("dup".into(), "c".into()),
        ]
    );
    db.delete_pair().unwrap(); // Empty key is absent and changes nothing.
    db.set_key("dup".into());
    db.delete_pair().unwrap();
    db.set_value("reinserted".into());
    db.write_pair().unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(
        db.get_file_content(),
        [
            ("keep".into(), "b".into()),
            ("dup".into(), "reinserted".into()),
        ]
    );
}

#[test]
fn a_torn_final_record_is_ignored_and_repaired_before_the_next_append() {
    use std::io::Write;

    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    db.set_key_value("key".into(), "kept".into());
    db.write_pair().unwrap();
    let good = std::fs::read(&path).unwrap();
    drop(db);

    // An incomplete journal update whose value ends halfway through a UTF-8 character.
    let broken = b"\xfe\xff\xff\xff\x05\0\0\0\xfa\xff\xff\xff\x01\x03";
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(broken)
        .unwrap();

    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(reopened.get_file_content(), [("key".into(), "kept".into())]);
    reopened.set_key_value("next".into(), "ok".into());
    reopened.write_pair().unwrap();
    let repaired = std::fs::read(&path).unwrap();
    assert!(repaired.starts_with(&good));
    assert_eq!(repaired.len(), good.len() + 31);

    let mut verified = temp.open();
    verified.read_data().unwrap();
    assert_eq!(
        verified.get_file_content(),
        [("key".into(), "kept".into()), ("next".into(), "ok".into())]
    );
}

#[test]
fn staged_in_memory_edits_are_preserved_by_the_next_persisted_change() {
    let temp = TempDb::new();
    let mut db = temp.open();
    db.set_key_value("initial".into(), "will be replaced".into());
    db.write_pair().unwrap();
    db.set_file_content(vec![("staged".into(), "data".into())]);
    db.set_key_value("another".into(), "pair".into());
    db.write_pair().unwrap();

    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(
        reopened.get_file_content(),
        [
            ("staged".into(), "data".into()),
            ("another".into(), "pair".into())
        ]
    );
}

#[test]
fn stale_clean_writer_refreshes_and_preserves_the_other_commit() {
    let temp = TempDb::new();
    let mut stale = temp.open();
    stale.read_data().unwrap();

    let mut writer = temp.open();
    writer.set_key_value("new".into(), "persisted".into());
    writer.write_pair().unwrap();

    stale.set_key_value("other".into(), "stale".into());
    stale.write_pair().unwrap();
    assert_eq!(stale.get_file_content().len(), 2);
    assert_eq!(stale.get_logger().get_added().len(), 1);

    let mut verified = temp.open();
    verified.read_data().unwrap();
    assert_eq!(
        verified.get_file_content(),
        [
            ("new".into(), "persisted".into()),
            ("other".into(), "stale".into())
        ]
    );
}

#[test]
fn dual_update_uses_the_incremental_path() {
    use injekt2::local::LocalFile;

    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    db.set_key_value("key".into(), "old".into());
    db.write_pair().unwrap();
    let original = std::fs::read(&path).unwrap();
    let mut local = LocalFile::from(temp.open());
    local.dual_update(db, ("key".into(), "new".into())).unwrap();
    assert!(std::fs::read(&path).unwrap().starts_with(&original));
    assert_eq!(local.get_content(), [("key".into(), "new".into())]);

    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(reopened.get_file_content(), local.get_content());
}

#[test]
fn stale_staged_replacement_is_rejected_even_after_same_size_compaction() {
    use injekt2::shard::TErrors;
    let temp = TempDb::new();
    let mut first = temp.open();
    first.set_file_content(vec![("key".into(), "old".into())]);
    first.write_all().unwrap();
    let mut stale = temp.open();
    stale.read_data().unwrap();
    stale.set_file_content(vec![("key".into(), "bad".into())]);

    first.set_file_content(vec![("key".into(), "new".into())]);
    first.write_all().unwrap();
    assert_eq!(stale.write_all(), Err(TErrors::SnapshotConflict));
    assert_eq!(stale.read_data(), Err(TErrors::SnapshotConflict));
    assert_eq!(stale.get_file_content(), [("key".into(), "bad".into())]);

    let mut fresh = temp.open();
    fresh.read_data().unwrap();
    assert_eq!(fresh.get_file_content(), [("key".into(), "new".into())]);
}

#[test]
fn corrupt_complete_frames_are_not_silently_truncated() {
    use injekt2::shard::TErrors;
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    db.set_key_value("key".into(), "value".into());
    db.write_pair().unwrap();
    let mut contents = std::fs::read(&path).unwrap();
    let last = contents.len() - 5;
    contents[last] ^= 1;
    std::fs::write(&path, &contents).unwrap();

    let mut db = temp.open();
    assert_eq!(db.read_data(), Err(TErrors::CorruptData));
    db.set_key_value("other".into(), "pair".into());
    assert_eq!(db.write_pair(), Err(TErrors::CorruptData));
    assert_eq!(std::fs::read(&path).unwrap(), contents);
}

#[test]
fn native_snapshot_checks_header_and_payload() {
    use injekt2::shard::TErrors;
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    db.set_file_content(vec![("key".into(), "value".into())]);
    db.write_all().unwrap();
    let original = std::fs::read(&path).unwrap();
    for index in [0, 12, original.len() - 1] {
        let mut changed = original.clone();
        changed[index] ^= 1;
        std::fs::write(&path, &changed).unwrap();
        assert_eq!(temp.open().read_data(), Err(TErrors::CorruptData));
    }
}

#[test]
fn automatic_checkpoint_bounds_history_for_repeated_large_updates() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut db = temp.open();
    for i in 0..20 {
        db.set_key_value("key".into(), format!("{i:02}{}", "x".repeat(64 * 1024)));
        db.update_pair().unwrap();
    }
    assert!(std::fs::metadata(path).unwrap().len() < 512 * 1024);
    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(reopened.get_file_content(), db.get_file_content());
    assert!(reopened.get_file_content()[0].1.starts_with("19"));
}

#[test]
fn export_legacy_produces_plain_records_without_overwriting() {
    use injekt2::shard::TErrors;
    let temp = TempDb::new();
    let export = temp.0.join("legacy.dat");
    let mut db = temp.open();
    db.set_key_value("key".into(), "old".into());
    db.write_pair().unwrap();
    db.set_value("new".into());
    db.update_pair().unwrap();
    db.export_legacy(&export).unwrap();
    assert_eq!(
        std::fs::read(&export).unwrap(),
        b"\x03\0\0\0key\x03\0\0\0new"
    );
    assert_eq!(db.export_legacy(&export), Err(TErrors::FileCreateError));
}

#[test]
fn blank_is_visible_to_older_instances_and_does_not_resurrect_data() {
    let temp = TempDb::new();
    let mut writer = temp.open();
    writer.set_key_value("removed".into(), "value".into());
    writer.write_pair().unwrap();
    let mut stale = temp.open();
    stale.read_data().unwrap();

    writer.file_blank().unwrap();
    assert!(!temp.0.join("test.dat").exists());
    assert!(writer.get_file_content().is_empty());
    stale.read_data().unwrap();
    assert!(stale.get_file_content().is_empty());
    stale.set_key_value("new".into(), "after blank".into());
    stale.write_pair().unwrap();
    assert_eq!(
        stale.get_file_content(),
        [("new".into(), "after blank".into())]
    );
}

#[test]
#[ignore = "runs only in a subprocess"]
fn reliability_worker() {
    let path = std::path::PathBuf::from(std::env::var_os("INJEKT_TEST_DB").unwrap());
    let worker = std::env::var("INJEKT_TEST_WORKER").unwrap();
    let mut db = Instance::init(path.to_str().unwrap()).unwrap();
    db.set_log(false);
    if worker == "crash" {
        use std::io::Write;
        db.set_key_value("committed".into(), "before kill".into());
        db.write_pair().unwrap();
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".injekt-lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        lock.lock().unwrap();
        let mut disk = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        disk.write_all(b"\xfe\xff\xff\xff\x0d\0").unwrap();
        disk.sync_all().unwrap();
        std::fs::write(path.with_extension("ready"), b"ready").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    for i in 0..24 {
        db.set_key_value(format!("worker-{worker}-{i}"), worker.clone());
        db.write_pair().unwrap();
        if i % 8 == 0 {
            db.set_key_value("shared".into(), worker.clone());
            db.write_pair().unwrap();
            db.write_all().unwrap();
        }
    }
}

fn start_worker(path: &std::path::Path, id: &str) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "reliability_worker"])
        .env("INJEKT_TEST_DB", path)
        .env("INJEKT_TEST_WORKER", id)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

fn finish_worker(mut child: std::process::Child) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(result) = child.try_wait().unwrap() {
            assert!(result.success(), "writer failed: {result}");
            return;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("writer did not finish");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn independent_processes_write_and_compact_without_lost_records() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let a = start_worker(&path, "a");
    let b = start_worker(&path, "b");
    finish_worker(a);
    finish_worker(b);

    let mut db = temp.open();
    db.read_data().unwrap();
    let contents = db.get_file_content();
    assert_eq!(contents.len(), 49);
    for worker in ["a", "b"] {
        for i in 0..24 {
            assert!(contents.contains(&(format!("worker-{worker}-{i}"), worker.to_string())));
        }
    }
    assert_eq!(contents.iter().filter(|(k, _)| k == "shared").count(), 1);
}

#[test]
fn killing_writer_releases_lock_and_preserves_last_committed_record() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut child = start_worker(&path, "crash");
    let start = std::time::Instant::now();
    while !path.with_extension("ready").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child exited before reaching crash point: {status}");
        }
        if start.elapsed() > std::time::Duration::from_secs(15) {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("child did not reach crash point");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();

    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(
        db.get_file_content(),
        [("committed".into(), "before kill".into())]
    );
    db.set_key_value("recovered".into(), "after kill".into());
    db.write_pair().unwrap();
    let mut verified = temp.open();
    verified.read_data().unwrap();
    assert_eq!(verified.get_file_content(), db.get_file_content());
}

#[test]
fn transaction_commits_all_edits_or_none() {
    use injekt2::shard::TErrors;
    let temp = TempDb::new();
    let mut db = temp.open();
    let count = db
        .transaction(|pairs| {
            pairs.push(("one".into(), "1".into()));
            pairs.push(("two".into(), "2".into()));
            Ok(pairs.len())
        })
        .unwrap();
    assert_eq!(count, 2);

    let failed: Result<(), TErrors> = db.transaction(|pairs| {
        pairs.clear();
        Err(TErrors::IndexError)
    });
    assert_eq!(failed, Err(TErrors::IndexError));
    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(
        reopened.get_file_content(),
        [("one".into(), "1".into()), ("two".into(), "2".into())]
    );
}

#[test]
fn opens_and_upgrades_the_previous_append_format() {
    let temp = TempDb::new();
    let path = temp.0.join("test.dat");
    let mut old = b"\x03\0\0\0key\x03\0\0\0old".to_vec();
    old.extend_from_slice(b"\xff\xff\xff\xff\x01\x03\0\0\0key\x03\0\0\0new");
    old.extend_from_slice(b"\x04\0\0\0more\x01\0\0\0x");
    old.extend_from_slice(b"\xff\xff\xff\xff\x02\x04\0\0\0more");
    std::fs::write(&path, &old).unwrap();
    let mut db = temp.open();
    db.read_data().unwrap();
    assert_eq!(db.get_file_content(), [("key".into(), "new".into())]);
    assert_eq!(std::fs::read(&path).unwrap(), old);

    db.set_key_value("extra".into(), "ok".into());
    db.write_pair().unwrap();
    let upgraded = std::fs::read(&path).unwrap();
    assert_eq!(&upgraded[4..8], b"INJ2");
    let mut reopened = temp.open();
    reopened.read_data().unwrap();
    assert_eq!(reopened.get_file_content(), db.get_file_content());
}
