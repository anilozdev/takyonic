//! Pure-Rust Bloom filter used to avoid unnecessary SSTable block reads.

use crate::error::{Result, StorageError};

/// Bloom filter magic bytes (`"TKBF"`).
pub const BLOOM_MAGIC: [u8; 4] = *b"TKBF";
const BLOOM_HEADER_SIZE: usize = 12;

fn fnv1a(key: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in key {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn djb2(key: &[u8]) -> u64 {
    let mut hash = 5_381_u64;
    for byte in key {
        hash = hash.wrapping_mul(33).wrapping_add(u64::from(*byte));
    }
    hash
}

/// Fixed-size probabilistic set with no false negatives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomFilter {
    hashes: u32,
    bit_count: usize,
    words: Vec<u64>,
}

impl BloomFilter {
    /// Builds a filter sized for `expected_items` entries (~10 bits/item).
    #[must_use]
    pub fn new(expected_items: usize) -> Self {
        let bits = (expected_items.saturating_mul(10).max(64)).next_power_of_two();
        let words = bits.div_ceil(64);
        Self {
            hashes: 3,
            bit_count: words * 64,
            words: vec![0; words],
        }
    }

    /// Number of hash functions.
    #[must_use]
    pub const fn hashes(&self) -> u32 {
        self.hashes
    }

    /// Number of bits in the filter.
    #[must_use]
    pub const fn bit_count(&self) -> usize {
        self.bit_count
    }

    /// Inserts a key.
    pub fn insert(&mut self, key: &[u8]) {
        let first = fnv1a(key);
        let second = djb2(key) | 1;
        for index in 0..self.hashes {
            let position = self.position(first, second, index);
            self.words[position / 64] |= 1_u64 << (position % 64);
        }
    }

    /// Returns `false` only when the key was definitely never inserted.
    #[must_use]
    pub fn might_contain(&self, key: &[u8]) -> bool {
        let first = fnv1a(key);
        let second = djb2(key) | 1;
        for index in 0..self.hashes {
            let position = self.position(first, second, index);
            if self.words[position / 64] & (1_u64 << (position % 64)) == 0 {
                return false;
            }
        }
        true
    }

    fn position(&self, first: u64, second: u64, index: u32) -> usize {
        let combined = first.wrapping_add(u64::from(index).wrapping_mul(second));
        (combined % self.bit_count as u64) as usize
    }

    /// Serialised length in bytes.
    #[must_use]
    pub fn serialized_len(&self) -> usize {
        BLOOM_HEADER_SIZE + self.words.len() * 8
    }

    /// Serialises the filter as `[magic][hashes][bit_count][words...]` (LE).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.serialized_len());
        out.extend_from_slice(&BLOOM_MAGIC);
        out.extend_from_slice(&self.hashes.to_le_bytes());
        out.extend_from_slice(&(self.bit_count as u32).to_le_bytes());
        for word in &self.words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// Decodes a serialised filter, rejecting malformed or truncated input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < BLOOM_HEADER_SIZE {
            return Err(StorageError::CorruptSsTable {
                path: "bloom filter".to_owned(),
                reason: "header too short".to_owned(),
            });
        }
        if bytes[0..4] != BLOOM_MAGIC {
            return Err(StorageError::CorruptSsTable {
                path: "bloom filter".to_owned(),
                reason: "bad magic".to_owned(),
            });
        }
        let hashes = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let bit_count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        if !(1..=16).contains(&hashes) || bit_count == 0 || bit_count % 64 != 0 {
            return Err(StorageError::CorruptSsTable {
                path: "bloom filter".to_owned(),
                reason: "invalid filter parameters".to_owned(),
            });
        }
        let words = bit_count / 64;
        let expected = words
            .checked_mul(8)
            .and_then(|len| len.checked_add(BLOOM_HEADER_SIZE))
            .ok_or(StorageError::CorruptSsTable {
                path: "bloom filter".to_owned(),
                reason: "length overflow".to_owned(),
            })?;
        if bytes.len() != expected {
            return Err(StorageError::CorruptSsTable {
                path: "bloom filter".to_owned(),
                reason: "length mismatch".to_owned(),
            });
        }
        let mut decoded = Vec::with_capacity(words);
        for chunk in bytes[BLOOM_HEADER_SIZE..].chunks_exact(8) {
            decoded.push(u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]));
        }
        Ok(Self {
            hashes,
            bit_count,
            words: decoded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserted_keys_are_never_false_negative() -> Result<()> {
        let mut filter = BloomFilter::new(100);
        for index in 0..100_u64 {
            filter.insert(&index.to_be_bytes());
        }
        for index in 0..100_u64 {
            assert!(filter.might_contain(&index.to_be_bytes()));
        }
        let mut false_positives = 0;
        for index in 100..200_u64 {
            if filter.might_contain(&index.to_be_bytes()) {
                false_positives += 1;
            }
        }
        assert!(
            false_positives < 10,
            "unexpected false positives: {false_positives}"
        );

        let bytes = filter.to_bytes();
        let decoded = BloomFilter::from_bytes(&bytes)?;
        assert_eq!(decoded, filter);
        assert!(decoded.might_contain(&7_u64.to_be_bytes()));
        assert_eq!(bytes.len(), filter.serialized_len());
        Ok(())
    }

    #[test]
    fn malformed_filters_are_rejected() {
        assert!(BloomFilter::from_bytes(&[0; 4]).is_err());
        let mut bytes = BloomFilter::new(8).to_bytes();
        bytes[0..4].copy_from_slice(b"XXXX");
        assert!(BloomFilter::from_bytes(&bytes).is_err());
        bytes = BloomFilter::new(8).to_bytes();
        bytes[4] = 0;
        assert!(BloomFilter::from_bytes(&bytes).is_err());
    }
}
