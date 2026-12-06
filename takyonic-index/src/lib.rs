//! `takyonic-index` — unified multi-model indexes (secondary, graph, FTS, HNSW).
//!
//! Every index mutation shares the caller's `takyonic_storage::Transaction`,
//! so index updates are atomic with the primary row write. The crate depends
//! only on `std`, `takyonic-core`, and `takyonic-storage`, and forbids `unsafe`.
#![cfg_attr(not(feature = "simd"), forbid(unsafe_code))]
#![cfg_attr(feature = "simd", deny(unsafe_code))]

#[cfg(feature = "simd")]
mod simd;

pub mod error;
pub mod fts;
pub mod graph;
pub mod hnsw;
pub mod secondary;

#[cfg(not(feature = "simd"))]
/// Active distance backend when the `simd` feature is disabled.
pub const fn active_simd_backend() -> &'static str {
    "scalar"
}
#[cfg(feature = "simd")]
pub use simd::active_simd_backend;

pub use error::{IndexError, Result};
pub use fts::{
    Analyzer, FtsCacheStats, FtsHit, FtsPosting, FtsPostingCache, FtsSnapshot, FullTextIndex,
    DEFAULT_B, DEFAULT_K1, FTS_PREFIX,
};
pub use graph::{
    EdgeRecord, GraphIndex, GraphStep, Neighbor, GRAPH_IN_PREFIX, GRAPH_OUT_PREFIX,
};
pub use hnsw::{DistanceMetric, VectorIndex, MAX_LEVEL, VECTOR_PREFIX};
pub use secondary::{
    decode_hex, decode_value, encode_key, encode_value, hex, IndexMeta, SecondaryIndex,
    INDEX_CATALOG_PREFIX,
    INDEX_MAGIC, INDEX_VERSION, SECONDARY_PREFIX, TAG_BOOL, TAG_BYTES, TAG_DECIMAL, TAG_FLOAT64,
    TAG_INT64, TAG_NULL, TAG_RECORD_ID, TAG_STRING, TAG_TIMESTAMP,
};
