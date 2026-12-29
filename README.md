# injekt2

A dependency-free embedded key-value store for Rust 1.89 and later.

**[Five-minute quick start](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/QUICKSTART.md)**
builds a notebook that remembers a note between runs. In a checkout of this
repository, try it now by running the same command twice.

```sh
cargo run --example quickstart
cargo run --example quickstart
```

The first run saves a note in `quickstart.inj4`. The second prints
`Your note: Buy limes`. See the [commented source](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/examples/quickstart.rs)
or browse the [API reference](https://docs.rs/injekt2/2.1.0/injekt2/).

[**PagedDatabase**](PAGED.md) keeps an ordered B+ tree on disk.
Choose [JournalDatabase](JOURNAL.md) for append-heavy workloads. Existing
INJ2 and INJ3 APIs keep their original formats. Migration is an explicit
copy into a new file. See the [engine selection guide](PAGED.md#choosing-an-engine),
[release history](CHANGELOG.md) and [comparison runner](comparison/README.md).

Based on [Occsy/inject](https://github.com/Occsy/inject), originally released under MIT.

---

## Features

- Persistent B+ trees, checksummed copy-on-write pages, bounded page caching and key-ordered range scans in INJ4
- Incremental typed journal batches, streaming checkpoints and configurable append durability in IJ31
- Reusable read indexes in the INJ2 and INJ3 APIs
- Checksummed snapshots and append records, with recovery of incomplete trailing records
- Coordinated access from multiple cooperating processes on a local filesystem
- Synced single-key commits and atomic snapshot transactions
- Optional `Instance` write logging and explicit read logging
- Cached access through `Instance`, configurable text storage through `Database`, and raw binary snapshots through `TypedDatabase`

---

## Installation

Add the following to your `Cargo.toml`:

```toml
[dependencies]
injekt2 = "2.1.0"
```

See the [expanded struct API](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/STRUCTS.md) for examples covering bulk operations, conditional writes, cached reads and borrowed data.

---

## Injekt Admin — Desktop GUI

[Injekt Admin](https://github.com/ParallelCodigo/injekt-admin) is a standalone, native Rust desktop administration tool for Injekt2. Its pgAdmin-inspired interface is designed specifically for embedded `.dat` key-value databases, rather than relational databases.

### Install and launch

[Injekt Admin v0.4.1](https://github.com/ParallelCodigo/injekt-admin/releases/tag/v0.4.1) uses Injekt2 1.1.0. Install the desktop app separately from [crates.io](https://crates.io/crates/injekt-admin).

```sh
cargo install injekt-admin --version 0.4.1 --locked
injekt-admin
```

### Desktop tools

- Open and create local databases, inspect properties and dashboard statistics, and search, insert, update or delete key-value pairs.
- Visualize database-to-key membership and value sizes; monitor external database changes and session activity.
- Create logical backups, restore into a new database, compare snapshots, and import or export DAT, JSON, CSV and TXT (JSON Lines).
- Stage native Injekt commands and bulk edits, commit them atomically, and undo or redo transaction-editor commits with conflict detection.
- Manage checkpoints, run engine-backed integrity checks, estimate storage overhead, and benchmark database operations using isolated test data.
- Build **Data Collections** (`Blob<'a>`) from ordered borrowed slices, organize them into **Collection Groups** (`BlobCollection`), inspect dependencies, generate equivalent Rust source, and save collection definitions in workspaces.

The GUI is optional and distributed separately; adding `injekt2` to a Rust project does not pull in GUI dependencies. Injekt Admin uses the existing Injekt2 API and storage format. It does not provide SQL, relational schemas, remote database servers, or cross-database transactions. Detailed journal diagnostics and memory profiling remain limited.

See the [desktop guide](https://github.com/ParallelCodigo/injekt-admin#readme) for workspace setup, transaction commands and limitations. Check the [latest release](https://github.com/ParallelCodigo/injekt-admin/releases/latest) for updates.

[GUI source repository](https://github.com/ParallelCodigo/injekt-admin) · [GUI crate](https://crates.io/crates/injekt-admin)

---

## Write and read a setting with INJ4

```rust
use injekt2::database::{PagedDatabase, Result, Value};

fn main() -> Result<()> {
    let db = PagedDatabase::open("app.inj4")?;
    db.put("theme", Value::Text("dark".into()))?;
    assert_eq!(db.get("theme")?, Some(Value::Text("dark".into())));
    Ok(())
}
```

See [INJ4 configuration, migration and recovery](PAGED.md) for API examples and limits.

## Legacy Instance quick start

```rust
use injekt2::shard::Instance;

fn main() {
    let mut db = Instance::default(); // uses ./default.dat

    // Write a new key-value pair
    db.set_key_value("name".to_string(), "Alice".to_string());
    db.write_pair().unwrap();

    // Update an existing key
    db.set_key_value("name".to_string(), "Bob".to_string());
    db.update_pair().unwrap();

    // Delete a key
    db.set_key("name".to_string());
    db.delete_pair().unwrap();
}
```

---

## API

### `Instance`

The original cached text interface.

| Method | Description |
|--------|-------------|
| `Instance::init(path)` | Opens or creates the database at `path` |
| `Instance::default()` | Creates an instance backed by `./default.dat` |
| `set_key_value(key, value)` | Sets the active key and value (leading/trailing whitespace is stripped) |
| `set_key(key)` | Sets only the active key (leading/trailing whitespace is stripped) |
| `set_value(value)` | Sets only the active value (leading/trailing whitespace is stripped) |
| `kv_to_contents()` | Appends the active key-value pair to the in-memory content (does not write to disk) |
| `write_pair()` | Writes the active key-value pair to disk (skips if key exists) |
| `write_all()` | Compacts current data or commits staged contents; rejects stale staged edits |
| `transaction(edit)` | Commits several edits as one snapshot, or discards them if the callback returns an error |
| `export_legacy(path)` | Exports a snapshot to a new file readable by older Injekt versions |
| `update_pair()` | Updates an existing key, or inserts it if it does not exist |
| `delete_pair()` | Deletes the entry matching the active key |
| `read_data()` | Reads the file from disk into memory |
| `get_key()` | Returns a `&str` reference to the active key |
| `get_value()` | Returns a `&str` reference to the active value |
| `get_file()` | Returns a `&KnownFile` reference to the underlying file handle |
| `set_file(file)` | Replaces the underlying `KnownFile` |
| `get_file_path()` | Returns a `&str` reference to the file path |
| `set_file_path(path)` | Sets the file path on the underlying `KnownFile` (does not move the file on disk) |
| `get_file_content()` | Returns a `&[(String, String)]` slice of the in-memory content |
| `set_file_content(vec)` | Replaces the in-memory content vector directly |
| `file_blank()` | Deletes the database file and clears the in-memory cache |
| `set_log(bool)` | Enables or disables operation logging |
| `get_log()` | Returns whether logging is enabled |
| `get_logger()` | Returns a `&Logger` reference to the internal logger |
| `set_logger(logger)` | Replaces the internal logger |

---

### `Logger`

Records pairs in separate action buckets. `Instance` logs single-key writes
by default. Reads only enter the log when explicitly recorded. See the
[logging and cache guide](STRUCTS.md#logging-and-cached-reads).

| Method | Description |
|--------|-------------|
| `get_read()` | Returns a `&[(String, String)]` slice of all pairs that were read |
| `get_added()` | Returns a `&[(String, String)]` slice of all pairs that were added |
| `get_deleted()` | Returns a `&[(String, String)]` slice of all pairs that were deleted |
| `get_updated()` | Returns a `&[(String, String)]` slice of all pairs that were updated |
| `add_read(pair)` | Records a pair as having been read |
| `add_add(pair)` | Records a pair as having been added |
| `add_deleted(pair)` | Records a pair as having been deleted |
| `add_updated(pair)` | Records a pair as having been updated |
| `run_logger(action, pair)` | Routes a pair into the correct log bucket |

---

### `KnownFile`

Low-level file handle. You normally interact with this through `Instance`, but it is public for advanced use.

| Method | Description |
|--------|-------------|
| `KnownFile::new(path)` | Makes an empty in-memory handle without opening a file |
| `get_path()` | Returns a `&str` reference to the file path |
| `set_path(path)` | Updates the stored path (does not move the file on disk) |
| `get_contents()` | Returns a `&[(String, String)]` slice of the in-memory content |
| `set_contents(vec)` | Replaces the in-memory content vector |
| `append_contents(key, value)` | Adds a pair to the in-memory content |
| `remove_contents(key)` | Removes all entries matching the key (`key` is `&str`) |
| `update_by_key(key, value)` | Updates an existing key's value in-place |
| `truncate_contents()` | Clears the in-memory content |
---

## Borrowing data with `Blob`

A `local::Blob<'a>` holds an ordered `Vec<&'a [(String, String)]>`. The source
slices must outlive the blob; their pairs and strings are not cloned.
For lookup, replacement, and removal by title, the title is the first key
in each slice. Empty slices are skipped, and the first matching slice wins.

```rust
use injekt2::local::Blob;

let pairs = [("theme".to_owned(), "dark".to_owned())];
let mut blob = Blob::new("settings", "profile");
blob.append_content(&pairs);
assert_eq!(blob.search_content("theme"), Some(pairs.as_slice()));
```

Use `Blob::from_collection` to borrow each `LocalFile` in a collection, or
`iter_pairs` to traverse every pair without flattening into a new vector.

## Error Handling

Fallible methods return `Result` with `TErrors` on failure. Common errors include:

| Variant | Meaning |
|---------|---------|
| `ContentsEmpty` | The file exists but has no data |
| `ReadBytesError` | Failed to read from the file |
| `WriteBytesError` | Failed to write to the file |
| `IndexError` | A key lookup returned no result |
| `FileIOError` | General I/O error |
| `FileCreateError` | The file could not be created |
| `FlushError` | Failed to flush the write buffer |
| `FilePathError` | The path has no file name |
| `PairNotFound` | A requested pair or slice was not found |
| `SnapshotConflict` | Staged edits would overwrite a newer committed version; reopen or restage against the latest data |
| `CorruptData` | A complete frame or snapshot failed validation |
| `TempCreate` | Failed to create the `.tmp` file |
| `TempReplace` | Failed to rename `.tmp` to `.dat` |
| `RenameError` | A file rename operation failed |

---

## Examples

### Writing multiple pairs

```rust
use injekt2::shard::Instance;

let mut db = Instance::default();

let pairs = vec![
    ("username", "alice"),
    ("language", "Rust"),
    ("version",  "1.0"),
];

for (key, value) in pairs {
    db.set_key_value(key.to_string(), value.to_string());
    db.write_pair().unwrap();
}
```

### Reading the database back from disk

```rust
use injekt2::shard::Instance;

let mut db = Instance::default();
db.read_data().unwrap();

for (key, value) in db.get_file().get_contents() {
    println!("{key} = {value}");
}
```

### Using the logger

```rust
use injekt2::shard::Instance;

let mut db = Instance::default();

db.set_key_value("score".to_string(), "42".to_string());
db.write_pair().unwrap();

db.set_key_value("score".to_string(), "99".to_string());
db.update_pair().unwrap();

let logger = db.get_logger();
println!("Added:   {:?}", logger.get_added());
println!("Updated: {:?}", logger.get_updated());
```

### Disabling the logger

```rust
use injekt2::shard::Instance;

let mut db = Instance::default();
db.set_log(false);

db.set_key_value("key".to_string(), "value".to_string());
db.write_pair().unwrap();
// Nothing is recorded in the logger
```

### Error handling

```rust
use injekt2::shard::{Instance, TErrors};

let mut db = Instance::default();
db.set_key_value("city".to_string(), "Madrid".to_string());

match db.write_pair() {
    Ok(()) => println!("Written successfully"),
    Err(TErrors::FileCreateError) => eprintln!("Could not create the file"),
    Err(e) => eprintln!("Unexpected error: {e:?}"),
}
```

---

## Legacy INJ2 file format

Each `.dat` file stores records in a binary length-prefixed format. For every key-value pair, the following bytes are written in order:

| Field | Size | Description |
|-------|------|-------------|
| Key length | 4 bytes | Number of bytes in the key, encoded as a u32 (little-endian) |
| Key | N bytes | Key string encoded as UTF-8 |
| Value length | 4 bytes | Number of bytes in the value, encoded as a u32 (little-endian) |
| Value | M bytes | Value string encoded as UTF-8 |

The table describes the legacy records and the payload inside a native snapshot.
New snapshots start with a version marker, a generation identifier, and
checksums. Each following edit has its own length check and CRC-32.
An incomplete final frame is ignored and removed before the next append.
A complete frame or snapshot with a failed integrity check returns
`CorruptData`; Injekt does not silently discard it.

Existing `.dat` files, including the previous append format, remain readable.
The first write to an older file upgrades it. Older Injekt versions cannot
read new native files; use `export_legacy(path)` to make a separate legacy file
if needed. Keep a backup before upgrading data you cannot regenerate.

## Storage optimizations (v0.9.0)

Version 0.9.0 adds three optimizations without changing the native
snapshot or journal format or adding dependencies:

- **Hash index:** first-match key lookups and updates use an in-memory hash
  index while preserving the ordered pair vector and legacy duplicate
  semantics. Deletes still need to compact the vector and rebuild the index.
  The index stores one extra owned key per unique key.
- **Incremental journal replay:** a clean cache with an unchanged native
  snapshot generation and growing file can validate and apply only new
  checksummed frames. A changed generation, shrink, stale cache, or legacy
  format falls back to a full load. This optimization assumes cooperating
  writers never rewrite previously committed bytes in place.
- **Bounded parallel snapshot serialization:** large snapshots can encode
  ordered chunks in up to four workers, each with at most 4 MiB of encoded
  data (up to 16 MiB total chunk payload). CRC-32 concatenation preserves
  exactly the same payload checksum as sequential serialization. Small
  snapshots, oversized individual records and single-core environments
  retain the streaming path. Atomic publication and sync guarantees are
  unchanged.

New APIs in v0.9.0:

```rust
db.read_data()?;
let value = db.get_cached_value("key"); // expected O(1), no disk I/O
db.verify_and_refresh()?; // full checksum validation, refuses staged edits
```

Incremental refresh does not re-check previously validated bytes for latent corruption. Use verify_and_refresh when a full integrity scan is required.

### Reproduce the performance checks

Run optimized benchmarks on temporary databases:

```sh
cargo test --release --test perf -- --ignored --nocapture
cargo test --release --lib benchmark_snapshot_serialization -- --ignored --nocapture
```

On one test machine (8 available logical CPUs), medians for 100,000 cached
keys were 2303.069 ms linear vs. 0.979 ms indexed for 10,000 queries, and
76.213 ms full verification vs. 0.342 ms incremental refresh after one append.
For a 66,752,000-byte snapshot payload, sequential serialization and sync
took 291.891 ms vs. 116.790 ms for bounded parallel serialization and sync.
A 16,688,000-byte payload stayed on the streaming path (65.990 vs. 66.175 ms).
These microbenchmarks compare alternative paths, not overall application
speed guarantees.

## INJ2 reliability and limits

- Single-key operations execute under a database lock and sync before returning
  success. An exclusive lock also covers snapshot transactions and checkpoints.
  Do not delete the `.injekt-lock` sidecar while any process uses the database.
  All processes must use the same local file and protocol. Network filesystems,
  hard-link aliases, and concurrent access by older Injekt versions are unsupported.
- `read_data()` refreshes a cached instance after another process commits.
  Staged edits never silently replace a newer snapshot. For a grouped change,
  `transaction` publishes a synced snapshot only if its callback succeeds.
- Checkpoints write and sync a temporary sibling before publishing it. Injekt
  attempts an automatic checkpoint when journal bytes reach the larger of
  the snapshot size or 1 MiB. `write_all()` forces a checkpoint and reports
  its outcome. The sync cost is the durability tradeoff for single-key writes.
- A cold open still reads the entire file. Cached key lookups use a hash index; v0.8.0 used linear scans.
  For indexed disk lookups, use `PagedDatabase` (INJ4). None of the engines
  support SQL or transactions across multiple databases. Guarantees depend on
  the OS, filesystem, and drive honoring flushes. This is not a substitute
  for backups or power-loss testing on your deployment hardware.

---

## Configurable database API (v1.0.0)

The new database module introduces read-only access, configurable lock timeouts,
resource limits, structured errors, streaming live-entry iteration, batch edits,
integrity statistics, native backup/restore, prefix and lexical range queries,
and reversible binary-value encoding. It preserves the existing Instance API
and file format. The new API is included in v1.0.0.

See [DATABASE.md](DATABASE.md) for examples, configuration, defaults, semantics
and important memory, locking and binary-encoding limitations.

### Snapshot publication resilience

The filesystem can temporarily deny atomic replacement when another program holds
the source or destination open. Injekt retries MoveFileExW on OS errors
5 (access denied), 32 (sharing violation) and 33 (lock violation), with
exponential backoff and a two-second retry budget. The exclusive database
lock remains held, and the already synced temporary snapshot is reused.
The replacement still uses the original write-through rename; there is
no delete-first or in-place-copy fallback. A persistent denial returns
an error rather than overriding another application's sharing restrictions.
This retry budget is separate from lock acquisition timeouts, and does not
bound individual OS calls or thread scheduling delays. The Database API
preserves the final OS error; Instance retains its existing TempReplace
error for compatibility.

## Native typed snapshots (1.1)

For raw binary values without hex expansion, use the opt-in INJ3 format:

```rust
use injekt2::database::{TypedDatabase, Value, Options};
let db = TypedDatabase::create_new("typed.inj3", Options::default(), &vec![])?;
db.put("image", Value::Binary(vec![0, 255, 128]))?;
db.put("name", Value::Text("example".into()))?;
```

The original INJ2 format and string APIs remain supported. INJ3 stores a
type marker, UTF-8 key and raw value bytes. It uses checksummed, atomic
complete snapshots, not incremental journals, and loads live values in memory.
Older readers reject INJ3. TypedDatabase::migrate_text copies into a new
destination and never overwrites the source. Hex decoding during migration
is explicit and can interpret matching text values as binary; the default
recommended behavior is to preserve literal text.

Database::transaction now supports configured atomic callback edits;
Database::create_new and export_legacy publish new destinations without
overwriting. See DATABASE.md for the APIs and limits.

## Testing

The regression suite is organized by public API, storage integrity, randomized
reference-model checks, concurrency, compatibility and performance. See
[TESTING.md](TESTING.md) for the complete test matrix, reproducible stress and
benchmark commands, and coverage limitations.

    cargo test --locked
    cargo test --locked --release

CI runs debug and release tests using stable Rust and Rust 1.89.0. Benchmarks and extended stress are opt-in.

## License

MIT
