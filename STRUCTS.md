# Expanded struct API

These additions are available in injekt2 1.2.0. Run `cargo doc --no-deps --open`
to browse signatures and examples for each type. The data formats and the
existing active-key API are unchanged.

## Choose a handle

| Task | Start here | Read cost |
| --- | --- | --- |
| Repeated exact lookups in a loaded cache | `Instance::open(path)?` | `get_cached_value` uses the in-memory index. `get` refreshes first. |
| A group of text queries against the same committed state | `Database::open_existing(path)?` | `get_many` validates once, then reads the first match for each key. |
| Distinguish arbitrary raw bytes from text | `TypedDatabase::open_existing(path)?` | Each read loads and validates the complete typed snapshot. |
| Navigate data that already lives in memory | `LocalFile::from_entries` or `KnownFile::from_entries` | Local files scan in order. Known files index the first row per key. |
| Search across files without copying pairs | `BlobCollection::from_files(&files)` | Borrows source slices and visits matching rows in order. |

## Read and update several keys

```rust
use injekt2::database::{Database, Result};

fn set_preferences(db: &Database) -> Result<()> {
    db.put_many([("theme", "dark"), ("language", "es")])?;
    let preferences = db.get_many(["language", "theme", "missing"])?;
    assert_eq!(preferences, [Some("es".into()), Some("dark".into()), None]);

    // A concurrent change to "theme" prevents this update.
    if db.compare_exchange("theme", Some("dark"), "light")? {
        println!("Theme changed to light");
    }
    Ok(())
}
```

Both database handles provide `open_existing` and `open_read_only` for
existing files. To create an INJ2 text database on first open, use
`Database::open`. Create a new INJ3 typed snapshot explicitly with
`Builder::new(path).create_typed(&rows)`. A new snapshot never replaces an
existing file at the destination.

| Methods on both database handles | Behavior |
| --- | --- |
| `keys`, `values`, `get_all` | Return owned results in row order, retaining duplicates. `get_all` selects one exact key. |
| `get_many` | Return one first match or `None` per request. Repeated keys repeat their values, so size large requests to fit in memory. |
| `insert_many`, `put_many`, `remove_many` | Insert only absent keys, upsert the first row per key, or remove every occurrence. Insert keeps the first input. Put keeps the last input. |
| `compare_exchange` | Match the first value, including its type on INJ3. `None` requires absence. Returns whether the expectation matched. Mismatches and identical replacements skip publication. |
| `rename_key` | Rename all occurrences in place. Missing sources, identical names and occupied destinations return `false` without writing. |
| `remove_prefix` | Remove matching rows and return their count. **An empty prefix matches the entire database.** |

These write methods use an exclusive lock and a complete atomic snapshot.
The bulk methods check each edit against `max_batch_edits` and the applicable
size limits. A validation failure leaves the previous file intact. Avoid
reentering the same database from a bulk iterator or the text `get_many`
iterator. See [DATABASE.md](DATABASE.md) for locking and I/O error handling.

### Typed values

```rust
use injekt2::database::{Result, TypedDatabase, Value};

fn store_profile(db: &TypedDatabase) -> Result<()> {
    db.put_many([
        ("name", Value::Text("Ana".into())),
        ("image", Value::Binary(vec![0, 255])),
    ])?;
    assert_eq!(db.get_bytes("image")?, Some(vec![0, 255]));
    Ok(())
}
```

`TypedDatabase` also gains `options`, `len`, `is_empty`, `contains_key`,
`prefix`, `range`, `insert`, `clear`, `put_text`, `put_bytes`, `get_text`
and `get_bytes`. Typed getters return `Ok(None)` for missing keys and
`Error::TypeMismatch` for the other kind. The key range includes its lower
bound and excludes its upper bound. Results preserve insertion order.

## Logging and cached reads

```rust
use injekt2::shard::{Instance, LoggerActions, TErrors};

fn edit(db: &mut Instance) -> Result<(), TErrors> {
    db.put("theme", "dark")?;
    let values = db.get_many(["theme", "language"])?;
    println!("{values:?}");
    let log = db.take_logger();
    println!("{} additions", log.count(LoggerActions::Added));
    Ok(())
}
```

- `Instance::open` loads the cache immediately. `entries`, `len`, `is_empty`,
  `contains_key`, `get` and `get_many` refresh before answering. The borrowed
  results refer to the instance's cache.
- Direct `insert`, `put` and `remove` preserve whitespace and leave the
  active key and value untouched. Their boolean result indicates a change.
  Legacy active setters still trim whitespace.
- `stage_put` and `stage_remove` refresh before editing the in-memory view.
  Check `has_pending_changes`, then use `write_all` to commit or
  `discard_pending` to reload. A failed reload retains the staged rows.
  Direct writes return `SnapshotConflict` until pending edits are resolved.
- `Instance` logs successful direct changes by default. Use `set_log(false)`
  to disable logging. Ordinary reads add no log entries. Explicitly recording
  a read requires an owned pair. Logged pairs stay in memory until removed.
- `take_logger` moves out the current log. `clear_log` keeps bucket capacity.
  Neither changes the logging setting. `Database` and `TypedDatabase` do
  not use the instance logger.

Use `Logger::new` or `Logger::with_capacity` for a separate log. Query
`len`, `is_empty`, `entries(action)`, `count(action)` and
`values_for(action, key)`. `take` moves a bucket out, `append` moves all
buckets from another log, and `clear` retains capacity. Order is tracked
within each action bucket.

## In-memory files and borrowed groups

```rust
use injekt2::local::{BlobCollection, LocalFile, LocalFileCollection};

let files = LocalFileCollection::from_files("settings", [
    LocalFile::from_entries("app", [("theme", "dark")]),
    LocalFile::from_entries("editor", [("theme", "light")]),
]);
let views = BlobCollection::from_files(&files);
assert_eq!(views.values_for("theme").collect::<Vec<_>>(), ["dark", "light"]);
```

| Struct | New associated functions | New methods |
| --- | --- | --- |
| `KnownFile` | `from_entries` | `len`, `is_empty`, `distinct_keys`, `contains_key`, `get`, `get_mut`, `keys`, `values`, `values_for`, `prefix`, `insert`, `put`, `rename_key`, `remove_prefix`, `take_contents` |
| `LocalFile` | `new`, `from_entries`, `from_instance` | `len`, `is_empty`, `iter`, `keys`, `values`, `contains_key`, `get`, `get_mut`, `values_for`, `prefix`, `insert`, `put`, `rename_key`, `remove`, `remove_prefix`, `clear`, `into_entries` |
| `LocalFileCollection` | `new`, `from_files` | `len`, `is_empty`, `iter`, `iter_mut`, `get`, `get_mut`, `contains_title`, `by_title`, `by_key`, `replace`, `remove`, `pair_count`, `iter_pairs`, `as_blob`, `clear` |
| `Blob` | `from_slices`, `from_file` | `len`, `is_empty`, `pair_count`, `get`, `contains_key`, `values_for`, `prefix`, `keys`, `values`, `to_local_file`, `clear` |
| `BlobCollection` | `from_blobs`, `from_files` | `iter_mut`, `contains_title`, `by_title`, `by_key`, `pair_count`, `iter_pairs`, `values_for`, `remove_by_label`, `clear` |

`KnownFile` and `LocalFile` edits affect memory only. Their `put` methods
return the previous first value and leave later duplicates alone.
`LocalFile::from_instance` refreshes the instance and copies its current
view, including valid pending edits. It returns errors to the caller.

`Blob::len` counts slices, even empty ones. `pair_count` counts rows.
`Blob::get` searches every row, while `search_content` checks only the first
key of each slice. `to_local_file` copies the data into an independent file.

## Configuration and inspection

| Struct | New associated functions | New methods |
| --- | --- | --- |
| `Limits` | `for_file_bytes` | `validate`, `check_pair`, `check_rows`, `check_typed_rows` |
| `Options` | `existing`, `read_only` | `validate`, `with_limits`, `builder` |
| `Builder` | `new` | `path`, `configuration`, `validate`, `create_new`, `open_typed`, `create_typed` |
| `Statistics` | `read` | `is_clean`, `has_recoverable_tail`, `duplicate_count`, `checkpoint_bytes`, `reclaimable_bytes` |

`Limits::check_rows` and `check_typed_rows` return the encoded snapshot size
after validation. `Statistics::read` inspects an existing text database
under a shared lock. `checkpoint_bytes` predicts the resulting native
snapshot size. `reclaimable_bytes` includes an incomplete trailing record
and returns zero when a checkpoint would increase file size.
