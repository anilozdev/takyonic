# Takyonic v1.0.0 — Release Notes

**Release date:** 2026-12-07 · **Git tag:** `v1.0.0`

Takyonic is a pure-Rust hybrid database engine combining a zero-copy record
format, CRC32 WAL, MVCC Snapshot Isolation, Zone-Map SSTables, a cost-based TQL
engine with a 128-row vectorized executor, unified secondary/graph/HNSW/BM25
indexes, and embedded, TCP and PostgreSQL wire access.

## Guarantees

- **Six workspace crates:** `takyonic-core`, `takyonic-storage`, `takyonic-index`,
  `takyonic-query`, `takyonic-net`, `takyonic-bench`.
- **Zero third-party dependencies:** `std` and workspace crates only;
  `cargo tree --workspace` lists exactly the six local crates.
- **Memory safety:** default builds enforce `#![forbid(unsafe_code)]`;
  the opt-in `simd` feature isolates intrinsics in one module under `deny`.
- **Deterministic errors:** no `.unwrap()` / `.expect()` in library code;
  strict `missing_docs` and `clippy::all` lints pass with `-D warnings`.
- **Verified:** `cargo check`, `cargo clippy --workspace --all-targets --
  -D warnings` and `cargo test --workspace` (250 default / 251 `simd` tests)
  exit `0` in both configurations.

## Architectural highlights

- **Storage:** 12-byte aligned `RecordView`; CRC32 WAL with adaptive group
  commit; LSM `TakyonKV` with MVCC Snapshot Isolation; resident Zone-Map-first
  SSTable block index; 16 MiB / 256-entry decompressed `BlockCache`; pure-Rust
  `CompressionCodec::Lz4Fast`; `TKSNAPV1` atomic backup/restore; lazy and
  rewriting `ALTER TABLE` schema evolution.
- **Indexing:** sort-preserving `IndexOnlyScan`; bidirectional `RELATE` graph
  edges; epoch-cached BM25; layered HNSW with scalar pre-filtering and runtime
  `avx512f` / `avx2+fma` / `neon` SIMD dispatch.
- **Query:** arena Pratt parser (`MAX_PARSE_DEPTH = 64`), CBO, 256-register
  bytecode VM, 128-row `VectorBatch`, `TIME_BUCKET`, shared-sort windows,
  joins/CTEs/subqueries/set operations/three-valued `NULL` logic, and virtual
  `pg_catalog` / `information_schema`.
- **Network:** embedded `Takyonic`, `TKYN` binary TCP, PostgreSQL v3 Simple &
  Extended Query, explicit transactions with SQLSTATE `40001`/`25006`, Raft
  with `InstallSnapshot`, and the `takyonic` CLI/REPL.

## CLI quickstart

```bash
# Embedded / REPL server with both listeners
cargo run -p takyonic-net --bin takyonic -- \
  --data-dir ./data \
  --listen 127.0.0.1:7080 \
  --pg-listen 127.0.0.1:7081

# One-shot statement
cargo run -p takyonic-net --bin takyonic -- \
  --data-dir ./data --exec "SELECT 1"

# Backup / restore
cargo run -p takyonic-net --bin takyonic -- --data-dir ./data --backup ./db.tksnap
cargo run -p takyonic-net --bin takyonic -- --data-dir ./data --restore ./db.tksnap

# Benchmarks (default and opt-in SIMD)
cargo run --release -p takyonic-bench
cargo run --release -p takyonic-bench -- --features simd --filter hnsw
cargo run --release -p takyonic-bench -- --quick --json
```

`takyonic --version` → `takyonic 1.0.0`; `takyonic-bench --version` →
`takyonic-bench 1.0.0`.

## Benchmark summary (default / `--features simd`)

Measured on AMD Ryzen 9 9950X (16c/32t), Windows 11 Pro for Workstations,
rustc 1.99.1. SIMD runtime dispatch selected `avx512f` (default: `scalar`).
Each cell is `default / SIMD`.

| Suite / case | Ops | p50 µs | Ops/s | Notes |
| :--- | ---: | ---: | ---: | :--- |
| WAL · 16 threads coalesced | 1024 | 961.2 / 903.8 | 16,382 / 17,410 | `tx_per_sync=5.31` |
| MVCC · readers uniform | 960 | 13.9 / 10.0 | 17,861 / 19,017 | zone_skip 95.3% |
| HNSW · top-10 ef=64 | 48 | 94.5 / 69.0 | 4,906 / 6,173 | recall@10 1.000 |
| FTS/TQL · BM25 top-10 | 40 | 251.8 / 253.0 | 3,968 / 3,950 | cached postings |
| Timeseries · TIME_BUCKET selective | 32 | 13,762.7 / 11,397.9 | 72.7 / 87.7 | 29,717 / 35,882 rows/s |
| Timeseries · narrow window scan | 32 | 11,972.0 / 11,992.1 | 83.5 / 83.4 | zone_skip 100%, 0 disk reads |

Full five-suite tables, configuration and scalar-vs-SIMD deltas are in
`README.md` and `Architecture.md`.

## PostgreSQL v3 compatibility matrix

| Area | Support |
| :--- | :--- |
| Wire protocol | Simple Query and Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`, portals, pipelined recovery) |
| Handshake | `PostgreSQL 16.0 (Takyonic 1.0.0)`, `takyonic-1.0.0` ParameterStatus, OIDs 16/17/20/21/23/25/700/701/1043/1114/1184/1700 |
| Transactions | `BEGIN`/`START TRANSACTION`/`COMMIT`/`ROLLBACK`, isolation levels, `READ ONLY|WRITE`, ReadyForQuery `I`/`T`/`E`, disconnect rollback |
| SQLSTATEs | `40001` serialization failure, `25006` read-only violation, `42000` generic |
| SQL | joins, CTEs, derived tables, subqueries, set operations, `DISTINCT`, window functions, `TIME_BUCKET`, three-valued logic, casts, virtual catalogs |
| DML | `RETURNING`, `ON CONFLICT DO NOTHING / DO UPDATE`, `TRUNCATE`, `ALTER TABLE` |
| Isolation | G0/G1/P2/P3/P4 prevented; G2-item permitted (Snapshot Isolation); Hermitage + 8-client transfer stress |
| `.slt` corpus | 522 assertions per wire mode (1,044 total), plus 308 vectorized-vs-row parity assertions |

See `CHANGELOG.md` for the complete capability inventory and `Roadmap.md` for
the Wave 0–4 readiness checklist.
