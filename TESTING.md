# Injekt2 verification guide

All tests use isolated temporary files or in-memory byte buffers. No real database is required. The suite has no external Rust dependencies.

## Organization

| File | Responsibility |
| --- | --- |
| tests/database.rs | Original persistence, journal compatibility, recovery, cross-process concurrency, crash/kill and transaction regressions |
| tests/windows_publication.rs | Real Windows sharing-denial reproduction, recovery after handle release, persistent failure, unchanged old snapshot and temp-file cleanup |
| tests/database_api.rs | Configurable database API, streaming scan, atomic batches, cross-API compatibility, read-only enforcement, limits, backup/restore, binary round trips and corruption boundaries |
| tests/typed_database.rs | Typed snapshots, migration, bulk edits, text and binary type checks, validation before writes, duplicate-key limits and rollback across both formats |
| tests/optimizations.rs | Hash index consistency, incremental replay, staged conflicts, checksum verification |
| tests/model.rs | Eight reproducible mixed-operation sequences against an independent ordered-vector model (1,760 operations), with three independent database instances, cached lookup checks and cold reopens; opt-in extended model stress |
| tests/concurrency.rs | Eight concurrent writers, transaction counters, atomic reader observations, independent lock domains, panic recovery and conflicts |
| tests/api_contracts.rs | Log transfer and reuse, indexed edits, active pair preservation, staged conflicts and recovery, local collection order, borrowed slice identity and error paths |
| tests/blob.rs and tests/blob_collection.rs | Borrowed slices, ordered groups, first-match semantics |
| tests/quickstart.rs | Check that the full program compiled by rustdoc in QUICKSTART.md matches the runnable Cargo example |
| src/storage_tests.rs | Independent CRC and wire-format fixtures, every single-bit mutation of representative complete native snapshot/frame, all torn frame boundaries, malformed checksummed payloads, 20,000 deterministic parser fuzz inputs, every split of a 2 KiB CRC input, serial/parallel equivalence, oversized records, injected write and seek failures |
| tests/perf.rs and storage benchmark | Opt-in optimized microbenchmarks |
| Rust documentation | Compiled and runnable API examples |

## Run

    cargo test --locked
    cargo test --locked --release
    cargo fmt --all -- --check
    cargo rustdoc --locked --lib -- -D warnings -D missing_docs

To try the [five-minute quick start](QUICKSTART.md), run
`cargo run --example quickstart` twice from the repository root.
With a fresh `quickstart.inj4`, the first run saves a note and the second
prints `Your note: Buy limes`. Later runs read the same file.

Target a specific suite, for example:

    cargo test --locked --release --test model
    cargo test --locked --release --test concurrency
    cargo test --locked --release --lib storage_tests

Extended stress (32 seeds, 1,000 steps each; not part of the default suite):

    cargo test --locked --release --test model extended_model_stress -- --ignored --nocapture

Benchmarks:

    cargo test --locked --release --test perf -- --ignored --nocapture
    cargo test --locked --release --lib benchmark_snapshot_serialization -- --ignored --nocapture

To isolate the cost of explicitly recording every cached read, run

    cargo test --locked --release --test perf cached_read_logging -- --ignored --nocapture

The timing covers 10,000 lookups of 128-byte values with the logging flag
off, on, and with a manual copy of each pair into a separate log. Setup,
file I/O and dropping the log are outside the timer. Compare medians on the
same machine. The benchmark checks that ordinary reads leave the log empty.

Do not run all ignored tests indiscriminately: the legacy reliability_worker is a subprocess helper, not a standalone benchmark.

## CI and limitations

The regression workflow tests stable Rust and the declared minimum Rust 1.89.0. It runs both debug and release profiles and checks formatting.

Finite tests cannot prove correctness for every possible input or interleaving. The deterministic fuzz corpus is not a substitute for ongoing coverage-guided fuzzing. The mutation tests exhaust all single-bit flips of the specific fixtures, not every possible multi-bit corruption of all file sizes. Fault injection covers the writer interface, and the existing suite exercises process termination; it does not simulate every hardware power-loss or filesystem failure. No line/branch coverage percentage is claimed. Performance varies by machine; benchmarks are not timing gates in CI.

## 1.3 through 2.0

- tests/database_api.rs checks reusable lookup indexes across writers, clones,
  duplicate keys, range ordering, checkpoints and typed value replacement.
- tests/journal.rs tests cuts at every byte of a batch, complete frame corruption,
  compatibility, concurrent writers, streaming checkpoints, resource limits,
  cache retention, inspection and repair. The journal unit test injects
  short writes throughout a frame.
- tests/paged.rs covers page sizes, cache eviction, randomized operations
  against BTreeMap, multilevel tree splits and collapse, allocation reuse,
  overflow chains, read-only and failed writes, mixed batches, migration,
  root-slot damage and forced termination of a writer subprocess.
- Run the [separate comparison](comparison/README.md) with current stable
  Rust. This optional package uses SQLite and redb outside the library.

A writer process being killed leaves the OS and drive running. The suite
does not prove that storage honors barriers under sudden hardware power loss.
