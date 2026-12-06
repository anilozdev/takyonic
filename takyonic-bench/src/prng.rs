//! Deterministic pure-Rust pseudo-random generators used by every benchmark.
//!
//! `SplitMix64` seeds a `Xoshiro256StarStar` generator; a separate, stateless
//! CDF gives reproducible Zipfian (hot-key) sampling. Synthetic documents and
//! unit-normalised clustered vectors are derived from the same stream, so a
//! given seed always produces byte-identical workloads across runs and crates.

use crate::BenchError;

/// Multiplier used by `SplitMix64` (the golden ratio in fixed point).
pub const GOLDEN_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// Avalanche mixer shared by both generators.
#[must_use]
pub const fn mix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// Deterministic `SplitMix64` generator, primarily used to seed other streams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a generator at `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Advances the stream and returns the next mixed value.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(GOLDEN_GAMMA);
        mix64(self.state)
    }
}

/// `Xoshiro256**` generator with a `SplitMix64`-scrambled seed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xoshiro256StarStar {
    state: [u64; 4],
}

impl Xoshiro256StarStar {
    /// Creates a generator whose four state words come from `SplitMix64(seed)`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut mixer = SplitMix64::new(seed);
        Self {
            state: [
                mixer.next_u64(),
                mixer.next_u64(),
                mixer.next_u64(),
                mixer.next_u64(),
            ],
        }
    }

    /// Returns the next uniformly distributed `u64`.
    pub fn next_u64(&mut self) -> u64 {
        let result = self.state[1]
            .wrapping_mul(5)
            .rotate_left(7)
            .wrapping_mul(9);
        let t = self.state[1] << 17;
        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];
        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);
        result
    }

    /// Returns the next `f64` in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        f64::from_bits((self.next_u64() >> 12) | 0x3FF0_0000_0000_0000) - 1.0
    }

    /// Returns a value in `[0, upper)`; `upper == 0` yields `0`.
    pub fn below(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }
}

/// Discrete Zipfian distribution over `0..n` with a fixed exponent.
#[derive(Clone, Debug, PartialEq)]
pub struct Zipfian {
    cumulative: Vec<f64>,
    total: f64,
}

impl Zipfian {
    /// Builds the cumulative weight table for `n` ranks and `exponent`.
    pub fn new(n: usize, exponent: f64) -> Result<Self, BenchError> {
        if n == 0 || !exponent.is_finite() || exponent < 0.0 {
            return Err(BenchError::InvalidArgument(format!(
                "invalid Zipfian parameters: n={n}, exponent={exponent}"
            )));
        }
        let mut cumulative = Vec::with_capacity(n);
        let mut total = 0.0_f64;
        for rank in 1..=n {
            total += (rank as f64).powf(-exponent);
            cumulative.push(total);
        }
        Ok(Self { cumulative, total })
    }

    /// Samples a rank in `0..n` using `rng` and binary search on the CDF.
    pub fn sample(&self, rng: &mut Xoshiro256StarStar) -> usize {
        if self.cumulative.len() == 1 {
            return 0;
        }
        let target = rng.next_f64() * self.total;
        self.cumulative
            .partition_point(|weight| *weight < target)
            .min(self.cumulative.len() - 1)
    }

    /// Number of ranks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cumulative.len()
    }

    /// Returns `true` when the distribution has no ranks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cumulative.is_empty()
    }
}

/// Bench-facing random stream with forkable, labelled seeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BenchRng {
    seed: u64,
    core: Xoshiro256StarStar,
}

impl BenchRng {
    /// Creates a stream from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            core: Xoshiro256StarStar::new(seed),
        }
    }

    /// Creates an independent deterministic child stream identified by `label`.
    #[must_use]
    pub fn fork(&self, label: &str) -> Self {
        let mut label_hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in label.bytes() {
            label_hash ^= u64::from(byte);
            label_hash = label_hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        Self::new(mix64(self.seed ^ label_hash))
    }

    /// Returns the next uniformly distributed `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.core.next_u64()
    }

    /// Returns the next `f64` in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        self.core.next_f64()
    }

    /// Returns a `f64` uniformly distributed in `[low, high)`.
    pub fn uniform(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.next_f64()
    }

    /// Returns a random index in `0..upper`.
    pub fn below(&mut self, upper: usize) -> usize {
        self.core.below(upper as u64) as usize
    }

    /// Samples a rank from `distribution`.
    pub fn zipfian(&mut self, distribution: &Zipfian) -> usize {
        distribution.sample(&mut self.core)
    }

    /// Builds `len` pseudo-random bytes.
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len)
            .map(|_| (self.next_u64() & 0xFF) as u8)
            .collect()
    }

    /// Builds a synthetic document of Zipfian-distributed vocabulary terms.
    pub fn text(&mut self, vocabulary: &[String], distribution: &Zipfian, terms: usize) -> String {
        let mut document = String::new();
        for index in 0..terms {
            if index > 0 {
                document.push(' ');
            }
            let rank = self.zipfian(distribution).min(vocabulary.len() - 1);
            document.push_str(&vocabulary[rank]);
        }
        document
    }

    /// Builds an L2-normalised vector around `center` with bounded noise.
    pub fn unit_vector(&mut self, dims: usize, center: &[f32], noise: f32) -> Vec<f32> {
        let mut vector = Vec::with_capacity(dims);
        let mut squared = 0.0_f64;
        for dimension in 0..dims {
            let base = f64::from(*center.get(dimension).unwrap_or(&0.0));
            let offset = self.uniform(-f64::from(noise), f64::from(noise));
            let value = base + offset;
            squared += value * value;
            vector.push(value as f32);
        }
        if squared > 0.0 {
            let scale = 1.0 / squared.sqrt();
            for value in &mut vector {
                *value = (f64::from(*value) * scale) as f32;
            }
        } else if let Some(value) = vector.first_mut() {
            *value = 1.0;
        }
        vector
    }

    /// Generates `count` deterministic unit-normalised cluster centroids.
    pub fn cluster_centers(&mut self, count: usize, dims: usize) -> Vec<Vec<f32>> {
        (0..count)
            .map(|_| {
                let center: Vec<f32> = (0..dims)
                    .map(|_| self.uniform(-0.5, 0.5) as f32)
                    .collect();
                let mut squared = 0.0_f64;
                for value in &center {
                    squared += f64::from(*value) * f64::from(*value);
                }
                let scale = if squared > 0.0 {
                    1.0 / squared.sqrt()
                } else {
                    1.0
                };
                center
                    .into_iter()
                    .map(|value| (f64::from(value) * scale) as f32)
                    .collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_are_reproducible_and_seed_sensitive() {
        let first = BenchRng::new(42);
        let mut a = first.clone();
        let mut b = BenchRng::new(42);
        let mut c = BenchRng::new(43);
        let left: Vec<u64> = (0..64).map(|_| a.next_u64()).collect();
        let right: Vec<u64> = (0..64).map(|_| b.next_u64()).collect();
        let other: Vec<u64> = (0..64).map(|_| c.next_u64()).collect();
        assert_eq!(left, right);
        assert_ne!(left, other);
        assert_ne!(first.fork("x"), first.fork("y"));
        assert_eq!(first.fork("x"), first.fork("x"));
    }

    #[test]
    fn zipfian_is_deterministic_and_skewed() {
        let distribution = Zipfian::new(64, 1.0).expect("valid distribution");
        let mut rng = BenchRng::new(7);
        let mut first = [0_u64; 64];
        for _ in 0..20_000 {
            first[rng.zipfian(&distribution)] += 1;
        }
        let mut rng = BenchRng::new(7);
        let mut second = [0_u64; 64];
        for _ in 0..20_000 {
            second[rng.zipfian(&distribution)] += 1;
        }
        assert_eq!(first, second);
        assert!(first[0] > first[63] * 10);
        assert!(Zipfian::new(0, 1.0).is_err());
        assert!(Zipfian::new(4, -1.0).is_err());
    }

    #[test]
    fn vectors_are_normalised_and_documents_are_stable() {
        let mut rng = BenchRng::new(99);
        let center = vec![0.5_f32; 8];
        let vector = rng.unit_vector(8, &center, 0.1);
        let norm: f64 = vector.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
        assert!((norm.sqrt() - 1.0).abs() < 1e-4);

        let vocabulary: Vec<String> = (0..16).map(|i| format!("word{i}")).collect();
        let distribution = Zipfian::new(vocabulary.len(), 1.0).expect("valid distribution");
        let mut a = BenchRng::new(3);
        let mut b = BenchRng::new(3);
        let left = a.text(&vocabulary, &distribution, 25);
        let right = b.text(&vocabulary, &distribution, 25);
        assert_eq!(left, right);
        assert!(left.split_whitespace().all(|term| vocabulary.iter().any(|v| v == term)));
    }
}
