# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0] - 2027-01-01

### Added

- PostgreSQL mathematical functions `MOD`, `DIV`, `POWER`/`POW`, `SQRT`,
  `CBRT`, `SIGN`, `TRUNC`, `LN`, `LOG`, `LOG10`, `EXP`, `PI`, `DEGREES`,
  `RADIANS`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, and `ATAN2`.
  `NULL` arguments return `NULL`. `MOD`/`DIV` keep integer results when both
  arguments are integers. Domain errors cover a negative `SQRT`, a zero
  `MOD`/`DIV` divisor, non-positive logarithms, and inverse trig inputs
  outside `[-1, 1]`.

## [1.2.0] - 2026-12-31

### Added

- `GREATEST` and `LEAST` return the maximum or minimum of their arguments,
  skipping `NULL`s and returning `NULL` when every argument is `NULL`.
- PostgreSQL string functions `CONCAT`, `CONCAT_WS`, `REPLACE`, `LEFT`,
  `RIGHT`, `LPAD`, `RPAD`, `LTRIM`, `RTRIM`, `STRPOS`, `REVERSE`, `REPEAT`,
  `INITCAP`, and `SPLIT_PART`. `CONCAT` skips `NULL`s; `LEFT`/`RIGHT` accept
  negative lengths; `SPLIT_PART` accepts negative field numbers.

## [1.1.0] - 2026-12-29

### Added

- `RIGHT [OUTER] JOIN` and `FULL [OUTER] JOIN` keep unmatched right rows
  (and, for `FULL`, unmatched left rows) with NULL padding on the missing
  side. Empty inputs recover declared column names so qualified
  projections still resolve.
- `llms.txt` documents the public `Transaction` savepoint APIs and UNIQUE
  `NULLS DISTINCT` / named-column `ON CONFLICT` behaviour, with runnable
  examples.

### Fixed

- UNIQUE indexes now treat NULL as distinct, matching PostgreSQL
  `NULLS DISTINCT`. Several rows may store NULL in a UNIQUE column.
  `INSERT ... ON CONFLICT` matches the named conflict columns only and
  never treats a NULL target as a conflict.
- PostgreSQL `SAVEPOINT`, `RELEASE SAVEPOINT`, and `ROLLBACK TO SAVEPOINT`
  now snapshot and restore the session write set. `ROLLBACK TO SAVEPOINT`
  clears an aborted transaction (`25P02`) so later statements can run.
- Public storage `Transaction` methods `savepoint`,
  `rollback_to_savepoint`, and `release_savepoint` restore or drop a
  named write-set snapshot.
- The `takyonic-storage` savepoint example is named `storage_savepoint` so
  `cargo build --workspace --all-targets` no longer warns about an output
  filename collision with the `takyonic-net` `savepoint` example.

## [1.0.3] - 2026-12-25

### Fixed

- `COPY ... TO STDOUT` now reads through the open PostgreSQL session
  transaction, matching `SELECT` and `COPY FROM STDIN`. Uncommitted inserts
  in a `BEGIN` block were previously invisible to `COPY TO`.
- `DELETE`, `TRUNCATE`, and `INSERT ... ON CONFLICT` now keep live
  `row_count` statistics in one WAL commit per statement. `UPDATE` leaves
  `row_count` unchanged. Field sketches are still rebuilt by `ANALYZE`.
- Catalog default-column scans compile cleanly under rustc 1.101.0
  `clippy::unnecessary_as_slice`.
- The group-commit hysteresis test asserts drained coordinator state and
  one WAL batch per lone commit, with a Windows `fsync` jitter margin on
  the remaining latency stall check.

## [1.0.2] - 2026-12-19

### Fixed

- Multi-row `INSERT` now updates table statistics in one WAL commit instead of
  one commit per row. A 25-row insert previously issued 26 durability syncs
  (one for the data and one per statistics observation).
- PostgreSQL and binary TCP servers set `TCP_NODELAY` on accepted sockets.
  Extended-query replies are small packets; Nagle plus delayed ACK added about
  40 ms per statement on Linux and could stall Windows CI long enough for the
  SLT harness 15-second read timeout to fire.
- The SLT harness uses a 60-second socket timeout, enables `TCP_NODELAY` on
  the client, and reports the failing SQL when a socket error occurs. Coverage
  of the `.slt` corpus is unchanged.

### Changed

- `llms.txt` crate-reference links now point at docs.rs `/latest/` pages.

## [1.0.1] - 2026-12-14

### Added

- Root `llms.txt` (llmstxt.org) linking the README, the five published crate
  docs, the changelog, agent rules, roadmap, and runnable embedded,
  transaction, and pgwire examples. The same programs are documentation tests.

### Changed

- The FIFO commit-pipeline lock wakes the next ticket holder directly instead
  of every waiter. Arrival order is unchanged. On a 4-core Linux host with the
  WAL on tmpfs (`takyonic-bench --filter wal`, three runs, rustc 1.100.1),
  16-thread immediate commit throughput rose from a median of about 53.0k to
  99.7k tx/s and that case's median p99 fell from about 0.38 ms to 0.19 ms.
  Eight-thread immediate throughput rose from about 73.8k to 94.3k tx/s with
  a lower p99. Coalesced throughput stayed within run-to-run noise.

## [1.0.0] - 2026-12-11

Final v1.0.0 release, superseding the first `v1.0.0` tag (`6cce5b2`).

### Fixed — concurrency, durability and protocol hardening (`takyonic-storage`, `takyonic-net`)

- Lost updates under snapshot isolation: concurrent group-commit leaders
  could publish a newer commit timestamp before an older batch reached the
  MemTable, so new snapshots missed committed versions but still passed
  first-committer-wins validation. Commit batches are now serialized end to
  end (validation, WAL append + sync, MemTable apply, publication).
- Read-write transactions now pin their snapshot like read-only ones, so
  compaction can no longer discard versions an open transaction (for example
  a pgwire `BEGIN` block) is still reading. The snapshot timestamp is chosen
  under the same lock that registers it.
- Flush keeps frozen MemTables readable until the replacing SSTable is
  installed (committed rows could disappear mid-flush), rotates the WAL and
  freezes the MemTable atomically with commit batches, and is serialized
  with compaction (a concurrent flush's SSTable could drop out of the read
  path).
- `install_snapshot` persists the installed state immediately; previously
  it deleted the old WAL and kept the new state only in memory. It now writes
  the snapshot as an SSTable before releasing the old tables and WAL.
- Superseded SSTables (compaction inputs, tables replaced by an installed
  snapshot) and WAL segments are recorded in a durable `obsolete-files`
  journal before the replacement appears. A failed deletion (e.g. on Windows
  while another handle holds the file open) or a crash mid-deletion can no
  longer resurrect compacted-away versions or deleted rows after a restart:
  journaled files are excluded at startup and their deletion is retried on
  the next flush, compaction or startup. Previously compaction returned an
  error after swapping in its output and left the old tables to be reloaded.
  New SSTables are written to a `.tmp` file and renamed into place; stray
  `.tmp` files are removed at startup. `StorageEngine::set_file_remover`
  injects deletion failures in tests.
- Commit-batch serialization is now fair: the commit pipeline uses a FIFO
  ticket lock instead of `std::sync::Mutex`. Serializing batches (the lost
  update fix) exposed unfair lock handoff that starved some committers: with
  16 uncoalesced committers the p99 commit latency rose from about 10 ms to
  32-48 ms and the maximum to about 97 ms. With the ticket lock it is about
  5.6-5.8 ms (p99) and 6 ms (max) in the same benchmark, without weakening
  the isolation guarantees.
- CI and release workflows use `actions/checkout@v7` (Node 24) instead of the
  deprecated Node 20 `v4`.
- The first-committer-wins table is pruned below the low-water mark instead
  of growing with every key ever written.
- pgwire rejects every statement after a failure inside an explicit
  transaction with SQLSTATE `25P02` until `COMMIT` / `ROLLBACK` /
  `ROLLBACK TO SAVEPOINT` (simple, extended and `COPY`).
- pgwire: a failed `COMMIT` (e.g. SQLSTATE `40001`) now ends the transaction
  block and reports `ReadyForQuery` status `I` (idle), matching PostgreSQL;
  previously the session reported `E` and required an extra `ROLLBACK`.
- pgwire, binary TCP and Raft accept loops survive transient `accept()`
  errors instead of exiting while the listener stays bound (clients hung in
  the backlog); Raft forces accepted sockets into blocking mode so frames
  arriving after `accept` are not dropped on platforms that inherit the
  listener's non-blocking flag.
- Regression coverage: `takyonic-storage/tests/mvcc_isolation.rs`,
  `takyonic-storage/tests/durability_races.rs`,
  `takyonic-storage/tests/obsolete_files.rs`, new pgwire and Raft TCP
  tests, and conflict-table pruning, journal and ticket-lock unit tests. Workspace tests
  report 291 (default) / 292 (`--features simd`).

### Added — v1.1 production wire protocols (`takyonic-query`, `takyonic-net`)

- Pure-`std` SCRAM-SHA-256 authentication (RFC 5802/7677) backed by
  hand-written SHA-256, HMAC-SHA-256, PBKDF2-HMAC-SHA-256, Base64 and
  constant-time comparison in `takyonic-net/src/auth.rs`. Verifiers are stored
  under `_sys/auth/users/{username}`; plaintext passwords are never persisted.
- `CREATE USER|ROLE` / `ALTER USER|ROLE ... WITH PASSWORD`, plus
  `--auth <trust|scram-sha-256>`, `--password` and `--password-env` on the CLI
  and `PgServer::with_auth`. Authentication failures use SQLSTATE `28P01`.
- Parser/AST and wire streaming for `COPY ... FROM STDIN` / `COPY ... TO STDOUT`
  in TEXT and CSV with `FORMAT`, `DELIMITER`, `NULL`, `HEADER`, `QUOTE`,
  `ESCAPE`, multi-frame `CopyData`, RFC 4180 quoting, atomic MVCC rollback on
  `CopyFail`/malformed rows, and SQLSTATE `25006` in `READ ONLY` transactions.
- RFC vector unit tests and six TCP integration tests in
  `takyonic-net/tests/v1_1_protocols.rs`. Workspace tests now report 274
  (default) / 275 (`--features simd`); neither `psql` nor `psycopg` is installed
  locally, so the optional live-client smoke check was skipped.

### Fixed — SQLAlchemy 2.0 ORM compatibility
- Parse now accepts SQLAlchemy-style DDL (`SERIAL`, `INTEGER`, `VARCHAR`,
  `DOUBLE PRECISION`, inline `PRIMARY KEY (...)` / `UNIQUE (...)`), PostgreSQL
  `CAST(expr AS type)`, `ANY (ARRAY[...])`, `IS TRUE/FALSE`, quoted aliases and
  derived-table `AS` aliases, multi-word `SHOW`, and libpq savepoint /
  `DEALLOCATE ALL` session commands.
- Extended the virtual `pg_catalog` with `pg_attrdef`, `pg_description`,
  `pg_sequence`, `pg_collation`, `pg_am`, `pg_opclass`, `pg_constraint`,
  `pg_tablespace` and `pg_inherits`, plus catalog helper functions
  (`format_type`, `pg_table_is_visible`, `pg_get_expr`, `col_description`,
  `json_build_object`, `array_agg`, `current_setting`, …) used by reflection.
- `Parse` no longer validates parameter values; `Bind` supplies them later.
- `INSERT ... ON CONFLICT` now uses the same key encoding as ordinary INSERTs,
  so integer primary keys resolve instead of tripping UNIQUE validation.
- Result `RowDescription` advertises real OIDs inferred from returned values.
- Verified live with SQLAlchemy 2.1.10 + psycopg 3.3.9 (`postgresql+psycopg`):
  all 16 reflection and ORM checks passed; workspace tests 260 default /
  261 `--features simd`.

### Initial v1.0.0 content (first tag, 2026-12-07)

This tag includes the real-client compatibility fixes from `d9b3b48`; every
item below is part of the released `v1.0.0` tree.

First stable release of the Takyonic hybrid database engine: six pure-`std`
crates (`takyonic-core`, `takyonic-storage`, `takyonic-index`, `takyonic-query`,
`takyonic-net`, `takyonic-bench`) with zero third-party dependencies and
`#![forbid(unsafe_code)]` on default builds.

### Added — Storage & Durability (`takyonic-core`, `takyonic-storage`)

- 12-byte aligned zero-copy record format: `RecordEncoder` / `RecordView` with
  absolute field-offset tables, typed tags for `Null`, `Bool`, `Int64`,
  `Float64`, `Decimal`, `String`, `Bytes`, `Timestamp`, `RecordId` and `Vector`,
  lazy UTF-8 validation and canonical padding validation.
- IEEE 802.3 CRC32 WAL (poly `0xEDB88320`) with segment headers, torn-tail
  recovery, commit/abort frames and adaptive `GroupCommitConfig` batching with
  `concurrency_streak` hysteresis (200 µs default window, `notify_one` on full
  batch, yield-spin sub-millisecond path).
- `TakyonKV` LSM engine: ART `MemTable`, leveled compaction, monotonic-timestamp
  MVCC with Snapshot Isolation and first-committer-wins conflict detection,
  prefix/range scans and pinned-snapshot low-water marks.
- Resident CRC-protected SSTable block index with Zone-Map-first pruning by key
  range and `min_ts..max_ts`; skipped blocks cause zero cache probes and zero
  disk reads.
- 16 MiB / 256-entry LRU `BlockCache` of decompressed blocks, keyed by
  `(sstable_id, block_offset)`.
- Pure-Rust `CompressionCodec::Lz4Fast` (8,192-slot hash table, 64 KiB window,
  CRC-first decode, safe overlap expansion, automatic `None` fallback for
  incompressible blocks) with persisted compression telemetry.
- `TKSNAPV1` atomic `BACKUP [DATABASE] TO` / `RESTORE [DATABASE] FROM` via
  `<path>.tmp.<pid>` + `sync_all` + `rename`, CRC32 validation before install,
  metadata/FTS epoch bumps and CLI `--backup` / `--restore` flags.
- `ALTER TABLE` schema evolution (`ADD COLUMN [IF NOT EXISTS] ... [DEFAULT]`,
  `DROP COLUMN [IF EXISTS]`, `RENAME COLUMN`, `RENAME TO`) with lazy defaults in
  `_sys/catalog/default/` for historical rows and in-transaction field-name
  rewriting for rename/drop.
- Committed tombstones are preserved by version resolution in
  `collect_bounded`, so `DELETE` and `TRUNCATE` no longer resurrect older
  versions from earlier SSTable levels in prefix or bounded range scans.

### Added — Multi-Model Indexing (`takyonic-index`)

- Sort-preserving secondary and composite `UNIQUE` indexes with `IndexOnlyScan`
  plans served from index tuple bytes plus the encoded `RecordId`.
- Bidirectional graph edge indexes (`edge_out:` / `edge_in:`) with deduplicated
  multi-hop `RELATE` traversal and adjacency-key peer decoding.
- Native BM25 full-text index (k1 = 1.2, b = 0.75), epoch + MVCC-watermark
  `FtsPostingCache` with upper-bound top-k pruning and incremental maintenance.
- Layered HNSW vector index (L2 / Cosine / InnerProduct) with scalar
  pre-filtering during traversal and persisted neighbor lists.
- Opt-in runtime-dispatched SIMD distance kernels (`avx512f` → `avx2+fma` →
  `neon` → safe scalar), isolated in one internal module with narrow allows and
  `// SAFETY:` documentation; default builds remain `#![forbid(unsafe_code)]`.

### Added — Query Engine & Vectorized Analytics (`takyonic-query`)

- Arena-allocated Pratt parser with `MAX_PARSE_DEPTH = 64`, cost-based optimizer
  with HyperLogLog cardinality and equi-depth histograms, and a 256-register
  bytecode VM.
- 128-row vectorized columnar execution (`VectorBatch`, typed `ColumnVec`, NULL
  bitmaps, `SelectionVector`), `VectorTimeBucketAgg` and `VectorWindowEval`
  with shared-sort `WindowSignature`.
- Relational SQL: chained `INNER JOIN` / `LEFT [OUTER] JOIN` with aliases and
  qualified columns, `WITH` CTEs, `SELECT DISTINCT`, `COUNT`/`SUM`/`AVG(DISTINCT
  ...)`, `ORDER BY` ordinals with `NULLS FIRST|LAST`, `UNION`/`INTERSECT`/
  `EXCEPT [ALL]`, scalar / `IN` / `NOT IN` / `EXISTS` / derived `FROM`/`JOIN`
  subqueries, and `QueryError::Semantic` for ambiguous unqualified columns.
- `INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE SET ... [WHERE ...]` with
  `EXCLUDED.*` and `RETURNING` for INSERT/UPDATE/DELETE.
- Core SQL expressions: `CASE`, `COALESCE`, `NULLIF`, `[NOT] BETWEEN`, `[NOT]
  IN`, `[NOT] LIKE`/`ILIKE ... ESCAPE`, `IS [NOT] NULL`, `||`, scalar math/string
  functions, chained `::type` casts and full SQL three-valued `NULL` logic.
- Virtual `pg_catalog` and `information_schema` relations synthesized from the
  live catalog (never persisted as duplicate rows).
- `GROUP BY` and `HAVING` are executed over CTEs, derived tables and virtual
  catalog scans instead of being silently discarded.
- `PARTITION BY` / `ORDER BY` window keys that are not in the SELECT list are
  decoded as hidden columns and dropped before projection via
  `Op::ProjectOutput`, so ranking is correct without extra output columns in
  both the row and vectorized executors.

### Added — Networking, Consensus & Compatibility (`takyonic-net`)

- Embedded `Takyonic` handle with `execute`, `execute_params`, `query`,
  `transaction`, `backup_to` / `restore_from` and vectorization toggle.
- Framed `TKYN` binary TCP protocol (handshake/query/execute/result/error) with
  `MAX_PAYLOAD` caps and bounded result-count decoding.
- PostgreSQL v3 `pgwire` Simple & Extended Query: `Parse`/`Bind`/`Describe`/
  `Execute`/`Sync`, parameter OIDs, NULLs, portals and `PortalSuspended`,
  pipelined error recovery, `PostgreSQL 16.0 (Takyonic 1.0.0)` handshake and
  `takyonic-1.0.0` ParameterStatus. `SSLRequest` (80877103) and
  `GSSENCRequest` (80877104) startup probes are answered with a bare `N` byte
  for standard libpq plain-text negotiation, so `psql`, `psycopg` and JDBC
  complete the handshake instead of failing during the SSL exchange.
- Text-format timestamp parameters for OID `1114` (`timestamp`) and `1184`
  (`timestamptz`) parse PostgreSQL / ISO-8601 text with timezone offsets and
  fractional seconds (plus the legacy raw-nanosecond integer form), matching
  what real drivers send in `Bind` messages.
- `EXPLAIN` returns a standard `QUERY PLAN` row set (`RowDescription` plus
  `DataRow`s) instead of only a `CommandComplete`, so driver `cursor.fetchall()`
  calls consume plans cleanly.
- Explicit session transactions (`BEGIN`/`START TRANSACTION`/`COMMIT`/
  `ROLLBACK`) with `ISOLATION LEVEL` and `READ ONLY|WRITE` modes, `I`/`T`/`E`
  ReadyForQuery status, disconnect rollback, SQLSTATE `40001`
  (`serialization_failure`) for MVCC write conflicts and `25006` for writes in a
  read-only transaction.
- Raft consensus (elections, replication, failover) with deterministic
  simulated network and `InstallSnapshot` log compaction over TCP and in-memory
  transports.
- `takyonic` server/REPL CLI with `--data-dir`, `--listen`, `--pg-listen`,
  `--exec`, `--backup`, `--restore`, `-V`/`--version` and `-h`/`--help`.

### Added — Hardening, Verification & Benchmarks (`takyonic-bench`, test suites)

- ~24,000 pure-`std` deterministic mutation cases across `RecordView`, storage
  frames, TQL, `TKYN` and PostgreSQL frontend messages; structured errors for
  malformed input and pre-allocation length caps.
- Pure-`std` multi-client Hermitage suite verifying G0/G1/P1–P4 and
  characterizing G2-item Snapshot Isolation, plus an 8-client transfer stress
  test with retry-on-`40001` and exact balance conservation.
- Pure-`std` `sqllogictest` harness with 10 `.slt` files: 522 assertions per
  wire mode (1,044 Simple + Extended replays) plus 308 vectorized-vs-row parity
  assertions over live `pgwire`.
- `takyonic-bench`: five deterministic suites (`wal`, `mvcc`, `hnsw`, `fts-tql`,
  `timeseries`) with `default / --features simd` release tables, JSON output
  and `--quick` CI mode.
- Full verification: `cargo check --workspace`, `cargo clippy --workspace
  --all-targets -- -D warnings`, and `cargo test --workspace` (**260 passed**
  default / **261 passed** `--features simd`) pass in both configurations;
  `cargo tree --workspace` lists only the six local crates with zero
  third-party dependencies.
- Live external client verification against a release server (`--features
  simd`, non-default ports): `psql (PostgreSQL) 17.12` Simple Query **15/15**
  checks passed and `psycopg 3.3.9` (bundled libpq) Extended Query **14/14**
  checks passed, including handshake, identity, catalog introspection,
  transactions, UPSERT `RETURNING`, `EXPLAIN TIME_BUCKET`, windows, SQLSTATEs
  `25006`/`40001`, and CTE analytics.

[Unreleased]: https://github.com/anilozdev/takyonic/compare/v1.3.0...HEAD
[1.3.0]: https://github.com/anilozdev/takyonic/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/anilozdev/takyonic/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/anilozdev/takyonic/compare/v1.0.3...v1.1.0
[1.0.3]: https://github.com/anilozdev/takyonic/compare/v1.0.2...v1.0.3
[1.0.2]: https://github.com/anilozdev/takyonic/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/anilozdev/takyonic/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/anilozdev/takyonic/releases/tag/v1.0.0
