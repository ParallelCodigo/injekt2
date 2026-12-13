# Injekt2 verification guide

All tests use isolated temporary files or in-memory byte buffers. No real database is required. The suite has no external Rust dependencies.

## Organization

| File | Responsibility |
| --- | --- |
| tests/database.rs | Original persistence, journal compatibility, recovery, cross-process concurrency, crash/kill and transaction regressions |
| tests/windows_publication.rs | Real Windows sharing-denial reproduction, recovery after handle release, persistent failure, unchanged old snapshot and temp-file cleanup |
| tests/database_api.rs | Configurable database API, streaming scan, atomic batches, cross-API compatibility, read-only enforcement, limits, backup/restore, binary round trips and corruption boundaries |
| tests/optimizations.rs | Hash index consistency, incremental replay, staged conflicts, checksum verification |
| tests/model.rs | Eight reproducible mixed-operation sequences against an independent ordered-vector model (1,760 operations), with three independent database instances, cached lookup checks and cold reopens; opt-in extended model stress |
| tests/concurrency.rs | Eight concurrent writers, transaction counters, atomic reader observations, independent lock domains, panic recovery and conflicts |
| tests/api_contracts.rs | Logger, KnownFile, Instance, LocalFile, LocalFileCollection, Blob metadata, borrowing and error paths |
| tests/blob.rs and tests/blob_collection.rs | Borrowed slices, ordered groups, first-match semantics |
| src/storage_tests.rs | Independent CRC and wire-format fixtures, every single-bit mutation of representative complete native snapshot/frame, all torn frame boundaries, malformed checksummed payloads, 20,000 deterministic parser fuzz inputs, every split of a 2 KiB CRC input, serial/parallel equivalence, oversized records, injected write and seek failures |
| tests/perf.rs and storage benchmark | Opt-in optimized microbenchmarks |
| Rust documentation | Compiled and runnable API examples |

## Run

    cargo test --locked
    cargo test --locked --release
    cargo fmt --all -- --check

Target a specific suite, for example:

    cargo test --locked --release --test model
    cargo test --locked --release --test concurrency
    cargo test --locked --release --lib storage_tests

Extended stress (32 seeds, 1,000 steps each; not part of the default suite):

    cargo test --locked --release --test model extended_model_stress -- --ignored --nocapture

Benchmarks:

    cargo test --locked --release --test perf -- --ignored --nocapture
    cargo test --locked --release --lib benchmark_snapshot_serialization -- --ignored --nocapture

Do not run all ignored tests indiscriminately: the legacy reliability_worker is a subprocess helper, not a standalone benchmark.

## CI and limitations

The regression workflow tests Windows, Linux and macOS with stable Rust and the declared minimum Rust 1.89.0. It runs both debug and release profiles and checks formatting.

Finite tests cannot prove correctness for every possible input or interleaving. The deterministic fuzz corpus is not a substitute for ongoing coverage-guided fuzzing. The mutation tests exhaust all single-bit flips of the specific fixtures, not every possible multi-bit corruption of all file sizes. Fault injection covers the writer interface, and the existing suite exercises process termination; it does not simulate every hardware power-loss or filesystem failure. No line/branch coverage percentage is claimed. Performance varies by machine; benchmarks are not timing gates in CI.
