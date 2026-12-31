# Takyonic v1.2.0 — Release Notes

**Release date:** 2026-12-31 · **Git tag:** `v1.2.0`

Minor release on v1.1.0. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`. The new SQL functions are
backward compatible.

Pushing the tag `v1.2.0` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.2.0.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### `GREATEST` and `LEAST`

`GREATEST(...)` and `LEAST(...)` return the maximum or minimum of their
arguments. `NULL` arguments are skipped. The result is `NULL` when every
argument is `NULL`. Remaining values must be comparable. Both functions
accept `pg_catalog.` qualification and require at least one argument.

### PostgreSQL string functions

`CONCAT` concatenates the text representation of its arguments and skips
`NULL`s, returning an empty string when every argument is `NULL`.
`CONCAT_WS` uses the first argument as the separator and returns `NULL`
when that separator is `NULL`.

Also included: `REPLACE`, `LEFT`, `RIGHT`, `LPAD`, `RPAD`, `LTRIM`,
`RTRIM`, `STRPOS`, `REVERSE`, `REPEAT`, `INITCAP`, and `SPLIT_PART`.
`LEFT` and `RIGHT` accept negative lengths and remain JOIN keywords unless
called as functions, including `pg_catalog.left(...)`. `SPLIT_PART` accepts
negative field numbers.

### Maintenance

The weekly audit on rustc 1.101.0 found `cargo fmt --check`, clippy
`-D warnings` (default and `--features simd`), workspace tests, and
`cargo audit` clean. GitHub Actions remain on `actions/checkout@v7`,
`Swatinem/rust-cache@v2`, and `dtolnay/rust-toolchain@stable`. docs.rs built
`1.1.0` of all five published crates. `Cargo.lock` still contains only the
six workspace crates. There were no open issues or Dependabot pull requests.

## Guarantees

- **Six workspace crates at `1.2.0`:** `takyonic-core`, `takyonic-storage`,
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

`takyonic --version` → `takyonic 1.2.0`; `takyonic-bench --version` →
`takyonic-bench 1.2.0`. `version()` reports
`PostgreSQL 16.0 (Takyonic 1.2.0)` and the pgwire `server_version`
ParameterStatus is `takyonic-1.2.0`. Both strings are the same length as in
1.1.0.

The product overview, compatibility matrix, and v1.0.0 hardening notes stay in
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The previous minor and
patches are in [`RELEASE_NOTES_v1.1.0.md`](RELEASE_NOTES_v1.1.0.md),
[`RELEASE_NOTES_v1.0.3.md`](RELEASE_NOTES_v1.0.3.md),
[`RELEASE_NOTES_v1.0.2.md`](RELEASE_NOTES_v1.0.2.md) and
[`RELEASE_NOTES_v1.0.1.md`](RELEASE_NOTES_v1.0.1.md). The capability list for
this minor release is in [`CHANGELOG.md`](CHANGELOG.md).
