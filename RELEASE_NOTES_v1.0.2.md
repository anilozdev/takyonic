# Takyonic v1.0.2 — Release Notes

**Release date:** 2026-12-19 · **Git tag:** `v1.0.2`

Patch release on v1.0.1. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`.

Pushing the tag `v1.0.2` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.0.2.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### Multi-row `INSERT` statistics

A multi-row `INSERT` now updates table statistics in a single WAL commit
(`StatsStore::observe_rows`) instead of one commit per row. A 25-row insert
previously issued 26 durability syncs: one for the data and one per
statistics observation. Histograms are still rebuilt by `ANALYZE`.

### `TCP_NODELAY` on wire sockets

PostgreSQL (`PgServer`), binary TCP (`Server`), and `TcpClient` sockets now
enable `TCP_NODELAY`. Extended Query replies are small packets; Nagle plus
delayed ACK added about 40 ms per statement on Linux and about 200 ms on
Windows, which could stall CI long enough for a 15-second SLT read timeout
to fire.

### SLT harness

The SLT harness raises the socket timeout to 60 seconds, enables
`TCP_NODELAY` on the client, and includes the failing SQL on socket errors.
Coverage of the `.slt` corpus is unchanged.

### `llms.txt`

Crate-reference links in root [`llms.txt`](llms.txt) now point at docs.rs
`/latest/` pages, so they stay current across releases. The example sources
remain the fenced snippets in that file and are also documentation tests.

### Maintenance

No dependency, audit, or workflow change shipped in this patch. On rustc
1.100.1, `cargo clippy --workspace --all-targets -- -D warnings` was clean,
`Cargo.lock` contains only the six workspace crates, and the workflows remain
on `actions/checkout@v7`, `Swatinem/rust-cache@v2`, and
`dtolnay/rust-toolchain@stable`.

## Guarantees

- **Six workspace crates at `1.0.2`:** `takyonic-core`, `takyonic-storage`,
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

`takyonic --version` → `takyonic 1.0.2`; `takyonic-bench --version` →
`takyonic-bench 1.0.2`. `version()` reports
`PostgreSQL 16.0 (Takyonic 1.0.2)` and the pgwire `server_version`
ParameterStatus is `takyonic-1.0.2`. Both strings are the same length as in
1.0.1.

The product overview, compatibility matrix, and v1.0.0 hardening notes stay in
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The previous patch is in
[`RELEASE_NOTES_v1.0.1.md`](RELEASE_NOTES_v1.0.1.md). The capability list for
this patch is in [`CHANGELOG.md`](CHANGELOG.md).
