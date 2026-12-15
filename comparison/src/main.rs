use injekt2::database::Value;
use injekt2::database::{JournalDatabase, JournalEdit};
use injekt2::database::{PageEdit, PagedDatabase};
// A standalone client. Its dependencies never enter the injekt2 crate.
use injekt2::database::{BatchEdit, Database};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const TABLE: TableDefinition<&str, &str> = TableDefinition::new("kv");
type Edit = (String, Option<String>);
enum Engine {
    Paged(PagedDatabase),
    Journal(JournalDatabase),
    Text(Database),
    Sql(rusqlite::Connection),
    Red(Arc<redb::Database>),
}
impl Engine {
    fn open(kind: &str, p: &Path) -> Self {
        match kind {
            "journal" => Self::Journal(JournalDatabase::open(p).unwrap()),
            "paged" => Self::Paged(PagedDatabase::open(p).unwrap()),
            "injekt2" => Self::Text(Database::open(p).unwrap()),
            "sqlite" => {
                let db = rusqlite::Connection::open(p).unwrap();
                db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY,v TEXT NOT NULL) WITHOUT ROWID;").unwrap();
                Self::Sql(db)
            }
            "redb" => Self::Red(Arc::new(redb::Database::create(p).unwrap())),
            _ => panic!("unknown engine {kind}"),
        }
    }
    fn reader(&self, path: &Path) -> Self {
        match self {
            Self::Journal(d) => Self::Journal(d.clone()),
            Self::Paged(d) => Self::Paged(d.clone()),
            Self::Text(d) => Self::Text(d.clone()),
            Self::Red(d) => Self::Red(d.clone()),
            Self::Sql(_) => Self::Sql(rusqlite::Connection::open(path).unwrap()),
        }
    }
    fn get(&self, k: &str) -> Option<String> {
        use rusqlite::OptionalExtension;
        match self {
            Self::Journal(d) => d.get(k).unwrap().map(|v| match v {
                Value::Text(x) => x,
                _ => panic!("unexpected binary"),
            }),
            Self::Paged(d) => d.get(k).unwrap().map(|v| match v {
                Value::Text(x) => x,
                _ => panic!("unexpected binary"),
            }),
            Self::Text(db) => db.get(k).unwrap(),
            Self::Sql(db) => db
                .prepare_cached("SELECT v FROM kv WHERE k=?1")
                .unwrap()
                .query_row([k], |row| row.get(0))
                .optional()
                .unwrap(),
            Self::Red(db) => {
                let tx = db.begin_read().unwrap();
                let table = tx.open_table(TABLE).unwrap();
                table.get(k).unwrap().map(|v| v.value().to_owned())
            }
        }
    }
    fn commit(&mut self, edits: &[Edit]) {
        match self {
            Self::Journal(d) => d
                .batch(edits.iter().map(|(k, v)| match v {
                    Some(x) => JournalEdit::Put(k.clone(), Value::Text(x.clone())),
                    None => JournalEdit::Remove(k.clone()),
                }))
                .unwrap(),
            Self::Paged(d) => d
                .batch(edits.iter().map(|(k, v)| match v {
                    Some(x) => PageEdit::Put(k.clone(), Value::Text(x.clone())),
                    None => PageEdit::Remove(k.clone()),
                }))
                .unwrap(),
            Self::Text(db) => {
                if let [(k, v)] = edits {
                    if let Some(v) = v {
                        db.put(k, v).unwrap();
                    } else {
                        db.remove(k).unwrap();
                    }
                } else {
                    db.batch(edits.iter().map(|(k, v)| match v {
                        Some(v) => BatchEdit::Put(k.clone(), v.clone()),
                        None => BatchEdit::Remove(k.clone()),
                    }))
                    .unwrap()
                }
            }
            Self::Sql(db) => {
                let tx = db.transaction().unwrap();
                {
                    let mut put = tx
                        .prepare_cached("INSERT OR REPLACE INTO kv VALUES (?1,?2)")
                        .unwrap();
                    let mut del = tx.prepare_cached("DELETE FROM kv WHERE k=?1").unwrap();
                    for (k, v) in edits {
                        if let Some(v) = v {
                            put.execute([k, v]).unwrap();
                        } else {
                            del.execute([k]).unwrap();
                        }
                    }
                }
                tx.commit().unwrap();
            }
            Self::Red(db) => {
                let mut tx = db.begin_write().unwrap();
                tx.set_durability(redb::Durability::Immediate).unwrap();
                {
                    let mut t = tx.open_table(TABLE).unwrap();
                    for (k, v) in edits {
                        if let Some(v) = v {
                            t.insert(k.as_str(), v.as_str()).unwrap();
                        } else {
                            t.remove(k.as_str()).unwrap();
                        }
                    }
                }
                tx.commit().unwrap();
            }
        }
    }
}

fn sample(name: &str, count: usize, mut run: impl FnMut(usize)) {
    let mut times = Vec::with_capacity(count);
    let all = Instant::now();
    for i in 0..count {
        let t = Instant::now();
        run(i);
        times.push(t.elapsed().as_nanos());
    }
    let ops = count as f64 / all.elapsed().as_secs_f64();
    times.sort_unstable();
    println!(
        "{name:18} {ops:12.1} ops/s  p50 {:10} ns  p99 {:10} ns",
        times[count / 2],
        times[(count * 99).div_ceil(100) - 1]
    );
}
fn number(key: &str, default: usize) -> usize {
    let n = std::env::var(key)
        .map(|s| s.parse().unwrap())
        .unwrap_or(default);
    assert!(n > 0);
    n
}
fn key(i: usize) -> String {
    format!("k{i:015}")
}
fn value(i: usize) -> String {
    format!("{i:0128}")
}
fn main() {
    let n = number("ROWS", 2000);
    let reads = number("READS", 5000);
    let writes = number("WRITES", 20);
    let batch = number("BATCH", 1000);
    let dir = std::env::temp_dir().join(format!(
        "injekt-compare-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    println!("rows={n} reads={reads} writes={writes} batch={batch}");
    let mut seed = 97u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 16) as usize % n
    };
    let lookups: Vec<_> = (0..reads).map(|_| random()).collect();
    let mutations: Vec<_> = (0..writes).map(|_| random()).collect();
    for kind in ["injekt2", "paged", "journal", "sqlite", "redb"] {
        if std::env::var("ENGINE").is_ok_and(|x| x != kind) {
            continue;
        }
        println!("\n{kind}");
        let sub = dir.join(kind);
        fs::create_dir(&sub).unwrap();
        let path = sub.join("data");
        let mut db = Engine::open(kind, &path);
        sample("insert batches", n.div_ceil(batch), |i| {
            let rows: Vec<_> = (i * batch..n.min((i + 1) * batch))
                .map(|j| (key(j), Some(value(j))))
                .collect();
            db.commit(&rows)
        });
        drop(db);
        let t = Instant::now();
        let mut db = Engine::open(kind, &path);
        assert_eq!(db.get(&key(0)), Some(value(0)));
        println!("reopen + first get {:?}", t.elapsed());
        sample("random read", reads, |i| {
            let j = lookups[i];
            assert_eq!(db.get(&key(j)), Some(value(j)));
        });
        for threads in [1, 4, 8, 16] {
            let readers: Vec<_> = (0..threads).map(|_| db.reader(&path)).collect();
            let start = Instant::now();
            std::thread::scope(|s| {
                for (r, chunk) in readers
                    .into_iter()
                    .zip(lookups.chunks(reads.div_ceil(threads)))
                {
                    s.spawn(move || {
                        for &j in chunk {
                            assert_eq!(r.get(&key(j)), Some(value(j)));
                        }
                    });
                }
            });
            println!(
                "{threads} reader(s) {:.0} ops/s",
                reads as f64 / start.elapsed().as_secs_f64()
            );
        }
        let mut expected = HashMap::new();
        for (label, stride, base) in [
            ("update", 1, 0),
            ("80/20 read/write", 5, writes),
            ("delete", 1, 2 * writes),
        ] {
            sample(label, writes * stride, |i| {
                if i % stride == 0 {
                    let j = mutations[i / stride];
                    let v = (label != "delete").then(|| value(n + base + i / stride));
                    db.commit(&[(key(j), v.clone())]);
                    expected.insert(j, v);
                } else {
                    let j = lookups[i % reads];
                    assert_eq!(
                        db.get(&key(j)),
                        expected.get(&j).cloned().unwrap_or_else(|| Some(value(j)))
                    );
                }
            });
            for (&j, v) in &expected {
                assert_eq!(&db.get(&key(j)), v);
            }
        }
        println!(
            "live files {} bytes",
            fs::read_dir(&sub)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum::<u64>()
        );
        drop(db);
        let db = Engine::open(kind, &path);
        for (j, v) in expected {
            assert_eq!(db.get(&key(j)), v);
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
