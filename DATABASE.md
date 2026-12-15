# Configurable database API

The new `injekt2::database::Database` API uses the existing native snapshot and journal format and the same persistent `.injekt-lock` protocol as `shard::Instance`. It does not require a data migration or external dependencies. The original API remains available.

## Example

```rust
use injekt2::database::{Database, BatchEdit, Limits, Options};
use std::time::Duration;

fn main() -> injekt2::database::Result<()> {
    let db = Database::builder("example.dat")
        .create_if_missing(true)
        .lock_timeout(Duration::from_secs(5))
        .checkpoint_threshold(8 * 1024 * 1024)
        .limits(Limits { max_value_bytes: 8 * 1024 * 1024, ..Limits::default() })
        .open()?;

    db.insert("name", "Alice")?;
    db.put("name", "Bob")?;
    assert_eq!(db.get("name")?.as_deref(), Some("Bob"));

    db.batch([
        BatchEdit::Put("account:1".into(), "enabled".into()),
        BatchEdit::Put("account:2".into(), "disabled".into()),
    ])?;

    db.for_each(|key, value| {
        println!("{key}: {value}");
        Ok(())
    })?;

    db.put_bytes("binary", &[0, 255, 128])?;
    assert_eq!(db.get_bytes("binary")?, Some(vec![0, 255, 128]));
    println!("{:?}", db.inspect()?);
    db.backup("new-backup.dat")?;
    Database::restore("new-backup.dat", "new-restored.dat", Options::default())?;
    Ok(())
}
```

## Configuration and access modes

- `read_only(true)` denies changes to the database through this handle, including checkpoint and recovery; backups into a new destination are allowed. The data file is opened read-only, but its directory/lock sidecar must permit coordinated locking. Other cooperating writers may still change the source.
- `create_if_missing(false)` requires an existing file. Creation, backup and restore publish without overwriting, using a same-directory temporary file and a hard link; the local filesystem must support hard links.
- `lock_timeout(duration)` bounds the lock acquisition wait, not file I/O, callback duration, or OS scheduling delays. Zero means try once. `blocking_lock()` opts into indefinite OS locking. Default timeout: five seconds. Windows snapshot replacement has a separate two-second retry budget for transient OS sharing/access errors; permanent denial is reported with its OS error.
- `auto_checkpoint(false)` disables threshold-driven compaction. Limits still trigger compaction when possible. Default journal threshold: 1 MiB.
- `Limits` bounds file bytes (256 MiB), individual key bytes (1 MiB), individual stored value bytes (16 MiB), live entry count (1,000,000), historical records (2,000,000), cumulative historical key bytes (64 MiB), live key/value payload (256 MiB), and batch edits (1,000,000). Each is configurable. Values are validated before allocating their declared field lengths. Limits are logical sizes, not a process RSS cap; allocation overhead, temporary buffers and caller data require additional memory.
- Limits belong to the handle, not the database format; old Instance users and other handles do not inherit them. A file exceeding a configured limit is refused, even if compaction could make it smaller.

## API and semantics

See the [expanded struct API](STRUCTS.md) for the 1.2.0 multi-key,
conditional write, configuration and inspection methods.

| Method | Behavior |
| --- | --- |
| insert | Inserts only if absent; bool indicates modification |
| put | Inserts or updates first match; bool indicates modification |
| remove | Removes all matching keys; bool indicates modification |
| get / contains_key | Read first match or check existence |
| entries / len / is_empty | Collect ordered entries or inspect count |
| batch / clear / checkpoint | Publish one atomic native snapshot |
| prefix / range | Collect matches in original entry order; range is lexical and half-open |
| for_each | Stream live entries through a callback after validating the file |
| inspect / statistics | Report format, integrity, distinct keys, entries, record count, physical/valid/snapshot/journal/torn-tail bytes and live payload |
| recover_tail | Truncate only a recoverable incomplete suffix after verification |
| backup / restore | Logical point-in-time native snapshot, new destination only |
| put_bytes / get_bytes | Explicit reversible binary encoding |

The new API preserves exact UTF-8 whitespace and uses case-sensitive keys, unlike the legacy active-key/value setters which trim. Duplicate legacy keys retain first-update/delete-all semantics.

Streaming builds an index of keys and value offsets, verifies the full file, and visits values one at a time under a shared lock. It does not materialize all values at once. In 1.3, ordinary INJ2 lookups share a BTreeMap of keys and offsets across clones. Prefix and range reads seek matching values in row order. Typed point lookups retain the first value per key. Both recheck generation, length and available modification time while locked. A changed stamp rebuilds the index. This assumes cooperating writers and does not detect every in-place edit or latent media fault. Use inspect() for full INJ2 verification or entries() for INJ3. Use clear_cache() to discard a shared index. Batch, backup, and checkpoint paths may load the full live dataset, bounded by configured logical limits. No callbacks should reenter the same database while holding a lease; locks may time out or deadlock in blocking mode.

In `Database`, binary values use the explicit string prefix `injekt:hex:v1:` followed by lowercase hex. This represents all byte sequences including empty and non-UTF-8 data, but doubles the payload size plus the prefix. Text APIs see the encoded string. `get_bytes` interprets only this canonical encoding. Literal text matching the encoding is indistinguishable from encoded binary. Use `TypedDatabase` for native raw bytes with an explicit type marker.

## Integrity and error contracts

`Error` provides typed permission, limit, timeout, missing/existing destination, binary encoding, corruption offset/reason and I/O errors. The I/O variant carries operation, path and original std::io::Error. Storage serialization errors wrap TErrors. Malformed data that exceeds a configured limit may return a Limit error before checksum verification. Integrity reports distinguish clean files from recoverable torn tails; complete corruption returns an error, never silent repair.

The same filesystem and locking constraints as Instance apply. The database directory must be trusted. Do not replace lock files, use hard-link aliases, or bypass the protocol. A sync or publication error can have an uncertain commit outcome (especially after rename/link succeeds but directory sync fails); reopen and verify before retrying. No cross-database transactions, hardware failure guarantees or automatic corruption salvage are provided.

## Validation

```sh
cargo test --release --test database_api
cargo test --locked --release
```

The database API is included in v1.0.0. See TESTING.md for test scope and limitations.

## Additions in 1.1.0

Database::transaction applies a trusted Rust callback to the latest validated
snapshot while holding the configured exclusive lock. Errors and resource
limit failures before publication leave the old data intact. The callback
must not reenter the database. Limits constrain the committed result, not
arbitrary allocations inside a callback. This is a whole-snapshot operation;
the journal checkpoint threshold is not used for it.

Database::create_new and Database::export_legacy publish to new destinations
without overwriting. The typed API is separate: TypedDatabase::create_new,
open, entries, get, put, remove, transaction, backup and migrate_text. The
INJ3 format has an explicit text/binary type marker and stores raw bytes
without encoding expansion. Existing INJ2 files are not converted in place.
INJ3 uses complete atomic snapshots and does not support incremental replay
or the legacy Instance API. The typed reader loads all values under limits.
