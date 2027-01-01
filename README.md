# Takyonic

A pure-Rust hybrid database engine: zero-copy records, CRC32 WAL, MVCC,
zone-map SSTables, TQL with a cost-based optimizer and bytecode VM, unified
secondary/graph/HNSW/BM25 indexes, embedded + TCP + PostgreSQL wire access,
and deterministic Raft clustering.

The workspace manifests declare `1.3.0`. The annotated `v1.2.0` tag points
at the previous release. The annotated `v1.0.0` tag includes the real-client
compatibility fixes from `d9b3b48`. Waves 1–4 (expressions, subqueries/set
operations, transaction modes/isolation, and the exhaustive 524-assertion
corpus with vectorized-vs-row parity) are complete, and live external clients
passed: `psql (PostgreSQL) 17.12` Simple Query 15/15 and `psycopg 3.3.9`
Extended Query 14/14. The untagged `v1.1` work adds pure-`std` SCRAM-SHA-256
authentication and PostgreSQL v3 `COPY FROM STDIN` / `COPY TO STDOUT`
streaming. `1.1.0` adds `RIGHT`/`FULL OUTER JOIN`, UNIQUE `NULLS DISTINCT`
with named-column `ON CONFLICT` matching, and public `Transaction` savepoint
APIs plus PostgreSQL `SAVEPOINT` / `RELEASE SAVEPOINT` /
`ROLLBACK TO SAVEPOINT`. `1.2.0` adds `GREATEST`/`LEAST` and the PostgreSQL
string functions `CONCAT`, `CONCAT_WS`, `REPLACE`, `LEFT`/`RIGHT`,
`LPAD`/`RPAD`, `LTRIM`/`RTRIM`, `STRPOS`, `REVERSE`, `REPEAT`, `INITCAP`,
and `SPLIT_PART`. `1.3.0` adds the PostgreSQL mathematical functions
`MOD`, `DIV`, `POWER`/`POW`, `SQRT`, `CBRT`, `SIGN`, `TRUNC`, `LN`,
`LOG`/`LOG10`, `EXP`, `PI`, `DEGREES`, `RADIANS`, and the trigonometric
family. Final verification of `1.0.0` was **291 passed** by
default and **292 passed** with `--features simd`. See [`ROADMAP.md`](ROADMAP.md),
[`CHANGELOG.md`](CHANGELOG.md),
[`RELEASE_NOTES_v1.3.0.md`](RELEASE_NOTES_v1.3.0.md),
[`RELEASE_NOTES_v1.2.0.md`](RELEASE_NOTES_v1.2.0.md),
[`RELEASE_NOTES_v1.1.0.md`](RELEASE_NOTES_v1.1.0.md),
[`RELEASE_NOTES_v1.0.3.md`](RELEASE_NOTES_v1.0.3.md),
[`RELEASE_NOTES_v1.0.2.md`](RELEASE_NOTES_v1.0.2.md),
[`RELEASE_NOTES_v1.0.1.md`](RELEASE_NOTES_v1.0.1.md) and
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md).

## Build and test

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# opt-in SIMD HNSW kernels (off by default)
cargo build --release --features simd
cargo test --workspace --features simd
```

The same default and `--features simd` checks are enforced by
[`.github/workflows/ci.yml`](.github/workflows/ci.yml) on pushes to `main` and
`v*` tags and on pull requests. CI verifies the six-crate dependency DAG,
formatting, `cargo check`, clippy `-D warnings`, rustdoc `-D warnings`, the full
test suite (including `slt_harness` and `hermitage`) on Linux, Windows and
macOS (x86_64 AVX2/AVX-512 and ARM64 NEON), plus release CLI `--version` /
`--help` smoke checks. Run `cargo fmt --all -- --check` locally before pushing.

The workspace has **no third-party dependencies**: every crate uses only `std`
and other workspace crates. Default builds `#![forbid(unsafe_code)]` globally;
the opt-in `simd` feature confines all `std::arch` intrinsics to one internal
module with narrow `#[allow(unsafe_code)]` and `// SAFETY:` documentation, and
runtime-detects AVX-512F → AVX2+FMA → NEON → safe scalar. `active_simd_backend()`
is reported as `simd_backend=<name>` in the HNSW benchmark.

## Architecture

```text
takyonic-net     embedded API, binary TCP, PostgreSQL wire, Raft, CLI
  -> takyonic-query    TQL lexer/Pratt parser, CBO, register bytecode VM
     -> takyonic-index    secondary, graph, HNSW, BM25 indexes
     -> takyonic-storage  WAL, MemTable, SSTables, MVCC
        -> takyonic-core  values, zero-copy records, arena, errors
```

[`ARCHITECTURE.md`](ARCHITECTURE.md) documents every binary layout, the `_sys/` and `_idx/` key
encodings, cost formulas, wire frames, and Raft transport design.

## Embedded usage

```rust
use takyonic_net::Takyonic;

let mut db = Takyonic::open("./data")?;
db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
db.execute("INSERT INTO users (id, name) VALUES ('alice', 'Alice')")?;
let rows = db.query("SELECT name FROM users WHERE id = 'alice'")?;
assert_eq!(rows[0].as_str("name"), Some("Alice"));
db.close()?;
```

`Takyonic::execute_params` binds `?` (legacy) or `$n` placeholders through
first-class TQL parameter expressions; `QueryEngine::execute_with_params` and
`describe` expose the same binder directly. `Takyonic::transaction` runs a
closure as one logical unit; `flush` and `compact` control durability.
Storage `Transaction` methods `savepoint`, `rollback_to_savepoint`, and
`release_savepoint` snapshot and restore the uncommitted write set.

## Server and REPL

```bash
cargo run -p takyonic-net --bin takyonic -- \
  --data-dir ./data \
  --listen 127.0.0.1:7080 \
  --pg-listen 127.0.0.1:7081
```

Without `--listen` the binary opens an interactive terminal REPL. `--exec "SQL"`
runs one statement and exits. Standard PostgreSQL drivers can connect to the
`--pg-listen` port (protocol 3.0); the binary TCP port uses the framed `TKYN`
protocol implemented by `TcpClient`.

Both binaries support `-V` / `--version` (printing `takyonic 1.3.0` and
`takyonic-bench 1.3.0`) and `-h` / `--help`. The server CLI documents
`--data-dir`, `--listen`, `--pg-listen`, `--exec`, `--backup`, `--restore`,
`--auth`, `--password`, `--password-env`, `--version`, and `--help` with
examples; the benchmark CLI documents `--filter`,
`--quick`, `--json`, `--version`, and `--help`. Unknown flags exit non-zero with
a clear message.

The PostgreSQL listener supports the v3 **extended query protocol**:
`Parse` → `Bind` → `Describe` → `Execute` → `Sync` with `$1`, `$2`, ...
parameters, NULL values, text/binary format codes, inferred OID `0` values,
named prepared statements and portals, `max_rows` portal pagination
(`PortalSuspended`), `Close`, `Flush`, and pipelined error recovery that
discards messages until `Sync`. Supported OIDs include bool (16), bytea (17),
int2/int4/int8 (21/23/20), float4/float8 (700/701), text/varchar (25/1043),
timestamp (1114/1184) and numeric (1700).

### PostgreSQL driver and ORM compatibility

ORMs can introspect a virtual `pg_catalog` and `information_schema` synthesised
from the live catalog (never persisted as duplicate system rows):

```sql
SELECT relname, relkind FROM pg_catalog.pg_class;
SELECT attname, atttypid, attnum, attnotnull FROM pg_attribute ORDER BY attnum;
SELECT oid, typname FROM pg_type WHERE oid = 20;
SELECT table_name, column_name, data_type FROM information_schema.columns;
SELECT id FROM public.users;
```

`pg_namespace` exposes `pg_catalog` (11), `public` (2200), and
`information_schema` (13211); `pg_type` OIDs align with the pgwire mappings;
`pg_class` uses stable OIDs for tables (`relkind='r'`) and indexes (`'i'`).
Postfix casts (`expr::int4`, `::int8`, `::float8`, `::bool`, `::numeric`,
`::timestamp`, `::text`, `::regclass`, `::regtype`) work in any expression.
Handshake functions `version()` (reports `PostgreSQL 16.0 (Takyonic 1.3.0)`),
`current_database()`, `current_schema()`, and `current_user()` execute without
`FROM`, so driver version sniffing succeeds. `SET SESSION/LOCAL`, `SET NAMES`,
and `SHOW` are supported with per-connection overrides in the wire session.

Real libpq clients are supported at the handshake: `SSLRequest` and
`GSSENCRequest` probes receive a bare `N` byte, selecting standard plain-text
negotiation. Text-format timestamp parameters (OID `1114` / `1184`) accept
PostgreSQL / ISO-8601 text with timezone offsets and fractional seconds.
`EXPLAIN` returns a standard `QUERY PLAN` row set (`RowDescription` plus
`DataRow`s), so `cursor.fetchall()` works in drivers.

SQLAlchemy 2.0 is verified over `postgresql+psycopg://`: declarative
`create_all`, `inspect()` schema/column/PK/index reflection, `MetaData.reflect`,
unit-of-work insert/update/delete/rollback, ORM joins, aggregates and windows,
and PostgreSQL-dialect UPSERT with `RETURNING` all pass (16/16 checks). The
virtual `pg_catalog` covers the helper functions and relations its reflection
queries use; result OIDs are inferred from returned values so drivers apply the
correct result processors.

DML supports `RETURNING` (`*`, column lists, aliases, and computed expressions):
`INSERT ... RETURNING *`, `UPDATE ... RETURNING id, age AS new_age`, and
`DELETE ... RETURNING id` return rows in both Simple Query and Extended Query;
`Describe` emits `RowDescription` and `Execute` emits `DataRow`s with
`INSERT 0 n` / `UPDATE n` / `DELETE n` tags.

Relational SQL is supported over both persisted tables and virtual catalogs:
chained `INNER JOIN` / `LEFT [OUTER] JOIN` / `RIGHT [OUTER] JOIN` /
`FULL [OUTER] JOIN` with `ON` predicates, table aliases
and qualified columns (`c.relname`, `n.nspname`), `WITH` CTEs (including chained
CTEs and CTE-to-table joins), and `INSERT ... ON CONFLICT (...) DO NOTHING |
DO UPDATE SET ... [WHERE ...]` with `EXCLUDED.*` and `RETURNING`. UNIQUE
indexes treat NULL as distinct (`NULLS DISTINCT`). `ON CONFLICT (columns)`
matches the named conflict columns only and never treats a NULL target as a
conflict. `GROUP BY`
and `HAVING` also execute over CTEs, derived tables and virtual catalog scans.
Window `PARTITION BY` / `ORDER BY` keys that are absent from the SELECT list
are decoded as hidden columns and removed by `Op::ProjectOutput` before
projection, so row and vectorized executors return identical result shapes.

```sql
SELECT c.relname, n.nspname FROM pg_catalog.pg_class c
  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace;
WITH adults AS (SELECT id, name FROM users WHERE age >= 30)
  SELECT name FROM adults;
INSERT INTO users (id, name, hits) VALUES ('x', 'Alice', 99)
  ON CONFLICT (name) DO UPDATE SET hits = EXCLUDED.hits
  WHERE users.hits < 50 RETURNING *;
```

`LEFT JOIN` pads unmatched left rows with `NULL`, `RIGHT JOIN` pads unmatched right rows, and `FULL OUTER JOIN` keeps unmatched rows from both sides. `NULL` join keys never match.

### PostgreSQL Wave 1 compatibility

Explicit session transactions are available over both wire modes:

```sql
BEGIN TRANSACTION;       -- or START TRANSACTION
INSERT INTO users (id, name) VALUES ('d', 'Dave');
SELECT name FROM users WHERE id = 'd';  -- sees the uncommitted row
COMMIT;                  -- or ROLLBACK
```

One MVCC transaction stays open per connection until `COMMIT`/`ROLLBACK`;
`ReadyForQuery` reports `I`, `T`, or `E` (failed transaction, requiring
`ROLLBACK` or `ROLLBACK TO SAVEPOINT`). `SAVEPOINT`, `RELEASE SAVEPOINT`,
and `ROLLBACK TO SAVEPOINT` snapshot and restore the session write set;
`ROLLBACK TO SAVEPOINT` also clears SQLSTATE `25P02` so later statements
can run. A client that disconnects
mid-transaction automatically rolls back. `CASE`, `COALESCE`, `NULLIF`, `[NOT] BETWEEN`, `[NOT] IN`, `[NOT]
LIKE`/`ILIKE ... ESCAPE`, `IS [NOT] NULL`, `||`, and scalar functions
`ABS`, `ROUND`, `FLOOR`, `CEIL`, `LOWER`, `UPPER`, `LENGTH`/`CHAR_LENGTH`,
`TRIM`, `SUBSTRING`, `GREATEST`, `LEAST`, `CONCAT`, `CONCAT_WS`, `REPLACE`,
`LEFT`/`RIGHT`, `LPAD`/`RPAD`, `LTRIM`/`RTRIM`, `STRPOS`, `REVERSE`,
`REPEAT`, `INITCAP`, `SPLIT_PART`, `MOD`, `DIV`, `POWER`, `SQRT`,
`CBRT`, `SIGN`, `TRUNC`, `LN`, `LOG`/`LOG10`, `EXP`, `PI`, `DEGREES`,
`RADIANS`, `SIN`/`COS`/`TAN`, `ASIN`/`ACOS`/`ATAN`/`ATAN2` run in projections, filters,
joins, and DML. `AND`/`OR`/
`NOT` follow SQL three-valued logic, and arithmetic/comparisons propagate
`NULL`. `HAVING` filters aggregate output; `IF NOT EXISTS` / `IF EXISTS` guard
DDL; `TRUNCATE [TABLE] <name>` empties a table in one transaction.

A pure-`std` sqllogictest runner lives in
`takyonic-net/tests/slt_harness.rs` with its four-file corpus in
`takyonic-net/tests/slt/`. It drives a live `PgServer` over both Simple and
Extended Query with no third-party driver: 110 assertions per mode pass in
each mode. `cargo test -p takyonic-net --test slt_harness` runs the corpus.

### PostgreSQL Wave 2 compatibility

Subqueries and derived tables:
`SELECT (SELECT MAX(salary) FROM emp)`, `WHERE id IN (SELECT ...)`, `WHERE NOT
EXISTS (SELECT ...)` (correlated through the enclosing alias), and
`FROM (SELECT ...) AS alias` / `JOIN (SELECT ...) AS alias ON ...`. Scalar
subqueries return `NULL` on zero rows and a structured error on more than one.

```sql
SELECT DISTINCT dept FROM emp;
SELECT COUNT(DISTINCT dept), SUM(DISTINCT salary) FROM emp;
SELECT id, salary FROM emp ORDER BY 2 DESC NULLS FIRST;
SELECT id FROM emp WHERE dept = 'eng' UNION SELECT id FROM emp WHERE dept = 'sales';
SELECT id FROM emp EXCEPT SELECT id FROM emp WHERE dept = 'sales';

ALTER TABLE emp ADD COLUMN note STRING DEFAULT 'none';
ALTER TABLE emp RENAME COLUMN note TO label;
ALTER TABLE emp DROP COLUMN label;
ALTER TABLE emp RENAME TO staff;
```

`INTERSECT` binds tighter than `UNION`/`EXCEPT`; set branches must have equal
column counts, and `ALL` preserves duplicates. Added columns keep their
defaults in `_sys/catalog/default/`, so historical SSTables are not rewritten;
`pg_catalog` and `information_schema.columns` reflect the new schema as soon as
the metadata cache is invalidated. Dropping a column referenced by an index and
adding a `NOT NULL` column without `DEFAULT` are rejected with structured
errors. Two more `.slt` files bring the corpus to **159 assertions per mode**.

### PostgreSQL Wave 3 compatibility

```sql
BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY;
SHOW transaction_isolation;      -- serializable
INSERT INTO t (id) VALUES ('x'); -- SQLSTATE 25006, transaction state 'E'
ROLLBACK;

START TRANSACTION READ WRITE ISOLATION LEVEL REPEATABLE READ;
SET TRANSACTION READ ONLY;
SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED;
```

All four isolation spellings are implemented by the same MVCC snapshot-isolation
engine; the active level is reported by `SHOW transaction_isolation` (default
`repeatable read`) and `SHOW default_transaction_isolation`. Write-write
conflicts from first-committer-wins MVCC surface as SQLSTATE `40001`
(`serialization_failure`) so ordinary driver retry loops work over both Simple
and Extended Query.

`takyonic-net/tests/hermitage.rs` is a pure-`std`, `Barrier`-synchronized
multi-connection pgwire suite verifying the Hermitage matrix:

| Anomaly | Result |
| :--- | :--- |
| G0 Dirty Write | prevented — uncommitted writes invisible; losing commit `40001` |
| G1a/G1b/G1c Dirty / Aborted / Intermediate Read | prevented |
| P2 Non-repeatable Read | prevented — repeated reads see the pinned snapshot |
| P3 Phantom Read | prevented — repeated predicate scans see the same rows |
| P4 Lost Update | prevented — second commit fails with `40001` |
| G2-item Write Skew | permitted — disjoint updates both commit (Snapshot Isolation) |

It also runs an 8-client transfer stress test with retry-on-`40001`, verifying
exact balance conservation and no negative balances. The corpus now totals
**171 assertions per mode**.

### PostgreSQL Wave 4 compatibility and `v1.0.0` readiness

Four further `.slt` files bring the corpus to **524 assertions per wire mode**
(1,044 total replays): boundary literals and 3VL truth tables; chained/self/non-
equi joins across tables, CTEs, derived tables and system catalogs; analytic
windows and `TIME_BUCKET` rollups over 0/1/127/128/129/300 rows (crossing
`VECTOR_BATCH_SIZE = 128`); and correlated subqueries, set operations and
transactional DML/UPSERT/ALTER stress. The analytical file is also replayed
against both `with_vectorization(true)` and `with_vectorization(false)` over
live `pgwire` in Simple and Extended Query (77 × 4 parity replays, identical
wire rows).

| Wave | Compatibility area | Status |
| :--- | :--- | :--- |
| 0 | Baseline hygiene, six-crate audit, CLI | ✅ |
| 1 | Core expressions, 3VL, transactions, DDL guards | ✅ |
| 2 | Subqueries, `DISTINCT`, set operations, `ALTER TABLE` | ✅ |
| 3 | `BEGIN` modes, SQLSTATE `40001`/`25006`, Hermitage SI | ✅ |
| 4 | 524-assertion corpus, vectorized/row parity, `v1.0.0` sign-off | ✅ |

Final verification: `cargo check --workspace`, `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo test --workspace` (**291 passed** by
default, **292 passed** with `--features simd`) and `cargo tree --workspace`
(only the six local crates, zero third-party dependencies) all exit `0`. The
same tree was verified live with `psql (PostgreSQL) 17.12` (15/15 Simple Query
checks) and `psycopg 3.3.9` with bundled libpq (14/14 Extended Query checks)
against a release server on non-default ports. Deletes and `TRUNCATE` remain
durable across SSTable levels because `collect_bounded` preserves committed
tombstones during version resolution.

### PostgreSQL v1.1 production wire protocols

Authentication is optional and defaults to `trust`, preserving all existing
workflows. Starting the server with `--auth scram-sha-256` negotiates RFC 5802 /
RFC 7677 SASL over the v3 protocol: `AuthenticationSASL` → `SASLInitialResponse`
→ `AuthenticationSASLContinue` → `SASLResponse` → `AuthenticationSASLFinal` →
`AuthenticationOk`. SHA-256, HMAC-SHA-256, PBKDF2-HMAC-SHA-256 (4,096
iterations), Base64 and constant-time comparison are implemented from scratch in
`takyonic-net/src/auth.rs` with no third-party crates. Only a salted verifier
(`salt`, `iterations`, `stored_key`, `server_key`) is persisted under
`_sys/auth/users/{username}`; plaintext passwords are never stored. Wrong
passwords, unknown users and malformed SASL payloads return SQLSTATE `28P01`.

```bash
takyonic --data-dir ./data --pg-listen 127.0.0.1:7081 \
  --auth scram-sha-256 --password-env TAKYONIC_PASSWORD
```

`CREATE USER <name> WITH PASSWORD '<secret>'` and `ALTER USER` / `ALTER ROLE`
with the same syntax create or replace verifiers (via the embedded API and the
wire session). `--password <secret>` bootstraps the `postgres` user when the
server starts.

Bulk data uses PostgreSQL's COPY protocol:

```sql
COPY users (id, name) FROM STDIN WITH (FORMAT csv, HEADER true, DELIMITER ',', NULL 'NA');
COPY (SELECT id, name FROM users ORDER BY id) TO STDOUT WITH (FORMAT csv, HEADER true);
```

`FORMAT text|csv`, `DELIMITER`, `NULL`, `HEADER [true|false]`, `QUOTE` and
`ESCAPE` are supported (TEXT defaults: tab / `\N`; CSV defaults: comma / empty
string / `"`). `COPY FROM STDIN` streams `CopyData` frames (splitting rows and
quoted CSV fields across frames), inserts all rows in one MVCC transaction with
index maintenance, and atomically rolls back on `CopyFail`, malformed rows, or
constraint errors; `COPY ... TO STDOUT` streams `CopyData` frames and finishes
with `CopyDone` and a `COPY n` tag. `COPY FROM STDIN` inside a `READ ONLY`
transaction is rejected with SQLSTATE `25006`. COPY is intercepted on the
Simple Query path; Extended Query `Parse`/`Bind`/`Execute` continues to serve
ordinary statements. Coverage: RFC vector unit tests
for SHA-256/HMAC/PBKDF2/SCRAM and six TCP wire tests in
`takyonic-net/tests/v1_1_protocols.rs`. Neither `psql` nor `psycopg` is installed
in this environment, so the optional live-client smoke check was skipped.

## TQL examples

```sql
CREATE TABLE users HYBRID (id STRING NOT NULL, name STRING, age INT, vec VECTOR);
CREATE UNIQUE INDEX ix_id ON users (id);
CREATE FULLTEXT INDEX ix_name ON users (name);
CREATE VECTOR INDEX ix_vec ON users (vec) METRIC COSINE DIMS 3;

INSERT INTO users (id, name, age, vec) VALUES
  ('alice', 'Alice', 30, [1.0, 0.0, 0.0]),
  ('bob',   'Bob',   41, [0.0, 1.0, 0.0]);

RELATE users:alice -> follows -> users:bob SET since = 2024;
SELECT id FROM users:alice->follows->users;
SELECT id FROM users:name @@ 'Alice' LIMIT 5;
SELECT id FROM users WHERE vec <-> [1.0, 0.0, 0.0] < 0.5 LIMIT 3;
EXPLAIN SELECT * FROM users WHERE id = 'alice';
DELETE FROM users WHERE id = 'bob';
```

Time-series downsampling and analytic windows:

```sql
CREATE TABLE events FLEXIBLE (id STRING, ts TIMESTAMP, value INT, category STRING);

-- exact integer floor alignment; buckets are returned as TIMESTAMP values
SELECT TIME_BUCKET('5 seconds', ts) AS bucket, COUNT(*) AS n
FROM events GROUP BY bucket ORDER BY bucket;

-- bounds are pushed into the scan plan (EXPLAIN shows ts_bound=[...])
EXPLAIN SELECT id FROM events WHERE ts >= 0 AND ts < 10000000000;

-- ranking and window aggregates with partitions, peer groups, and ROWS frames
SELECT id, category, value,
       ROW_NUMBER() OVER (PARTITION BY category ORDER BY value DESC) AS rn,
       RANK()       OVER (PARTITION BY category ORDER BY value DESC) AS rk,
       DENSE_RANK() OVER (PARTITION BY category ORDER BY value DESC) AS dr
FROM events;

SELECT id, value,
       SUM(value) OVER (PARTITION BY category ORDER BY value
                        ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS rolling_sum,
       AVG(value) OVER (PARTITION BY category) AS category_avg
FROM events;
```

`$1` placeholders work for bucket widths/origins and `OVER` expressions over
both the embedded `execute_params` API and the PostgreSQL wire protocol. Window
functions are rejected in `WHERE`/`GROUP BY` with structured errors.

## Durability and cluster compaction

- **WAL group commit**: concurrent `ReadWrite` commits coalesce into a single
  CRC32-framed batch and one `fsync`. Configure with
  `StorageEngine::set_group_commit_config(GroupCommitConfig { delay, max_txns, max_bytes })`;
  `Duration::ZERO` flushes each batch immediately. The default window is
  `200 us` (NVMe-tuned); a full batch wakes the leader via `notify_one`, and
  sub-millisecond windows yield-spin instead of using an OS-timer `wait_timeout`.
  `concurrency_streak` hysteresis keeps the window armed for 8 batches after
  any coalescing, so a brief dip to one writer does not flush small batches;
  a genuinely single-threaded workload still bypasses the delay and stays
  sub-millisecond. First-committer-wins conflicts are resolved atomically
  inside each batch.
- **State-machine snapshots**: `QueryEngine::export_snapshot()` produces a
  deterministic CRC32-verified image of all live keys (catalog, statistics,
  indexes, and rows); `install_snapshot()` restores it in place and advances
  the MVCC clock without restarting the process. TQL exposes this as
  `BACKUP [DATABASE] TO '/path/db.tksnap'` / `RESTORE [DATABASE] FROM $1`,
  writing through `<path>.tmp.<pid>` + `sync_all` + `rename` so interrupted
  backups leave no partial file. Restore validates magic and CRC32 before
  changing state and bumps both metadata and FTS cache epochs. The embedded
  API uses `Takyonic::backup_to`/`restore_from`, and the CLI adds
  `--backup <path>` / `--restore <path>` alongside `--data-dir`/`--exec`.
- **Raft compaction**: `RaftConfig::snapshot_threshold_entries` triggers log
  compaction after enough entries are applied. Lagging followers receive
  chunked `InstallSnapshot` RPCs with CRC32 validation and retry-safe
  reassembly over both TCP and the deterministic simulated network.

## Benchmarks and stress tests

`takyonic-bench` is a zero-dependency workspace leaf: all workloads come from a
deterministic `SplitMix64` / `Xoshiro256**` stream (`Zipfian` hot keys,
synthetic text, and unit-normalised clustered vectors), so identical seeds
produce identical datasets and results. Latencies are recorded in nanoseconds
and reported with `min`/`mean`/`p50`/`p95`/`p99`/`p99.9`/`max` and throughput.

```bash
cargo run --release -p takyonic-bench
cargo run --release -p takyonic-bench -- --quick          # CI-sized run
cargo run --release -p takyonic-bench -- --filter hnsw
cargo run --release -p takyonic-bench -- --filter fts-tql --json
cargo run --release -p takyonic-bench -- --filter timeseries
```

| Suite (`--filter`) | Workload and reported metrics |
| :--- | :--- |
| `wal` | Concurrent `ReadWrite` commits at 1/4/8/16 threads, immediate versus coalesced group commit; committed tx/s, MB/s, commit p50/p95/p99, WAL syncs, batches, `tx_per_sync` coalescing ratio, average batch size, conflicts. |
| `mvcc` | 80% snapshot point lookups + 20% bounded range scans against 20% updates under background `flush()`/`compact()`, with uniform and Zipfian keys; reader/writer p50/p95/p99, conflict retries, Bloom and zone-map skip rates, SSTable `compression_ratio` and `disk_bytes`. |
| `hnsw` | Deterministic 128-D clustered vectors with exact brute-force ground truth; insertion QPS, unfiltered and scalar-prefiltered top-10 QPS, p50/p95/p99, and empirical `Recall@10` at `ef_search` 16/64/128 and 10%/50% selectivity. |
| `fts-tql` | Zipfian synthetic document corpus; BM25 build rate and multi-term top-10 search latency/QPS, plus TQL `PointGet`, `IndexOnlyScan`, and two-hop `RELATE` traversal throughput. |
| `timeseries` | Deterministic chronological telemetry (4,096 rows / 16 devices, flushed to multiple SSTables); narrow time-window scans with `zone_skip_pct`, block-cache counters, `compression_ratio` and `disk_bytes`, `TIME_BUCKET('1 minute', ts)` selective/full-history downsampling with `rows_per_sec`, and `ROW_NUMBER`/`RANK`/`DENSE_RANK`/running `SUM`/sliding `AVG` window QPS and p50/p95/p99. |

### Verified full 5-suite measurements

The tables below are transcribed from one complete `cargo run --release
-p takyonic-bench` pass and one `cargo run --release -p takyonic-bench
--features simd` pass on a single machine: **AMD Ryzen 9 9950X** (16 cores /
32 logical), **Windows 11 Pro for Workstations**, **rustc 1.99.1**. Each cell
is written `default / SIMD`; `Ops` is identical because both runs use the
same deterministic seeds. The SIMD build selected **`simd_backend=avx512f`**
at runtime; the default build reports `simd_backend=scalar`.

Both runs used `GroupCommitConfig::default()` (200 µs coalescing window with
adaptive single-writer hysteresis), `CompressionCodec::Lz4Fast` for SSTable
data blocks, a 16 MiB / 256-entry LRU `BlockCache` holding decompressed
blocks, a resident CRC-protected block index with Zone-Map-first pruning, and
the 128-row vectorized analytical path. Single-machine numbers vary a few
percent between runs (WAL `fsync` and OS scheduler jitter dominate the tail);
the scalar-vs-SIMD deltas below are stable because both passes share hardware.

#### `wal` — group commit

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Key counters (default / SIMD) |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| 1 threads / immediate | 64 | 264.9 / 280.0 | 373.6 / 384.3 | 644.7 / 656.1 | 3717.0 / 3523.3 | tx_per_sync 1.00 / 1.00, avg_batch 1.00 / 1.00 |
| 1 threads / coalesced | 64 | 263.8 / 276.2 | 342.4 / 368.7 | 497.8 / 571.6 | 3737.4 / 3565.9 | tx_per_sync 1.00 / 1.00 |
| 4 threads / immediate | 256 | 1112.5 / 1043.3 | 2034.9 / 2345.2 | 3890.3 / 4131.5 | 3483.4 / 3648.9 | tx_per_sync 1.00 / 1.00 |
| 4 threads / coalesced | 256 | 564.8 / 530.7 | 718.1 / 677.7 | 967.8 / 1319.3 | 6999.2 / 7454.9 | tx_per_sync 2.00 / 2.00, avg_batch 2.00 / 2.00 |
| 8 threads / immediate | 512 | 2112.9 / 2053.2 | 4467.1 / 4191.8 | 9776.1 / 7444.6 | 3558.0 / 3745.1 | tx_per_sync 1.00 / 1.00 |
| 8 threads / coalesced | 512 | 895.1 / 579.2 | 1031.3 / 692.5 | 1174.4 / 934.6 | 8827.8 / 13610.8 | tx_per_sync 2.67 / 4.00, avg_batch 2.67 / 4.00 |
| 16 threads / immediate | 1024 | 4359.6 / 4075.6 | 8720.4 / 8457.8 | 14257.3 / 15811.4 | 3503.4 / 3708.4 | tx_per_sync 1.00 / 1.00 |
| 16 threads / coalesced | 1024 | 961.2 / 903.8 | 1095.9 / 1090.6 | 1311.4 / 1365.3 | 16381.6 / 17410.1 | tx_per_sync 5.31 / 5.31, avg_batch 5.31 / 5.31 |

At 16 writers, coalescing raises throughput from 3,503 to 16,382 tx/s (default)
with 193 WAL syncs instead of 1,024 (`tx_per_sync=5.31`).

#### `mvcc` — snapshot reads, updates, compaction

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Key counters (default / SIMD) |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| readers / uniform | 960 | 13.9 / 10.0 | 25.7 / 17.5 | 230.8 / 96.2 | 17860.9 / 19016.6 | bloom_skip 100%, zone_skip 95.3%, compression_ratio 0.173 / 0.173, disk_bytes 20766 / 20770 |
| writers / uniform | 120 | 749.0 / 705.4 | 2058.5 / 1502.5 | 4458.0 / 4210.5 | 2232.6 / 2377.1 | conflicts 0 / 0, maintenance_cycles 3 |
| readers / zipfian | 960 | 10.5 / 10.5 | 20.4 / 19.0 | 199.8 / 61.3 | 19021.0 / 19463.1 | bloom_skip 100%, zone_skip 95.1%, compression_ratio 0.166 / 0.166, disk_bytes 20096 / 20110 |
| writers / zipfian | 120 | 623.5 / 740.7 | 1476.8 / 1736.6 | 3380.2 / 4215.9 | 2377.6 / 2432.9 | conflicts 4 / 3, maintenance_cycles 3 |

#### `hnsw` — approximate nearest neighbours (128-D)

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Key counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| insert / clustered | 1024 | 168.5 / 152.4 | 361.1 / 328.5 | 635.1 / 484.1 | 5932.1 / 6559.4 | `simd_backend` scalar / avx512f, vectors 1024, dims 128 |
| top-10 unfiltered / ef=16 | 48 | 96.1 / 69.2 | 103.0 / 74.9 | 142.3 / 95.7 | 4817.4 / 6083.3 | recall@10 1.000 / 1.000 |
| top-10 unfiltered / ef=64 | 48 | 94.5 / 69.0 | 99.1 / 73.5 | 110.4 / 99.6 | 4906.4 / 6172.9 | recall@10 1.000 / 1.000 |
| top-10 unfiltered / ef=128 | 48 | 94.5 / 68.0 | 100.6 / 72.4 | 110.7 / 77.0 | 4915.4 / 6252.6 | recall@10 1.000 / 1.000 |
| 10% filtered / ef=64 | 48 | 32.7 / 27.0 | 36.6 / 30.3 | 51.8 / 39.8 | 17666.5 / 21420.0 | recall@10 1.000, eligible 103 |
| 50% filtered / ef=64 | 48 | 64.7 / 53.3 | 68.9 / 62.5 | 72.1 / 66.9 | 7618.1 / 9163.1 | recall@10 1.000, eligible 514 |

#### `fts-tql` — BM25 and end-to-end TQL

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Key counters (default / SIMD) |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| BM25 build / bulk index | 50 | 2866.0 / 2737.8 | 3281.3 / 2989.0 | 3370.3 / 3358.7 | 255.8 / 267.8 | documents 2000, vocabulary 64, cache_hits 2864 |
| BM25 top-10 multi-term search | 40 | 251.8 / 253.0 | 345.9 / 344.0 | 353.7 / 379.8 | 3967.8 / 3950.2 | fts_cache_hits 40, fts_cache_fills 1, catalog_fills 110, stats_fills 98 |
| TQL PointGet (record key) | 40 | 8.4 / 8.4 | 8.7 / 8.6 | 21.3 / 20.0 | 115506.8 / 115740.7 | cache_hits 2864 |
| TQL IndexOnlyScan | 40 | 409.0 / 413.0 | 416.4 / 431.1 | 525.8 / 523.7 | 2444.6 / 2420.9 | cache_hits 2864 |
| TQL two-hop RELATE traversal | 40 | 9.2 / 9.1 | 10.1 / 9.5 | 13.1 / 11.9 | 108049.7 / 109319.5 | edges 95, cache_hits 2864 |

#### `timeseries` — TIME_BUCKET, Zone-Map pruning, windows

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Key counters (default / SIMD) |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| zone-map / narrow window scan | 32 | 11972.0 / 11992.1 | 14291.4 / 15205.9 | 17458.3 / 19185.7 | 83.5 / 83.4 | zone_skip 100%, blocks_pruned 1360, blocks_read 0, probe_cache_misses 0, compression_ratio 0.187, disk_bytes 1197601 |
| TIME_BUCKET / downsampling / selective | 32 | 13762.7 / 11397.9 | 17151.1 / 13818.0 | 20511.2 / 13946.4 | 72.7 / 87.7 | rows_per_sec 29717 / 35882 |
| TIME_BUCKET / downsampling / full history | 32 | 38638.3 / 39835.0 | 43391.5 / 48749.9 | 43555.8 / 52209.5 | 25.9 / 25.1 | rows_per_sec 106007 / 102822 |
| window / row_number + rank | 8 | 13926.1 / 14527.8 | 19318.3 / 16864.7 | 19318.3 / 16864.7 | 71.8 / 68.8 | partitions 16, rows_processed 4096 |
| window / running sum | 8 | 7520.4 / 6890.2 | 9370.4 / 8480.1 | 9370.4 / 8480.1 | 133.0 / 145.1 | partitions 16, rows_processed 4096 |
| window / dense rank | 8 | 9694.5 / 10834.1 | 10920.4 / 12523.9 | 10920.4 / 12523.9 | 103.1 / 92.3 | partitions 16, rows_processed 4096 |
| window / sliding ROWS frame | 8 | 5583.7 / 7138.9 | 5901.2 / 9437.6 | 5901.2 / 9437.6 | 179.1 / 140.1 | ROWS BETWEEN 4 PRECEDING AND CURRENT ROW |

#### Scalar vs SIMD (`hnsw`, `avx512f`)

| Case | p50 µs scalar → SIMD | p50 Δ | Ops/s scalar → SIMD | QPS Δ | recall@10 |
| :--- | :--- | ---: | :--- | ---: | :--- |
| insert / clustered | 168.5 → 152.4 | −9.6% | 5932 → 6559 | +10.6% | — |
| top-10 unfiltered / ef=16 | 96.1 → 69.2 | −28.0% | 4817 → 6083 | +26.3% | 1.000 → 1.000 |
| top-10 unfiltered / ef=64 | 94.5 → 69.0 | −27.0% | 4906 → 6173 | +25.8% | 1.000 → 1.000 |
| top-10 unfiltered / ef=128 | 94.5 → 68.0 | −28.0% | 4915 → 6253 | +27.2% | 1.000 → 1.000 |
| 10% filtered / ef=64 | 32.7 → 27.0 | −17.4% | 17667 → 21420 | +21.2% | 1.000 → 1.000 |
| 50% filtered / ef=64 | 64.7 → 53.3 | −17.6% | 7618 → 9163 | +20.3% | 1.000 → 1.000 |

The SIMD feature changes only the HNSW distance kernels; WAL, MVCC, BM25, TQL,
and time-series cases stay within run-to-run variance. `avx512f` was selected
without `RUSTFLAGS=-C target-cpu=native` because runtime `OnceLock` dispatch
detects the CPU feature directly.

The default output is an ASCII/Markdown table; `--json` emits machine-readable
metrics with raw nanosecond percentiles and named counters. `--quick` runs the
same five suites with smaller workloads and is exercised by
`cargo test --workspace`.

Hot paths tuned from these measurements: a bounded LRU block cache keyed by
`(sstable_id, block_offset)` inside `StorageEngine`, an epoch-invalidated
in-memory catalog/statistics cache in `QueryEngine` (`cache_stats()` exposes
fill/hit counters), and eight-lane unrolled HNSW distance kernels. All remain
pure `std` under `#![forbid(unsafe_code)]`.

SSTable data blocks use a zero-dependency, safe LZ4-style compressor
(`CompressionCodec::Lz4Fast`, the default). A CRC-protected frame per block
stores the codec byte, uncompressed length, payload, and checksum; the CRC is
validated before decompression, and high-entropy or tiny blocks automatically
fall back to `CompressionCodec::None` so they never expand on disk. The block
cache stores **decompressed** bytes, so repeated point/range lookups pay no
decompression cost. `StorageEngine::storage_stats()` reports
`compression_ratio`, `disk_bytes`, and per-codec block counts; reopening and
compaction preserve both the data and its telemetry.

The TQL hot path now targets sub-millisecond p50: `Transaction::get_with` decodes
`RowView` fields from borrowed MemTable/block-cache slices; bounded prefix/range
scans push their bounds into storage; `FtsPostingCache` reuses decoded postings
across queries with epoch + MVCC-watermark invalidation and top-k score pruning;
the CBO emits `IndexOnlyScan` when the index tuple and `RecordId` cover all
referenced fields; and graph hops deduplicate frontiers and decode peers from
adjacency keys without intermediate row fetches. `EXPLAIN` reports
`IndexOnlyScan` for covered secondary predicates.

Analytical scans use a 128-row columnar path: `VectorBatch` decodes only the
referenced fields into typed `ColumnVec` primitives with compact NULL bitmaps,
`SelectionVector` filters them without copying values, and the batch buffers
are reused across chunks. The CBO selects `VectorTimeBucketAgg` for
`TIME_BUCKET` rollups and `VectorWindowEval` for analytic windows; multiple
`OVER` clauses with the same partition/order signature share one row-permutation
sort. `QueryEngine::with_vectorization(false)` switches back to the row
bytecode VM, and parity tests assert byte-identical results across batch
boundaries, sparse NULLs, pre-epoch timestamps, and sliding frames.

## Boundary hardening and deterministic mutation coverage

All binary decoders return structured errors for malformed input. Limits are
checked **before** any buffer allocation: `MAX_TKYN_FRAME_BYTES` and
`MAX_PAYLOAD` (16 MiB) for `TKYN` frames, `MAX_PG_MESSAGE_BYTES` (16 MiB) for
PostgreSQL messages, a 16 MiB decompressed cap for LZ4 blocks, and count-vs-
remaining-bytes checks for snapshot entries, SSTable indexes, and result-set
rows/columns/vectors. The TQL Pratt parser caps recursion at
`MAX_PARSE_DEPTH = 64`, so deeply nested parentheses or operators return
`QueryError::Syntax` rather than overflowing the stack.

`takyonic-core/src/mutation.rs` is a zero-dependency harness (`SplitMix64` +
`Xoshiro256StarStar`) that replays fixed-seed byte mutations: truncation at
every boundary, bit/byte flips, insertions, deletions, splicing, boundary
integers (`0`, `1`, `-1`, `i16::MIN`, `u16::MAX`, `i32::MIN`, `u32::MAX`,
`i64::MIN/MAX`, `usize::MAX`), and adversarial streams. `cargo test --workspace`
runs 19,000+ deterministic cases: 5,120 `RecordView`, 5,632 storage frames
(LZ4/WAL/snapshot/SSTable), 5,120 TQL statements, 3,072 `TKYN` frames, and
5,120 PostgreSQL Simple/Extended messages, plus deep-nesting and startup-length
boundary tests. No third-party fuzzing crate is used.

See [`ROADMAP.md`](ROADMAP.md) for phase status and [`AGENTS.md`](AGENTS.md) for engineering invariants.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
