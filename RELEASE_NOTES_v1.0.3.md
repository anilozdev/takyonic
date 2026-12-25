# Takyonic v1.0.3 — Release Notes

**Release date:** 2026-12-25 · **Git tag:** `v1.0.3`

Patch release on v1.0.2. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`.

Pushing the tag `v1.0.3` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.0.3.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### `COPY ... TO STDOUT` session visibility

`COPY ... TO STDOUT` now reads through the open PostgreSQL session
transaction, matching `SELECT` and `COPY FROM STDIN`. After `BEGIN` and an
uncommitted `INSERT`, `COPY table TO STDOUT` previously streamed only
previously committed rows because `copy_out` always opened a fresh
auto-commit snapshot. When a session transaction is open, `COPY TO` now
runs through `execute_with_transaction`.

### DML `row_count` statistics

v1.0.2 batched multi-row `INSERT` statistics, but `DELETE` left `row_count`
unchanged and `INSERT ... ON CONFLICT` skipped statistics entirely. The
planner and virtual `pg_class` catalog then overestimated table size until
`ANALYZE`.

- `DELETE` decrements `row_count` once per statement
  (`StatsStore::observe_deletes`).
- `TRUNCATE` clears `row_count` (`StatsStore::observe_truncate`).
- `INSERT ... ON CONFLICT` observes only rows that were actually inserted.
- `UPDATE` leaves `row_count` unchanged.

HyperLogLog sketches and histograms are still rebuilt by `ANALYZE`, because
sketches cannot remove observations. Each of these statements persists
statistics in one WAL commit.

### Maintenance

No dependency, audit, or workflow change shipped in this patch. Catalog
lookups drop a redundant `Vec::as_slice` so `cargo clippy --workspace
--all-targets -- -D warnings` stays clean on rustc 1.101.0
(`clippy::unnecessary_as_slice`). The group-commit hysteresis test now
asserts drained streak and one-batch-per-commit after concurrent load, and
keeps a stall bound with a Windows `fsync` jitter margin. `Cargo.lock`
contains only the six workspace crates, and the workflows remain on
`actions/checkout@v7`, `Swatinem/rust-cache@v2`, and
`dtolnay/rust-toolchain@stable`.

## Guarantees

- **Six workspace crates at `1.0.3`:** `takyonic-core`, `takyonic-storage`,
  `takyonic-index`, `takyonic-query`, `takyonic-net`, `takyonic-bench`.
  Only the first five are published.
- **Zero third-party dependencies:** `std` and workspace crates only.
- **Memory safety:** default builds enforce `#![forbid(unsafe_code)]`;
  the opt-in `simd` feature isolates intrinsics in one module under `deny`.
- **Deterministic errors:** no `.unwrap()` / `.expect()` in library code of
  `takyonic-core`, `takyonic-storage`, `takyonic-query`, and `takyonic-index`.

## CLI quickstart

```bash
cargo run -p takyonic-net --bin takyonic -- \
  --data-dir ./data \
  --listen 127.0.0.1:7080 \
  --pg-listen 127.0.0.1:7081

cargo run --release -p takyonic-bench -- --filter wal
```

`takyonic --version` → `takyonic 1.0.3`; `takyonic-bench --version` →
`takyonic-bench 1.0.3`. `version()` reports
`PostgreSQL 16.0 (Takyonic 1.0.3)` and the pgwire `server_version`
ParameterStatus is `takyonic-1.0.3`. Both strings are the same length as in
1.0.2.

The product overview, compatibility matrix, and v1.0.0 hardening notes stay in
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The previous patches are
in [`RELEASE_NOTES_v1.0.2.md`](RELEASE_NOTES_v1.0.2.md) and
[`RELEASE_NOTES_v1.0.1.md`](RELEASE_NOTES_v1.0.1.md). The capability list for
this patch is in [`CHANGELOG.md`](CHANGELOG.md).
