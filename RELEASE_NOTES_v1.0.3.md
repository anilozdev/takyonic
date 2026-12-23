# Takyonic v1.0.3 — Release Notes

**Release date:** 2026-12-23 · **Git tag:** `v1.0.3`

Patch release on v1.0.2. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`.

Pushing the tag `v1.0.3` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.0.3.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### `COPY ... TO STDOUT` session transactions

`COPY ... TO STDOUT` now reads through the open PostgreSQL session
transaction, matching `SELECT` and `COPY FROM STDIN`. A `BEGIN` block that
inserts a row and then copies the table previously exported only committed
rows, because `COPY TO` opened a fresh auto-commit read. Uncommitted inserts
in that session are now visible to `COPY TO`, and a later `ROLLBACK` still
hides them from a subsequent copy.

### Live `row_count` statistics for DML

`DELETE`, `TRUNCATE`, and `INSERT ... ON CONFLICT` now keep live `row_count`
statistics in one WAL commit per statement. `DELETE` decrements `row_count`
by the number of rows removed. `TRUNCATE` clears it. An `ON CONFLICT` insert
of a new row increments `row_count`; `DO UPDATE` and a skipped `DO NOTHING`
leave it unchanged. `UPDATE` also leaves `row_count` unchanged. HyperLogLog
cannot remove observations, so field sketches are still rebuilt by `ANALYZE`.

### Maintenance

No dependency, audit, or workflow change shipped in this patch. On rustc
1.100.1, `cargo clippy --workspace --all-targets -- -D warnings` was clean,
`Cargo.lock` contains only the six workspace crates, and the workflows remain
on `actions/checkout@v7`, `Swatinem/rust-cache@v2`, and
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
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The previous patch is in
[`RELEASE_NOTES_v1.0.2.md`](RELEASE_NOTES_v1.0.2.md). The capability list for
this patch is in [`CHANGELOG.md`](CHANGELOG.md).
