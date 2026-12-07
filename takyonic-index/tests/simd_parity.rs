//! Exact Recall@10 parity for any runtime-selected distance backend.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::TableId;
use takyonic_index::{active_simd_backend, DistanceMetric, VectorIndex};
use takyonic_storage::StorageEngine;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-simd-parity-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn recall_at_ten_matches_exact_ground_truth_on_active_backend() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    let dims = 128;
    let data: Vec<Vec<f32>> = (0..160_u32)
        .map(|document| {
            (0..dims)
                .map(|dimension| ((document * 31 + dimension as u32) as f32 * 0.01).sin())
                .collect()
        })
        .collect();
    let index = VectorIndex::new(TableId::new(1), 1, dims, DistanceMetric::Cosine, 16, 64, 64);
    {
        let mut tx = engine.begin_read_write();
        let mut writable = index.clone();
        for (position, vector) in data.iter().enumerate() {
            writable.insert(&mut tx, format!("v{position}").as_bytes(), vector)?;
        }
        tx.commit()?;
    }
    let tx = engine.begin_read_only();
    let mut loaded = index;
    loaded.load(&tx)?;

    let query: Vec<f32> = (0..dims)
        .map(|dimension| (dimension as f32 * 0.05).cos())
        .collect();
    let mut expected: Vec<(usize, f64)> = data
        .iter()
        .enumerate()
        .map(|(position, vector)| {
            (
                position,
                DistanceMetric::Cosine
                    .distance(&query, vector)
                    .unwrap_or(f64::MAX),
            )
        })
        .collect();
    expected.sort_by(|left, right| left.1.total_cmp(&right.1));
    let ground_truth: Vec<Vec<u8>> = expected
        .into_iter()
        .take(10)
        .map(|(position, _)| format!("v{position}").into_bytes())
        .collect();

    let hits = loaded.search(&query, 10, &|_key| true)?;
    let found: Vec<Vec<u8>> = hits.into_iter().map(|(key, _)| key).collect();
    assert_eq!(found, ground_truth, "backend {}", active_simd_backend());
    tx.rollback()?;
    drop(loaded);
    drop(engine);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
