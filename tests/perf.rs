//! Reproducible release-mode microbenchmark. Run explicitly with --ignored --nocapture.
use injekt2::shard::Instance;
use std::{
    fs,
    hint::black_box,
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    xs[xs.len() / 2]
}

/// Compare cached reads with the logging flag off/on, then explicitly log
/// a copy of each pair. Excludes database setup, I/O and dropping the log.
#[test]
#[ignore]
fn cached_read_logging() {
    use injekt2::shard::Logger;

    let dir = Temp(std::env::temp_dir().join(format!(
        "injekt-log-bench-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    )));
    fs::create_dir(&dir.0).unwrap();
    let mut db = Instance::init(dir.0.join("log.dat").to_str().unwrap()).unwrap();
    db.set_file_content(
        (0..10000)
            .map(|i| (format!("key{i:06}"), "x".repeat(128)))
            .collect(),
    );
    let queries: Vec<_> = (0..10000)
        .map(|i| format!("key{:06}", i * 7919 % 10000))
        .collect();
    let mut samples = [vec![], vec![], vec![]];
    for rep in 0..12 {
        for step in 0..3 {
            let mode = (rep + step) % 3;
            db.set_log(mode != 0);
            let mut log = Logger::default();
            let start = Instant::now();
            for k in &queries {
                let v = black_box(db.get_cached_value(k)).unwrap();
                if mode == 2 {
                    log.add_read((k.clone(), v.to_owned()));
                }
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(
                log.get_read().len(),
                if mode == 2 { queries.len() } else { 0 }
            );
            assert!(db.get_logger().get_read().is_empty());
            if rep >= 3 {
                samples[mode].push(ms);
            }
        }
    }
    let [off, on, explicit] = samples.map(median);
    println!(
        "10,000 cached reads, 128-byte values: off {off:.3} ms, on {on:.3} ms, explicit copies {explicit:.3} ms"
    );
}

#[test]
#[ignore]
fn lookup_and_refresh() {
    let p = Temp(std::env::temp_dir().join(format!(
            "injekt-bench-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    fs::create_dir(&p.0).unwrap();
    let path = p.0.join("db.dat");
    let mut a = Instance::init(path.to_str().unwrap()).unwrap();
    a.set_log(false);
    a.transaction(|r| {
        r.extend((0..100_000).map(|i| (format!("key{i:06}"), "x".repeat(128))));
        Ok(())
    })
    .unwrap();
    let queries: Vec<_> = (0..10_000)
        .map(|i| format!("key{:06}", i * 7919 % 100_000))
        .collect();
    let mut linear = vec![];
    let mut indexed = vec![];
    for rep in 0..6 {
        for mode in [rep % 2, 1 - rep % 2] {
            let t = Instant::now();
            for k in &queries {
                let v = if mode == 0 {
                    a.get_file_content()
                        .iter()
                        .find(|p| &p.0 == k)
                        .map(|p| p.1.as_str())
                } else {
                    a.get_cached_value(k)
                };
                assert!(black_box(v).is_some());
            }
            let elapsed = t.elapsed().as_secs_f64() * 1000.;
            if rep > 0 {
                if mode == 0 {
                    linear.push(elapsed)
                } else {
                    indexed.push(elapsed)
                }
            }
        }
    }
    println!(
        "LOOKUP 10000 queries: linear {:.3} ms indexed {:.3} ms",
        median(linear),
        median(indexed)
    );
    let mut b = Instance::init(path.to_str().unwrap()).unwrap();
    b.set_log(false);
    b.read_data().unwrap();
    let mut c = Instance::init(path.to_str().unwrap()).unwrap();
    c.set_log(false);
    c.read_data().unwrap();
    let mut full = vec![];
    let mut incremental = vec![];
    for rep in 0..8 {
        a.set_key_value("key050000".into(), format!("value{rep}"));
        a.update_pair().unwrap();
        for mode in [rep % 2, 1 - rep % 2] {
            let t = Instant::now();
            if mode == 0 {
                c.verify_and_refresh().unwrap();
            } else {
                b.read_data().unwrap();
            }
            let ms = t.elapsed().as_secs_f64() * 1000.;
            if rep > 0 {
                if mode == 0 {
                    full.push(ms)
                } else {
                    incremental.push(ms)
                }
            }
        }
        assert_eq!(
            b.get_cached_value("key050000"),
            c.get_cached_value("key050000")
        );
    }
    println!(
        "REFRESH 100000 keys, one appended record: full {:.3} ms incremental {:.3} ms",
        median(full),
        median(incremental)
    );
}
