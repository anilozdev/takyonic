//! Pure-`std` deterministic byte-level mutation harness for boundary tests.
//!
//! No third-party fuzzing crate is used: [`SplitMix64`] and
//! [`Xoshiro256StarStar`] seed a fixed sequence of operators so every
//! `cargo test --workspace` run replays the exact same inputs. The harness is
//! a small library utility (not a fuzz target) and works on byte slices from
//! records, compressed frames, wire messages, and TQL text alike.

/// Fast seeding PRNG (`SplitMix64`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a generator from a fixed seed.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Returns the next uniformly distributed `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    /// Returns a value in `0..upper` without modulo bias beyond a negligible
    /// amount for the small operator counts used here.
    pub fn below(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() % upper as u64) as usize
    }
}

/// Xoshiro256** PRNG used for the second independent operator stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xoshiro256StarStar {
    state: [u64; 4],
}

impl Xoshiro256StarStar {
    /// Creates a generator split from one `SplitMix64` seed.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut mix = SplitMix64::new(seed);
        Self {
            state: [
                mix.next_u64(),
                mix.next_u64(),
                mix.next_u64(),
                mix.next_u64(),
            ],
        }
    }

    /// Returns the next `u64`.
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

    /// Returns a value in `0..upper`.
    pub fn below(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() % upper as u64) as usize
    }
}

/// Boundary integers injected into length prefixes, offsets, and counts.
pub const BOUNDARY_VALUES: [u64; 10] = [
    0,
    1,
    u64::MAX,
    i64::MIN as u64,
    i64::MAX as u64,
    u16::MAX as u64,
    i16::MIN as u64,
    u32::MAX as u64,
    i32::MIN as u64,
    usize::MAX as u64,
];

/// The eight systematic mutation operators.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MutationOp {
    /// Truncate at a randomly chosen byte boundary.
    Truncate,
    /// Flip one or several bits.
    BitFlip,
    /// Overwrite one byte with a deterministic value.
    ByteOverwrite,
    /// Insert a short deterministic byte run.
    Insert,
    /// Delete a short deterministic byte run.
    Delete,
    /// Splice two regions of the seed.
    Splice,
    /// Inject a boundary value as a 1/2/4/8-byte little-endian integer.
    Boundary,
    /// Replace the whole buffer with a short adversarial byte pattern.
    Adversarial,
}

/// Deterministic mutator driven by two fixed-seed PRNG streams.
#[derive(Clone, Debug)]
pub struct Mutator {
    mix: SplitMix64,
    xoshiro: Xoshiro256StarStar,
}

impl Mutator {
    /// Creates a mutator with independent streams derived from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            mix: SplitMix64::new(seed ^ 0x5DEE_CE66_EF12_3456),
            xoshiro: Xoshiro256StarStar::new(seed ^ 0x9E37_79B9_7F4A_7C15),
        }
    }

    /// Systematic truncation at every boundary `0..seed.len()` for case 0,
    /// then pseudo-random operator mixes for subsequent cases.
    #[must_use]
    pub fn mutate(&mut self, seed: &[u8], case: usize) -> Vec<u8> {
        if case < seed.len() + 1 {
            return seed[..case].to_vec();
        }
        let mut out = seed.to_vec();
        if out.is_empty() {
            out.push(self.mix.next_u64() as u8);
        }
        let op = match self.mix.below(8) {
            0 => MutationOp::Truncate,
            1 => MutationOp::BitFlip,
            2 => MutationOp::ByteOverwrite,
            3 => MutationOp::Insert,
            4 => MutationOp::Delete,
            5 => MutationOp::Splice,
            6 => MutationOp::Boundary,
            _ => MutationOp::Adversarial,
        };
        self.apply(&mut out, op);
        out
    }

    /// Applies one explicit operator (used by targeted boundary tests).
    pub fn apply(&mut self, bytes: &mut Vec<u8>, op: MutationOp) {
        match op {
            MutationOp::Truncate => {
                let keep = self.xoshiro.below(bytes.len() + 1);
                bytes.truncate(keep);
            }
            MutationOp::BitFlip => {
                let count = 1 + self.xoshiro.below(4);
                for _ in 0..count {
                    let at = self.xoshiro.below(bytes.len());
                    bytes[at] ^= 1_u8 << self.xoshiro.below(8);
                }
            }
            MutationOp::ByteOverwrite => {
                let count = 1 + self.xoshiro.below(4);
                for _ in 0..count {
                    let at = self.xoshiro.below(bytes.len());
                    bytes[at] = self.mix.next_u64() as u8;
                }
            }
            MutationOp::Insert => {
                let at = self.xoshiro.below(bytes.len() + 1);
                let len = 1 + self.xoshiro.below(4);
                let mut run = Vec::with_capacity(len);
                for _ in 0..len {
                    run.push(self.mix.next_u64() as u8);
                }
                bytes.splice(at..at, run);
            }
            MutationOp::Delete => {
                if bytes.is_empty() {
                    return;
                }
                let at = self.xoshiro.below(bytes.len());
                let available = bytes.len() - at;
                let len = 1 + self.xoshiro.below(4).min(available - 1);
                bytes.drain(at..at + len);
            }
            MutationOp::Splice => {
                if bytes.is_empty() {
                    return;
                }
                let from = self.xoshiro.below(bytes.len());
                let available = bytes.len() - from;
                let len = 1 + self.xoshiro.below(4).min(available - 1);
                let piece = bytes[from..from + len].to_vec();
                let at = self.xoshiro.below(bytes.len() + 1);
                bytes.splice(at..at, piece);
            }
            MutationOp::Boundary => {
                let width = [1_usize, 2, 4, 8][self.xoshiro.below(4)];
                let value = BOUNDARY_VALUES[self.mix.below(BOUNDARY_VALUES.len())];
                let at = self.xoshiro.below(bytes.len());
                for offset in 0..width {
                    if at + offset < bytes.len() {
                        bytes[at + offset] = (value >> (8 * offset)) as u8;
                    }
                }
            }
            MutationOp::Adversarial => {
                bytes.clear();
                let len = self.xoshiro.below(64);
                for _ in 0..len {
                    bytes.push(self.mix.next_u64() as u8);
                }
            }
        }
    }

    /// Returns `true` when `f(seed)` never panics for any of `cases`
    /// mutations, treating a panic as a test failure via `catch_unwind`.
    #[must_use]
    pub fn assert_no_panic<F>(&mut self, seed: &[u8], cases: usize, f: F) -> bool
    where
        F: Fn(&[u8]) + std::panic::RefUnwindSafe,
    {
        for case in 0..cases {
            let bytes = self.mutate(seed, case);
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&bytes))).is_err() {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generators_are_deterministic() {
        let mut a = SplitMix64::new(42);
        let mut b = SplitMix64::new(42);
        for _ in 0..64 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let mut x = Xoshiro256StarStar::new(7);
        let mut y = Xoshiro256StarStar::new(7);
        for _ in 0..64 {
            assert_eq!(x.next_u64(), y.next_u64());
        }
    }

    #[test]
    fn mutation_sequence_is_reproducible() {
        let seed = b"abcdefghijklmnop";
        let mut first = Mutator::new(1234);
        let mut second = Mutator::new(1234);
        for case in 0..256 {
            assert_eq!(first.mutate(seed, case), second.mutate(seed, case));
        }
    }

    #[test]
    fn truncation_covers_every_prefix() {
        let seed = b"0123456789";
        let mut mutator = Mutator::new(9);
        for case in 0..=seed.len() {
            assert_eq!(mutator.mutate(seed, case), seed[..case]);
        }
    }
}
