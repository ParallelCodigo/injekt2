# Incremental typed journal (IJ31)

Use JournalDatabase with a new local file. A batch accepts text, raw bytes
and deletes. Keys are unique UTF-8 strings and the last edit per key wins.

```rust
use injekt2::database::{JournalDatabase, JournalEdit, Value, Result};
fn example() -> Result<()> {
    let db = JournalDatabase::open("settings.ij31")?;
    db.batch([
        JournalEdit::Put("theme".into(), Value::Text("light".into())),
        JournalEdit::Put("photo".into(), Value::Binary(vec![0, 255])),
        JournalEdit::Remove("old".into()),
    ])?;
    assert_eq!(db.get("photo")?, Some(Value::Binary(vec![0, 255])));
    db.checkpoint()
}
```

## Compatibility

INJ2 Database, Instance and INJ3 TypedDatabase retain their original APIs
and wire formats. For explicit copy migration, pass typed.entries()? to
JournalDatabase::create_new(path, options, rows). Convert INJ2 text to
Value::Text first. Literal hex tags are text unless explicitly decoded.
The destination must be new. Duplicate source keys cause an error. Journal
iteration sorts by key. Keep the source and verify the copy before switching.
Old readers reject IJ31. Never mix protocols or remove active lock files.

## Commit and replay

The 48-byte header contains the snapshot sentinel, IJ31 signature, generation,
base end and its complement, reserved bytes and CRC-32. The base is a mandatory
transaction. Each frame starts with TX01, the little-endian payload length
(u64) and complement. Edits store a one-byte kind (text 0, binary 1, remove 2),
two u32 lengths, then key and value. A CRC-32 of the payload and END1 close
the frame. A synced append publishes the batch under the exclusive sidecar
lock. A failed I/O operation can have an uncertain outcome. Reopen and check
before retrying. A complete bad frame fails validation. An incomplete trailing
append is skipped and trimmed on the next append. A truncated base is fatal.

Cooperating writers append or replace the generation. The read index retains
keys, offsets and value checksums. Other handles rebuild after a stamp change.
Each new open replays the file. Explicit checkpoints and automatic compaction
replace the whole base atomically. Automatic compaction occurs at the larger
of the configured threshold and base size, or when needed to fit record/file
limits. Batch buffers are limited by max_batch_edits and max_file_bytes.
Checkpoints and entries() can materialize the live values. Requires local
storage that honors locks, durable sync and same-directory atomic replacement.
