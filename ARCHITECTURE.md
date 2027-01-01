# Takyonic — System Architecture and Technical Design (`ARCHITECTURE.md`)

**Takyonic** is a hybrid, pure-Rust database engine combining PostgreSQL’s Cost-Based Optimizer (CBO), strict ACID/MVCC isolation, and analytical scanning capabilities with SurrealDB’s `JOIN`-free direct record links, multi-model flexibility, and sequential log-structured (LSM) write throughput.

---

## 1. High-Level Architectural Overview

Takyonic decouples compute (query execution) from storage through clean, well-defined traits:

```text
+-----------------------------------------------------------------------+
|                      Client & Protocol Layer                          |
|   [Embedded Rust API]   [Takyon Binary TCP]   [PostgreSQL Wire Subset]|
+-----------------------------------+-----------------------------------+
                                    |
+-----------------------------------v-----------------------------------+
|                    Query Engine (takyonic-query)                      |
|  [Pratt Parser] -> [AST] -> [Hybrid CBO Planner] -> [Bytecode VM]     |
+-------------------+-------------------------------+-------------------+
                    |                               |
+-------------------v-----------+   +---------------v-------------------+
| Index Layer (takyonic-index)  |   | Storage Engine (takyonic-storage) |
| [ART] [Graph] [HNSW] [BM25]   |   | [MVCC Manager] [Zone-Map Scanner] |
+-------------------+-----------+   +---------------+-------------------+
                    |                               |
                    +---------------+---------------+
                                    |
+-----------------------------------v-----------------------------------+
|                    TakyonKV Core Storage                              |
|        [CRC32 WAL]  --->  [ART MemTable]  --->  [Zone-Map SSTable]    |
+-----------------------------------------------------------------------+
```

---

## 2. Crate Structure and Component Details

### 2.1. `takyonic-core`: Zero-Copy Binary Record Format
Records are stored on disk and in the block cache using an aligned header and field offset table. This layout enables `O(1)` random field access without deserializing the entire row.

```text
+----------------+----------------+-------------------+-----------------------+
| Magic & Flags  | Field Count    | Offset Table      | Raw Payload Bytes     |
| (4 Bytes)      | (2 Bytes)      | (N * 4 Bytes)     | (Variable Length)     |
+----------------+----------------+-------------------+-----------------------+
```

#### V1 concrete byte layout (implemented in Phase 1)

The header is padded to 12 bytes so the offset table and every field start on a
4-byte boundary. Field offsets in the table are **absolute byte offsets** from
the start of the record. All integers are little-endian except record keys.

```text
 Offset  Size  Field
 +------+------+------------------------------------------------------------+
 | 0    | 2    | MAGIC = 0x54 0x4B ("TK")                                   |
 | 2    | 1    | FORMAT_VERSION = 1                                         |
 | 3    | 1    | FLAGS (all bits reserved; must be 0 in v1)                 |
 | 4    | 2    | FIELD_COUNT (u16 LE, 0 ..= 65535)                          |
 | 6    | 4    | RECORD_LEN (u32 LE; total bytes incl. trailing alignment)  |
 | 10   | 2    | RESERVED (must be 0; keeps the table 4-byte aligned)       |
 | 12   | N*4  | OFFSET TABLE: N absolute u32 LE offsets                    |
 | 12+4N| var  | PAYLOAD: [tag:u8][value bytes][zero pad to 4-byte boundary]|
 +------+------+------------------------------------------------------------+
```

Field payload encodings (tag byte first):

```text
 tag  type        value bytes                                   total (unpadded)
 0x00 Null        none                                          1
 0x01 Bool        0x00 / 0x01                                   2
 0x02 Int64       i64 LE                                        9
 0x03 Float64     f64 bits LE                                   9
 0x04 Decimal     i128 mantissa LE + u8 scale (0 ..= 18)        18
 0x05 String      u32 LE byte length + UTF-8 bytes              5 + len
 0x06 Bytes       u32 LE byte length + raw bytes                5 + len
 0x07 Timestamp   i64 LE nanoseconds since Unix epoch           9
 0x08 RecordId    u32 BE table id + u32 BE key length + key     9 + key_len
 0x09 Vector      u32 LE element count + count * f32 LE bits    5 + 4*count
```

`RecordId` deterministic key encoding (used by indexes and graph edges):

```text
 +---------------+------------------+----------------------+
 | table_id (4B) | key_length (4B)  | key bytes (variable) |
 | big-endian    | big-endian u32   | raw                  |
 +---------------+------------------+----------------------+
```

Big-endian integers make byte-wise comparison equal to `(table_id, key)`
ordering, enabling ART prefix scans.

**Validation performed by `RecordView::new`** (all failures are returned as
`TakyonicError`, never panics): minimum header length, magic, version, flags,
reserved bytes, `FIELD_COUNT` limit, `RECORD_LEN == slice.len()`, 4-byte record
alignment, table fits in the record, offsets in bounds, 4-byte alignment,
strictly increasing offsets, canonical contiguous padding (padding bytes must
be zero), known type tags, boolean byte values, decimal scale, and all length
prefixes. UTF-8 is validated lazily when a string field is read. Field access
returns borrowed `&str`, `&[u8]`, `RecordIdRef`, `VectorRef`, or typed scalars
without deserialising the record or allocating.

* **Core Data Types:** `Null`, `Bool`, `Int64`, `Float64`, `Decimal`, `String`, `Bytes`, `Timestamp`, `RecordId(TableId, KeyBytes)`, `Vector(Vec<f32>)`.
* **QueryArena:** A query-scoped chunked bump allocator (`Arena` / `QueryArena`) that frees all intermediate AST and execution allocations in one deterministic `reset()` once the query completes.

### 2.2. `takyonic-storage`: TakyonKV and MVCC Engine
* **Write Path:**
  1. Transaction records are appended sequentially to a CRC32-checksummed **WAL (Write-Ahead Log)**.
  2. Records are concurrently inserted into an in-memory **ART (Adaptive Radix Tree) MemTable**.
  3. Once the MemTable reaches its threshold (default 64 MB), it becomes immutable and flushes asynchronously to disk as an **SSTable**.
* **Zone-Map Enabled SSTables:** Every 16 KB data block header stores `min` and `max` metadata for numeric and temporal fields. Analytical range queries skip non-matching blocks without reading them from disk.
* **MVCC (Snapshot Isolation):** Each record version is keyed by `(KeyBytes, tx_commit_ts)`. Readers access the latest committed version `<= read_ts`, ensuring readers never block writers and writers never block readers.

#### V1 WAL frame layout (implemented in Phase 2)

```text
Segment file: wal-{segment_id:020}.log
  Segment header (16 bytes):
    0..4   MAGIC = b"TKWL"
    4      VERSION = 1
    5..8   RESERVED (zero)
    8..16  SEGMENT_ID (u64 LE)

  Frame header (40 bytes), repeated sequentially:
    0..8   LSN (u64 LE)
    8..16  TX_ID (u64 LE)
    16     OP_TYPE: 1 Put | 2 Delete | 3 Commit | 4 Abort
    17..24 RESERVED (zero)
    24..32 COMMIT_TS (u64 LE, meaningful on Commit frames)
    32..36 KEY_LEN (u32 LE)
    36..40 VALUE_LEN (u32 LE)

  Frame body: [KEY bytes][VALUE bytes]
  Frame tail: CRC32 (u32 LE) over header + key + value (IEEE 802.3, poly 0xEDB88320)
```

Recovery validates every CRC, buffers pending writes per `TX_ID`, and applies
them only when a matching `Commit` frame is seen. The first torn or corrupt
frame terminates replay for that segment; `WalReader::truncate_torn_tails`
physically truncates it to the last valid offset. Aborted and uncommitted
transactions are discarded. Segments are rotated by size and deleted only
after their contents are durable in an SSTable.

#### WAL group commit (added in Phase 5 hardening)

```text
concurrent commits -> [Mutex<GroupState> + Condvar]
  leader: wait until deadline OR max_txns/max_bytes (followers notify_one early)
  leader: sub-millisecond windows yield-spin; >=1 ms windows use wait_timeout
  leader: FCW check for every member under one commits-lock critical section
  leader: append each member's Put/Delete+Commit frames with individual CRC32
  leader: ONE write stream + ONE sync_data/fsync for the whole batch
  leader: apply all versions to the active MemTable, publish commit boundary
  followers: wake on per-batch Condvar with their own CommitInfo / WriteConflict
```

`GroupCommitConfig { delay, max_txns, max_bytes, adaptive_single_writer }`
controls coalescing. A lone active writer (`active_writers <= 1`) skips the
window entirely only when the coordinator's `concurrency_streak` has drained:
any batch with `>= 2` transactions or simultaneous writers replenishes the
streak to `8` batches, and each single-transaction flush decrements it. This
hysteresis prevents a transient dip to one writer under sustained load from
collapsing the coalescing window, while a genuinely single-threaded workload
still syncs immediately. The
default `delay` is 200 us (NVMe-class `sync_data`), `Duration::ZERO` disables
the window entirely. A follower that pushes the queue to `max_txns` or
`max_bytes` calls `Condvar::notify_one` immediately, so a full batch never
sleeps out the remaining window. Sub-millisecond delays use bounded
`thread::yield_now()` polling instead of `wait_timeout`, avoiding the ~15 ms
OS timer quantum on Windows. Batches are applied one at a time under a
first-come, first-served ticket lock (`commit_pipeline`): a plain `Mutex` let a
just-released leader barge back in, starving other committers (16 immediate
committers measured pipeline-lock waits of p50 0 us but p99 32-36 ms and max
51-54 ms against roughly 0.3 ms per sync), whereas the ticket lock bounds a
commit's wait by the number of batches ahead of it. Recovery replays a valid prefix of a coalesced
batch frame-by-frame: intact transactions before a torn frame remain committed,
while the torn transaction's pending writes are discarded.

#### State-machine snapshot format (added in Phase 5 hardening)

```text
+--------+---------+------------+------------+--------------------------+---------+
| MAGIC  | VERSION | READ_TS    | ENTRY_CNT  | [key_len][key][val_len]  | CRC32   |
| 8 B    | 1 B     | u64 LE     | u32 LE     | [value] ...              | u32 LE  |
+--------+---------+------------+------------+--------------------------+---------+

MAGIC = b"TKSNAPV1"    CRC32 over every byte before the final field.
```

Exports contain all live keys sorted by key — including `_sys/` catalog and
statistics plus `_idx/` secondary/graph/FTS/HNSW entries. `install_snapshot`
validates the CRC, rotates the WAL to a fresh segment, replaces MemTables and
SSTables, and advances the MVCC clock in place (no restart).

#### TQL backup/restore and cache invalidation

```text
BACKUP [DATABASE] TO <path_expr>       -> QueryEngine::backup_to
  export_snapshot -> TKSNAPV1 bytes -> <path>.tmp.<pid>
  File::write_all + File::sync_all + fs::rename(<tmp>, <path>)
  result row: (path, bytes_written, snapshot_ts)

RESTORE [DATABASE] FROM <path_expr>    -> QueryEngine::restore_from
  fs::read -> SnapshotData::from_bytes (magic + CRC32 validation)
            -> install_snapshot (only after validation succeeds)
            -> MetadataCache::invalidate (schema epoch++)
            -> FtsPostingCache::invalidate (FTS epoch++)
  result row: (path, bytes_read, restored_ts)
```

The temporary sibling and atomic rename mean an interrupted backup never
leaves a partial target file. Both path expressions accept string literals and
`$n` parameters. Missing files, truncated images, CRC32 mismatches, and I/O
failures return structured `QueryError::Backup`/`QueryError::Restore` without
touching live state. The CLI exposes the same operations as
`--backup <path>`/`--restore <path>` alongside `--data-dir` and `--exec`.

#### MVCC key encoding (implemented in Phase 2)

```text
BTreeMap key = [ user_key bytes ][ !(commit_ts) : 8 bytes big-endian ]

Bloom-filtered SSTable key = raw user_key bytes
```

Inverting the timestamp sorts the newest version first for each user key,
making a snapshot read a single ordered seek to the first version whose
`commit_ts <= read_ts`. Prefix scans use a radix byte-trie over user keys;
range scans use inclusive/exclusive MVCC-key bounds with decoded-key checks.
`Transaction::prefix_scan`/`range_scan` translate prefixes into `[start, end)`
bounds and pass them to `MemTable::range_scan` (ordered `BTreeMap::range`, early
break at the upper bound) and `SsTableReader::range_scan`; they no longer walk
every stored key before filtering.

Version resolution in `collect_bounded` retains committed tombstones: a newer
delete must mask older versions still living in other memtables or SSTables.
Only after the winning version per key is selected do
`Transaction::prefix_scan`/`range_scan` drop tombstone entries. Without this,
`DELETE` and `TRUNCATE` rows resurrected from earlier SSTable levels.

#### Zero-copy borrowed lookups

```text
Transaction::get_with(key, F: FnOnce(&[u8]) -> R)
  own writes          -> f(value slice)
  active/immutable    -> MvccEntryRef.value (&[u8] into the MemTable)
  SSTable blocks      -> SsTableReader::get_ref -> ValueSlice(Arc<Vec<u8>>, range)
                         from the bounded LRU block cache; f(&slice)
```

The callback receives borrowed bytes only; no intermediate `Vec<u8>` row copy
is made. Callers decode `RowView` fields, FTS counters, or graph properties
directly from those slices.

#### V1 SSTable layout (implemented in Phase 2)

```text
Header (32 bytes):
  0..8   MAGIC = b"TKSSTABL"
  8      VERSION = 1
  9..16  RESERVED (zero)
  16..24 INDEX_OFFSET (u64 LE)
  24..32 BLOOM_OFFSET (u64 LE)

Compressed data-block frame at each BlockMeta.offset:
  0..1   CODEC (u8): 0 = raw (None), 1 = Lz4Fast
  1..5   UNCOMPRESSED_LEN (u32 LE)
  5..N   PAYLOAD (raw TKBL block or LZ4 token stream)
  N..N+4 CRC32 (u32 LE over every preceding frame byte)

Decompressed payload (the original block, padded to a 4096-byte multiple):
  0..4   BLOCK_MAGIC = b"TKBL"
  4..8   ENTRY_COUNT (u32 LE)
  8..12  PAYLOAD_LEN (u32 LE)
  12..16 RESERVED (zero)
  16..   [key_len u32][value_len u32 | 0xFFFFFFFF=tombstone]
          [commit_ts u64][lsn u64][key bytes][value bytes]

Bloom filter at BLOOM_OFFSET:
  [b"TKBF"][hashes u32 LE][bit_count u32 LE][bit words u64 LE...]

Block index at INDEX_OFFSET:
  [block_count u32 LE]
  per block (44-byte fixed part + keys, zone map embedded):
    [offset u64][length u64][min_ts u64][max_ts u64]
    [entry_count u32][min_key_len u32][max_key_len u32]
    [min_key bytes][max_key bytes]
  [raw_bytes_written u64][compressed_bytes_written u64]
  [blocks_compressed u64][blocks_stored_raw u64]
  [CRC32 u32 LE over all preceding index bytes]

Footer (16 bytes at EOF): [file_len u64 LE][b"TKSSEOF!"]
```

Each block's zone map stores `min_key`, `max_key`, `min_ts`, and `max_ts`. A
range scan skips blocks whose key interval or timestamp range cannot match;
point lookups first consult the Bloom filter and skip the table entirely on a
negative answer. `Compactor` merges overlapping tables, keeps the newest
version plus versions at/after the low-water mark when a snapshot is pinned,
and garbage-collects tombstones once no older value can be resurrected.

#### SSTable replacement and the `obsolete-files` journal

SSTables are written to `sst-{id:020}-L{level:02}.sst.tmp`, synced, and
renamed to their final name, so a final name always denotes a complete table
(stray `.tmp` files are deleted at startup). Compaction and snapshot
installation replace files: before the replacement SSTable can appear, a
record is appended to the `obsolete-files` journal in the database directory.
The journal is rewritten atomically (`obsolete-files.tmp`, sync, rename,
directory sync on Unix) and removed when empty. One UTF-8 line per record:

```text
<output-sst-name> \t <wal-segment-upper-bound | '-'> \t <sst-name>,<sst-name>,...
```

A record is conditional on its output. If the output file exists, every
listed SSTable and every WAL segment with id <= the bound is obsolete: it is
never loaded or replayed, and it is deleted. If the output does not exist
(a crash before the rename) the record is void and the inputs stay
authoritative. Startup resolves the journal before replaying the WAL or
loading SSTables; flushes and compactions retry pending deletions. Records
are dropped once all their files are gone, so a deletion that fails (for
example on Windows while another handle holds the file open) can never bring
compacted-away versions or tombstoned rows back after a restart. If a
superseded WAL segment still cannot be deleted at startup, opening fails
rather than replaying it. Names are
bare file names; a journal line containing a path separator is rejected as
corruption. `StorageEngine::set_file_remover` replaces the deletion hook for
fault-injection tests.

#### Bounded LRU block cache

```text
key   = (sstable_id, block_offset)
value = Arc<Vec<u8>> raw block bytes (16 MiB / 256 entries by default)

SsTableReader::open_with_cache(path, engine_block_cache)
  read_block: cache.get -> hit: decode cached bytes (no read_at/seek_read)
                        -> miss: positioned read, cache.insert, decode
  eviction: least-recently-used entry while entries/bytes exceed the bound
```

All readers of one `StorageEngine` share the cache; table ids are monotonic so
a compacted-away table cannot collide with the replacement. `install_snapshot`
clears it. `ScanStats::blocks_cached` and `BlockCacheStats` expose hit rates.

#### Resident block index and Zone-Map-first pruning

`SsTableReader::open_with_cache` reads only the header, Bloom filter,
CRC-protected block index, and footer from disk. The index is decoded once into
an immutable `Arc<[BlockMeta]>` (`BlockIndex`) plus a min-key-sorted
`Arc<[usize]>` ordering. Data blocks are never loaded or inserted into
`BlockCache` while opening a table.

```text
point lookup / bounded scan
  Bloom negative                         -> return without touching blocks
  partition_point(max_key < start)       -> first candidate block
  partition_point(min_key < end)         -> last candidate block
  evaluate zone contains/overlaps + visible_at(read_ts) in memory
       pruned -> blocks_pruned++, NO BlockCache probe, NO disk read
       kept   -> load_block -> BlockCache hit (blocks_cached++) or
                              positioned read (blocks_read++)
```

`BlockCache` is therefore reserved strictly for data blocks that survive
Zone-Map and key-range pruning. Skipped blocks increment `blocks_pruned` with
zero cache misses and zero disk reads; when all blocks are pruned,
`blocks_read == 0` and the cache counter delta is zero.

#### SSTable block compression (zero dependencies, safe Rust)

`StorageConfig { compression: CompressionCodec }` selects the codec for newly
written SSTables; `Lz4Fast` is the default and `None` stores blocks verbatim.
The setting is carried through flushes and compaction, while reads always take
the codec from the on-disk frame, so tables written under either setting reopen
without configuration.

`SsTableBuilder::write_block` frames each padded raw `TKBL` block with
`encode_block_frame` (codec, `uncompressed_len`, payload, CRC32). For
`Lz4Fast`, `compress` performs one forward pass:

```text
hash table: 8192 u32 slots, key = (4-byte LE sequence * 0x9E3779B9) >> 19
window:     u16::MAX (64 KiB) backward, MIN_MATCH = 4

for each position i:
  slot = hash(input[i..i+4]); previous = table[slot]; table[slot] = i+1
  if previous != 0 and i - (previous-1) <= WINDOW:
      extend match while bytes are equal
      if match >= MIN_MATCH:
          emit token (literal nibble, match nibble), literal bytes,
                 u16 LE offset, extended-length bytes
          anchor = i + match_len; insert hashes for positions inside the match
emit final token with match nibble 0 + trailing literals
```

If the framed compressed size does not save at least 12.5% versus a framed raw
block, `CompressionCodec::None` is chosen automatically, so high-entropy and
tiny blocks never expand on disk.

The matched decoder (`decompress`) is hardened entirely with safe slices:

* every token, literal run, and extended-length byte is bounds-checked;
* `offset == 0` or `offset > out.len()` is rejected;
* `uncompressed_len` is capped at `MAX_BLOCK_BYTES = 16 MiB`;
* overlap (`offset < match_len`) is expanded one byte at a time, so RLE-style
  matches are safe without `unsafe`;
* trailing bytes and length mismatches are rejected.

`SsTableReader::load_block` reads the frame, checks CRC32 **before**
decompression, maps any frame/token fault to `StorageError::CorruptBlock`, and
inserts only the **decompressed** block bytes into `BlockCache` keyed by
`(sstable_id, block_offset)`. Cache hits therefore skip the disk read and the
decompression entirely; `ValueSlice` still borrows from the cached `Arc`.

Compression counters (`raw_bytes_written`, `compressed_bytes_written`,
`blocks_compressed`, `blocks_stored_raw`) are encoded in the CRC-protected
block index, so they survive reopen and compaction. `SsTableStats` and
`StorageEngine::storage_stats()` expose them plus `compression_ratio` and
`disk_bytes`; both `mvcc` and `timeseries` benchmarks report those counters.

### 2.3. `takyonic-index`: Unified Multi-Model Indexing
All secondary and multi-model index updates occur atomically within the same MVCC transaction boundary as the primary record:

* **Primary & Composite Indexes:** Prefix-compressed Adaptive Radix Trees (ART).
* **Graph Edge Indexes:** Executing `RELATE user:1 -> bought -> product:42` generates two deterministic keys in storage:
  * Forward edge: `edge_out:{table}:{source_id}:{edge_type}:{target_id}`
  * Reverse edge: `edge_in:{table}:{target_id}:{edge_type}:{source_id}`
  This eliminates runtime `JOIN` overhead for multi-hop traversals.
* **Built-in HNSW Vector Index:** Integrated directly with storage blocks, supporting pre-filtered nearest-neighbor search alongside scalar predicates.
* **BM25 Full-Text Index:** Native tokenizer and inverted index embedded directly in the core engine.

#### V1 index key encodings (implemented in Phase 4)

Sort-preserving scalar encoding (tag byte + value) makes byte-wise order in
`takyonic-storage` match logical `Value` order:

```text
NULL      = 0x00
BOOL      = 0x01 | 0/1
INT64     = 0x02 | (value as u64 XOR 0x8000000000000000) BE
FLOAT64   = 0x03 | transformed bits BE:
              NaN -> 0x7FF8000000000000
              negative -> !bits
              non-negative -> bits XOR 0x8000000000000000
STRING    = 0x04 | UTF-8 with 0x00 escaped as [0x00,0xFF], terminated by [0x00,0x00]
TIMESTAMP = 0x05 | sign-flipped nanoseconds BE
RECORDID  = 0x06 | table_id u32 BE | key_len u32 BE | key bytes
BYTES     = 0x07 | escaped bytes (same scheme as STRING)
DECIMAL   = 0x08 | sign-flipped mantissa BE | scale u8
```

Composite keys concatenate components; prefix scans use the encoded leading
components as a byte prefix.

```text
_idx/sec/{table_id BE}/{index_id BE}/{encoded_tuple}/{hex(record_key)} -> record_key
_idx/graph/out/{hex(src_key)}/{label}/{hex(dst_key)} -> [dst_key, label, props...]
_idx/graph/in/{hex(dst_key)}/{label}/{hex(src_key)} -> [src_key, label, props...]
_idx/fts/{table_id BE}/{index_id BE}/p/{term}/{hex(doc_key)} -> [tf u32][doc_len u32]
_idx/fts/{table_id BE}/{index_id BE}/d/{hex(doc_key)} -> [term, tf]...
_idx/fts/{table_id BE}/{index_id BE}/meta/count -> corpus doc count u64 LE
_idx/fts/{table_id BE}/{index_id BE}/meta/total -> summed doc lengths u64 LE
_idx/vec/{table_id BE}/{index_id BE}/n/{hex(record_key)} ->
    [node_index u32][key][vector f32 LE][level u8][layer_count u8]
    [per layer: neighbor_count u16][neighbor u32]...
_idx/vec/{table_id BE}/{index_id BE}/meta/{entry,dims,metric} -> metadata
_sys/catalog/index/{name} -> [b"QTID"][version][unique][kind][table_id]
                             [dims u32][name][table][metric][columns...]
```

All index mutations reuse the caller's MVCC `Transaction`, so index entries,
graph edges, postings, and HNSW nodes commit atomically with the primary row.
UNIQUE indexes check visible entries for the encoded tuple inside that
transaction before writing; duplicate tuples from other rows are rejected.
NULL values are distinct, matching PostgreSQL `NULLS DISTINCT`: any NULL in
the indexed tuple skips the uniqueness check, so several rows may store NULL
in a UNIQUE column.

BM25 uses `k1 = 1.2`, `b = 0.75`, `idf = ln(1 + (N - df + 0.5)/(df + 0.5))`, and
`score = Σ idf * tf*(k1+1) / (tf + k1*(1-b + b*dl/avgdl))`. The analyzer
lowercases, tokenises on Unicode non-alphanumerics, removes stop words, and
strips basic `ing/ed/es/s` suffixes. Each posting already inlines `doc_len`, so
scoring never issues a per-candidate document lookup.

```text
FtsPostingCache = AtomicU64 mutation epoch + RwLock<Arc<FtsSnapshot>>
FtsSnapshot     = (table_id, index_id, epoch, watermark_ts,
                   doc_count, total_tokens, postings: term -> [(key, tf, dl)])
  invalidation: every FTS write bumps epoch and sets epoch_watermark = ts+1
  reuse: epoch matches AND watermark_ts >= epoch_watermark AND <= reader ts
  multi-term: process terms by descending idf*(k1+1) bound; drop candidates
              whose score + remaining upper bound cannot reach top-k
```

Stale snapshots from older MVCC readers cannot be published after a concurrent
commit, preserving snapshot isolation. `FtsCacheStats` exposes fills/hits/epoch.

Graph traversal deduplicates each hop's frontier with a `HashSet`, decodes peer
`RecordId`s from adjacency key suffixes instead of edge values, and skips all
primary row fetches on intermediate hops; only final-hop fields are decoded via
`get_with` + `RowView`.

Secondary indexes can produce `IndexOnlyScan` rows entirely from the
sort-preserving tuple bytes plus the encoded `RecordId` (`id`); no primary row
is read when every projected and filtered field is covered.

HNSW keeps up to four layers with configurable `M`, `ef_construction`, and
`ef_search`, supports L2 / Cosine / InnerProduct, and persists every node and
neighbour list so reopening the engine needs no rebuild. Search seeds the final
beam from live nodes and applies the scalar pre-filter during traversal, so
deleted or non-matching rows cannot enter the top-k result set. The three
distance kernels (`l2_distance_scalar`, `cosine_distance_scalar`,
`inner_product_scalar`) accumulate in eight independent lanes over
`chunks_exact(8)` slices, which gives LLVM contiguous fixed-trip-count loops to
auto-vectorise without `unsafe`.

#### Opt-in `simd` feature and unsafe isolation

Default builds forbid `unsafe` in every crate (`#![forbid(unsafe_code)]` in each
crate root; `takyonic-index` uses `cfg_attr` so the default still forbids and
the feature build uses `deny`). The optional `simd` feature is off by default
and forwarded through `takyonic-query`, `takyonic-net`, and `takyonic-bench`:
`cargo build --release --features simd` (or `--features takyonic-index/simd`).

All intrinsics live in a single internal `takyonic-index/src/simd.rs` module.
Its low-level kernels carry narrow `#[allow(unsafe_code)]` attributes and
`// SAFETY:` comments covering slice bounds, unaligned 64/32/16-byte loads and
stores, and `#[target_feature]` preconditions; no other file in the workspace
contains `unsafe`.

```text
active_simd_backend() -> runtime OnceLock<u8> detection, priority:
  x86_64: avx512f (16 f32 lanes) -> avx2+fma (8 lanes, _mm256_fmadd_ps) -> scalar
  aarch64: neon (4 lanes, vfmaq_f32) -> scalar
  other/default: safe 8-lane unrolled scalar kernels
```

Unaligned loads (`_mm512_loadu_ps`, `_mm256_loadu_ps`, `vld1q_f32`) accept
`&[f32]` slices from `RecordView` or heap vectors without alignment
requirements; `len % lanes` remainders are handled by the safe scalar tail
loop. `active_simd_backend()` is exported from `takyonic-index` and reported
as `simd_backend=<name>` in the `takyonic-bench` HNSW suite.

TQL additions: `CREATE [UNIQUE|FULLTEXT|VECTOR] INDEX [IF NOT EXISTS]`,
`DROP INDEX [IF EXISTS]`,
`RELATE src:key -> label -> dst:key [SET ...]`, `UNRELATE ...`, `@@` full-text
predicates, `bm25()`, vector literals `[f, ...]`, and `<->` distance. The CBO
selects `UniqueIndexGet`, `SecondaryIndexScan`, `GraphEdgeTraversal`,
`FtsBm25Scan`, and `HnswVectorSearch` when a matching index exists; otherwise it
falls back to the Phase 3 plans.

### 2.4. `takyonic-query`: TQL, Hybrid CBO, and Bytecode VM
* **TQL (Takyonic Query Language):** Combines SQL's analytical expressiveness with SurrealQL's directional graph traversal (`->`) syntax.
* **Hybrid Cost-Based Optimizer (CBO):**
  * Maintains per-table **HyperLogLog** cardinality estimates and **equi-depth histograms**.
  * Selects `PointLookup` or `PrefixScan` plans for single-record fetches and graph traversals, while switching to `ZoneMapBlockScan` and vectorized batch execution for analytical scans.
* **Register-Based Bytecode VM:** Compiles execution plans into compact bytecode operating over virtual registers (`R0..R255`).

#### TQL grammar overview (implemented in Phase 3)

```text
statement   := EXPLAIN statement
             | BACKUP [DATABASE] TO expr | RESTORE [DATABASE] FROM expr
              | CREATE USER|ROLE ident WITH PASSWORD 'secret'
              | ALTER USER|ROLE ident WITH PASSWORD 'secret'
              | COPY ident [(col,...)] FROM STDIN [[WITH] (options)]
              | COPY (query) TO STDOUT [[WITH] (options)]
option        := FORMAT text|csv | DELIMITER char | NULL string
               | HEADER [true|false] | QUOTE char | ESCAPE char
             | CREATE TABLE [IF NOT EXISTS] ident [STRICT|HYBRID|FLEXIBLE] '(' field (',' field)* ')'
             | DROP TABLE [IF EXISTS] ident | TRUNCATE [TABLE] ident
             | ALTER TABLE ident (ADD COLUMN [IF NOT EXISTS] ident ident [NOT NULL] [DEFAULT literal]
                                 | DROP COLUMN [IF EXISTS] ident
                                 | RENAME COLUMN ident TO ident | RENAME TO ident)
             | ANALYZE TABLE ident | COMMIT|ROLLBACK [TRANSACTION|WORK]
             | (BEGIN|START TRANSACTION) [ISOLATION LEVEL level] [READ WRITE|READ ONLY] ...
             | SET [SESSION CHARACTERISTICS AS] TRANSACTION [ISOLATION LEVEL level]
                 [READ WRITE|READ ONLY]
level       := READ UNCOMMITTED | READ COMMITTED | REPEATABLE READ | SERIALIZABLE
             | INSERT INTO ident '(' ident (',' ident)* ')' VALUES tuple (',' tuple)*
                 [ON CONFLICT '(' ident (',' ident)* ')' (DO NOTHING
                  | DO UPDATE SET ident '=' expr (',' ...)* [WHERE expr])]
                 [RETURNING projection (',' projection)*]
             | SET [SESSION|LOCAL] name (TO|'=') value | SET NAMES charset
             | SHOW name
             | WITH cte_name [(col,...)] AS '(' statement ')' (',' ...)* statement
             | SELECT [DISTINCT] projection (',' projection)* FROM source [AS alias]
                 [JOIN | INNER JOIN | LEFT [OUTER] JOIN (table | '(' query ')' alias) [AS alias] ON expr]*
                 [WHERE expr] [GROUP BY expr (',' expr)*] [HAVING expr]
                 [ORDER BY (expr | ordinal) [ASC|DESC] [NULLS FIRST|LAST] (',' ...)*]
                 [LIMIT uint] [OFFSET uint]
compound   := select (UNION|INTERSECT|EXCEPT [ALL] select)* [ORDER BY ...] [LIMIT ...]
             | UPDATE source SET ident '=' expr (',' ...)* [WHERE expr] [RETURNING projection (',' projection)*]
             | DELETE FROM source [WHERE expr] [RETURNING projection (',' projection)*]
field       := ident ident [NOT NULL]
source      := ident [':' ident] ['->' edge_type '->' target_table ...]
join        := JOIN | INNER JOIN | LEFT [OUTER] JOIN
projection  := '*' | expr [AS ident]
expr        := expr OR expr | expr AND expr | comparison | additive | multiplicative
comparison  := primary ('='|'!='|'<'|'<='|'>'|'>=') primary
             | primary [NOT] BETWEEN primary AND primary
             | primary [NOT] IN '(' expr (',' expr)* ')'
             | primary [NOT] LIKE|ILIKE primary [ESCAPE primary]
             | primary IS [NOT] NULL
additive    := primary (('+'|'-'|'||') primary)*
multiplicative := primary (('*'|'/'|'%') primary)*
primary     := NULL | TRUE | FALSE | string | number | $n | ident ('.' ident)*
             | '(' query ')' | EXISTS '(' query ')'
             | CASE [expr] (WHEN expr THEN expr)+ [ELSE expr] END
             | COALESCE '(' expr (',' expr)* ')' | NULLIF '(' expr ',' expr ')'
             | ABS|ROUND|FLOOR|CEIL|LOWER|UPPER|LENGTH|CHAR_LENGTH|TRIM|SUBSTRING '(' expr (',' expr)* ')'
             | CONCAT|CONCAT_WS|REPLACE|LEFT|RIGHT|LPAD|RPAD|LTRIM|RTRIM|STRPOS|REVERSE|REPEAT|INITCAP|SPLIT_PART '(' expr (',' expr)* ')'
             | MOD|DIV|POWER|POW|SQRT|CBRT|SIGN|TRUNC|LN|LOG|LOG10|EXP|PI|DEGREES|RADIANS|SIN|COS|TAN|ASIN|ACOS|ATAN|ATAN2 '(' expr (',' expr)* ')'
             | ident ':' ident | COUNT '(' '*' ')' | SUM|AVG|MIN|MAX '(' expr ')'
             | version() | current_database() | current_schema() | CURRENT_USER
             | TIME_BUCKET '(' expr ',' expr [',' expr] ')'
cast        := primary '::' type_name (postfix, binds tighter than all binaries)
             | (ROW_NUMBER | RANK | DENSE_RANK | SUM | AVG | COUNT | MIN | MAX)
               '(' [expr] ')' window_spec
window_spec := OVER '(' [PARTITION BY expr (',' expr)*]
                         [ORDER BY expr [ASC|DESC] [NULLS FIRST|LAST] (',' ...)*]
                         [ROWS BETWEEN frame_bound AND frame_bound] ')'
frame_bound := UNBOUNDED PRECEDING | n PRECEDING | CURRENT ROW
             | n FOLLOWING | UNBOUNDED FOLLOWING
```

Positional parameters `$1..$n` are first-class `Expr::Param(n)` AST nodes in
every expression context (projections, `WHERE`, `LIMIT`/`OFFSET`, `INSERT
VALUES`, `UPDATE SET`/`WHERE`, `DELETE WHERE`, vector/FTS predicates).
`bind_parameters` mutates the arena AST in place, rejecting `$0`/out-of-range
indices with `QueryError::Parameter`; `QueryEngine::execute_with_params` and
`describe` expose the binder to embedders and the PG wire server. The binder
also walks `TIME_BUCKET` and `OVER` clauses, so `$1` can supply bucket widths,
origins, partition/order expressions, and projection aliases.

`MAX_PARSE_DEPTH = 64` bounds every recursive Pratt `parse_expr` call — nested
parentheses, unary operators, chained binaries, `TIME_BUCKET`, and window
arguments — so hostile nesting yields `QueryError::Syntax` instead of a stack
overflow. Numeric literals are parsed with `parse::<i64>()`/`parse::<f64>()`
and out-of-range values are structured syntax errors.

`resolve_column` rejects an unqualified column reference when two or more
joined relations expose that name, returning `QueryError::Semantic` with
`ambiguous column reference "name"`; qualified references and single-source
columns resolve normally. The handshake version string is
`concat!("PostgreSQL 16.0 (Takyonic ", env!("CARGO_PKG_VERSION"), ")")`, and
the pgwire `server_version` ParameterStatus is `concat!("takyonic-",
env!("CARGO_PKG_VERSION"))`, so both track crate version `1.2.0`.

#### PostgreSQL driver compatibility layer

Virtual system relations are synthesised from the live `Catalog` + `StatsStore`
in `virtual_catalog.rs`; no duplicate system rows are persisted:

| Relation | Columns / source |
| :--- | :--- |
| `pg_catalog.pg_namespace` | `oid`, `nspname`, `nspowner` — pg_catalog `11`, public `2200`, information_schema `13211` |
| `pg_catalog.pg_type` | `oid`, `typname`, `typnamespace`, `typlen`, `typtype`, `typcategory`, `typbasetype`, `typelem` — bool `16`, bytea `17`, int8 `20`, int2 `21`, int4 `23`, text `25`, float4 `700`, float8 `701`, timestamp `1114`, timestamptz `1184`, numeric `1700`, regclass `2205`, regtype `2206` |
| `pg_catalog.pg_class` | `oid`, `relname`, `relnamespace`, `relkind` (`r`/`i`), `reltuples`, `relnatts`, `relhasindex` — stable OIDs for user tables and indexes |
| `pg_catalog.pg_attribute` | 1-based `attnum` metadata with `atttypid`/`attlen` aligned to pgwire OIDs |
| `pg_catalog.pg_index` | `indexrelid`, `indrelid`, `indnatts`, `indisunique`, `indisprimary`, `indkey` |
| `information_schema.tables` / `.columns` | table/column names, ordinal position, `data_type`, `is_nullable` |

Schema-qualified sources (`pg_catalog.pg_class`, `information_schema.columns`,
`public.users`) are resolved by the parser/planner; unqualified names use the
implicit `public` search path. The planner materialises `ScanPlan::VirtualRows`
and reuses the normal projection/filter/sort/limit bytecode. `SELECT` without
`FROM` produces one synthetic row so `SELECT version()` works.

Handshake functions `version()` → `"PostgreSQL 16.0 (Takyonic 1.2.0)"`,
`current_database()`, `current_schema()`, `current_user()` compile to
`Op::EvalSystem`. Postfix `::type` casts (`expr::int4`, `::int8`, `::float8`,
`::bool`, `::numeric`, `::timestamp`, `::text`, `::regclass`, `::regtype`)
compile to `Op::EvalCast` and use `apply_cast`.
`SET [SESSION|LOCAL] name TO value`, `SET NAMES charset`, and `SHOW name`
are planned as `SystemSet` / `SystemShow`; pgwire stores overrides in
`PgSession.settings` and `SHOW` resolves built-in defaults.

`INSERT`/`UPDATE`/`DELETE ... RETURNING` builds a read-only companion
`Select` plan: INSERT projects the inserted `VirtualRows`; UPDATE runs the
companion after the write so new values are returned; DELETE captures rows
before tombstoning. The companion result is returned as `QueryResult::Rows`,
so Simple Query emits `RowDescription` + `DataRow`s and Extended Query
`Describe` emits `RowDescription` instead of `NoData`. `CommandComplete`
tags are `INSERT 0 n` / `UPDATE n` / `DELETE n`.

#### Relational joins, CTEs, and UPSERT

`ScanPlan::Join` materialises chained `INNER`/`LEFT [OUTER]`/`RIGHT [OUTER]`/
`FULL [OUTER] JOIN` clauses into one row stream. Both inputs are scanned
(persisted tables, `VirtualRows` catalogs, or CTEs) and materialised into named
rows; equi-join conjunctions use a hash table over canonical `Value` keys,
non-equi `ON` expressions use a nested loop, and `NULL` keys never match.
`LEFT JOIN` emits unmatched left rows with every right column set to
`Value::Null`. `RIGHT JOIN` emits unmatched right rows with every left column
set to `Value::Null`. `FULL OUTER JOIN` keeps unmatched rows from both sides.
Empty inputs recover declared column names from the catalog so padding still
qualifies `alias.column`. Joined rows carry qualified
columns (`alias.column`) on collisions, and `read_field` resolves two-segment
paths against those names, so `c.relname` and `EXCLUDED.hits` work in
projections, `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, and `OVER`. Ambiguous
unqualified names are rejected with `QueryError::Semantic` by `resolve_column`.

`WITH` CTEs are planned into `PlanKind::With { ctes, inner }`. Each CTE is
executed in declaration order and materialised into a `VirtualRows` relation
visible to later CTEs and the main query, including inside `JOIN`. Optional
CTE column lists rename the emitted columns. `GROUP BY` and `HAVING` are
honoured for CTE, derived-table (`ScanPlan::Subquery`) and virtual catalog
(`ScanPlan::VirtualRows`) sources; the planner passes the parsed grouping keys
and post-aggregate predicate to `PlanKind::Select` for those sources instead
of discarding them.

`ON CONFLICT (cols)` validates targets against `id` or a declared UNIQUE
index. Existing rows are located by primary key or by scanning the table for
matching values in the named conflict columns. A NULL conflict target never
matches, so the insert proceeds. `DO NOTHING` skips the row (no affected count, no
`RETURNING` row). `DO UPDATE SET ... [WHERE ...]` evaluates assignments over
the existing row plus `EXCLUDED.<col>` values, applies the optional predicate,
rewrites the row in place, and refreshes secondary/FTS/vector indexes through
`IndexRuntime::on_update` under the same MVCC transaction. `RETURNING` is
projected from the final row values over both Simple and Extended Query.

#### Wave 1 scalar expressions and three-valued logic

`Expr::Extended` / `ScalarExpr::Extended` carry the PostgreSQL scalar forms the
core binary grammar cannot express: `CASE [operand] WHEN ... THEN ... [ELSE
...] END`, `COALESCE`, `NULLIF`, `[NOT] BETWEEN`, `[NOT] IN`, `[NOT]
LIKE|ILIKE ... ESCAPE`, `IS [NOT] NULL`, and scalar functions (`ABS`, `ROUND`,
`FLOOR`, `CEIL`, `LOWER`, `UPPER`, `LENGTH`/`CHAR_LENGTH`, `TRIM`,
`SUBSTRING`, `GREATEST`/`LEAST`, and the string functions `CONCAT`,
`CONCAT_WS`, `REPLACE`, `LEFT`/`RIGHT`, `LPAD`/`RPAD`, `LTRIM`/`RTRIM`,
`STRPOS`, `REVERSE`, `REPEAT`, `INITCAP`, `SPLIT_PART`, and the
mathematical functions `MOD`, `DIV`, `POWER`, `SQRT`, `LN`, `LOG`, `PI`,
and the trigonometric family).
`ExtendedScalar::descriptor()` returns an `ExtendedKind` plus the
ordered child expressions; the compiler lowers each child to a register and
emits the single `Op::EvalExtended` instruction, while the planner's row path
(`eval_row_expr`) evaluates the same descriptor directly for `ON`, `DO UPDATE`,
and `RETURNING`. `LIKE` is a hand-written wildcard matcher (`%` any run, `_`
one character, `ESCAPE` literal), and `ILIKE` compares lowercased characters.

SQL three-valued logic is now explicit: `AND`/`OR` return `NULL` unless the
other operand determines the result, `NOT NULL` is `NULL`, and comparisons and
arithmetic with a `NULL` operand return `NULL`. `BETWEEN`/`IN`/`LIKE` propagate
`NULL` rather than collapsing it to false. `||` concatenates strings and is
`NULL` when either operand is `NULL`.

`HAVING` is parsed as a post-aggregation predicate, planned as
`PlanKind::Select.having`, compiled to `Op::FilterOutput`, and evaluated over
the emitted aggregate rows by column name (so `SELECT ..., COUNT(*) AS n ...
HAVING n > 1` works). DDL accepts `IF NOT EXISTS` on `CREATE TABLE` / `CREATE
INDEX` and `IF EXISTS` on `DROP TABLE` / `DROP INDEX`; the planner substitutes
a `PlanKind::Noop` instead of raising an error when the guard is satisfied.
`TRUNCATE [TABLE]` becomes `PlanKind::Truncate`, which deletes every row under
the table's key prefix in one MVCC transaction and invalidates the metadata
and FTS caches.

#### Wave 2: subqueries, DISTINCT, set operations and schema evolution

Parenthesized `SELECT`s appear in three AST shapes: `Expr::Extended(Subquery)`
for scalar / `EXISTS` / `IN (SELECT ...)` uses, and `Source.subquery` /
`TableRef.subquery` for derived `FROM`/`JOIN` tables. The planner converts each
into a nested `PhysicalPlan` carried by `ScalarExpr::Subquery` or
`ScanPlan::Subquery`; the compiler recursively compiles it into a `Program`
embedded in `Op::EvalSubquery` / `ScanPlan::Subquery`. At runtime the VM creates
a nested `Vm` sharing the same MVCC transaction, passing the outer row and its
alias (`tag_subquery_alias` records the alias at plan time) so `alias.column`
references resolve in the enclosing row. Scalar subqueries return `Value::Null`
on zero rows, the first column of the single row on one row, and
`QueryError::Semantic("more than one row returned by a subquery used as an
expression")` on more than one. `IN`/`NOT IN` apply exact three-valued logic
over the subquery's first column. Derived tables are materialised as
`RowSlot`s whose columns are alias-qualified, so they participate in joins and
`GROUP BY`/`ORDER BY`/`OVER` like ordinary relations.

`SELECT DISTINCT` becomes `Op::Distinct`, which deduplicates emitted rows with
SQL equality (`NULL == NULL`) after projection/aggregation and before
`OFFSET`/`LIMIT`. `COUNT`/`SUM`/`AVG(DISTINCT expr)` map to dedicated `AggFunc`
variants; `compute_aggregate` ignores NULLs and deduplicates values per group.
`ORDER BY` accepts 1-based ordinals (validated by `resolve_order_terms` against
the select list) and `NULLS FIRST`/`LAST`; `Op::Sort` and
`vector::finish_rows` apply all keys as stable sorts in reverse order, with
PostgreSQL's default placement (ASC → NULLS LAST, DESC → NULLS FIRST).

Compound `SELECT`s parse `UNION`/`EXCEPT` left-associatively with `INTERSECT`
binding tighter, and are planned as `PlanKind::SetOp` with a mandatory
equal-column-count check. `Op::SetOp` runs both branch programs, then applies
set (deduplicated) or multiset (`ALL`) union/intersection/difference using
`NULL == NULL`; trailing `ORDER BY`/`LIMIT`/`OFFSET` apply to the combined rows.

`ALTER TABLE` is planned as `PlanKind::AlterTable` and executed through
`Catalog::alter_schema`, which writes the updated `TableMeta` bytes and bumps
the metadata epoch. Added columns' `DEFAULT` values are stored under a new key:

```text
_sys/catalog/default/{table_id BE 4 bytes}/{normalized_column_name}
    -> RowView-encoded single field [("default", Value)]
```

`Catalog::defaults(table_id)` is consulted when planning a table scan and the
compiler embeds those pairs in `Op::OpenTable`; `Vm::with_defaults` fills
missing trailing fields at materialisation time, so historical SSTables stay
byte-identical. Dropping a column referenced by any secondary/FTS/HNSW index
and adding a `NOT NULL` column without `DEFAULT` return structured semantic
errors. `pg_catalog.pg_class`, `pg_catalog.pg_attribute` and
`information_schema.columns` read the mutated `TableMeta` from the invalidated
metadata cache on the next query.

#### Wave 3: transaction modes, SQLSTATEs and Hermitage isolation

`BEGIN [TRANSACTION]` and `START TRANSACTION` parse transaction modes in any
order: `ISOLATION LEVEL ...`, `READ ONLY|WRITE`, `REPEATABLE READ`, and
`SERIALIZABLE`. `SET [SESSION CHARACTERISTICS AS] TRANSACTION ...` updates the
current transaction or the session default. Every level is served by the same
monotonic-timestamp MVCC engine; `PgSession.isolation` / `default_isolation`
drive `SHOW transaction_isolation` / `SHOW default_transaction_isolation` with
a default of `repeatable read` (PostgreSQL's name for Snapshot Isolation). All
four levels share `ReadWrite` transactions unless `READ ONLY` is requested, in
which case `begin_read_only()` is used.

Before executing any statement, `QueryEngine::is_mutation(sql)` classifies the
AST; a mutating statement inside a `READ ONLY` transaction returns
`QueryError::ReadOnlyTransaction`, which maps to SQLSTATE `25006` and sets the
connection to failed-transaction state (`'E'`) until `ROLLBACK`. A
`StorageError::WriteConflict` raised by first-committer-wins at `COMMIT` maps
through `QueryError::sqlstate()` / `NetError::sqlstate()` to `40001`
(`serialization_failure`) in `ErrorResponse`, on both Simple and Extended
Query; other errors keep `42000`.

`takyonic-net/tests/hermitage.rs` uses only `std::thread` and `std::sync::Barrier`
to step two or more pgwire clients through Kleppmann's Hermitage scenarios over
a shared `PgServer`: G0 dirty writes are isolated and the losing commit returns
`40001`; G1 dirty/aborted/intermediate reads are never observed; P2 and P3
repeated reads/predicate scans inside a transaction see the pinned snapshot;
P4 lost updates fail the second commit with `40001`; G2-item write skew is
**permitted** because Snapshot Isolation does not prevent disjoint writes.
An 8-thread transfer stress test retries only on `40001` and verifies exact
balance conservation with no negative balances.

#### Wave 4: exhaustive corpus and vectorized/row parity

The `.slt` corpus now contains ten files and **524 assertions per wire mode**
(1,044 Simple + Extended replays). `07_*` exercises 3VL truth tables, nested
`CASE`/`COALESCE`/`NULLIF`/`BETWEEN`/`IN`/`LIKE`, casts, `i64::MIN/MAX`, empty-
table aggregates and structured error cases. `08_*` covers chained/self/non-
equi joins, CTEs, derived tables and system catalogs. `09_*` covers windows and
`TIME_BUCKET` over 0/1/127/128/129/300 rows, explicitly crossing
`VECTOR_BATCH_SIZE = 128`. `10_*` covers correlated subqueries, 3VL `NOT IN`,
set operations with `ALL` and combined `ORDER BY`/`LIMIT`/`OFFSET`, plus
transactional DML/UPSERT/ALTER stress.

`Takyonic::with_vectorization(bool)` exposes `QueryEngine::with_vectorization`
over `PgServer`. `slt_harness.rs` replays the analytical file against both the
vectorized executor and the row VM in Simple and Extended Query (77 × 4 parity
replays) and asserts identical wire rows. Library fixes found by the corpus:
atomic `i64::MIN` literals; `Op::EvalCast` propagates cast failures instead of
swallowing them; `collect_join` recursively materialises chained joins without
double-qualifying columns; timestamp-bound pushdown is restricted to the `ts`
field so arbitrary numeric predicates do not replace a join plan; window plans
apply all outer `ORDER BY` keys as stable least-significant-first sorts;
`NULLS FIRST|LAST` is carried through `WindowOrder`, `WindowSpec` and
`WindowSignature` into both window evaluators; `COUNT(*) OVER ()` counts all
rows in the frame in both executors; `ON CONFLICT ... RETURNING *` excludes
internal `excluded.*` helper columns; and `ALTER TABLE` rename/drop rewrite
historical record field names in the same transaction while `ADD COLUMN`
defaults remain lazy.

#### `TIME_BUCKET` exact alignment

```text
bucket(ts, width, origin) = origin + floor_div(ts - origin, width) * width
floor_div                 = i64::div_euclid (exact for negative/pre-epoch ts)
width                     = parse_interval(text) nanoseconds:
                            us/ms/s/m/h/d/w or bare integer microseconds
```

`TIME_BUCKET` is an `Expr::TimeBucket` arena node compiled to `Op::EvalTimeBucket`,
which reads timestamp nanoseconds from a register and emits a `Timestamp`.
`GROUP BY`/`ORDER BY` expressions are mapped to deterministic synthetic
projection aliases, so a bucket expression can be grouped or ordered without a
separate materialisation pass.

#### CBO timestamp bound pushdown

`WHERE ts >= lo AND ts < hi` (including equality on `TIME_BUCKET(width, ts)`)
derives `[lo, hi)` `Timestamp` bounds in nanoseconds from constant or bound
expressions. When a secondary index on the timestamp column exists the planner
keeps `SecondaryIndexScan`/`IndexOnlyScan`; otherwise it emits
`BoundedRangeScan` over the table key prefix. `EXPLAIN` appends
`ts_bound=[field: lo, hi]` to the description, making SSTable Zone-Map pruning
explicit.

#### Analytic window execution

```text
PhysicalPlan::Window { input, specs, order_by, limit, offset, columns }
  input  = scan/filter/aggregate plan that emits the candidate rows
  specs  = ROW_NUMBER / RANK / DENSE_RANK / SUM / AVG / COUNT / MIN / MAX
           with partition column names, order columns, ROWS frame, alias
```

`Op::WindowEval` runs after the inner plan has emitted all rows and before
outer `ORDER BY`/`LIMIT`/`OFFSET`. Partitions are keyed by the deterministic
`(partition...)` value tuple; rows inside a partition are sorted by
`value_cmp` (Null < Bool < Int64 < Float64 < Timestamp < Decimal < String, with
stable original-index tie-breaking). `ROW_NUMBER` is `1..N` per partition;
`RANK` jumps to the 1-based peer position and leaves gaps; `DENSE_RANK`
increments once per peer group. Window aggregates use prefix sums/counts for
`SUM`/`AVG`/`COUNT`, bounded scans for `MIN`/`MAX`, whole-partition frames when
`ORDER BY` is absent, running peer-group frames for the SQL default, and
explicit `ROWS BETWEEN` offsets clamped to the partition; all are linear per
partition. Window functions are rejected in `WHERE` and `GROUP BY` with
structured semantic errors.

`PARTITION BY` / `ORDER BY` keys and window arguments that are absent from the
SELECT list are appended as hidden input projections so both executors decode
real values. The row plan then drops them with `Op::ProjectOutput` immediately
after `Op::WindowEval`; the vectorized plan projects them away in
`window_table` before `finish_rows` sorts. Both paths emit exactly the declared
output columns, preserving row/vectorized parity.

#### 128-row columnar analytical batches

Supported analytical `SELECT`s bypass the per-row register loop and execute
through the columnar layer in `takyonic-query/src/vector.rs`:

```text
VECTOR_BATCH_SIZE = 128

VectorBatch
  names: [String]                 (only WHERE/GROUP BY/OVER/SELECT fields)
  columns: [ColumnVec]            Int64 | Float64 | Timestamp | Bool(u64 words)
                                  | Decimal(i128) | String | Mixed(Value)
  nulls: NullBitmap               [u64; 2] inline, Vec<u64> overflow
  SelectionVector                 Vec<u16> row offsets (<= 128)

scan -> RowView::get(field) -> typed ColumnVec buffers (128-row chunks)
     -> VectorPredicate::evaluate -> SelectionVector (no value copying)
     -> reset() reuses every column's heap capacity for the next chunk
```

The CBO selects `VectorTimeBucketAgg` for a `GROUP BY` containing a
`TIME_BUCKET` projection and `VectorWindowEval` for window functions over
table / bounded-range scans. OLTP point lookups, DML, joins, index scans, and
expressions outside the supported columnar grammar retain the row-oriented
bytecode VM. The compiler emits `Op::VectorBatchScan`,
`Op::VectorTimeBucketAgg`, and `Op::VectorWindowEval`; the VM delegates those
to the columnar executor.

`VectorTimeBucketAgg` computes `origin + (ts - origin).div_euclid(width) *
width` over dense `&[i64]` timestamp slices for the active selection, then
updates typed `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` accumulators keyed by a reused
group-key buffer — no per-row `Value` boxing for primitive columns.

`VectorWindowEval` accumulates batches into table-level `ColumnVec` buffers,
groups window specs by `(partition_by, order_by)` signature via
`WindowSignature`, and builds **one** lightweight `Vec<u32>` row permutation
per signature even when several `OVER` clauses share it. Ranking and window
aggregates read typed slices through that permutation and emit output in
128-row chunks. NULL validity uses the same bitmap semantics as the row VM,
so sparse NULLs, pre-epoch timestamps, peer ties, and sliding `ROWS BETWEEN`
frames produce byte-identical result rows.

Lexer tokens borrow the source text and carry byte spans plus 1-based
line/column. The Pratt parser allocates every AST node inside
`takyonic_core::QueryArena` and references children by `ArenaRef` handles, so a
query can be parsed, executed, and freed with a single arena `reset()`.

#### `_sys/` catalog and statistics keys (implemented in Phase 3)

```text
_sys/auth/users/{username}        -> [b"TKSCRAM1"][iterations u32 BE]
                                      [salt 16 B][stored_key 32 B][server_key 32 B]
_sys/catalog/next_id              -> u32 LE next TableId
_sys/catalog/table/{name}         -> [b"QTBL"][version u8][mode u8][table_id u32 LE]
                                     [field_count u32 LE]
                                     per field: [name_len u32][name][type_tag u8][nullable u8]
_sys/stats/table/{name}           -> [b"QTST"][version u8][row_count u64 LE]
                                     [field_count u32 LE]
                                     per field: [name_len u32][name][null_count u64]
                                                [HLL 128 bytes]
                                                [hist_len u32][hist bytes]
hist bytes                        -> [bucket_count u32]
                                     per bucket: [min f64][max f64][rows u64]
```

User rows are stored under `RecordId(TableId, key).encode_key()` as alternating
`[name: String][value: typed]` fields in the Phase 1 record format, allowing
`RowView` to read only referenced fields through `RecordView`.

#### CBO cost formulas (implemented in Phase 3)

```text
rows_per_block = 64                IO_WEIGHT = 10
estimated_rows:
  PointGet          = 1
  LinkTraversal     = max(1, row_count * 0.01)
  PrefixScan        = max(1, row_count * 0.10)
  BoundedRangeScan  = max(1, row_count * selectivity(field, predicate))
  FullTableScan     = row_count
io_cost             = 1 for PointGet, else ceil(estimated_rows / rows_per_block) + 1
cpu_cost            = estimated_rows
total_cost          = io_cost * IO_WEIGHT + cpu_cost
```

The CBO selects `IndexOnlyScan` when a matching secondary index covers every
projected/filtered column (or the field is `id`, decoded from the `RecordId`),
otherwise `SecondaryIndexScan`. `EXPLAIN` reports the chosen plan name.

Selectivity comes from per-field HyperLogLog distinct counts and numeric
equi-depth histograms. `id = <literal>` selects `PointGet`; `id <op> <literal>`
selects `BoundedRangeScan` (zone-map pruning in storage); graph paths select
`LinkTraversal`; everything else uses `FullTableScan`.

#### Bytecode VM instruction set (implemented in Phase 3)

```text
OpenTable           open ScanPlan (PointGet / PrefixScan / BoundedRangeScan /
                    LinkTraversal / FullTableScan) into the scan buffer
PointLookup         load the one point-lookup row into a register
ScanNext            advance the scan, jumping to the end label when exhausted
LoadConst / Copy    register moves
ReadFieldZeroCopy   decode one named field directly from RecordView
LoadField           follow a dotted path, dereferencing RecordId links
EvalUnary / EvalBinOp / EvalExtended / EvalSubquery / EvalCast / RowKey
Jump / JumpIfFalse / Filter
Project / ProjectStar / Aggregate / FilterOutput / ProjectOutput / Distinct
SetOp / Sort / Limit
InsertRow / UpdateRow / DeleteRow
Emit / Halt
```

Instructions operate on 256 registers; `SELECT`/`EXPLAIN` run inside a
`ReadOnly` storage transaction, DDL/DML inside a `ReadWrite` transaction with
first-committer-wins conflict detection.

#### In-memory catalog and statistics cache

```text
MetadataCache = RwLock<{tables, indexes, stats}> + AtomicU64 schema epoch
  lazy miss: load from _sys/ once, stamp with current epoch, reuse thereafter
  hit: clone cached Vec<TableMeta> / Vec<IndexDefinition> / TableStats
  DDL or ANALYZE/observe commit: epoch.fetch_add(1) + clear stale snapshots
  QueryEngine::cache_stats(): catalog_fills / stats_fills / hits / epoch
```

Read-only planning (`PointGet`, `SecondaryIndexScan`, `GraphEdgeTraversal`,
`FtsBm25Scan`, `HnswVectorSearch`) resolves metadata from memory after the first
warm-up; tests assert that catalog and statistics fill counters do not increase
across repeated `EXPLAIN`/`SELECT` calls.

### 2.5. `takyonic-net`: Deployment Modes
* **Embedded Mode (`Embedded`):** Links directly into Rust applications as a zero-latency library (`Takyonic::open("./data")`).
* **Server Mode (`Server`):** Runs on a Thread-per-Core asynchronous network loop, exposing both a zero-copy binary TCP protocol and a PostgreSQL wire protocol compatibility layer.

#### V1 binary wire frame (implemented in Phase 5)

```text
+--------+---------+--------+------------+-------------+---------+---------+
| MAGIC  | VERSION | TYPE   | REQUEST_ID | PAYLOAD_LEN | PAYLOAD | CRC32   |
| 4 B    | 1 B     | 1 B    | u64 LE     | u32 LE      | var     | u32 LE  |
+--------+---------+--------+------------+-------------+---------+---------+

MAGIC    = b"TKYN"                 VERSION = 1
TYPE     = 1 Handshake | 2 Query | 3 Execute | 4 Ping
           5 ResultSet | 6 Error | 7 Close
CRC32    = IEEE 802.3 over bytes [0 .. header + payload_len)
```

`MAX_PAYLOAD` is 16 MiB and `MAX_TKYN_FRAME_BYTES = HEADER_SIZE + MAX_PAYLOAD
+ 4`. `Frame::decode` rejects longer frames before any allocation. Result-set
decoding validates `column_count`, `row_count`, `width`, and vector element
counts against the bytes that remain (`bounded_count`) before calling
`Vec::with_capacity`, so mutated counts cannot trigger huge reservations.

Every request ID is echoed by the server. Malformed magic, unknown type,
truncation, trailing bytes, and checksum mismatches are rejected with an
`Error` frame. Result-set payloads use a one-byte discriminator followed by
`[column_count][columns][row_count][rows]` with typed value tags.

#### PostgreSQL v3 wire flow (implemented in Phase 5)

```text
client -> SSLRequest          [len i32][80877103]     (optional libpq probe)
server -> 'N'                 [single byte: SSL unavailable]
client -> GSSENCRequest       [len i32][80877104]     (optional libpq probe)
server -> 'N'                 [single byte: GSS unavailable]
client -> StartupMessage      [len i32][protocol 196608][key\0value\0 ... \0]
server -> AuthenticationOk    'R' [len i32][0 i32]
server -> ParameterStatus     'S' [len i32]["server_version\0takyonic-1.2.0\0"]
server -> BackendKeyData      'K' [len i32][pid i32][secret i32]
server -> ReadyForQuery       'Z' [len i32]['I']
client -> Simple Query        'Q' [len i32]["TQL statement\0"]
server -> RowDescription      'T' [len i32][count i16][name\0][table oid i32]
                                  [attr i16][type oid i32][typlen i16]
                                  [typmod i32][format i16] ...
server -> DataRow             'D' [len i32][count i16][len i32][text bytes] ...
server -> CommandComplete     'C' [len i32]["SELECT n\0" | "UPDATE n\0" | ...]
server -> ErrorResponse       'E' [len i32]['S' severity]['C' code]['M' message][0]
server -> ReadyForQuery       'Z' [len i32]['I']
client -> Terminate           'X' [len i32]
```

`SSLRequest` and `GSSENCRequest` are answered with a single bare `N` byte;
sending an `ErrorResponse` instead aborts libpq-based clients (`psql`,
`psycopg`, JDBC) during the encryption exchange. The real `StartupMessage`
follows any number of such probes.

`EXPLAIN` is planned but not executed; over the wire it emits a `RowDescription`
for a single `QUERY PLAN` column followed by one `DataRow` per plan line, which
is the shape libpq-based drivers expect when fetching results.

All projected columns are reported as TEXT (OID 25). Errors are always followed
by `ReadyForQuery`: generic failures use SQLSTATE `42000`, write-write conflicts
use `40001` (`serialization_failure`), and writes inside a `READ ONLY`
transaction use `25006`. A Simple Query string may
contain several semicolon-delimited statements: `split_statements` respects
single-quoted literals (including doubled quotes and backslash escapes) and
double-quoted identifiers, so `"SELECT 'a;b'; SELECT 2;"` emits two sequential
`RowDescription`/`DataRow`/`CommandComplete` sequences followed by **one**
`ReadyForQuery`.

Explicit session transactions are intercepted before normal execution:
`BEGIN [TRANSACTION|WORK]` and `START TRANSACTION` open a `ReadWrite` MVCC
transaction stored in `PgSession.transaction`; every following statement on
that connection is executed through `QueryEngine::execute_with_transaction`
against the same transaction, so reads see its own buffered writes and writes
remain invisible to other connections until commit. `COMMIT` finishes the
transaction in one group-commit batch, `ROLLBACK` appends an `Abort` frame and
discards buffered writes, and an error inside a transaction sets
`transaction_failed` so `ReadyForQuery` reports `'E'` until `ROLLBACK`. A
client disconnect or server shutdown always calls `rollback_session`, which
discards uncommitted writes and releases the pinned snapshot. `ReadyForQuery`
carries `'I'` (idle), `'T'` (in transaction), or `'E'` (failed transaction);
`QueryEngine::command_tag` emits `BEGIN`, `COMMIT`, `ROLLBACK`, `SET`, `SHOW`,
and `TRUNCATE n` tags. The same session interception applies to Extended Query
`Bind`, where execution occurs.

`MAX_PG_MESSAGE_BYTES` is 16 MiB. Both the startup handshake and the frontend
message loop cap a declared `i32` length before allocating the read buffer;
negative or oversized lengths return a structured `NetError::Pg` or close the
connection. The public `decode_frontend_message(tag, body, db, session)` entry
point exposes every Simple (`Q`) and Extended (`P`/`B`/`D`/`E`/`C`/`H`/`S`)
decoder for deterministic mutation tests. `Cursor::take` bounds every field
with checked addition, `length_prefixed` rejects negative lengths, and
`Parse`/`Bind` reject negative count prefixes before reserving capacity.

#### PostgreSQL v3 SCRAM-SHA-256 authentication (v1.1)

`--auth trust` (default) keeps the plain `AuthenticationOk` startup flow. With
`--auth scram-sha-256`, `--password` / `--password-env` bootstrap the `postgres`
verifier at server start; `CREATE USER` / `ALTER USER` write verifiers at any
time via a read-write MVCC transaction.

```text
client -> StartupMessage [len][196608]["user\0" user "\0" ... "\0"]
server -> AuthenticationSASL       'R' [len][10 i32]["SCRAM-SHA-256\0\0"]
client -> SASLInitialResponse      'p' [len]["SCRAM-SHA-256\0"][i32 n][n,,n=user,r=nonce]
server -> AuthenticationSASLContinue 'R' [len][11 i32]["r=<nonce+nonce>,s=<b64 salt>,i=4096"]
client -> SASLResponse             'p' [len]["c=biws,r=<nonce>,p=<b64 ClientProof>"]
server -> AuthenticationSASLFinal  'R' [len][12 i32]["v=<b64 ServerSignature>"]
server -> AuthenticationOk         'R' [len][0 i32]
server -> ParameterStatus 'S' / BackendKeyData 'K' / ReadyForQuery 'Z'
```

`AuthMessage = client-first-bare + "," + server-first + "," +
client-final-without-proof`. `SaltedPassword = PBKDF2-HMAC-SHA-256(password,
salt, iterations)`, `ClientKey = HMAC(SaltedPassword, "Client Key")`,
`StoredKey = SHA256(ClientKey)`, `ServerKey = HMAC(SaltedPassword, "Server
Key")`, `ClientProof = ClientKey XOR HMAC(StoredKey, AuthMessage)`, and
`ServerSignature = HMAC(ServerKey, AuthMessage)`. The server XORs the received
proof with its own `ClientSignature` and compares `SHA256(recovered_key)` to
`StoredKey` with a constant-time `ct_eq`. Unknown users, malformed SASL
payloads, nonce/channel-binding mismatches and invalid proofs return
`ErrorResponse` with SQLSTATE `28P01` and close the socket.

```text
ScramVerifier (92 bytes, stored under _sys/auth/users/{username}):
  0..8    MAGIC = b"TKSCRAM1"
  8..12   ITERATIONS (u32 BE, default 4096)
  12..28  SALT (16 bytes)
  28..60  STORED_KEY (32 bytes = SHA256(ClientKey))
  60..92  SERVER_KEY (32 bytes = HMAC(SaltedPassword, "Server Key"))
```

No plaintext password is ever persisted. `takyonic-net/src/auth.rs` implements
SHA-256 (RFC 6234), HMAC (RFC 2104), PBKDF2 (RFC 2898), Base64 (RFC 4648) and
SCRAM name/attribute encoding entirely in safe `std`; nonces mix
`/dev/urandom` (when readable), two fresh `RandomState` hashers, wall-clock and
monotonic time, thread ID and an `AtomicU64` counter through SHA-256.

#### PostgreSQL v3 COPY bulk streaming (v1.1)

```text
COPY FROM STDIN:
client -> Simple Query 'Q' ["COPY table (cols) FROM STDIN [WITH (options)]\0"]
server -> CopyInResponse  'G' [i8 format=0][i16 column_count][i16 format...]*
client -> CopyData        'd' [payload]*   (lines/quoted fields may span frames)
client -> CopyDone        'c' | CopyFail 'f' [reason\0]
server -> CommandComplete 'C' ["COPY n\0"] + ReadyForQuery 'Z'

COPY TO STDOUT:
client -> Simple Query 'Q' ["COPY (SELECT ...) TO STDOUT [WITH (options)]\0"]
server -> CopyOutResponse 'H' [i8 format=0][i16 column_count][i16 format...]*
server -> CopyData        'd' [row bytes]* (header first when HEADER true)
server -> CopyDone        'c' + CommandComplete 'C' + ReadyForQuery 'Z'
```

Options: `FORMAT text|csv`, `DELIMITER` (tab / comma), `NULL` (`\N` / empty),
`HEADER [true|false]`, `QUOTE` (`"`), `ESCAPE` (`"`). TEXT input decodes
`\t`/`\n`/`\r`/`\\` backslash escapes; CSV input is an RFC 4180 state machine
supporting quoted commas, quoted newlines and doubled-quote escapes. Rows are
typed against `TableMeta` fields and inserted through one caller-owned or
implicit MVCC transaction using `INSERT ... VALUES ($1..$n)` so secondary,
graph, FTS and HNSW indexes are maintained atomically. `CopyFail`, bad field
counts, type errors and constraint failures roll back all COPY rows (implicit
transactions drop the uncommitted transaction; explicit ones enter failed
transaction state `'E'`). `COPY FROM STDIN` in a `READ ONLY` transaction returns
SQLSTATE `25006`.

#### PostgreSQL v3 extended query flow

```text
client -> Parse    'P'  [name\0][query\0][i16 oid_count][i32 oid...]
server -> ParseComplete '1'
client -> Bind     'B'  [portal\0][statement\0][i16 fmts][i16 fmt...]
                          [i16 nparams][{i32 len | -1 = NULL}[bytes]][i16 rfmts][i16...]
server -> BindComplete '2'
client -> Describe 'D'  ['S'|'P'][target\0]
server -> ParameterDescription 't' + RowDescription 'T' | NoData 'n'
client -> Execute  'E'  [portal\0][i32 max_rows]   (0 = unlimited)
server -> DataRow 'D'* then PortalSuspended 's' | CommandComplete 'C'
client -> Close    'C'  ['S'|'P'][name\0]      -> CloseComplete '3'
client -> Flush    'H'                        -> (flush pending bytes)
client -> Sync     'S'                        -> ReadyForQuery 'Z'
```

Per-connection session state:

```text
PgSession {
  statements: HashMap<name, PreparedStatement{sql, param_oids, columns}>
  portals:    HashMap<name, Portal{result_formats, rows, columns, position, tag}>
  failed:     bool
  transaction: Option<Transaction>   // explicit BEGIN ... COMMIT/ROLLBACK
  transaction_failed: bool           // ReadyForQuery 'E' until ROLLBACK
  read_only: bool                    // current transaction access mode
  isolation: String                  // reported by SHOW transaction_isolation
  default_read_only: bool            // session default access mode
  default_isolation: String          // session default isolation
}
```

The unnamed (`""`) statement/portal is overwritten on every `Parse`/`Bind`; a
non-empty duplicate name is rejected until `Close` removes it. `Bind` resolves
`$n` values using declared OIDs (OID `0` means infer from text: bool/int/float/
string), executes once, and materialises result rows behind a portal cursor.
Repeated `Execute` calls stream `max_rows` rows each and emit
`PortalSuspended` until the cursor reaches the end, then `CommandComplete`.
`RETURNING` mutations are row-producing: `Describe` returns `RowDescription`
and `Execute` emits `DataRow`s followed by `INSERT 0 n` / `UPDATE n` /
`DELETE n`; non-`RETURNING` DML still returns `NoData`.

OID mapping (text and binary formats):

| Takyonic type | PostgreSQL OIDs |
| :--- | :--- |
| `Bool` | 16 |
| `Bytes` | 17 |
| `Int64` | 21 (`int2`), 23 (`int4`), 20 (`int8`) |
| `Float64` | 700 (`float4`), 701 (`float8`) |
| `String` | 25 (`text`), 1043 (`varchar`) |
| `Timestamp` | 1114 (`timestamp`), 1184 (`timestamptz`), µs since 2000-01-01 |
| `Decimal` | 1700 (`numeric`), base-10000 binary digits |

Text-format `timestamp`/`timestamptz` parameters accept PostgreSQL/ISO-8601
calendars (`YYYY-MM-DD[ T]HH:MM:SS[.fraction][Z|±HH[:MM]]`) and convert them to
Unix nanoseconds; binary format uses microseconds since 2000-01-01. Bare
integers remain accepted as legacy nanoseconds.

Error-recovery state machine: after a `Parse`/`Bind`/`Describe`/`Execute`
failure the server sends `ErrorResponse` and sets `failed=true`; every queued
frontend message except `Sync`/`Terminate` is read and discarded. `Sync` clears
the flag, emits `ReadyForQuery`, and the session accepts new messages again.

#### Raft state machine and transports (implemented in Phase 5)

```text
RaftNode: Follower -> Candidate -> Leader -> Follower
  deterministic election timeout = 12 + node_id * 3 ticks
  heartbeat interval = 4 ticks
  RPCs: RequestVote / VoteResponse / AppendEntries / AppendResponse
  log entry = [term u64][index u64][TQL command]
  commit when a majority reports match_index >= candidate index
  application: committed commands are executed by a StateMachine
               (QueryStateMachine applies them to a Takyonic handle)
```

`RaftTransport` has two implementations: `TcpRaftTransport` sends framed RPC
payloads to a static address map, and `SimulatedRaftNetwork` is a tick-driven
in-memory network with configurable drop rate, delay, and partitions. Consensus
tests advance logical ticks — no wall-clock sleeps — and verify elections,
replication, minority-partition safety, failover, and convergence.

`ShardRouter` hashes record keys (or extracts them from `table:key` / `id =`
literals) into stable shard indices; `Cluster::execute` forwards statements to
the owning embedded engine, and `execute_all` broadcasts DDL.

#### Raft log compaction and InstallSnapshot (added in Phase 5 hardening)

```text
RaftConfig { snapshot_threshold_entries, snapshot_chunk_bytes }

when last_applied - snapshot_last_index >= snapshot_threshold_entries:
  bytes = state_machine.export_snapshot()
  snapshot_last_index = last_applied; snapshot_last_term = term(last_applied)
  log.retain(|entry| entry.index > snapshot_last_index)
  keep (last_included_index, last_included_term) for AppendEntries boundary checks

leader -> follower (when next_index[peer] <= snapshot_last_index):
  InstallSnapshot { term, leader_id, last_included_index, last_included_term,
                    offset, data, done, crc32 }   -- repeated per chunk
follower -> leader:
  InstallSnapshotResponse { term, follower, index, offset, success, done }

follower: validate term + CRC32, reassemble chunks (retry-safe by offset),
install into its state machine, set commit_index/last_applied to the snapshot
index, discard superseded log entries, then resume normal AppendEntries.
```

Both `TcpRaftTransport` and `SimulatedRaftNetwork` carry the new RPCs; the
simulated network supports drops, delays, and partitions so snapshot catch-up
tests run deterministically without wall-clock sleeps.

### 2.6 `takyonic-bench`: reproducible measurement leaf

```text
takyonic-bench -> { takyonic-core, takyonic-storage, takyonic-index,
                    takyonic-query, takyonic-net }   (leaf; std only)

prng.rs   SplitMix64 -> Xoshiro256** -> Zipfian / text / unit vectors
stats.rs  LatencyStats: black_box samples -> min/mean/p50/p95/p99/p99.9/max
suites    wal (group commit) | mvcc (MVCC + compaction) |
          hnsw (Recall@10 + QPS) | fts-tql (BM25 + TQL VM) |
          timeseries (TIME_BUCKET, Zone-Map pruning, window functions)
```

All workloads derive from fixed seeds, so datasets and ground truth are
byte-identical across runs. The stress suites exercise two concurrency
properties of the storage layer: `SsTableReader::read_block` uses positioned
reads (duplicated OS handles share a file cursor), and `MemTable::range_scan`
uses a hash set for version de-duplication (a linear `Vec` made large scans
quadratic). Neither change alters any on-disk byte layout.

#### Verified 5-suite release / SIMD measurements

Both full passes (`cargo run --release -p takyonic-bench` and
`cargo run --release -p takyonic-bench --features simd`) were executed on an
**AMD Ryzen 9 9950X** (16 cores / 32 logical threads), Windows 11 Pro for
Workstations, rustc 1.99.1. Each cell reads `default release / --features
simd`; SIMD runtime dispatch selected `avx512f` (default build: `scalar`).
Configuration: `GroupCommitConfig::default()` (200 µs window + adaptive
single-writer hysteresis), `CompressionCodec::Lz4Fast`, 16 MiB / 256-entry
LRU `BlockCache` of decompressed blocks, resident CRC-protected block index
with Zone-Map-first pruning, and 128-row vectorized analytical execution.
Expect a few percent of single-machine variance from `fsync`/scheduler jitter;
the same seeds make the `Ops` column identical across passes.

`wal`

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| 1 / immediate | 64 | 264.9 / 280.0 | 373.6 / 384.3 | 644.7 / 656.1 | 3717.0 / 3523.3 | tx_per_sync 1.00/1.00 |
| 1 / coalesced | 64 | 263.8 / 276.2 | 342.4 / 368.7 | 497.8 / 571.6 | 3737.4 / 3565.9 | tx_per_sync 1.00/1.00 |
| 4 / immediate | 256 | 1112.5 / 1043.3 | 2034.9 / 2345.2 | 3890.3 / 4131.5 | 3483.4 / 3648.9 | tx_per_sync 1.00/1.00 |
| 4 / coalesced | 256 | 564.8 / 530.7 | 718.1 / 677.7 | 967.8 / 1319.3 | 6999.2 / 7454.9 | tx_per_sync 2.00/2.00 |
| 8 / immediate | 512 | 2112.9 / 2053.2 | 4467.1 / 4191.8 | 9776.1 / 7444.6 | 3558.0 / 3745.1 | tx_per_sync 1.00/1.00 |
| 8 / coalesced | 512 | 895.1 / 579.2 | 1031.3 / 692.5 | 1174.4 / 934.6 | 8827.8 / 13610.8 | tx_per_sync 2.67/4.00 |
| 16 / immediate | 1024 | 4359.6 / 4075.6 | 8720.4 / 8457.8 | 14257.3 / 15811.4 | 3503.4 / 3708.4 | tx_per_sync 1.00/1.00 |
| 16 / coalesced | 1024 | 961.2 / 903.8 | 1095.9 / 1090.6 | 1311.4 / 1365.3 | 16381.6 / 17410.1 | tx_per_sync 5.31/5.31 |

`mvcc`

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| readers / uniform | 960 | 13.9 / 10.0 | 25.7 / 17.5 | 230.8 / 96.2 | 17860.9 / 19016.6 | zone_skip 95.3%, compression_ratio 0.173, disk_bytes 20766/20770 |
| writers / uniform | 120 | 749.0 / 705.4 | 2058.5 / 1502.5 | 4458.0 / 4210.5 | 2232.6 / 2377.1 | conflicts 0, cycles 3 |
| readers / zipfian | 960 | 10.5 / 10.5 | 20.4 / 19.0 | 199.8 / 61.3 | 19021.0 / 19463.1 | zone_skip 95.1%, compression_ratio 0.166, disk_bytes 20096/20110 |
| writers / zipfian | 120 | 623.5 / 740.7 | 1476.8 / 1736.6 | 3380.2 / 4215.9 | 2377.6 / 2432.9 | conflicts 4/3, cycles 3 |

`hnsw`

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| insert / clustered | 1024 | 168.5 / 152.4 | 361.1 / 328.5 | 635.1 / 484.1 | 5932.1 / 6559.4 | backend scalar/avx512f, 128-D |
| top-10 / ef=16 | 48 | 96.1 / 69.2 | 103.0 / 74.9 | 142.3 / 95.7 | 4817.4 / 6083.3 | recall@10 1.000 |
| top-10 / ef=64 | 48 | 94.5 / 69.0 | 99.1 / 73.5 | 110.4 / 99.6 | 4906.4 / 6172.9 | recall@10 1.000 |
| top-10 / ef=128 | 48 | 94.5 / 68.0 | 100.6 / 72.4 | 110.7 / 77.0 | 4915.4 / 6252.6 | recall@10 1.000 |
| 10% filtered / ef=64 | 48 | 32.7 / 27.0 | 36.6 / 30.3 | 51.8 / 39.8 | 17666.5 / 21420.0 | recall@10 1.000, eligible 103 |
| 50% filtered / ef=64 | 48 | 64.7 / 53.3 | 68.9 / 62.5 | 72.1 / 66.9 | 7618.1 / 9163.1 | recall@10 1.000, eligible 514 |

`fts-tql`

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| BM25 build / bulk | 50 | 2866.0 / 2737.8 | 3281.3 / 2989.0 | 3370.3 / 3358.7 | 255.8 / 267.8 | 2000 docs, vocab 64 |
| BM25 top-10 multi-term | 40 | 251.8 / 253.0 | 345.9 / 344.0 | 353.7 / 379.8 | 3967.8 / 3950.2 | fts_cache_hits 40, fills 1 |
| TQL PointGet | 40 | 8.4 / 8.4 | 8.7 / 8.6 | 21.3 / 20.0 | 115506.8 / 115740.7 | cache_hits 2864 |
| TQL IndexOnlyScan | 40 | 409.0 / 413.0 | 416.4 / 431.1 | 525.8 / 523.7 | 2444.6 / 2420.9 | cache_hits 2864 |
| TQL two-hop RELATE | 40 | 9.2 / 9.1 | 10.1 / 9.5 | 13.1 / 11.9 | 108049.7 / 109319.5 | edges 95 |

`timeseries`

| Case | Ops | p50 µs | p95 µs | p99 µs | Ops/s | Counters |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| zone-map narrow scan | 32 | 11972.0 / 11992.1 | 14291.4 / 15205.9 | 17458.3 / 19185.7 | 83.5 / 83.4 | zone_skip 100%, pruned 1360, read 0, probe_cache_misses 0 |
| TIME_BUCKET selective | 32 | 13762.7 / 11397.9 | 17151.1 / 13818.0 | 20511.2 / 13946.4 | 72.7 / 87.7 | rows/s 29717 / 35882 |
| TIME_BUCKET full history | 32 | 38638.3 / 39835.0 | 43391.5 / 48749.9 | 43555.8 / 52209.5 | 25.9 / 25.1 | rows/s 106007 / 102822; compression_ratio 0.187, disk_bytes 1197601 |
| window / row_number + rank | 8 | 13926.1 / 14527.8 | 19318.3 / 16864.7 | 19318.3 / 16864.7 | 71.8 / 68.8 | 16 partitions, 4096 rows |
| window / running sum | 8 | 7520.4 / 6890.2 | 9370.4 / 8480.1 | 9370.4 / 8480.1 | 133.0 / 145.1 | 16 partitions, 4096 rows |
| window / dense rank | 8 | 9694.5 / 10834.1 | 10920.4 / 12523.9 | 10920.4 / 12523.9 | 103.1 / 92.3 | 16 partitions, 4096 rows |
| window / sliding ROWS | 8 | 5583.7 / 7138.9 | 5901.2 / 9437.6 | 5901.2 / 9437.6 | 179.1 / 140.1 | ROWS 4 PRECEDING..CURRENT |

Scalar → SIMD HNSW deltas: insert p50 −9.6% (QPS +10.6%); unfiltered top-10
p50 −27…−28% (QPS +26…+27%) at ef 16/64/128; filtered p50 −17…−18% (QPS
+20…+21%) at 10%/50% selectivity; `recall@10` remains 1.000 everywhere. The
opt-in feature affects only the HNSW distance kernels, so the other four suites
stay inside run-to-run noise. `avx512f` is selected by runtime `OnceLock`
dispatch without needing `RUSTFLAGS=-C target-cpu=native`.

#### Deterministic mutation and boundary hardening

`takyonic-core/src/mutation.rs` provides a pure-`std` harness: `SplitMix64`
and `Xoshiro256StarStar` seed reproducible operator streams (`Truncate`,
`BitFlip`, `ByteOverwrite`, `Insert`, `Delete`, `Splice`, `Boundary`,
`Adversarial`). `BOUNDARY_VALUES` injects `0`, `1`, `-1`, `i16::MIN`,
`u16::MAX`, `i32::MIN`, `u32::MAX`, `i64::MIN`, `i64::MAX`, and `usize::MAX`
into 1/2/4/8-byte fields. Every case replays identically under `cargo test`.

| Target | Cases | Coverage |
| :--- | ---: | :--- |
| `RecordView` | 5,120 + explicit operators | header, offsets, padding, every typed accessor, unaligned slices |
| SSTable frames / LZ4 / WAL / snapshot / SSTable open | 5,632 | CRC-first decode, cap checks, token bounds, file/index limits |
| TQL lexer / parser / binder / planner | 5,120 + deep nesting | `MAX_PARSE_DEPTH`, extreme literals, `$0`/large params, all statement forms |
| `TKYN` wire frames | 3,072 | handshake/query/execute/result/error, `Frame::decode`, result counts |
| PostgreSQL v3 frontend | 5,120 + startup | `Q`/`P`/`B`/`D`/`E`/`C`/`H`/`S`, HUL/numeric bounds, malformed lengths |

Library fixes prompted by the harness: parser recursion cap, snapshot and
SSTable index count caps before `Vec::with_capacity`, TKYN result-count caps,
pgwire message-length caps before allocation, and a public PG frontend decoder
for direct mutation coverage. No panic or pre-allocation attempt remains in
library code under any mutation.

#### Pure-`std` sqllogictest compatibility harness

`takyonic-net/tests/slt_harness.rs` is a zero-dependency `.slt` parser and
executor. It connects to a live `PgServer` with a hand-written v3 client,
replays every directive in `tests/slt/*.slt` in both Simple Query (`Q`) and
Extended Query (`P`/`B`/`D`/`E`/`S`) modes, and reports file, line, SQL, and
expected-vs-actual rows on failure. It understands `statement ok`, `statement
error`, `query <types> [rowsort|valuesort|nosort]` with `----` expected blocks,
`skipif` / `onlyif` (`postgresql`, `pg`, `takyonic`), and `#` comments. DataRow
fields of length `-1` are rendered as `NULL`; `rowsort` sorts result rows and
`valuesort` flattens and sorts all values. The four corpus files cover types
and arithmetic, three-valued predicates, joins/aggregates/HAVING/windows/CTEs,
transactions/DML/UPSERT/RETURNING/TRUNCATE, plus Wave 2 subqueries, DISTINCT,
set operations, `ALTER TABLE`, `ORDER BY` ordinals/NULL placement, Wave 3
transaction modes / `SHOW transaction_isolation`, and Wave 4 boundaries,
multi-joins, windows and DML stress — 524 assertions per mode, all passing.
The analytical file is additionally replayed against both executors in both
wire modes (77 × 4 parity assertions, identical wire rows).

#### Live external client verification

The released `v1.0.0` tree (commit `d9b3b48`) was also exercised with real
libpq-based clients against a release server built with `--features simd` on
non-default ports: `psql (PostgreSQL) 17.12` passed **15/15** Simple Query
checks and `psycopg 3.3.9` (bundled libpq) passed **14/14** Extended Query
checks. Those runs drove the handshake fixes (bare `N` for `SSLRequest` /
`GSSENCRequest`), ISO-8601 timestamp parameters, `EXPLAIN QUERY PLAN` result
rows, CTE `GROUP BY` analytics, hidden window keys, and durable deletes.
SQLAlchemy 2.1.10 over `postgresql+psycopg://` also passed 16/16 checks:
declarative DDL with inline PK/UNIQUE constraints, `inspect()` reflection of
schemas/tables/columns/PK/indexes, `MetaData.reflect`, unit-of-work CRUD with
rollback, ORM joins/aggregates/windows, and PostgreSQL-dialect UPSERT with
`RETURNING`. Supporting changes include additional virtual `pg_catalog`
relations and helper functions, PostgreSQL `CAST`/`ANY (ARRAY[...])`/`IS TRUE`
syntax, savepoint/`DEALLOCATE` session commands, parameter-value-independent
`Parse`, canonical integer record keys for `ON CONFLICT`, and typed result OIDs.

Final workspace verification: `cargo check --workspace`, clippy `-D warnings`,
rustdoc `-D warnings`, and `cargo tree --workspace` exit `0`, with
`cargo test --workspace` reporting **291 passed** by default and **292 passed**
with `--features simd`. The v1.1 SCRAM and COPY suite adds six TCP wire tests;
RFC vector unit tests cover SHA-256, HMAC-SHA-256, PBKDF2-HMAC-SHA-256 and the
SCRAM-SHA-256 handshake. Neither `psql` nor `psycopg` is installed locally, so
the optional live-client smoke check was skipped.

---

## 3. Schema Flexibility Models

Takyonic supports three configurable schema enforcement modes per table:

| Mode | Behavior | Target Use Case |
| :--- | :--- | :--- |
| **`STRICT`** | All fields and types must be predefined; undeclared fields are rejected. | Financial ledgers, mission-critical relational tables |
| **`HYBRID`** | Core declared fields are strictly typed and enforced; extra dynamic fields are allowed. | User profiles, extensible product catalogs |
| **`FLEXIBLE`** | Fully schemaless JSON/document-style records. | Event streams, logs, rapid prototyping |