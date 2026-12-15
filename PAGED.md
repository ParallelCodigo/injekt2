# INJ4 paged storage

Use `PagedDatabase` in injekt2 2.0 when a local application needs ordered
keys or indexed disk access without loading the full database. It uses unique
UTF-8 keys and native text and binary values. It has no runtime dependencies.

```rust,no_run
use injekt2::database::{PageEdit, PagedDatabase, Result, Value};

fn main() -> Result<()> {
    let db = PagedDatabase::open("app.inj4")?;
    db.batch([
        PageEdit::Put("account/01".into(), Value::Text("Ana".into())),
        PageEdit::Put("account/02".into(), Value::Binary(vec![0, 255])),
        PageEdit::Remove("account/old".into()),
    ])?;
    let values = db.get_many(&["account/02", "missing"])?;
    assert_eq!(values, vec![Some(Value::Binary(vec![0, 255])), None]);
    db.visit_range("account/", Some("account0"), |key, value| {
        println!("{key} = {value:?}");
        Ok(true)
    })?;
    let summary = db.inspect()?;
    println!("{} entries in {} leaves", summary.entries, summary.leaves);
    Ok(())
}
```

## Choosing an engine

| API | Fit | Main cost |
| --- | --- | --- |
| Instance / INJ2 | Existing cached string pairs and duplicate keys | All values in memory |
| Database / INJ2 | Existing ordered text data, configured limits | Full validation before changes |
| TypedDatabase / INJ3 | Small typed snapshots with duplicate keys | Snapshot replacement on changes |
| JournalDatabase / IJ31 | Frequent small synced edits to typed keys | Open replays the journal and indexes all live keys |
| PagedDatabase / INJ4 | Large files, bounded page cache and ordered ranges | Copy-on-write pages, two syncs per batch |

## Migration and compatibility

Existing files never change format automatically. Work on a backup, choose
a new destination and verify its contents before retiring the source.
Opening an existing file with the wrong engine fails. The companion desktop
app needs separate engine support for the new formats.

```rust,no_run
use injekt2::database::{PagedDatabase, PagedOptions, Result, TypedDatabase};

fn main() -> Result<()> {
    let old = TypedDatabase::open_read_only("original.inj3")?;
    let rows = old.entries()?;
    let count = rows.len() as u64;
    let new = PagedDatabase::create_new("copy.inj4", PagedOptions::default(), rows)?;
    assert_eq!(new.inspect()?.entries, count);
    for (key, value) in old.entries()? {
        assert_eq!(new.get(&key)?, Some(value));
    }
    Ok(())
}
```

For IJ31, use JournalDatabase::entries() as the input. For INJ2, wrap each
string value in Value::Text. Explicitly resolve duplicate keys first.
create_new rejects duplicates, existing destinations and inputs over the batch
limits. It builds an isolated sibling before linking it into place. A failed
directory sync can have an uncertain outcome. Inspect the destination before
retrying. Large imports can use multiple batches in a separate new database.
Atomicity then applies to each batch.

## Configuration and limits

| PagedOptions field | Default | Behavior |
| --- | --- | --- |
| page_size | 4096 | Create with 4096, 8192 or 16384 bytes. Existing files supply their size. |
| cache_bytes | 8 MiB | Floor of bytes divided by page size, in decoded page slots. Zero disables retention. |
| max_file_bytes | 1 TiB | Logical committed size limit, including root slots and reusable pages. |
| max_value_bytes | 16 MiB | Per-value allocation and input limit. |
| max_batch_edits | 1,000,000 | Before duplicate edits are combined. |
| max_batch_bytes | 256 MiB | Sum of input key and value lengths. |
| lock_timeout | 5 seconds | None permits blocking acquisition. |
| read_only / create_if_missing | false / true | PagedOptions::read_only() requires an existing file. |

Maximum key length is page_size / 4 minus 32 bytes (992, 2016 or 4064).
Values above one eighth of a page use overflow chains. The cache holds
decoded Rust objects with additional allocation overhead. A batch buffers
its inputs, page IDs and touched paths. inspect() tracks reachable page IDs.
range() and prefix() materialize results. Use visit_range() for incremental
consumption. Return false to stop. The end bound is exclusive. Callbacks
hold a shared lock and must not reenter the same database.

## On-disk layout and recovery

- Two 4 KiB root slots carry a version, file identity, generation, commit
  nonce, page size, tree root, page and row counts, free-list head and CRC-32.
  The valid slot with the highest generation wins. A torn slot can expose
  the preceding generation. Two invalid slots fail closed.
- Data pages start at offset 8192. Each carries a kind, ID, generation,
  length, count and CRC-32. Branches map exact maximum keys to children.
  Leaves store inline values or overflow references. Range scans seek the
  lower bound and traverse only relevant subtrees.
- Writers copy affected paths, split pages by encoded size, drop empty
  nodes and collapse single-child roots. Sparse pages can persist. A
  persistent free list recycles retired pages on later commits. The file
  does not shrink automatically. Deleted bytes are not securely erased.
- A writer syncs new pages before writing and syncing the alternate root.
  An interrupted batch can leave unreachable bytes beyond the committed
  file length. Later allocations reuse that space. A sync error may leave
  the commit outcome uncertain. Reopen and verify before retrying.
- Opening reads the slots and root. Normal reads verify pages on cache
  misses. inspect() bypasses the cache, validates reachable pages, depth,
  key bounds, counts and free-list disjointness, and reports corruption.
  Keep backups. CRCs do not authenticate untrusted files.
- Shared readers and an exclusive writer use the persistent local lock
  sidecar. Clones also serialize cache access. No MVCC, network filesystem
  support or cross-file transactions. All processes must use the same
  protocol. Durability depends on the OS and device honoring syncs.
