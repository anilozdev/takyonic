# Takyonic — Agent and Developer Operational Rules (`AGENTS.md`)

This document defines binding architectural rules, memory safety boundaries, and coding standards for AI coding agents and human developers working on the **Takyonic** database engine.

---

## 1. Core Engineering Principles

1. **Zero `unsafe` Policy:** `#![forbid(unsafe_code)]` is enforced across the entire workspace. Memory safety must be guaranteed strictly through Rust's ownership and lifetime rules. If an exceptional hardware-level optimization is ever proposed, it may only be considered in an isolated submodule with exhaustive Miri verification and architectural approval.
2. **Zero External C/C++ Dependencies:** Linking via FFI to C/C++ libraries such as RocksDB, SQLite, or OpenSSL is strictly prohibited. All storage structures, cryptographic checksums (CRC32/xxHash), network protocols, and index structures must be implemented in pure Rust (`std`).
3. **Zero-Copy First:** Data read from disk or network sockets must not be unnecessarily cloned into `String` or `Vec<u8>` within the query execution layer. Use `&[u8]` slices and arena-allocated references wherever possible.
4. **Deterministic Error Handling:** Using `.unwrap()` or `.expect()` in production code within core library crates (`takyonic-core`, `takyonic-storage`, `takyonic-query`, `takyonic-index`) is forbidden. All errors must be explicitly propagated using `thiserror` or custom `Result<T, TakyonError>` types.

---

## 2. Workspace and Module Boundaries

Agents must strictly preserve the directed acyclic graph (DAG) of dependencies between crates when generating or modifying code:

```text
takyonic-net
  ├── takyonic-query
  │     ├── takyonic-index
  │     └── takyonic-storage
  │           └── takyonic-core
```

* **`takyonic-core`:** Must not depend on any other Takyonic crate. Contains only core data types, zero-copy binary serialization, the arena allocator, and error definitions.
* **`takyonic-storage`:** Depends solely on `takyonic-core`. Implements the WAL, MemTable, SSTable, Compaction, and MVCC mechanisms. Has zero knowledge of the query language (TQL).
* **`takyonic-index`:** Consumes interfaces from `takyonic-core` and `takyonic-storage`. Manages ART trees, graph edge prefixes, HNSW, and BM25 structures.
* **`takyonic-query`:** Contains the Pratt parser, AST, Cost-Based Optimizer (CBO), and register-based bytecode VM.
* **`takyonic-net`:** Provides the embedded API (`Takyonic::open`), binary TCP server, and PostgreSQL wire protocol compatibility layer.

---

## 3. Coding Standards and Performance Rules

* **Memory Allocation:** Avoid heap allocations inside the query execution hot path. Use the `QueryArena` structure from `takyonic-core` for transient AST nodes and intermediate computation values.
* **Concurrency:** Avoid global `Mutex` or `RwLock` locks. Favor message passing (SPSC/MPSC channels) and lock-free atomic primitives aligned with a Thread-per-Core execution model.
* **Naming Conventions:**
  * File and module names: `snake_case` (e.g., `zone_map.rs`, `wal_writer.rs`).
  * Struct and Enum names: `PascalCase` (e.g., `RecordId`, `SnapshotTx`).
  * Binary format constants and magic bytes: `SCREAMING_SNAKE_CASE` (e.g., `SSTABLE_MAGIC_BYTES`).

---

## 4. Testing and Verification Protocol

Before any pull request or agent code output is considered complete, it must pass the following checks:

1. **Build and Linter:** `cargo clippy --workspace --all-targets -- -D warnings` must pass with zero warnings.
2. **Deterministic Simulation Testing (DST):** Changes to the storage and MVCC layers must be verified against simulation tests modeling random disk I/O latencies and abrupt process crashes.
3. **Binary Format Compatibility:** Round-trip unit tests (`encode -> decode -> assert_eq`) are mandatory for any byte layout changes in `takyonic-core`.
4. **Benchmark Verification:** Hot-path modifications must not introduce latency or allocation regressions in `criterion` benchmarks.

---

## 5. Agent Communication and Planning Format

* Before implementing a new feature, clearly define the public traits and interfaces for the target crate.
* Any modification to binary file formats (WAL records, SSTable blocks, Record byte layouts) must be updated simultaneously in the byte diagrams within `ARCHITECTURE.md`.