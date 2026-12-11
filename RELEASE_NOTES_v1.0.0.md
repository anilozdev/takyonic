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
- **Verified:** `cargo check --workspace`, `cargo clippy --workspace
  --all-targets -- -D warnings`, and `cargo test --workspace` (**291 passed**
  default / **292 passed** `--features simd`) exit `0` in both configurations.
  Real external clients were verified against the release server:
  `psql (PostgreSQL) 17.12` Simple Query **15/15**, `psycopg 3.3.9` Extended
  Query **14/14**, and SQLAlchemy 2.1.10 over `postgresql+psycopg://` **16/16**
  checks passed.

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
`README.md` and `ARCHITECTURE.md`.

## PostgreSQL v3 compatibility matrix

| Area | Support |
| :--- | :--- |
| Wire protocol | Simple Query and Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`, portals, pipelined recovery) |
| Handshake | `PostgreSQL 16.0 (Takyonic 1.0.0)`, `takyonic-1.0.0` ParameterStatus, OIDs 16/17/20/21/23/25/700/701/1043/1114/1184/1700; bare `N` reply to `SSLRequest`/`GSSENCRequest` for libpq plain-text negotiation |
| Parameters | Text-format OIDs `1114` (`timestamp`) / `1184` (`timestamptz`) accept PostgreSQL / ISO-8601 text with timezone offsets and fractional seconds |
| Transactions | `BEGIN`/`START TRANSACTION`/`COMMIT`/`ROLLBACK`, isolation levels, `READ ONLY|WRITE`, ReadyForQuery `I`/`T`/`E`, disconnect rollback |
| SQLSTATEs | `40001` serialization failure, `25006` read-only violation, `42000` generic |
| SQL | joins, CTEs, derived tables, subqueries, set operations, `DISTINCT`, window functions, `TIME_BUCKET`, three-valued logic, casts, virtual catalogs, `GROUP BY`/`HAVING` over CTEs/derived tables/virtual catalogs, hidden `OVER` keys |
| EXPLAIN | standard `QUERY PLAN` row set (`RowDescription` + `DataRow`) for driver `fetchall()` |
| DML | `RETURNING`, `ON CONFLICT DO NOTHING / DO UPDATE`, `TRUNCATE`, `ALTER TABLE` |
| Isolation | G0/G1/P2/P3/P4 prevented; G2-item permitted (Snapshot Isolation); Hermitage + 8-client transfer stress |
| `.slt` corpus | 522 assertions per wire mode (1,044 total), plus 308 vectorized-vs-row parity assertions |
| Live clients | `psql 17.12` Simple Query 15/15; `psycopg 3.3.9` Extended Query 14/14; SQLAlchemy 2.1.10 ORM 16/16 |
| ORM reflection | virtual `pg_catalog` relations and helper functions, inline PK/UNIQUE DDL, typed result OIDs, savepoint/`DEALLOCATE` commands |

## Real PostgreSQL client compatibility

The `d9b3b48` fixes are part of this tag (the annotated `v1.0.0` tag is
re-pointed to the tip of `main`). They were found by exercising a release
server with real libpq-based clients rather than the in-repo test client:

- `pgwire.rs` answers `SSLRequest` and `GSSENCRequest` with a single bare `N`
  byte, implementing standard plain-text negotiation so `psql`, `psycopg` and
  JDBC no longer abort during the SSL exchange.
- Text timestamp parameters for OIDs `1114` / `1184` parse PostgreSQL /
  ISO-8601 calendar text with timezone offsets and fractional seconds; binary
  microseconds and legacy raw nanoseconds remain supported.
- `EXPLAIN` emits a standard `QUERY PLAN` result set, so drivers can fetch the
  plan through `RowDescription` + `DataRow` instead of seeing only a command tag.
- `GROUP BY` / `HAVING` execute over CTEs, derived tables and virtual catalog
  scans. Window `PARTITION BY` / `ORDER BY` keys absent from the SELECT list
  are decoded as hidden columns and dropped by `Op::ProjectOutput` before
  projection, preserving row/vectorized parity.
- `collect_bounded` retains committed tombstones during version resolution,
  preventing deleted or truncated rows from reappearing across SSTable levels.

Verified live on non-default ports: `psql (PostgreSQL) 17.12` passed 15/15
Simple Query checks (identity, `SHOW`, `SET client_encoding`, catalog joins,
`information_schema.columns`, rollback/commit, `ON CONFLICT DO UPDATE
RETURNING`, `EXPLAIN TIME_BUCKET`, window queries); `psycopg 3.3.9` with
bundled libpq passed 14/14 Extended Query checks (parameterized UPSERT
`RETURNING`, SQLSTATE `25006`, CTE + `TIME_BUCKET` analytics, concurrent
`40001` serialization failure).

See `CHANGELOG.md` for the complete capability inventory and `ROADMAP.md` for
the Wave 0–4 readiness checklist.

---

## Additions and hardening since the first v1.0.0 tag

<!-- DRAFT-BANNER-START: delete this block (through DRAFT-BANNER-END) when v1.0.0 is re-cut. -->
> **Status: draft.** The `v1.0.0` tag and GitHub release currently point at
> `6cce5b2`. The plan is to re-cut `v1.0.0` from a later `main` commit; until
> then these items also live under `[Unreleased]` in `CHANGELOG.md`.
<!-- DRAFT-BANNER-END -->

This release supersedes the first `v1.0.0` tag (`6cce5b2`) with the protocol
additions and the concurrency, durability and protocol fixes below. The
on-disk WAL, SSTable and snapshot formats are unchanged; the only new on-disk
artifact is the `obsolete-files` journal described below.

### PostgreSQL wire protocol additions

- Pure-`std` SCRAM-SHA-256 authentication (RFC 5802 / RFC 7677) with
  hand-written SHA-256, HMAC-SHA-256, PBKDF2-HMAC-SHA-256 and Base64; only
  salted verifiers are stored under `_sys/auth/users/{username}`.
- `CREATE USER|ROLE` / `ALTER USER|ROLE ... WITH PASSWORD`; `--auth
  <trust|scram-sha-256>`, `--password` and `--password-env` on the CLI and
  `PgServer::with_auth`. Authentication failures use SQLSTATE `28P01`;
  `trust` remains the default.
- `COPY ... FROM STDIN` / `COPY ... TO STDOUT` streaming in TEXT and CSV with
  `FORMAT`, `DELIMITER`, `NULL`, `HEADER`, `QUOTE` and `ESCAPE`, atomic MVCC
  rollback on `CopyFail` or malformed rows, and SQLSTATE `25006` in
  `READ ONLY` transactions.

### Client compatibility

- SQLAlchemy 2.0 reflection and ORM SQL: SQLAlchemy-style DDL, `CAST`,
  `ANY (ARRAY[...])`, `IS TRUE/FALSE`, quoted and derived-table aliases,
  extended virtual `pg_catalog` tables and helper functions, parameter-free
  `Parse`, consistent `ON CONFLICT` key encoding and typed `RowDescription`
  OIDs.

### Correctness and durability fixes

- No lost updates under concurrent group commit: commit batches are
  serialized end to end, so commit timestamps become visible strictly in
  order.
- Read-write transactions pin their snapshot, so compaction never removes
  versions they still read.
- Flush, compaction and snapshot installation keep every committed version
  visible and durable (no rows vanishing mid-flush, no SSTable dropped by a
  concurrent compaction, installed snapshots persisted as an SSTable before
  the old state is released).
- Superseded SSTables and WAL segments are recorded in a durable
  `obsolete-files` journal before their replacement appears. If deleting them
  fails (for example on Windows while another handle holds a file open) or a
  crash interrupts the deletion, they are never loaded again and deletion is
  retried on the next flush, compaction or startup, so compacted-away
  versions and deleted rows cannot resurface after a restart. New SSTables
  are written to a temporary file and renamed into place.
- Commit batches are serialized through a fair (first-come, first-served)
  ticket lock, so isolation is preserved without starving committers: with 16
  uncoalesced committers p99 commit latency is about 5.7 ms instead of 32-48 ms
  with a plain mutex.
- Statements after an error inside a transaction block are rejected with
  SQLSTATE `25P02`, as in PostgreSQL. A failed `COMMIT` (for example
  SQLSTATE `40001`) ends the transaction block and returns the session to
  idle, also as in PostgreSQL.
- Network accept loops survive transient errors; Raft TCP frames that
  arrive after `accept` are no longer dropped.

### Verification

`cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`
(default and `--features simd`), `cargo doc` with `-D warnings`, and
`cargo test --workspace`: **291 passed** by default and **292 passed** with
`--features simd`. CI runs the full suite on Ubuntu, Windows and macOS.