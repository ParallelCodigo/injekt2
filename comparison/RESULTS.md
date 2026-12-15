# 100,000-key comparison

One release-mode run on Linux x86-64, Rust 1.100.1, with 9 logical CPUs
available in a virtual environment. The following command includes all
five clients. See [the runner](README.md) for the methodology and limitations.

    ROWS=100000 READS=50000 WRITES=100 BATCH=1000 cargo run --release --locked --manifest-path comparison/Cargo.toml

| Client | Reopen + first get (ms) | Random reads/s | Update p50 (µs) | Update p99 (µs) | Live file bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| injekt2 Database (INJ2) | 63.919 | 164,581 | 72,346.2 | 109,279.8 | 15,237,548 |
| injekt2 PagedDatabase (INJ4) | 0.108 | 67,215 | 76.2 | 203.3 | 31,940,608 |
| injekt2 JournalDatabase (IJ31) | 94.246 | 195,009 | 7.3 | 26.4 | 15,342,808 |
| SQLite (rusqlite 0.44.0, bundled) | 0.220 | 317,074 | 18.9 | 105.2 | 19,107,000 |
| redb 5.0.1 | 0.072 | 535,179 | 29.9 | 71.7 | 17,829,888 |

INJ4 reduced reopen and update costs compared with INJ2, but used more file
space and delivered fewer random reads per second on this workload. Its
default 8 MiB cache held only a fraction of the data pages. IJ31 retained a
complete key index and had the lowest median update time. SQLite and redb
both handled random reads faster than the three injekt2 clients.

Reopen did not evict operating system caches. Only 100 single-key updates
were timed per engine. File sizes include sidecars while the engine was open.
Storage virtualization can dominate sync timings. These results describe one
run, without a power-loss or hardware durability test. Repeat on the intended
deployment hardware before making performance decisions.
