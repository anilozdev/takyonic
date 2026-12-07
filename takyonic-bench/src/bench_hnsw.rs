//! Suite 3: HNSW insertion QPS, search latency, and filtered Recall@10.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::hint::black_box;
use std::time::Instant;

use takyonic_core::TableId;
use takyonic_index::{DistanceMetric, VectorIndex};
use takyonic_storage::StorageEngine;

use crate::prng::BenchRng;
use crate::stats::LatencyStats;
use crate::{cleanup_dir, temp_dir, Result, RunConfig, Suite, SuiteReport};

/// Deterministic clustered vector dataset with scalar category labels.
#[derive(Clone, Debug, PartialEq)]
pub struct Dataset {
    /// `(record key, vector)` pairs in deterministic insertion order.
    pub vectors: Vec<(Vec<u8>, Vec<f32>)>,
    /// Category label for each vector (ten evenly sized classes).
    pub categories: Vec<u8>,
    /// Unit-normalised cluster centroids.
    pub centers: Vec<Vec<f32>>,
}

/// Exact brute-force top-`k` keys under `allowed`, used as ground truth.
pub fn exact_top_k(
    query: &[f32],
    k: usize,
    vectors: &[(Vec<u8>, Vec<f32>)],
    allowed: &impl Fn(&[u8]) -> bool,
    metric: DistanceMetric,
) -> Result<Vec<Vec<u8>>> {
    if k == 0 {
        return Ok(Vec::new());
    }
    let mut scored: Vec<(Vec<u8>, f64)> = Vec::with_capacity(vectors.len());
    for (key, vector) in vectors {
        if !allowed(key) {
            continue;
        }
        scored.push((key.clone(), metric.distance(query, vector)?));
    }
    scored.sort_by(|left, right| {
        left.1
            .partial_cmp(&right.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(scored.into_iter().take(k).map(|(key, _)| key).collect())
}

fn generate_dataset(config: &RunConfig) -> Result<Dataset> {
    let dims = if config.quick { 8 } else { 128 };
    let count = if config.quick { 96 } else { 1024 };
    let clusters = 8;
    let mut rng = BenchRng::new(0x484E_5357);
    let centers = rng.cluster_centers(clusters, dims);
    let mut vectors = Vec::with_capacity(count);
    let mut categories = Vec::with_capacity(count);
    for index in 0..count {
        let vector = rng.unit_vector(dims, &centers[index % clusters], 0.35);
        vectors.push((format!("vec-{index:05}").into_bytes(), vector));
        categories.push((index % 10) as u8);
    }
    Ok(Dataset {
        vectors,
        categories,
        centers,
    })
}

fn generate_queries(dataset: &Dataset, config: &RunConfig) -> Vec<Vec<f32>> {
    let count = if config.quick { 8 } else { 48 };
    let mut rng = BenchRng::new(0x5155_4552);
    let dims = dataset
        .vectors
        .first()
        .map_or(0, |(_, vector)| vector.len());
    (0..count)
        .map(|index| rng.unit_vector(dims, &dataset.centers[index % dataset.centers.len()], 0.3))
        .collect()
}

fn recall(hits: &[(Vec<u8>, f64)], truth: &[Vec<u8>]) -> f64 {
    if truth.is_empty() {
        return 1.0;
    }
    let found: HashSet<&[u8]> = hits.iter().map(|(key, _)| key.as_slice()).collect();
    truth
        .iter()
        .filter(|key| found.contains(key.as_slice()))
        .count() as f64
        / truth.len() as f64
}

fn run_unfiltered(
    engine: &StorageEngine,
    dataset: &Dataset,
    queries: &[Vec<f32>],
    k: usize,
) -> Result<Vec<crate::Measurement>> {
    let table_id = TableId::new(1);
    let dims = dataset
        .vectors
        .first()
        .map_or(0, |(_, vector)| vector.len());
    let mut measurements = Vec::new();
    for ef_search in [16_usize, 64, 128] {
        let tx = engine.begin_read_only();
        let mut index =
            VectorIndex::new(table_id, 1, dims, DistanceMetric::Cosine, 16, 64, ef_search);
        index.load(&tx)?;
        let mut latencies = LatencyStats::new();
        let mut total_recall = 0.0_f64;
        let started = Instant::now();
        let allow_all = |_key: &[u8]| true;
        for query in queries {
            let truth = exact_top_k(
                query,
                k,
                &dataset.vectors,
                &allow_all,
                DistanceMetric::Cosine,
            )?;
            let search_started = Instant::now();
            let hits = black_box(index.search(query, k, &allow_all)?);
            latencies.record_duration(search_started.elapsed());
            total_recall += recall(&hits, &truth);
        }
        latencies.set_elapsed(started.elapsed());
        let average_recall = total_recall / queries.len().max(1) as f64;
        measurements.push(
            crate::Measurement::new(format!("top-{k} unfiltered / ef={ef_search}"), latencies)
                .number("simd_backend", backend_name())
                .number("recall@10", format!("{average_recall:.3}"))
                .number("queries", queries.len())
                .number("ef_search", ef_search),
        );
        tx.rollback()?;
    }
    Ok(measurements)
}

fn run_filtered(
    engine: &StorageEngine,
    dataset: &Dataset,
    queries: &[Vec<f32>],
    k: usize,
) -> Result<Vec<crate::Measurement>> {
    let table_id = TableId::new(1);
    let dims = dataset
        .vectors
        .first()
        .map_or(0, |(_, vector)| vector.len());
    let tx = engine.begin_read_only();
    let mut index = VectorIndex::new(table_id, 1, dims, DistanceMetric::Cosine, 16, 64, 64);
    index.load(&tx)?;
    let mut measurements = Vec::new();

    for (selectivity, label) in [(0.1_f64, "10%"), (0.5_f64, "50%")] {
        let cutoff = (selectivity * 10.0).round() as usize;
        let allowed_keys: HashSet<Vec<u8>> = dataset
            .vectors
            .iter()
            .zip(dataset.categories.iter())
            .filter(|(_, category)| usize::from(**category) < cutoff)
            .map(|((key, _), _)| key.clone())
            .collect();
        let allowed = |key: &[u8]| allowed_keys.contains(key);
        let mut latencies = LatencyStats::new();
        let mut total_recall = 0.0_f64;
        let started = Instant::now();
        for query in queries {
            let truth = exact_top_k(query, k, &dataset.vectors, &allowed, DistanceMetric::Cosine)?;
            let search_started = Instant::now();
            let hits = black_box(index.search(query, k, &allowed)?);
            latencies.record_duration(search_started.elapsed());
            total_recall += recall(&hits, &truth);
        }
        latencies.set_elapsed(started.elapsed());
        let average_recall = total_recall / queries.len().max(1) as f64;
        measurements.push(
            crate::Measurement::new(format!("{label} filtered / ef=64"), latencies)
                .number("simd_backend", backend_name())
                .number("recall@10", format!("{average_recall:.3}"))
                .number("eligible_vectors", allowed_keys.len())
                .number("queries", queries.len()),
        );
    }
    tx.rollback()?;
    Ok(measurements)
}

fn backend_name() -> &'static str {
    takyonic_index::active_simd_backend()
}

/// Executes insertion, unfiltered, and scalar-prefiltered HNSW cases.
pub fn run(config: &RunConfig) -> Result<SuiteReport> {
    let dataset = generate_dataset(config)?;
    let queries = generate_queries(&dataset, config);
    let k = 10;
    let dims = dataset
        .vectors
        .first()
        .map_or(0, |(_, vector)| vector.len());
    let dir = temp_dir("hnsw")?;
    let engine = StorageEngine::open(&dir)?;
    let mut measurements = Vec::new();

    {
        let mut index =
            VectorIndex::new(TableId::new(1), 1, dims, DistanceMetric::Cosine, 16, 64, 64);
        let mut tx = engine.begin_read_write();
        index.load(&tx)?;
        let mut latencies = LatencyStats::new();
        let started = Instant::now();
        for (key, vector) in &dataset.vectors {
            let insert_started = Instant::now();
            index.insert(&mut tx, key, vector)?;
            latencies.record_duration(insert_started.elapsed());
        }
        latencies.set_elapsed(started.elapsed());
        measurements.push(
            crate::Measurement::new("insert / clustered", latencies)
                .number("simd_backend", backend_name())
                .number("vectors", dataset.vectors.len())
                .number("dims", dims),
        );
        tx.commit()?;
    }

    measurements.extend(run_unfiltered(&engine, &dataset, &queries, k)?);
    measurements.extend(run_filtered(&engine, &dataset, &queries, k)?);
    drop(engine);
    cleanup_dir(&dir);
    Ok(SuiteReport {
        suite: Suite::Hnsw,
        measurements,
    })
}
