# Takyonic v1.0.1 — Release Notes

**Release date:** 2026-12-14 · **Git tag:** `v1.0.1`

Patch release on v1.0.0. The on-disk WAL, SSTable, snapshot, and
`obsolete-files` formats are unchanged. No third-party dependency was added.
`takyonic-bench` stays `publish = false`.

Pushing the tag `v1.0.1` is what [`.github/workflows/release.yml`](.github/workflows/release.yml)
publishes: the tag must equal `v` plus the workspace version, every published
crate must be that version, and this file must be named
`RELEASE_NOTES_v1.0.1.md`. Publishing order is `takyonic-core`,
`takyonic-storage`, `takyonic-index`, `takyonic-query`, `takyonic-net`.

## What changed

### Commit-ticket handoff

The FIFO commit-pipeline lock still grants the critical section in arrival
order. Unlock now wakes only the next ticket's condvar instead of every
waiter, so a commit batch no longer thunders the herd. The critical section
is still exclusive: validation, WAL append and sync, MemTable apply, and
timestamp publication stay serialized.

Headline, measured on a 4-core Linux host with the WAL on tmpfs
(`takyonic-bench --filter wal`, three runs, rustc 1.100.1; these are not the
README NVMe numbers):

| Case | Before | After |
| :--- | :--- | :--- |
| 16 threads, immediate commit | 53.0k tx/s, p99 0.38 ms | 99.7k tx/s, p99 0.19 ms |
| 8 threads, immediate commit | 73.8k tx/s | 94.3k tx/s, lower p99 |
| Coalesced commits | — | within run-to-run noise |

One 16-thread immediate run after the change had a p99 of 0.45 ms; the median
of the three runs is the 0.19 ms figure above. Single-thread throughput stayed
inside the noise of a 64-operation sample.

### `llms.txt` and runnable examples

Root [`llms.txt`](llms.txt) follows llmstxt.org: a title, a short summary, and
links to the README, the five crate docs, the changelog, `AGENTS.md`,
`ROADMAP.md`, and the embedded, transaction, and pgwire examples. The example
sources are the fenced snippets in `llms.txt` and are also documentation tests
on `Takyonic::open`, `Takyonic::transaction`, and `PgServer::bind`. Crate-doc
links in that file still point at the published docs.rs pages for 1.0.0 until
this version is on crates.io.

### Maintenance

No dependency, audit, or workflow change shipped in this patch. On rustc
1.100.1, `cargo clippy --workspace --all-targets -- -D warnings` was clean,
`cargo audit` 0.23.0 reported no advisories, `Cargo.lock` contains only the
six workspace crates, and the workflows were already on `actions/checkout@v7`
(7.0.1), `Swatinem/rust-cache@v2` (2.9.3), and `dtolnay/rust-toolchain@stable`.

## Guarantees

- **Six workspace crates at `1.0.1`:** `takyonic-core`, `takyonic-storage`,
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

`takyonic --version` → `takyonic 1.0.1`; `takyonic-bench --version` →
`takyonic-bench 1.0.1`. `version()` reports
`PostgreSQL 16.0 (Takyonic 1.0.1)` and the pgwire `server_version`
ParameterStatus is `takyonic-1.0.1`. Both strings are the same length as in
1.0.0.

The product overview, compatibility matrix, and v1.0.0 hardening notes stay in
[`RELEASE_NOTES_v1.0.0.md`](RELEASE_NOTES_v1.0.0.md). The capability list for
this patch is in [`CHANGELOG.md`](CHANGELOG.md).
