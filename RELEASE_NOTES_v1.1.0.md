# Takyonic v1.1.0 — Release Notes

**Release date:** 2026-12-29 · **Git tag:** `v1.1.0`

Minor release on v1.0.3. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`. The new SQL, UNIQUE, `ON CONFLICT`,
and savepoint behaviour is backward compatible.

Pushing the tag `v1.1.0` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.1.0.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### `RIGHT` and `FULL OUTER JOIN`

`RIGHT [OUTER] JOIN` keeps unmatched right rows with NULL padding on the
left. `FULL [OUTER] JOIN` keeps unmatched rows from both sides. Empty
inputs recover declared column names so qualified projections still
resolve. `NULL` join keys never match. `LEFT JOIN` behaviour is unchanged.

### UNIQUE `NULLS DISTINCT` and named-column `ON CONFLICT`

UNIQUE indexes now treat NULL as distinct, matching PostgreSQL
`NULLS DISTINCT`. Several rows may store NULL in a UNIQUE column.
`INSERT ... ON CONFLICT (columns)` matches the named conflict columns only
and never treats a NULL target as a conflict.

### Savepoints

PostgreSQL `SAVEPOINT`, `RELEASE SAVEPOINT`, and `ROLLBACK TO SAVEPOINT`
snapshot and restore the session write set. `ROLLBACK TO SAVEPOINT` clears
an aborted transaction (`25P02`) so later statements can run.

Public storage `Transaction` methods `savepoint`,
`rollback_to_savepoint`, and `release_savepoint` restore or drop a named
write-set snapshot. `llms.txt` documents those APIs and the UNIQUE /
`ON CONFLICT` behaviour with runnable examples.

### Maintenance

The weekly audit on rustc 1.101.0 found `cargo fmt --check`, clippy
`-D warnings` (default and `--features simd`), workspace tests, `cargo audit`,
and `cargo outdated` clean. GitHub Actions remain on `actions/checkout@v7`,
`Swatinem/rust-cache@v2`, and `dtolnay/rust-toolchain@stable`. docs.rs built
`1.0.3` of all five published crates. The `takyonic-storage` savepoint
example is renamed to `storage_savepoint` so workspace `--all-targets`
builds no longer warn about an output filename collision with the
`takyonic-net` `savepoint` example. `Cargo.lock` still contains only the
six workspace crates.

## Guarantees

- **Six workspace crates at `1.1.0`:** `takyonic-core`, `takyonic-storage`,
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

`takyonic --version` → `takyonic 1.1.0`; `takyonic-bench --version` →
`takyonic-bench 1.1.0`. `version()` reports
`PostgreSQL 16.0 (Takyonic 1.1.0)` and the pgwire `server_version`
ParameterStatus is `takyonic-1.1.0`. Both strings are the same length as in
1.0.3.

The product overview, compatibility matrix, and v1.0.0 hardening notes stay in
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The previous patches are
in [`RELEASE_NOTES_v1.0.3.md`](RELEASE_NOTES_v1.0.3.md),
[`RELEASE_NOTES_v1.0.2.md`](RELEASE_NOTES_v1.0.2.md) and
[`RELEASE_NOTES_v1.0.1.md`](RELEASE_NOTES_v1.0.1.md). The capability list for
this minor release is in [`CHANGELOG.md`](CHANGELOG.md).
