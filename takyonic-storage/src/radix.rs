//! Safe byte-trie prefix index used by the MemTable.

use std::collections::BTreeMap;

#[derive(Debug, Default)]
struct RadixNode {
    children: BTreeMap<u8, RadixNode>,
    values: Vec<Vec<u8>>,
}

/// Ordered radix prefix index over opaque byte keys.
///
/// This is a compact byte trie: every key is stored at the node reached by its
/// bytes, and prefix lookups walk once to the prefix node and collect all
/// terminal keys below it. No `unsafe` pointer manipulation is involved.
#[derive(Debug, Default)]
pub struct RadixIndex {
    root: RadixNode,
    len: usize,
}

impl RadixIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of distinct keys in the index.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the index is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Inserts a key, returning `true` when it was not present before.
    pub fn insert(&mut self, key: &[u8]) -> bool {
        let mut node = &mut self.root;
        for byte in key {
            node = node.children.entry(*byte).or_default();
        }
        if node.values.iter().any(|stored| stored.as_slice() == key) {
            return false;
        }
        node.values.push(key.to_vec());
        self.len += 1;
        true
    }

    /// Returns `true` when `key` is present.
    #[must_use]
    pub fn contains(&self, key: &[u8]) -> bool {
        let mut node = &self.root;
        for byte in key {
            match node.children.get(byte) {
                Some(child) => node = child,
                None => return false,
            }
        }
        node.values.iter().any(|stored| stored.as_slice() == key)
    }

    /// Collects every indexed key starting with `prefix` into `out`.
    pub fn collect_prefix(&self, prefix: &[u8], out: &mut Vec<Vec<u8>>) {
        let mut node = &self.root;
        for byte in prefix {
            match node.children.get(byte) {
                Some(child) => node = child,
                None => return,
            }
        }
        Self::collect_from(node, out);
    }

    /// Returns every indexed key starting with `prefix`.
    #[must_use]
    pub fn prefix_keys(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.collect_prefix(prefix, &mut out);
        out
    }

    fn collect_from(node: &RadixNode, out: &mut Vec<Vec<u8>>) {
        out.extend(node.values.iter().cloned());
        for child in node.children.values() {
            Self::collect_from(child, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_lookup_and_prefix_collection() {
        let mut index = RadixIndex::new();
        assert!(index.is_empty());
        assert!(index.insert(b"user:1"));
        assert!(index.insert(b"user:2"));
        assert!(index.insert(b"order:1"));
        assert!(!index.insert(b"user:1"));
        assert_eq!(index.len(), 3);

        assert!(index.contains(b"user:1"));
        assert!(!index.contains(b"user:9"));
        assert!(!index.contains(b""));
        assert!(index.prefix_keys(b"user:").len() == 2);
        assert!(index.prefix_keys(b"nope").is_empty());

        let mut collected = Vec::new();
        index.collect_prefix(b"", &mut collected);
        assert_eq!(collected.len(), 3);
    }
}
