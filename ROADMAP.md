# Takyonic — Development Roadmap (`ROADMAP.md`)

This document outlines the development phases, technical milestones, and acceptance criteria to take the **Takyonic** database engine from initial scaffolding to production readiness.

---

## Phase 1: Core Data Model and Zero-Copy Format (`takyonic-core`)
**Goal:** Implement fundamental data types, arena memory management, and the zero-copy binary layout with zero external dependencies.

* [x] Initialize the Cargo workspace and enforce `#![forbid(unsafe_code)]` globally.
* [x] Design core data types (`Value`, `RecordId`, `Vector`, `Timestamp`).
* [x] Implement the zero-copy binary record encoder and reader (`RecordEncoder` / `RecordView`) with field offset tables.
* [x] Implement the query-scoped `QueryArena` allocator.
* [x] **Acceptance Criterion:** Serialize and field-read 1 million records with zero heap cloning and 100% passing round-trip byte tests.

---

## Phase 2: TakyonKV Storage and MVCC Engine (`takyonic-storage`)
**Goal:** Build a crash-recoverable, high-throughput LSM storage engine with concurrent MVCC transactions.

* [x] Implement a CRC32-checksummed, sequential, crash-recoverable WAL writer and reader.
* [x] Implement the in-memory lock-friendly `MemTable` backed by an Adaptive Radix Tree (ART).
* [x] Implement the `SSTable` writer and reader with block-level `min/max` Zone-Map metadata.
* [x] Build the background `Leveled Compaction` worker.
* [x] Implement the monotonic timestamp MVCC transaction manager (`Snapshot Isolation` and write-write conflict detection).
* [x] **Acceptance Criterion:** Demonstrate zero data loss and full ACID consistency under Deterministic Simulation Testing (simulated process crashes and randomized I/O delays).

---

## Phase 3: TQL Parser, Cost-Based Optimizer, and Bytecode VM (`takyonic-query`)
**Goal:** Deliver an intelligent query engine capable of executing SQL analytics and graph traversals via TQL.

* [x] Finalize the TQL syntax specification (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `RELATE`, `DEFINE TABLE`).
* [x] Build the arena-allocated Pratt Parser and AST validator.
* [x] Implement background table statistics collection (HyperLogLog cardinality and equi-depth histograms).
* [x] Implement the Hybrid Cost-Based Optimizer (CBO) to choose between point lookups, graph prefix scans, and Zone-Map block scans.
* [x] Implement the register-based Bytecode VM and vectorized filter operators.
* [x] **Acceptance Criterion:** Verify that analytical range filters leverage Zone-Map block pruning to reduce disk I/O by >80% on clustered datasets.

---

## Phase 4: Unified Multi-Model Indexing (`takyonic-index`)
**Goal:** Unify secondary indexes, graph edges, vector search, and full-text search under a single atomic transaction boundary.

* [x] Integrate secondary and composite `UNIQUE` indexes with the MVCC layer.
* [x] Implement bidirectional (`->` and `<-`) graph edge indexes and multi-hop traversal operators.
* [x] Build the native HNSW vector index (Cosine, Euclidean, and Dot-Product metrics with scalar pre-filtering).
* [x] Implement the native inverted index and BM25 full-text search scorer.
* [x] **Acceptance Criterion:** Execute a single atomic TQL query combining a graph traversal, scalar filter, and vector similarity search consistently.

---

## Phase 5: Embedded API, Network Protocols, and Distributed Clustering (`takyonic-net`)
**Goal:** Expose Takyonic both as an embedded Rust library and as a horizontally scalable distributed server.

* [x] Deliver the ergonomic Rust embedded API (`Takyonic::open`, transaction closures, parameterized queries).
* [x] Build the Thread-per-Core asynchronous TCP server and zero-copy binary wire protocol.
* [x] Implement the PostgreSQL wire protocol compatibility layer for existing SQL drivers and BI tools.
* [x] Implement real-time streaming subscriptions (`LIVE SELECT`).
* [x] Integrate Raft consensus to shard key ranges across nodes for horizontal scaling and high availability.
* [x] **Acceptance Criterion:** Demonstrate automated failover and linear read/write throughput scaling across a multi-node cluster.

### Durability & cluster-compaction hardening

* [x] WAL group commit with `Mutex`/`Condvar` leader-follower batching, configurable coalescing, and atomic FCW across a batch.
* [x] Deterministic crash recovery of valid prefixes inside torn group-commit batches.
* [x] CRC32-verified state-machine snapshot export/restore covering `_sys/` and `_idx/` keys without a node restart.
* [x] Raft log compaction and chunked `InstallSnapshot` over both TCP and simulated transports, including lossy/partitioned catch-up.

---

## Benchmarking and reproducible stress testing (`takyonic-bench`)

**Goal:** pure-`std`, deterministic performance measurement of every critical path without third-party crates.

* [x] Workspace leaf crate depending only on `std` plus local Takyonic crates; `SplitMix64` / `Xoshiro256**` PRNG with Zipfian, synthetic-text, and unit-vector generators.
* [x] Nanosecond `LatencyStats` recorder with `min`/`mean`/`p50`/`p95`/`p99`/`p99.9`/`max`, throughput, `black_box` guards, ASCII/Markdown tables, and JSON output.
* [x] Suite `wal`: 1/4/8/16 concurrent writers comparing immediate commits with group-commit batching; tx/s, MB/s, commit percentiles, and exact `GroupCommitStats` coalescing ratios.
* [x] Suite `mvcc`: mixed snapshot reads/updates under uniform and Zipfian hot-key distributions with concurrent `flush()`/`compact()`, conflict retries, and Bloom/zone-map skip rates.
* [x] Suite `hnsw`: 128-D clustered datasets, exact top-k ground truth, insert QPS, unfiltered Recall@10 at `ef_search` 16/64/128, and 10%/50% scalar-prefiltered Recall@10/QPS.
* [x] Suite `fts-tql`: Zipfian corpus, BM25 build/search throughput, and end-to-end TQL `PointGet`, `SecondaryIndexScan`, and multi-hop `RELATE` traversal.
* [x] Suite `timeseries`: chronologically flushed telemetry, narrow-window Zone-Map pruning, `TIME_BUCKET` rollups, and columnar window functions with QPS/p50/p95/p99 and domain counters.
* [x] Unit/integration tests for percentile accuracy, PRNG/Zipfian/vector invariants, ground-truth recall, and `--quick` execution of all five suites; zero third-party dependencies retained.

### Release-benchmark-driven throughput optimizations

* [x] WAL group commit wakes its leader with `Condvar::notify_one` the moment `max_txns`/`max_bytes` is reached; default delay tuned to 200 us with yield-spin for sub-millisecond windows (no OS timer quantum stall).
* [x] `MetadataCache` (RwLock + atomic schema epoch) serves catalog/index/statistics metadata from memory; DDL and statistics commits invalidate atomically, verified with fill/hit counters.
* [x] Bounded LRU `(sstable_id, block_offset)` block cache inside `StorageEngine` removes repeated positioned reads during MVCC scans, HNSW hydration, and BM25 queries.
* [x] Eight-lane unrolled HNSW `l2`/`cosine`/`inner_product` kernels under `#![forbid(unsafe_code)]`, with naive-equivalence tests across 1..128 dimensions.
* [x] Before/after release benchmark comparison covering WAL coalesced throughput, MVCC p99, HNSW QPS, and TQL `PointGet`/`SecondaryIndexScan`/`RELATE` latency.

### Sub-millisecond TQL hot-path optimizations

* [x] `Transaction::get_with` borrowed lookups from MemTable bytes and block-cache `ValueSlice`s; bounded prefix/range scans push `[start, end)` into storage and stop at the upper bound.
* [x] Adaptive single-writer group-commit fast path skips the 200 us window when `active_writers <= 1`.
* [x] Inline FTS `doc_len`, epoch/MVCC-watermark posting cache with atomic invalidation, and upper-bound top-k score pruning.
* [x] Covering `IndexOnlyScan` selected by the CBO and executed from decoded index tuple keys + `RecordId`; non-covered plans use zero-copy `get_with` field projection.
* [x] HashSet frontier deduplication and adjacency-key peer decoding for multi-hop `RELATE`, with no intermediate row fetches.
* [x] Tests for `IndexOnlyScan` EXPLAIN selection, FTS cache invalidation under concurrent updates/deletes, diamond graph deduplication, and borrowed lookups; release benchmark reports sub-millisecond p50 for BM25, secondary scans, and `RELATE`.

### PostgreSQL extended query protocol

* [x] First-class TQL `$1..$n` parameter expressions across projections, predicates, `LIMIT`/`OFFSET`, DML, vector and FTS predicates, with structured `$0`/range errors and arena binding.
* [x] Frontend `Parse`/`Bind`/`Describe`/`Execute`/`Close`/`Flush`/`Sync` decoding and backend `ParseComplete`/`BindComplete`/`ParameterDescription`/`NoData`/`PortalSuspended`/`CloseComplete` encoding.
* [x] Per-connection statement/portal maps with unnamed overwrite, duplicate-name rejection, text/binary OID mapping, NULL parameters, and inferred OID `0` values.
* [x] `max_rows` portal cursors with incremental `DataRow` streaming, `PortalSuspended`, and final `CommandComplete`.
* [x] Pipelined error recovery: discard messages after a failed extended message until `Sync`, then emit `ReadyForQuery`.
* [x] Unit and TCP integration tests for pipelined parameters/NULL/inferred OIDs, named-statement reuse, binary formats, pagination, and error recovery.

### Time-series and analytic window queries

* [x] `TIME_BUCKET(interval, ts [, origin])` in the lexer/arena AST/Pratt parser with human-readable intervals, `$n` widths/origins, and exact `div_euclid` floor alignment for pre-epoch timestamps.
* [x] `PhysicalPlan::Window` with `ROW_NUMBER`, `RANK`, `DENSE_RANK`, and windowed `SUM`/`AVG`/`COUNT`/`MIN`/`MAX` over `PARTITION BY`/`ORDER BY` and `ROWS BETWEEN` frames; executed by `Op::WindowEval` in one pass per partition.
* [x] CBO timestamp bound pushdown with `ts_bound=[...]` EXPLAIN annotations and Zone-Map-friendly `BoundedRangeScan`/`SecondaryIndexScan`.
* [x] Structured rejection of window functions in `WHERE` and `GROUP BY`; `GROUP BY`/`ORDER BY` expression aliases; deterministic total value ordering.
* [x] Unit and TCP integration tests for bucket alignment, downsampling, rank ties/NULL order, whole/running/sliding frames, EXPLAIN pushdown, and Simple + Extended PostgreSQL wire execution.

### Backup/restore and WAL hysteresis

* [x] Adaptive group-commit hysteresis via `concurrency_streak`: multi-transaction batches replenish the window, single flushes drain it, so transient dips do not flush small batches while lone writers stay sub-millisecond.
* [x] TQL `BACKUP [DATABASE] TO` / `RESTORE [DATABASE] FROM` with string-literal and `$n` paths, atomic temp-file + `sync_all` + `rename` exports, and structured backup/restore errors.
* [x] Snapshot restore validates `TKSNAPV1` magic and CRC32 before installation, then atomically bumps metadata and FTS cache epochs.
* [x] `Takyonic::backup_to`/`restore_from` and CLI `--backup`/`--restore` flags compatible with `--data-dir`/`--exec`.
* [x] Tests for hysteresis latency/batch recovery, full backup/restore across secondary/graph/FTS/HNSW indexes with cache invalidation, truncated/CRC-corrupt rejection, and CLI subprocess round-trips.

### Opt-in SIMD distance kernels

* [x] `simd = []` feature in `takyonic-index` with forwarding features in `takyonic-query`, `takyonic-net`, and `takyonic-bench`; default builds remain `#![forbid(unsafe_code)]`.
* [x] All `std::arch` intrinsics isolated in one internal module with narrow allows and `// SAFETY:` documentation; runtime `OnceLock` dispatch selects AVX-512F, AVX2+FMA, NEON, or safe scalar fallback.
* [x] Unaligned loads for arbitrary `&[f32]` slices, scalar tail handling, and `active_simd_backend()` reported by the HNSW benchmark.
* [x] Numerical-equivalence and Recall@10 parity tests across 1..1536 dimensions, unaligned subslices, and zero vectors; default and `simd` builds both pass check/clippy/tests with zero warnings.

### Time-series benchmark suite

* [x] `takyonic-bench/src/bench_timeseries.rs`: deterministic chronological telemetry (4,096 rows / 16 devices full, 512 / 8 quick) ingested in chunks with an SSTable flush per chunk.
* [x] Narrow time-window scan case reporting QPS, p50/p95/p99, `zone_skip_pct`, pruned/read blocks, and block-cache hits.
* [x] `TIME_BUCKET('1 minute', ts)` downsampling over a 10% slice and full history with `rows_per_sec` and latency/QPS.
* [x] Analytic window cases: `ROW_NUMBER`/`RANK`/`DENSE_RANK`, running `SUM`, and `ROWS BETWEEN 4 PRECEDING AND CURRENT ROW` moving `AVG`, with partition/row counters.
* [x] Suite registered as `timeseries` for `--filter` and full runs, with `--quick` integration test asserting measurable Zone-Map skipping; README documents the new CLI example.

### Resident SSTable block index

* [x] SSTable open reads only header/Bloom/index/footer, decodes the CRC-protected block index once into an immutable `Arc<[BlockMeta]>` with a min-key-sorted order; data blocks never enter `BlockCache` during open.
* [x] Point and bounded scans use binary search over resident Zone-Map bounds (key and `min_ts..=max_ts`) before any cache probe or disk read.
* [x] `ScanStats` distinguishes in-memory `blocks_pruned` from actual `blocks_cached` hits and `blocks_read` disk reads; pruned blocks cause zero cache misses.
* [x] Storage tests verify cache-free index loading and out-of-range key/timestamp pruning with `blocks_read == 0`; benchmark reports `probe_cache_misses=0` for fully pruned narrow windows.

### Zero-dependency SSTable block compression

* [x] `takyonic-storage/src/compress.rs`: safe single-pass LZ4-style encoder with an 8,192-slot 4-byte hash table, 64 KiB backward window, `MIN_MATCH = 4`, token/literal/offset emission, and extended-length runs under `#![forbid(unsafe_code)]`.
* [x] Automatic incompressibility fallback: framed compressed blocks must save at least 12.5% or the block is stored with `CompressionCodec::None`, so high-entropy and tiny blocks never expand on disk.
* [x] Hardened decoder: bounds-checked tokens/literals, zero/out-of-range offsets rejected, overlapping RLE copy expanded safely, `MAX_BLOCK_BYTES = 16 MiB` cap, trailing-byte and length validation; malformed input returns `StorageError::Corruption`.
* [x] CRC-protected block framing (`codec: u8`, `uncompressed_len: u32`, payload, `crc32: u32`) validated before decompression; only decompressed bytes enter `BlockCache`, so hot cache hits pay no decompression cost.
* [x] `StorageConfig { compression }` with `Lz4Fast` default, applied on flush and compaction; reopen, multi-level compaction, and `TKSNAPV1` snapshot export/restore verified with and without compression.
* [x] `SsTableStats` / `StorageStats` telemetry persisted in the block index; `mvcc` and `timeseries` benchmarks report `compression_ratio` and `disk_bytes`.
* [x] Unit tests cover empty/tiny/repetitive/RLE/incompressible payloads and adversarial streams/frames; integration tests cover flush, reopen, `get_with`, `range_scan`, compaction, snapshots, and corrupted-frame rejection.

### Vectorized analytical batch execution

* [x] `takyonic-query/src/vector.rs`: `VECTOR_BATCH_SIZE = 128`, typed `ColumnVec` primitives (Int64/Float64/Timestamp/Bool/Decimal/String/Mixed), `[u64; 2]` NULL bitmaps with overflow words, `SelectionVector` (`Vec<u16>`), and `VectorBatch::reset()` that reuses heap capacity across chunks.
* [x] Late-materialized batch decode from `RowView` into only the columns referenced by `WHERE`/`GROUP BY`/`OVER`/`SELECT`; vectorized predicates including pushed-down timestamp bounds, primitive comparisons, `AND`/`OR`/`NOT`.
* [x] `VectorTimeBucketAgg` selected by the CBO for `TIME_BUCKET` grouping: exact `div_euclid` buckets over contiguous `&[i64]` slices plus typed `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` accumulators without per-row `Value` boxing.
* [x] `Op::VectorBatchScan` / `Op::VectorTimeBucketAgg` / `Op::VectorWindowEval` bytecode ops and VM delegation; row-oriented VM retained for OLTP, DML, joins, index scans, and unsupported expressions.
* [x] `VectorWindowEvaluator` accumulates table-level `ColumnVec` buffers, coalesces specs sharing `(partition_by, order_by)` into one `Vec<u32>` sort permutation, and evaluates ranking, running, peer-group, and sliding `ROWS BETWEEN` frames over typed slices.
* [x] Parity tests compare row-oriented and vectorized output across 0/1/127/128/129/1024 rows, sparse NULLs, negative pre-epoch timestamps, shared/distinct `OVER` clauses, and timestamp-bounded scans; unit tests verify sort coalescing.

### Unified release and SIMD benchmark verification

* [x] `cargo check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace` pass with exit 0 in **both** default and `--features simd` configurations (240 and 241 tests after Wave 1); `cargo tree --workspace` lists only the six local crates.
* [x] Full five-suite pass executed under `--release` and under `--release --features simd` on AMD Ryzen 9 9950X (16c/32t), Windows 11 Pro, rustc 1.99.1; unified `default / SIMD` tables published in `README.md` and `ARCHITECTURE.md`.
* [x] SIMD runtime dispatch selected `avx512f` (default build `scalar`); HNSW unfiltered top-10 p50 improves 27–28% at ef 16/64/128 with `recall@10=1.000`, filtered p50 improves 17–18%, insert p50 improves 9.6%. Other suites remain within run-to-run variance.
* [x] Verified configuration recorded alongside the tables: `GroupCommitConfig::default()` (200 µs window), `CompressionCodec::Lz4Fast`, 16 MiB / 256-entry decompressed-block LRU cache, resident Zone-Map-first block index, and 128-row vectorized analytical execution; the working tree contains no generated data directories.

### Deterministic mutation and decoder boundary hardening

* [x] `takyonic-core/src/mutation.rs`: pure-`std` `SplitMix64` / `Xoshiro256StarStar` harness with truncation, bit/byte flips, insert/delete/splice, 10 boundary integers, and adversarial patterns; seeds replay identically under `cargo test`.
* [x] `RecordView`: 5,120 mutations plus explicit operator sweeps over header, offset table, padding, UTF-8, unaligned slices, and all typed accessors — no library panic found.
* [x] Storage: 5,632 mutations over CRC-protected compressed frames, LZ4 token streams, WAL frames, `TKSNAPV1` images, and SSTable footers/indexes; snapshot and block-index entry counts are capped against remaining bytes before `Vec::with_capacity`.
* [x] TQL: 5,120 mutations over CREATE/INSERT/SELECT/UPDATE/DELETE/RELATE/TIME_BUCKET/OVER/BACKUP/RESTORE with `MAX_PARSE_DEPTH = 64`, extreme literals, and malformed `$0`/large parameter indices; deep nesting returns `QueryError::Syntax`.
* [x] `TKYN`: 3,072 mutations over handshake/query/execute/result/error frames; `MAX_TKYN_FRAME_BYTES` and result-set count caps prevent oversized pre-allocation.
* [x] PostgreSQL v3: 5,120 mutations over `Q`/`P`/`B`/`D`/`E`/`C`/`H`/`S` via the public `decode_frontend_message`, plus socket-level startup/SSLRequest hostile-length tests; `MAX_PG_MESSAGE_BYTES` caps declared lengths before read-buffer allocation.
* [x] Both default and `--features simd` configurations pass check, clippy `-D warnings`, and tests (240 / 241 cases after Wave 1); zero third-party crates and no `.unwrap()`/`.expect()` in library code.

### PostgreSQL driver and ORM compatibility

* [x] Virtual `pg_catalog.pg_namespace`, `pg_type`, `pg_class`, `pg_attribute`, `pg_index` plus `information_schema.tables`/`columns`, synthesised from the live `Catalog`/`StatsStore` via `ScanPlan::VirtualRows` with schema-qualified and implicit `public` search-path resolution.
* [x] Postfix `::type` cast operator (`text`, `int2/4/8`, `float4/8`, `bool`, `numeric`, `timestamp`, `regclass`, `regtype`) through lexer, AST, Pratt parser, planner, `Op::EvalCast`, and VM with `apply_cast`.
* [x] Handshake functions `version()`, `current_database()`, `current_schema()`, `current_user()` as `Op::EvalSystem`; `SELECT` without `FROM` materialises one synthetic row.
* [x] `SET [SESSION|LOCAL] name TO value`, `SET NAMES charset`, and `SHOW name` planned as `SystemSet`/`SystemShow` with per-connection pgwire session overrides and built-in defaults.
* [x] `INSERT`/`UPDATE`/`DELETE ... RETURNING` with `*`, column lists, aliases, and computed expressions via read-only companion selects; Simple Query and Extended Query emit `RowDescription` + `DataRow`s with `INSERT 0 n`/`UPDATE n`/`DELETE n` tags.
* [x] Unit tests for catalog introspection, casts, handshake functions, `SET`/`SHOW`, and `RETURNING`; TCP pgwire tests for Simple and Extended Query compatibility flows.

### Relational joins, CTEs, and UPSERT

* [x] `JOIN` / `INNER JOIN` / `LEFT [OUTER] JOIN` with `ON` predicates, table aliases, qualified columns, hash equi-joins and nested-loop non-equi joins, NULL-padded unmatched left rows, and NULL-key non-matching; works over persisted tables and `pg_catalog` / `information_schema` virtual rows.
* [x] `WITH` CTEs with optional column aliases, declaration-order materialisation, visibility to later CTEs and the main query, and CTE-to-table joins.
* [x] `INSERT ... ON CONFLICT (cols) DO NOTHING | DO UPDATE SET ... [WHERE ...]` with `EXCLUDED.*`, target validation against `id`/UNIQUE indexes, MVCC-safe in-place updates with index maintenance, and `RETURNING`.
* [x] Unit tests for joins (including ORM-style catalog joins), CTEs, and UPSERT; TCP pgwire tests over Simple and Extended Query protocols.

### Pre-`1.0.0` PostgreSQL compatibility test waves

The earlier "release readiness" checklist below is retained only as **Wave 0**
(baseline hygiene). It is explicitly **not** a `1.0.0` sign-off: the crate
manifests already carry `1.0.0`, but final release sign-off is gated on the
PostgreSQL compatibility corpus passing in full. Waves 1–4 are complete and the
`v1.0.0` readiness checklist below is closed.

#### Wave 0 — baseline hygiene (complete, not a release sign-off)

* [x] All six crates declare version `1.0.0`; `version()` and the pgwire `server_version` ParameterStatus derive from `env!("CARGO_PKG_VERSION")` (`PostgreSQL 16.0 (Takyonic 1.0.0)`, `takyonic-1.0.0`).
* [x] Ambiguous unqualified join columns return `QueryError::Semantic`; qualified/single-source columns still resolve normally. Simple Query splits semicolon-delimited statements while respecting quoted literals and emits one `ReadyForQuery`.
* [x] `takyonic` and `takyonic-bench` expose `-V`/`--version` and polished `-h`/`--help` with examples; unknown flags exit non-zero. Subprocess tests cover both binaries.
* [x] Six-crate audit: `#![forbid(unsafe_code)]` on default builds (`cfg_attr(not(feature = "simd"), forbid(...))` in `takyonic-index`), zero library `.unwrap()`/`.expect()`, complete public `missing_docs` coverage; README, Architecture, and Roadmap synchronized for `v1.0.0` with current test counts and benchmark tables.

#### Wave 1 — `.slt` corpus and core SQL / transaction semantics (complete)

* [x] Pure-`std` sqllogictest runner (`takyonic-net/tests/slt_harness.rs`) with a zero-dependency `.slt` parser/executor over the live pgwire v3 endpoint: `statement ok`, `statement error`, `query <types> [rowsort|valuesort|nosort]` with `----` blocks, `skipif` / `onlyif`, `#` comments, `NULL` formatting, and file/line/SQL/expected-vs-actual diagnostics.
* [x] Four compatibility files under `takyonic-net/tests/slt/`: types & arithmetic, predicates & three-valued logic, joins/aggregates/HAVING/windows/CTEs, and transactions/DML/UPSERT/RETURNING/TRUNCATE. All **110 assertions per mode** pass in both Simple Query and Extended Query modes (220 replayed assertions total).
* [x] Explicit session transactions (`BEGIN [TRANSACTION]`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`) keep one MVCC transaction open across statements on the same connection; `ReadyForQuery` reports `I` / `T` / `E`, errors move an open transaction to `E` until `ROLLBACK`, and a client disconnect explicitly rolls back buffered writes.
* [x] Core SQL expressions: `CASE`, `COALESCE`, `NULLIF`, `[NOT] BETWEEN`, `[NOT] IN`, `[NOT] LIKE` / `ILIKE ... ESCAPE`, `IS [NOT] NULL`, `||`, plus `ABS`, `ROUND`, `FLOOR`, `CEIL`, `LOWER`, `UPPER`, `LENGTH`/`CHAR_LENGTH`, `TRIM`, `SUBSTRING`; SQL three-valued `AND`/`OR`/`NOT` and NULL-propagating comparisons/arithmetic.
* [x] DDL ergonomics: `IF NOT EXISTS` / `IF EXISTS` on `CREATE`/`DROP TABLE` and `CREATE`/`DROP INDEX`, and `TRUNCATE [TABLE] <name>`; `INNER JOIN` keyword accepted alongside `JOIN`; own-write tombstones in `Transaction::prefix_scan`/`range_scan` now hide committed versions inside a session transaction.
* [x] Verification: `cargo check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` (240 / 241 cases in default / `simd`) and `cargo tree --workspace` (zero third-party crates) pass in both configurations.

#### Wave 2 — subqueries, DISTINCT, set operations and ALTER TABLE (complete)

* [x] Arena AST/parser support for scalar `(SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and derived `FROM`/`JOIN (SELECT ...) [AS] alias`; nested subqueries share the `MAX_PARSE_DEPTH = 64` cap.
* [x] VM executes correlated subqueries against a nested compiled program with the enclosing row/alias; scalar subqueries return `NULL` for zero rows, the single value for one row, and a structured semantic error for more than one row; `IN`/`NOT IN` implement SQL three-valued logic with `NULL` candidates.
* [x] `SELECT DISTINCT` deduplicates projected rows with `NULL == NULL` before `OFFSET`/`LIMIT`; `COUNT`/`SUM`/`AVG(DISTINCT ...)` deduplicate non-null inputs per group; `ORDER BY` accepts 1-based ordinals with range validation and `NULLS FIRST`/`LAST` (PostgreSQL defaults: ASC last, DESC first).
* [x] `UNION`/`INTERSECT`/`EXCEPT` with optional `ALL`, `INTERSECT` precedence over `UNION`/`EXCEPT`, column-count validation, multiset/set semantics, and combined `ORDER BY`/`LIMIT`/`OFFSET`.
* [x] `ALTER TABLE` `ADD COLUMN [IF NOT EXISTS] ... [DEFAULT literal]`, `DROP COLUMN [IF EXISTS]`, `RENAME COLUMN`, `RENAME TO`; schema metadata persists in `Catalog`, lazy defaults live under `_sys/catalog/default/` so historical SSTables are untouched, index-referencing drops and `NOT NULL` without `DEFAULT` are rejected, and virtual catalogs reflect changes immediately after cache invalidation.
* [x] Two new `.slt` files (`05_subqueries_distinct_sets.slt`, `06_alter_and_ordering.slt`) with **49 new assertions per mode** (159 total corpus assertions per mode) passing in both Simple and Extended Query.

#### Wave 3 — transaction modes, SQLSTATEs and concurrent Hermitage (complete)

* [x] `BEGIN|START TRANSACTION` parses `ISOLATION LEVEL {READ UNCOMMITTED|READ COMMITTED|REPEATABLE READ|SERIALIZABLE}` and `READ ONLY|READ WRITE` in any order; `SET [SESSION CHARACTERISTICS AS] TRANSACTION ...` sets current/session defaults. All four levels map to the same MVCC snapshot-isolation engine and `SHOW transaction_isolation` reports the active level (default `repeatable read`).
* [x] Mutating statements in a `READ ONLY` transaction are rejected before execution with PostgreSQL SQLSTATE `25006` and move the connection to failed-transaction status (`E`) until `ROLLBACK`. MVCC write-write conflicts map to `40001` (`serialization_failure`) on both Simple and Extended Query, so standard driver retry loops detect them.
* [x] `takyonic-net/tests/hermitage.rs`: pure-`std`, `Barrier`-synchronized multi-client pgwire suite (Simple + Extended Query) verifying G0 dirty-write isolation, G1 dirty/aborted read prevention, P2 repeatable read, P3 phantom prevention, P4 lost-update `40001`, G2-item write skew permitted under Snapshot Isolation, and an 8-thread account-transfer stress test with retry-on-`40001` conserving total balance.
* [x] SLT corpus extended with transaction-mode and `SHOW transaction_isolation` assertions: 171 assertions per mode in both wire modes.

#### Wave 4 — exhaustive corpus, vectorized parity and `v1.0.0` sign-off (complete)

* [x] Four new `.slt` files (`07_random_expressions_and_boundaries.slt`, `08_multi_joins_ctes_and_catalogs.slt`, `09_windows_timebucket_and_parity.slt`, `10_subqueries_sets_and_dml_stress.slt`) bring the corpus to **522 assertions per wire mode** (1,044 Simple + Extended replays). They cover 3VL truth tables, nested expressions and boundary literals, multi-way/self/non-equi joins with catalogs and CTEs, windows and `TIME_BUCKET` across 0/1/127/128/129/300 rows, and subquery/set/DML/UPSERT/ALTER stress.
* [x] `slt_harness.rs` replays the analytical file against both `QueryEngine::with_vectorization(true)` and `(false)` in Simple and Extended Query modes (77 × 4 parity replays), asserting byte-identical wire rows. `Takyonic::with_vectorization` exposes the executor switch over `pgwire`.
* [x] Root-cause library fixes found by the new corpus: atomic `i64::MIN` parsing, cast errors propagated instead of swallowed in the VM, chained-join row materialisation, timestamp-bound pushdown restricted to the `ts` field, multi-key outer `ORDER BY` for window plans, `NULLS FIRST|LAST` inside `OVER (...)`, `COUNT(*) OVER ()` in both executors, `ON CONFLICT ... RETURNING *` excluding `excluded.*`, and schema rename/drop rewriting historical records.
* [x] `v1.0.0` sign-off: `cargo check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace` pass in default and `simd` configurations; `cargo tree --workspace` lists only the six local crates with zero third-party dependencies; no stray test artifacts remain in the workspace root.

#### Compatibility summary (all waves complete)

| Wave | Coverage | Assertions / mode |
| :--- | :--- | ---: |
| 0 | Baseline hygiene, versions, CLI, six-crate audit | — |
| 1 | Expressions, 3VL, transactions, DDL ergonomics | 171 |
| 2 | Subqueries, DISTINCT, set operations, ALTER TABLE | +49 |
| 3 | Isolation levels, SQLSTATEs, Hermitage concurrency, SHOW | +12 |
| 4 | Boundaries, multi-joins, windows/parity, DML stress | +351 |
| **Total** | **Simple + Extended Query, vectorized + row VM parity** | **522** |

### Real-client verification (included in the re-pointed `v1.0.0` tag)

The fixes from `d9b3b48` are part of the released `v1.0.0` tree; the annotated
tag points at the tip of `main`.

* [x] Live release server (`--features simd`) exercised with real external
  clients on non-default ports: `psql (PostgreSQL) 17.12` passed **15/15**
  Simple Query checks (identity, `SHOW`, `SET client_encoding`, catalog joins,
  `information_schema.columns`, rollback/commit, UPSERT `RETURNING`,
  `EXPLAIN TIME_BUCKET`, window queries) and `psycopg 3.3.9` with bundled
  libpq passed **14/14** Extended Query checks (parameterized UPSERT
  `RETURNING`, SQLSTATE `25006`, CTE + `TIME_BUCKET` analytics, concurrent
  `40001` serialization failure).
* [x] `pgwire.rs` answers `SSLRequest` (80877103) and `GSSENCRequest`
  (80877104) with a single bare `N` byte — standard libpq plain-text
  negotiation — instead of an `ErrorResponse`.
* [x] Text-format OID `1114` (`timestamp`) / `1184` (`timestamptz`) parameters
  parse PostgreSQL / ISO-8601 calendar text with timezone offsets and
  fractional seconds; binary microseconds and legacy raw nanoseconds remain
  supported.
* [x] `EXPLAIN` emits a standard `QUERY PLAN` row set (`RowDescription` +
  `DataRow`) so driver `fetchall()` calls succeed.
* [x] `GROUP BY`/`HAVING` execute over CTEs, derived tables and virtual catalog
  scans; hidden `PARTITION BY`/`ORDER BY` window keys are decoded and dropped
  before projection via `Op::ProjectOutput`, preserving row/vectorized parity.
* [x] `collect_bounded` retains committed tombstones during version resolution
  so `DELETE`/`TRUNCATE` rows cannot reappear from earlier SSTable levels.
* [x] SQLAlchemy 2.1.10 + psycopg 3.3.9 verified over
  `postgresql+psycopg://` with **16/16** checks: declarative `create_all`,
  `inspect()` schema/table/column/PK/index reflection, `MetaData.reflect`,
  unit-of-work CRUD with rollback, ORM joins/aggregates/windows, and PostgreSQL
  dialect UPSERT `RETURNING`. Supporting fixes: ORM-style DDL types and table
  constraints, `CAST(... AS ...)`, `ANY (ARRAY[...])`, `IS TRUE`, quoted aliases,
  multi-word `SHOW`, savepoint/`DEALLOCATE` commands, more virtual `pg_catalog`
  relations/helper functions, value-independent `Parse`, canonical integer
  conflict keys, and typed result OIDs.
* [x] Regression tests added for each fix. Final verification in both default
  and `simd` configurations: `cargo check --workspace`, `cargo clippy
  --workspace --all-targets -- -D warnings`, and `cargo tree --workspace` exit
  `0`; `cargo test --workspace` reports **291 passed** (default) and
  **292 passed** (`--features simd`).

### v1.1 production wire protocols (complete)

* [x] Pure-`std` RFC 6234 SHA-256, RFC 2104 HMAC-SHA-256, RFC 2898
  PBKDF2-HMAC-SHA-256 (4,096 iterations), RFC 4648 Base64 and constant-time
  comparison in `takyonic-net/src/auth.rs` — zero third-party crates, no
  `unsafe`. Nonces mix `/dev/urandom`, `RandomState`, clocks, thread ID and an
  atomic counter through SHA-256.
* [x] `CREATE USER|ROLE ... WITH PASSWORD` / `ALTER USER|ROLE ...` store only
  `ScramVerifier { salt, iterations, stored_key, server_key }` under
  `_sys/auth/users/{username}`; plaintext passwords are never persisted.
* [x] `--auth <trust|scram-sha-256>` (default `trust`), `--password` and
  `--password-env` on the `takyonic` CLI and `PgServer::with_auth`; help text
  and CLI test updated. Full SASL handshake with SQLSTATE `28P01` for unknown
  users, malformed SASL and invalid proofs.
* [x] Parser/AST support for `COPY <table> [(cols)] FROM STDIN` and
  `COPY {<table> [(cols)] | (<query>)} TO STDOUT` with `FORMAT`, `DELIMITER`,
  `NULL`, `HEADER`, `QUOTE` and `ESCAPE`; `COPY FROM STDIN` is mutating and
  `COPY TO STDOUT` read-only, so `READ ONLY` sessions reject imports with
  SQLSTATE `25006`.
* [x] Wire streaming: `CopyInResponse` / `CopyOutResponse` / `CopyData` /
  `CopyDone` / `CopyFail`, buffered partial lines, multi-frame RFC 4180 CSV
  quoting and PostgreSQL TEXT escapes, typed insertion in one MVCC transaction
  with index maintenance, atomic rollback on `CopyFail` / bad rows / constraint
  errors, and chunked export with `COPY n` tags.
* [x] RFC vector unit tests plus six TCP tests in
  `takyonic-net/tests/v1_1_protocols.rs` (successful SCRAM login, wrong
  password, unknown user, CREATE/ALTER USER, CSV/TEXT COPY, header/delimiter/
  NULL/quote handling, multi-chunk frames, `CopyFail` and malformed-row
  rollback, COPY TO). `psql`/`psycopg` are not installed, so the optional live
  smoke check was skipped.
* [x] Default and `--features simd` build/lint/doc/test verification all exit
  `0`; `cargo tree --workspace` still lists only the six local crates.

### RIGHT and FULL OUTER JOIN

* [x] Parser and AST accept `RIGHT [OUTER] JOIN` and `FULL [OUTER] JOIN` with the same `ON` predicate rules as `INNER`/`LEFT` joins.
* [x] The VM emits unmatched right rows for `RIGHT JOIN` and unmatched rows from both sides for `FULL OUTER JOIN`, NULL-padding the missing side. Empty inputs recover declared column names so qualified projections still resolve.
* [x] Unit, PostgreSQL wire, and `.slt` coverage for unmatched right rows, both-sided `FULL` padding, and `RIGHT JOIN` against an empty left table.

### GREATEST and LEAST

* [x] Parser accepts `GREATEST(...)` and `LEAST(...)` with at least one argument, including `pg_catalog.` qualification.
* [x] Evaluation skips `NULL` arguments, returns `NULL` when every argument is `NULL`, and errors when remaining values are not comparable.
* [x] Unit, PostgreSQL wire, and `.slt` coverage for integers, mixed numeric types, strings, and all-`NULL` inputs.

### PostgreSQL string functions

* [x] Parser accepts `CONCAT`, `CONCAT_WS`, `REPLACE`, `LEFT`, `RIGHT`, `LPAD`, `RPAD`, `LTRIM`, `RTRIM`, `STRPOS`, `REVERSE`, `REPEAT`, `INITCAP`, and `SPLIT_PART`, including `pg_catalog.` qualification and `LEFT`/`RIGHT` as JOIN keywords.
* [x] `CONCAT` skips `NULL` arguments and returns an empty string when every argument is `NULL`. `CONCAT_WS` returns `NULL` when the separator is `NULL`.
* [x] `LEFT`/`RIGHT` honour negative lengths; `LPAD`/`RPAD` cycle the fill string and truncate when the target is shorter; `SPLIT_PART` accepts negative field numbers.
* [x] Unit, PostgreSQL wire, and `.slt` coverage for concatenation, replacement, padding, search, and `LEFT JOIN` remaining unambiguous.

### PostgreSQL mathematical functions

* [x] Parser accepts `MOD`, `DIV`, `POWER`/`POW`, `SQRT`, `CBRT`, `SIGN`, `TRUNC`, `LN`, `LOG`, `LOG10`, `EXP`, `PI`, `DEGREES`, `RADIANS`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, and `ATAN2`, including `pg_catalog.` qualification.
* [x] `NULL` arguments return `NULL`. Integer `MOD`/`DIV` keep integer results. `LOG(x)` is base 10 and `LOG(b, x)` is base `b`. `TRUNC(x, n)` truncates toward zero.
* [x] Domain errors reject a negative `SQRT`, a zero `MOD`/`DIV` divisor, non-positive logarithms, and inverse-trig inputs outside `[-1, 1]`.
* [x] Unit, PostgreSQL wire, and `.slt` coverage for remainder, roots, logarithms, truncation, `PI`, and trigonometric identities.