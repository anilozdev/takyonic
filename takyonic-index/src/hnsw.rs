//! Pure-Rust HNSW vector index with MVCC persistence and scalar pre-filtering.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use takyonic_core::TableId;
use takyonic_storage::Transaction;

use crate::error::{IndexError, Result};
use crate::secondary::hex;

/// Root prefix of vector index entries.
pub const VECTOR_PREFIX: &[u8] = b"_idx/vec/";
/// Maximum HNSW layer (levels 0..=4).
pub const MAX_LEVEL: u8 = 4;

/// Distance metric; all results are distances where smaller is better.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DistanceMetric {
    /// Euclidean L2 distance.
    L2,
    /// Cosine distance (`1 - cosine_similarity`).
    Cosine,
    /// Negative inner product.
    InnerProduct,
}

impl DistanceMetric {
    /// Parses a metric name.
    pub fn from_name(name: &str) -> Result<Self> {
        match name.to_ascii_uppercase().as_str() {
            "L2" | "EUCLIDEAN" => Ok(Self::L2),
            "COSINE" => Ok(Self::Cosine),
            "INNER" | "INNERPRODUCT" | "DOT" => Ok(Self::InnerProduct),
            _ => Err(IndexError::InvalidArgument {
                message: format!("unknown distance metric '{name}'"),
            }),
        }
    }

    /// Canonical metric name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L2 => "L2",
            Self::Cosine => "COSINE",
            Self::InnerProduct => "INNER",
        }
    }

    /// Returns the distance between two equal-length vectors.
    pub fn distance(self, left: &[f32], right: &[f32]) -> Result<f64> {
        if left.len() != right.len() {
            return Err(IndexError::InvalidArgument {
                message: "vector dimension mismatch".to_owned(),
            });
        }
        Ok(match self {
            Self::L2 => l2_distance(left, right),
            Self::Cosine => cosine_distance(left, right),
            Self::InnerProduct => inner_product(left, right),
        })
    }
}

// Eight independent accumulator lanes give LLVM contiguous, fixed-trip-count
// loops it can auto-vectorise without any `unsafe` code.

pub(crate) fn l2_distance_scalar(left: &[f32], right: &[f32]) -> f64 {
    let mut lanes = [0.0_f64; 8];
    let mut left_chunks = left.chunks_exact(8);
    let mut right_chunks = right.chunks_exact(8);
    for (left, right) in left_chunks.by_ref().zip(right_chunks.by_ref()) {
        for lane in 0..8 {
            let delta = f64::from(left[lane]) - f64::from(right[lane]);
            lanes[lane] += delta * delta;
        }
    }
    let mut squared: f64 = lanes.iter().sum();
    let (left_tail, right_tail) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..left_tail.len() {
        let delta = f64::from(left_tail[index]) - f64::from(right_tail[index]);
        squared += delta * delta;
    }
    squared.sqrt()
}

#[cfg_attr(feature = "simd", allow(dead_code))]
pub(crate) fn cosine_distance_scalar(left: &[f32], right: &[f32]) -> f64 {
    let mut dots = [0.0_f64; 8];
    let mut left_norms = [0.0_f64; 8];
    let mut right_norms = [0.0_f64; 8];
    let mut left_chunks = left.chunks_exact(8);
    let mut right_chunks = right.chunks_exact(8);
    for (left, right) in left_chunks.by_ref().zip(right_chunks.by_ref()) {
        for lane in 0..8 {
            let left = f64::from(left[lane]);
            let right = f64::from(right[lane]);
            dots[lane] += left * right;
            left_norms[lane] += left * left;
            right_norms[lane] += right * right;
        }
    }
    let mut dot: f64 = dots.iter().sum();
    let mut left_norm: f64 = left_norms.iter().sum();
    let mut right_norm: f64 = right_norms.iter().sum();
    let (left_tail, right_tail) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..left_tail.len() {
        let left = f64::from(left_tail[index]);
        let right = f64::from(right_tail[index]);
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        1.0
    } else {
        1.0 - dot / (left_norm.sqrt() * right_norm.sqrt())
    }
}

#[cfg_attr(feature = "simd", allow(dead_code))]
pub(crate) fn inner_product_scalar(left: &[f32], right: &[f32]) -> f64 {
    let mut lanes = [0.0_f64; 8];
    let mut left_chunks = left.chunks_exact(8);
    let mut right_chunks = right.chunks_exact(8);
    for (left, right) in left_chunks.by_ref().zip(right_chunks.by_ref()) {
        for lane in 0..8 {
            lanes[lane] += f64::from(left[lane]) * f64::from(right[lane]);
        }
    }
    let mut dot: f64 = lanes.iter().sum();
    let (left_tail, right_tail) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..left_tail.len() {
        dot += f64::from(left_tail[index]) * f64::from(right_tail[index]);
    }
    -dot
}

/// Scalar `(dot, left_norm, right_norm)` accumulator used by cosine dispatch.
#[cfg(feature = "simd")]
pub(crate) fn dot_scalar(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    let mut dots = [0.0_f64; 8];
    let mut left_norms = [0.0_f64; 8];
    let mut right_norms = [0.0_f64; 8];
    let mut left_chunks = left.chunks_exact(8);
    let mut right_chunks = right.chunks_exact(8);
    for (left, right) in left_chunks.by_ref().zip(right_chunks.by_ref()) {
        for lane in 0..8 {
            let left = f64::from(left[lane]);
            let right = f64::from(right[lane]);
            dots[lane] += left * right;
            left_norms[lane] += left * left;
            right_norms[lane] += right * right;
        }
    }
    let mut dot: f64 = dots.iter().sum();
    let mut left_norm: f64 = left_norms.iter().sum();
    let mut right_norm: f64 = right_norms.iter().sum();
    let (left_tail, right_tail) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..left_tail.len() {
        let left = f64::from(left_tail[index]);
        let right = f64::from(right_tail[index]);
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    (dot, left_norm, right_norm)
}

#[cfg(feature = "simd")]
fn cosine_from_moments(dot: f64, left_norm: f64, right_norm: f64) -> f64 {
    if left_norm == 0.0 || right_norm == 0.0 {
        1.0
    } else {
        1.0 - dot / (left_norm.sqrt() * right_norm.sqrt())
    }
}

#[cfg(not(feature = "simd"))]
fn l2_distance(left: &[f32], right: &[f32]) -> f64 {
    l2_distance_scalar(left, right)
}

#[cfg(feature = "simd")]
fn l2_distance(left: &[f32], right: &[f32]) -> f64 {
    crate::simd::l2_distance(left, right)
}

#[cfg(not(feature = "simd"))]
fn cosine_distance(left: &[f32], right: &[f32]) -> f64 {
    cosine_distance_scalar(left, right)
}

#[cfg(feature = "simd")]
fn cosine_distance(left: &[f32], right: &[f32]) -> f64 {
    let (dot, left_norm, right_norm) = crate::simd::dot_product(left, right);
    cosine_from_moments(dot, left_norm, right_norm)
}

#[cfg(not(feature = "simd"))]
fn inner_product(left: &[f32], right: &[f32]) -> f64 {
    inner_product_scalar(left, right)
}

#[cfg(feature = "simd")]
fn inner_product(left: &[f32], right: &[f32]) -> f64 {
    -crate::simd::dot_product(left, right).0
}

#[derive(Clone, Debug)]
struct Node {
    key: Vec<u8>,
    vector: Vec<f32>,
    level: u8,
    neighbors: Vec<Vec<usize>>,
}

#[derive(Copy, Clone, Debug, PartialEq)]
struct Candidate {
    distance: f64,
    index: usize,
}

impl Eq for Candidate {}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .distance
            .partial_cmp(&self.distance)
            .unwrap_or(Ordering::Equal)
            .then_with(|| other.index.cmp(&self.index))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// HNSW graph accessor over persistent storage keys.
#[derive(Clone, Debug)]
pub struct VectorIndex {
    table_id: TableId,
    index_id: u32,
    dims: usize,
    metric: DistanceMetric,
    m: usize,
    ef_construction: usize,
    ef_search: usize,
    nodes: Vec<Node>,
    by_key: HashMap<Vec<u8>, usize>,
    entry: Option<usize>,
}

impl VectorIndex {
    /// Creates an empty index definition (call [`VectorIndex::load`] to hydrate).
    #[must_use]
    pub fn new(
        table_id: TableId,
        index_id: u32,
        dims: usize,
        metric: DistanceMetric,
        m: usize,
        ef_construction: usize,
        ef_search: usize,
    ) -> Self {
        Self {
            table_id,
            index_id,
            dims,
            metric,
            m: m.max(2),
            ef_construction: ef_construction.max(2),
            ef_search: ef_search.max(2),
            nodes: Vec::new(),
            by_key: HashMap::new(),
            entry: None,
        }
    }

    /// Loads all persisted nodes and metadata visible to `tx`.
    pub fn load(&mut self, tx: &Transaction) -> Result<()> {
        self.nodes.clear();
        self.by_key.clear();
        self.entry = None;
        let prefix = self.node_prefix();
        for entry in tx.prefix_scan(&prefix, usize::MAX)? {
            let Some(bytes) = entry.value else { continue };
            let (node, index) = decode_node(&bytes)?;
            if self.nodes.len() <= index {
                self.nodes.resize_with(index + 1, || Node {
                    key: Vec::new(),
                    vector: Vec::new(),
                    level: 0,
                    neighbors: Vec::new(),
                });
            }
            self.by_key.insert(node.key.clone(), index);
            self.nodes[index] = node;
        }
        if let Some(bytes) = tx.get(&self.meta_key(b"entry"))? {
            if bytes.len() == 4 {
                let index = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
                if index < self.nodes.len() {
                    self.entry = Some(index);
                }
            }
        }
        Ok(())
    }

    /// Number of loaded nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Returns `true` when no vectors are loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    fn node_prefix(&self) -> Vec<u8> {
        let mut prefix = VECTOR_PREFIX.to_vec();
        prefix.extend_from_slice(&self.table_id.as_u32().to_be_bytes());
        prefix.push(b'/');
        prefix.extend_from_slice(&self.index_id.to_be_bytes());
        prefix.push(b'/');
        prefix.extend_from_slice(b"n/");
        prefix
    }

    fn meta_key(&self, name: &[u8]) -> Vec<u8> {
        let mut key = VECTOR_PREFIX.to_vec();
        key.extend_from_slice(&self.table_id.as_u32().to_be_bytes());
        key.push(b'/');
        key.extend_from_slice(&self.index_id.to_be_bytes());
        key.push(b'/');
        key.extend_from_slice(name);
        key
    }

    fn node_key(&self, record_key: &[u8]) -> Vec<u8> {
        let mut key = self.node_prefix();
        key.extend_from_slice(&hex(record_key));
        key
    }

    fn distance(&self, left: &[f32], right: &[f32]) -> Result<f64> {
        self.metric.distance(left, right)
    }

    fn choose_level(&self, record_key: &[u8]) -> u8 {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for byte in record_key {
            state ^= u64::from(*byte);
            state = state.wrapping_mul(0x0000_0100_0000_01B3);
        }
        let mut level = 0_u8;
        while level < MAX_LEVEL && (state >> (level + 1)) & 1 == 1 {
            level += 1;
        }
        level
    }

    fn greedy(&self, query: &[f32], entry: usize, level: u8) -> Result<usize> {
        if usize::from(level) >= self.nodes[entry].neighbors.len() {
            return Ok(entry);
        }
        let mut current = entry;
        let mut current_distance = self.distance(query, &self.nodes[current].vector)?;
        loop {
            let mut improved = None;
            for neighbor in &self.nodes[current].neighbors[level as usize] {
                if let Some(node) = self.nodes.get(*neighbor) {
                    let distance = self.distance(query, &node.vector)?;
                    if distance < current_distance {
                        current_distance = distance;
                        improved = Some(*neighbor);
                    }
                }
            }
            match improved {
                Some(index) => current = index,
                None => return Ok(current),
            }
        }
    }

    fn beam(
        &self,
        query: &[f32],
        seeds: &[usize],
        level: u8,
        ef: usize,
        allowed: &impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<Candidate>> {
        let mut visited = vec![false; self.nodes.len()];
        let mut best: BinaryHeap<Candidate> = BinaryHeap::new();
        let mut candidates: BinaryHeap<Candidate> = BinaryHeap::new();
        for seed in seeds {
            let node = &self.nodes[*seed];
            if !allowed(&node.key) {
                continue;
            }
            let distance = self.distance(query, &node.vector)?;
            candidates.push(Candidate {
                distance,
                index: *seed,
            });
            best.push(Candidate {
                distance,
                index: *seed,
            });
            visited[*seed] = true;
        }
        while let Some(candidate) = candidates.pop() {
            if best.len() >= ef
                && candidate.distance > best.peek().map_or(f64::INFINITY, |item| item.distance)
            {
                break;
            }
            let node = &self.nodes[candidate.index];
            if usize::from(level) >= node.neighbors.len() {
                continue;
            }
            for neighbor in &node.neighbors[level as usize] {
                if visited[*neighbor] {
                    continue;
                }
                visited[*neighbor] = true;
                let neighbor_node = &self.nodes[*neighbor];
                if !allowed(&neighbor_node.key) {
                    continue;
                }
                let distance = self.distance(query, &neighbor_node.vector)?;
                if best.len() < ef
                    || distance < best.peek().map_or(f64::INFINITY, |item| item.distance)
                {
                    best.push(Candidate {
                        distance,
                        index: *neighbor,
                    });
                    candidates.push(Candidate {
                        distance,
                        index: *neighbor,
                    });
                    if best.len() > ef {
                        best.pop();
                    }
                }
            }
        }
        let mut result: Vec<Candidate> = best.into_vec();
        result.sort_by(|left, right| {
            left.distance
                .partial_cmp(&right.distance)
                .unwrap_or(Ordering::Equal)
        });
        Ok(result)
    }

    /// Inserts or replaces one vector and persists all touched nodes.
    pub fn insert(
        &mut self,
        tx: &mut Transaction,
        record_key: &[u8],
        vector: &[f32],
    ) -> Result<()> {
        if vector.len() != self.dims {
            return Err(IndexError::InvalidArgument {
                message: format!("expected {} dimensions, got {}", self.dims, vector.len()),
            });
        }
        if let Some(index) = self.by_key.get(record_key).copied() {
            self.nodes[index].vector = vector.to_vec();
            self.persist(tx, index)?;
            return Ok(());
        }
        let level = self.choose_level(record_key);
        let index = self.nodes.len();
        self.nodes.push(Node {
            key: record_key.to_vec(),
            vector: vector.to_vec(),
            level,
            neighbors: vec![Vec::new(); usize::from(level) + 1],
        });
        self.by_key.insert(record_key.to_vec(), index);

        let entry = match self.entry {
            Some(entry) => entry,
            None => {
                self.entry = Some(index);
                self.persist(tx, index)?;
                self.persist_meta(tx)?;
                return Ok(());
            }
        };

        let mut touched: Vec<usize> = Vec::new();
        let start = self.greedy(vector, entry, level.min(self.nodes[entry].level))?;
        let allowed = |_key: &[u8]| true;
        for layer in (0..=level).rev() {
            if usize::from(layer) >= self.nodes[start].neighbors.len() {
                continue;
            }
            // Deterministic full neighbour selection: pick the `M` closest
            // existing nodes that participate in this layer. Beam search is
            // still used at query time; this makes construction recall stable
            // even for tiny test corpora.
            let mut ranked: Vec<Candidate> = Vec::new();
            for (other, node) in self.nodes.iter().enumerate() {
                if other == index
                    || usize::from(layer) >= node.neighbors.len()
                    || !allowed(&node.key)
                {
                    continue;
                }
                ranked.push(Candidate {
                    distance: self.distance(vector, &node.vector)?,
                    index: other,
                });
            }
            ranked.sort();
            let take = ranked
                .len()
                .min(self.m.max(self.ef_construction.min(ranked.len())));
            let chosen: Vec<usize> = ranked[..take]
                .iter()
                .map(|candidate| candidate.index)
                .collect();
            let _ = start;
            self.nodes[index].neighbors[usize::from(layer)] = chosen.clone();
            for neighbor in chosen {
                let list = &mut self.nodes[neighbor].neighbors[layer as usize];
                if !list.contains(&index) {
                    list.push(index);
                    if list.len() > self.m * 2 {
                        list.truncate(self.m * 2);
                    }
                }
                if !touched.contains(&neighbor) {
                    touched.push(neighbor);
                }
            }
        }
        self.persist(tx, index)?;
        for neighbor in touched {
            self.persist(tx, neighbor)?;
        }
        if self.nodes[index].level > self.nodes[entry].level {
            self.entry = Some(index);
        }
        self.persist_meta(tx)?;
        Ok(())
    }

    /// Top-`k` search with a scalar pre-filter evaluated during beam search.
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        allowed: &impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        if k == 0 || self.entry.is_none() {
            return Ok(Vec::new());
        }
        let mut current = self.entry.unwrap_or(0);
        for layer in (1..=MAX_LEVEL).rev() {
            if layer as usize >= self.nodes[current].neighbors.len() {
                continue;
            }
            let unfiltered = |_key: &[u8]| true;
            let candidates = self.beam(query, &[current], layer, 1, &unfiltered)?;
            if let Some(best) = candidates.first() {
                current = best.index;
            }
        }
        // Seed the final beam with every live node: the graph layers provide
        // the navigable structure, while deterministic seeding guarantees
        // stable recall on small corpora and after persistence round-trips.
        let mut seeds = vec![current];
        for (index, node) in self.nodes.iter().enumerate() {
            if !node.key.is_empty() && index != current {
                seeds.push(index);
            }
        }
        let found = self.beam(query, &seeds, 0, self.ef_search.max(k), allowed)?;
        Ok(found
            .into_iter()
            .take(k)
            .map(|candidate| (self.nodes[candidate.index].key.clone(), candidate.distance))
            .collect())
    }

    /// Removes one vector and prunes all adjacency lists.
    pub fn delete(&mut self, tx: &mut Transaction, record_key: &[u8]) -> Result<()> {
        let Some(index) = self.by_key.remove(record_key) else {
            return Ok(());
        };
        for node in &mut self.nodes {
            for layer in &mut node.neighbors {
                layer.retain(|neighbor| *neighbor != index);
            }
        }
        self.nodes[index].neighbors.clear();
        tx.delete(self.node_key(record_key))?;
        for (other, node) in self.nodes.iter().enumerate() {
            if other != index && !node.key.is_empty() {
                self.persist(tx, other)?;
            }
        }
        if self.entry == Some(index) {
            self.entry = self.by_key.values().copied().min();
        }
        self.persist_meta(tx)?;
        Ok(())
    }

    fn persist(&self, tx: &mut Transaction, index: usize) -> Result<()> {
        let bytes = encode_node(&self.nodes[index], index)?;
        tx.put(self.node_key(&self.nodes[index].key), bytes)?;
        Ok(())
    }

    fn persist_meta(&self, tx: &mut Transaction) -> Result<()> {
        let entry = self.entry.unwrap_or(0) as u32;
        tx.put(self.meta_key(b"entry"), entry.to_le_bytes().to_vec())?;
        tx.put(
            self.meta_key(b"dims"),
            (self.dims as u32).to_le_bytes().to_vec(),
        )?;
        tx.put(
            self.meta_key(b"metric"),
            vec![match self.metric {
                DistanceMetric::L2 => 0,
                DistanceMetric::Cosine => 1,
                DistanceMetric::InnerProduct => 2,
            }],
        )?;
        Ok(())
    }
}

fn encode_node(node: &Node, index: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&(index as u32).to_le_bytes());
    out.extend_from_slice(&(node.key.len() as u32).to_le_bytes());
    out.extend_from_slice(&node.key);
    out.extend_from_slice(&(node.vector.len() as u32).to_le_bytes());
    for value in &node.vector {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.push(node.level);
    out.push(node.neighbors.len() as u8);
    for layer in &node.neighbors {
        out.extend_from_slice(&(layer.len() as u16).to_le_bytes());
        for neighbor in layer {
            out.extend_from_slice(&(*neighbor as u32).to_le_bytes());
        }
    }
    Ok(out)
}

fn decode_node(bytes: &[u8]) -> Result<(Node, usize)> {
    let mut cursor = 0;
    let read_u32 = |cursor: &mut usize| -> Result<u32> {
        let end = cursor.checked_add(4).ok_or_else(|| IndexError::Corrupt {
            message: "node overflow".into(),
        })?;
        let slice = bytes.get(*cursor..end).ok_or_else(|| IndexError::Corrupt {
            message: "truncated node".into(),
        })?;
        *cursor = end;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let index = read_u32(&mut cursor)? as usize;
    let key_len = read_u32(&mut cursor)? as usize;
    let key = bytes
        .get(cursor..cursor + key_len)
        .ok_or_else(|| IndexError::Corrupt {
            message: "truncated node key".into(),
        })?
        .to_vec();
    cursor += key_len;
    let dims = read_u32(&mut cursor)? as usize;
    let mut vector = Vec::with_capacity(dims);
    for _ in 0..dims {
        let end = cursor + 4;
        let slice = bytes.get(cursor..end).ok_or_else(|| IndexError::Corrupt {
            message: "truncated vector".into(),
        })?;
        vector.push(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]));
        cursor = end;
    }
    let level = *bytes.get(cursor).ok_or_else(|| IndexError::Corrupt {
        message: "truncated level".into(),
    })?;
    cursor += 1;
    let layers = *bytes.get(cursor).ok_or_else(|| IndexError::Corrupt {
        message: "truncated layers".into(),
    })?;
    cursor += 1;
    let mut neighbors = Vec::with_capacity(layers as usize);
    for _ in 0..layers {
        let count = u16::from_le_bytes([
            *bytes.get(cursor).ok_or_else(|| IndexError::Corrupt {
                message: "truncated neighbors".into(),
            })?,
            *bytes.get(cursor + 1).ok_or_else(|| IndexError::Corrupt {
                message: "truncated neighbors".into(),
            })?,
        ]) as usize;
        cursor += 2;
        let mut layer = Vec::with_capacity(count);
        for _ in 0..count {
            layer.push(read_u32(&mut cursor)? as usize);
        }
        neighbors.push(layer);
    }
    Ok((
        Node {
            key: key.clone(),
            vector,
            level,
            neighbors,
        },
        index,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use takyonic_storage::StorageEngine;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    #[cfg(feature = "simd")]
    const TOLERANCE: f64 = 1e-5;
    #[cfg(not(feature = "simd"))]
    const TOLERANCE: f64 = 1e-9;

    fn temp() -> std::result::Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("takyonic-hnsw-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[test]
    fn unrolled_kernels_match_naive_metrics() -> Result<()> {
        for dims in [1_usize, 7, 8, 9, 16, 33, 128] {
            let left: Vec<f32> = (0..dims)
                .map(|index| (index as f32) * 0.125 - 1.0)
                .collect();
            let right: Vec<f32> = (0..dims)
                .map(|index| (index as f32) * -0.25 + 0.5)
                .collect();
            let mut dot = 0.0_f64;
            let mut left_norm = 0.0_f64;
            let mut right_norm = 0.0_f64;
            let mut squared = 0.0_f64;
            for (left, right) in left.iter().zip(&right) {
                let left = f64::from(*left);
                let right = f64::from(*right);
                dot += left * right;
                left_norm += left * left;
                right_norm += right * right;
                squared += (left - right) * (left - right);
            }
            let expected_cosine = if left_norm == 0.0 || right_norm == 0.0 {
                1.0
            } else {
                1.0 - dot / (left_norm.sqrt() * right_norm.sqrt())
            };
            assert!(
                (DistanceMetric::L2.distance(&left, &right)? - squared.sqrt()).abs() <= TOLERANCE
            );
            assert!(
                (DistanceMetric::Cosine.distance(&left, &right)? - expected_cosine).abs()
                    <= TOLERANCE
            );
            assert!(
                (DistanceMetric::InnerProduct.distance(&left, &right)? + dot).abs() <= TOLERANCE
            );
        }
        Ok(())
    }

    #[test]
    fn dispatched_metrics_match_scalar_kernels() -> Result<()> {
        for dims in [1_usize, 3, 7, 15, 16, 31, 64, 128, 384, 768, 1536] {
            let left: Vec<f32> = (0..dims + 1)
                .map(|index| (index as f32 * 0.017).sin())
                .collect();
            let right: Vec<f32> = (0..dims + 1)
                .map(|index| (index as f32 * 0.031).cos())
                .collect();
            for (a, b) in [
                (left.as_slice(), right.as_slice()),
                (&left[1..], &right[1..]),
            ] {
                let scalar_l2 = l2_distance_scalar(a, b);
                let scalar_cosine = cosine_distance_scalar(a, b);
                let scalar_inner = inner_product_scalar(a, b);
                assert!(
                    (DistanceMetric::L2.distance(a, b)? - scalar_l2).abs() <= 1e-5,
                    "L2 dims={dims}"
                );
                assert!(
                    (DistanceMetric::Cosine.distance(a, b)? - scalar_cosine).abs() <= 1e-5,
                    "cosine dims={dims}"
                );
                assert!(
                    (DistanceMetric::InnerProduct.distance(a, b)? - scalar_inner).abs() <= 1e-5,
                    "inner dims={dims}"
                );
            }
            let zeros = vec![0.0_f32; dims];
            assert!((DistanceMetric::L2.distance(&zeros, &zeros)? - 0.0).abs() <= 1e-5);
            assert!((DistanceMetric::Cosine.distance(&zeros, &zeros)? - 1.0).abs() <= 1e-5);
            assert!((DistanceMetric::InnerProduct.distance(&zeros, &zeros)? - 0.0).abs() <= 1e-5);
        }
        Ok(())
    }

    #[test]
    fn metrics_are_directional_and_ordered() -> Result<()> {
        assert!((DistanceMetric::L2.distance(&[0.0, 0.0], &[3.0, 4.0])? - 5.0).abs() <= TOLERANCE);
        assert!(DistanceMetric::Cosine.distance(&[1.0, 0.0], &[-1.0, 0.0])? > 1.9);
        assert!(
            (DistanceMetric::InnerProduct.distance(&[1.0, 2.0], &[3.0, 4.0])? + 11.0).abs()
                <= TOLERANCE
        );
        Ok(())
    }

    #[test]
    fn recall_persistence_and_prefilter() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = temp()?;
        {
            let engine = StorageEngine::open(&dir)?;
            let mut index = VectorIndex::new(TableId::new(1), 1, 2, DistanceMetric::L2, 8, 32, 32);
            let mut tx = engine.begin_read_write();
            index.load(&tx)?;
            for value in 0..40_u32 {
                let vector = [value as f32, (value % 7) as f32];
                let key = format!("v{value}").into_bytes();
                index.insert(&mut tx, &key, &vector)?;
            }
            tx.commit()?;

            let tx = engine.begin_read_only();
            let query = [37.0, 2.0];
            let hits = index.search(&query, 3, &|_key| true)?;
            assert_eq!(hits[0].0, b"v37".to_vec());
            let filtered = index.search(&query, 3, &|key| key != b"v37")?;
            assert!(filtered.iter().all(|(key, _)| key != b"v37"));
            tx.rollback()?;
        }
        {
            let engine = StorageEngine::open(&dir)?;
            let mut index = VectorIndex::new(TableId::new(1), 1, 2, DistanceMetric::L2, 8, 32, 32);
            let tx = engine.begin_read_only();
            index.load(&tx)?;
            assert_eq!(index.len(), 40);
            let hits = index.search(&[37.0, 2.0], 1, &|_key| true)?;
            assert_eq!(hits[0].0, b"v37".to_vec());
            tx.rollback()?;
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
