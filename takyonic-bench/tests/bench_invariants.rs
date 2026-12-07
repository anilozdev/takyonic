//! Invariant tests for the benchmark primitives and recall ground truth.

use std::error::Error;
use std::time::Duration;

use takyonic_bench::bench_hnsw::exact_top_k;
use takyonic_bench::prng::{BenchRng, SplitMix64, Zipfian};
use takyonic_bench::stats::LatencyStats;
use takyonic_index::DistanceMetric;

#[test]
fn latency_percentiles_match_known_samples() {
    let mut stats = LatencyStats::new();
    for value in (1..=100_u64).rev() {
        stats.record_ns(value);
    }
    stats.set_elapsed(Duration::from_millis(500));
    assert_eq!((stats.min_ns(), stats.max_ns()), (1, 100));
    assert!((stats.mean_ns() - 50.5).abs() < f64::EPSILON);
    assert_eq!(stats.p50_ns(), 50);
    assert_eq!(stats.p95_ns(), 95);
    assert_eq!(stats.p99_ns(), 99);
    assert_eq!(stats.p999_ns(), 100);
    assert!((stats.throughput_per_sec() - 200.0).abs() < f64::EPSILON);

    let mut constant = LatencyStats::new();
    for _ in 0..7 {
        constant.record_duration(Duration::from_nanos(17));
    }
    assert_eq!(constant.p50_ns(), 17);
    assert_eq!(constant.p99_ns(), 17);
}

#[test]
fn splitmix_and_benchrng_are_reproducible() {
    let mut left = SplitMix64::new(123);
    let mut right = SplitMix64::new(123);
    let first: Vec<u64> = (0..32).map(|_| left.next_u64()).collect();
    let second: Vec<u64> = (0..32).map(|_| right.next_u64()).collect();
    assert_eq!(first, second);
    assert_eq!(
        first[0],
        takyonic_bench::prng::mix64(123 + 0x9E37_79B9_7F4A_7C15)
    );

    let mut rng_a = BenchRng::new(777);
    let mut rng_b = BenchRng::new(777);
    assert_eq!(rng_a.bytes(64), rng_b.bytes(64));
    assert_eq!(rng_a.fork("workers/3"), rng_b.fork("workers/3"));
    assert_ne!(rng_a.fork("workers/3"), rng_a.fork("workers/4"));
}

#[test]
fn zipfian_hot_keys_and_uniform_fallback() {
    let zipf = Zipfian::new(32, 1.0).expect("valid zipf");
    let uniform = Zipfian::new(32, 0.0).expect("valid zipf");
    let mut hot = [0_u64; 32];
    let mut flat = [0_u64; 32];
    let mut rng = BenchRng::new(2026);
    for _ in 0..40_000 {
        hot[rng.zipfian(&zipf)] += 1;
        flat[rng.zipfian(&uniform)] += 1;
    }
    assert!(hot[0] > hot[31] * 10);
    let mean = flat.iter().sum::<u64>() / flat.len() as u64;
    assert!(flat
        .iter()
        .all(|count| (*count as i64 - mean as i64).abs() < mean as i64 / 3));
    assert_eq!(zipf.len(), 32);
    assert!(Zipfian::new(0, 1.0).is_err());
    assert!(Zipfian::new(8, f64::NAN).is_err());
}

#[test]
fn generated_vectors_are_unit_length_and_documents_are_stable() {
    let mut rng = BenchRng::new(55);
    let centers = rng.cluster_centers(4, 16);
    assert_eq!(centers.len(), 4);
    for center in &centers {
        let norm: f64 = center
            .iter()
            .map(|value| f64::from(*value) * f64::from(*value))
            .sum();
        assert!((norm.sqrt() - 1.0).abs() < 1e-4);
    }
    let vector = rng.unit_vector(16, &centers[0], 0.25);
    let norm: f64 = vector
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum();
    assert!((norm.sqrt() - 1.0).abs() < 1e-4);

    let vocabulary: Vec<String> = (0..20).map(|index| format!("w{index}")).collect();
    let zipf = Zipfian::new(vocabulary.len(), 1.0).expect("valid zipf");
    let mut first = BenchRng::new(88);
    let mut second = BenchRng::new(88);
    let document = first.text(&vocabulary, &zipf, 30);
    assert_eq!(document, second.text(&vocabulary, &zipf, 30));
    assert!(document
        .split_whitespace()
        .all(|term| vocabulary.iter().any(|v| v == term)));
}

#[test]
fn exact_top_k_matches_brute_force_and_filtering() -> Result<(), Box<dyn Error>> {
    let vectors = vec![
        (b"origin".to_vec(), vec![0.0_f32, 0.0]),
        (b"near".to_vec(), vec![1.0, 0.0]),
        (b"mid".to_vec(), vec![0.0, 2.0]),
        (b"far".to_vec(), vec![3.0, 0.0]),
    ];
    let truth = exact_top_k(&[0.0, 0.0], 2, &vectors, &|_| true, DistanceMetric::L2)?;
    assert_eq!(truth, vec![b"origin".to_vec(), b"near".to_vec()]);

    let filtered = exact_top_k(
        &[0.0, 0.0],
        2,
        &vectors,
        &|key| key != b"origin",
        DistanceMetric::L2,
    )?;
    assert_eq!(filtered, vec![b"near".to_vec(), b"mid".to_vec()]);

    let ties = vec![
        (b"b".to_vec(), vec![1.0_f32, 0.0]),
        (b"a".to_vec(), vec![1.0, 0.0]),
    ];
    assert_eq!(
        exact_top_k(&[0.0, 0.0], 2, &ties, &|_| true, DistanceMetric::L2)?,
        vec![b"a".to_vec(), b"b".to_vec()]
    );
    assert!(exact_top_k(&[0.0, 0.0], 0, &vectors, &|_| true, DistanceMetric::L2)?.is_empty());
    Ok(())
}
