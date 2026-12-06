//! `takyonic-core` — the dependency-free foundation of the Takyonic engine.
//!
//! This crate provides:
//!
//! * structured errors ([`TakyonicError`]) with deterministic propagation,
//! * the owned and borrowed data models ([`Value`], [`FieldValue`],
//!   [`RecordId`], [`TableId`], [`Timestamp`], [`Decimal`], [`SchemaMode`]),
//! * a validated zero-copy binary record format ([`RecordEncoder`],
//!   [`RecordView`]) with `O(1)` field access, and
//! * a safe chunked arena ([`Arena`], also called [`QueryArena`]).
//!
//! The crate depends only on `std` and forbids `unsafe` code.
#![forbid(unsafe_code)]

pub mod arena;
pub mod error;
pub mod mutation;
pub mod record;
pub mod types;

pub use arena::{Arena, ArenaRef, QueryArena};
pub use error::{Result, TakyonError, TakyonicError};
pub use mutation::{
    Mutator, MutationOp, SplitMix64, Xoshiro256StarStar, BOUNDARY_VALUES,
};
pub use record::{
    FieldIter, RecordEncoder, RecordView, FIELD_ALIGNMENT, HEADER_SIZE, MAX_FIELD_COUNT,
    OFFSET_ENTRY_SIZE, RECORD_FLAGS_NONE, RECORD_FORMAT_VERSION, RECORD_MAGIC,
};
pub use types::{
    Decimal, FieldType, FieldValue, RecordId, RecordIdRef, SchemaMode, TableId, Timestamp,
    Value, VectorRef, TYPE_TAG_BOOL, TYPE_TAG_BYTES, TYPE_TAG_DECIMAL, TYPE_TAG_FLOAT64,
    TYPE_TAG_INT64, TYPE_TAG_NULL, TYPE_TAG_RECORD_ID, TYPE_TAG_STRING, TYPE_TAG_TIMESTAMP,
    TYPE_TAG_VECTOR,
};
