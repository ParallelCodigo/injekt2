# Comparing embedded storage engines

Use current stable Rust and a C compiler for bundled SQLite. This separate
package keeps the library and its test suite dependency-free.

    cargo run --release --locked --manifest-path comparison/Cargo.toml
    ROWS=100000 READS=50000 WRITES=100 BATCH=1000 cargo run --release --locked --manifest-path comparison/Cargo.toml

The default smoke run uses 2,000 distinct 16-byte keys, 128-byte text values,
5,000 reads and 20 mutations per write phase. Use ENGINE=injekt2, ENGINE=redb
or ENGINE=sqlite to isolate a process, for example with /usr/bin/time -v to
measure peak RSS. Start small. The INJ2 path validates the entire file before
each write, and each multi-key commit rewrites its snapshot. Its default limits
apply. Run on a local disk with enough space for temporary files.

All clients use owned strings and the same deterministic workload with
replacement. A repeated deletion can miss. Every batch is one transaction.
Single edits use synced INJ2 appends, SQLite WAL with synchronous FULL and redb
Immediate durability. The workload includes key generation, client validation,
locking and commit time. Percentiles are per operation (per batch for inserts).
Parallel throughput includes spawning and joining threads. Reopening does not
drop the OS file cache. Live file sizes include sidecars, not physical SSD writes.
Compare repeated runs on the same machine and filesystem. No timing is a CI gate.

Use ENGINE=journal for the IJ31 typed append path. It uses the same text payloads and synced commit boundaries.

Use ENGINE=paged for the INJ4 engine with its default 8 MiB cache. The
same program runs all five clients when ENGINE is unset. See the
[100,000-row run](RESULTS.md) for a worked comparison.
