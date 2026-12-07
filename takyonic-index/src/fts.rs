//! Pure-Rust analyzer, inverted index, and Okapi BM25 scorer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use takyonic_core::TableId;
use takyonic_storage::Transaction;

use crate::error::{IndexError, Result};
use crate::secondary::hex;

/// Root prefix of full-text index entries.
pub const FTS_PREFIX: &[u8] = b"_idx/fts/";
/// BM25 term-frequency saturation parameter.
pub const DEFAULT_K1: f64 = 1.2;
/// BM25 document-length normalisation parameter.
pub const DEFAULT_B: f64 = 0.75;

/// Lowercasing, tokenising, stop-word filtering, and light suffix stemming.
#[derive(Clone, Debug)]
pub struct Analyzer {
    stop_words: HashSet<String>,
    min_token_len: usize,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer {
    /// Creates an analyzer with a small built-in English stop-word list.
    #[must_use]
    pub fn new() -> Self {
        let stop_words = ["a", "an", "and", "the", "is", "are", "of", "to", "in"]
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        Self {
            stop_words,
            min_token_len: 2,
        }
    }

    /// Replaces the stop-word set.
    #[must_use]
    pub fn with_stop_words(mut self, words: &[&str]) -> Self {
        self.stop_words = words.iter().map(|word| (*word).to_owned()).collect();
        self
    }

    /// Returns the normalised tokens of `text`.
    #[must_use]
    pub fn tokenize(&self, text: &str) -> Vec<String> {
        let lowered: String = text
            .chars()
            .flat_map(|character| {
                if character.is_alphanumeric() {
                    character.to_lowercase().collect::<Vec<char>>()
                } else {
                    vec![' ']
                }
            })
            .collect();
        lowered
            .split_whitespace()
            .filter(|token| token.len() >= self.min_token_len)
            .filter(|token| !self.stop_words.contains(*token))
            .map(stem)
            .collect()
    }
}

fn stem(token: &str) -> String {
    for suffix in ["ing", "ed", "es", "s"] {
        if token.len() > suffix.len() + 2 && token.ends_with(suffix) {
            return token[..token.len() - suffix.len()].to_owned();
        }
    }
    token.to_owned()
}

/// One BM25 search result.
#[derive(Clone, Debug, PartialEq)]
pub struct FtsHit {
    /// Matching record key.
    pub record_key: Vec<u8>,
    /// Relevance score (higher is better).
    pub score: f64,
}

/// One decoded posting: record key, term frequency, and inlined document length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FtsPosting {
    /// Document record key.
    pub record_key: Vec<u8>,
    /// Term frequency in that document.
    pub tf: u32,
    /// Total token count of the document (stored inline in the posting).
    pub doc_len: u32,
}

/// Immutable decoded posting snapshot pinned to a mutation epoch and an MVCC
/// watermark. Readers older than the watermark always fall back to storage.
#[derive(Clone, Debug)]
pub struct FtsSnapshot {
    table_id: u32,
    index_id: u32,
    epoch: u64,
    watermark_ts: u64,
    count: u64,
    total: u64,
    postings: HashMap<String, Vec<FtsPosting>>,
}

/// Observability counters for the posting cache.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FtsCacheStats {
    /// Number of snapshots decoded from storage.
    pub fills: u64,
    /// Number of searches served from memory.
    pub hits: u64,
    /// Current mutation epoch.
    pub epoch: u64,
}

/// Thread-safe, epoch-invalidated in-memory posting cache shared by all index
/// accessors of one engine.
#[derive(Clone, Debug, Default)]
pub struct FtsPostingCache {
    epoch: Arc<AtomicU64>,
    epoch_watermark: Arc<AtomicU64>,
    snapshot: Arc<RwLock<Option<Arc<FtsSnapshot>>>>,
    fills: Arc<AtomicU64>,
    hits: Arc<AtomicU64>,
}

impl FtsPostingCache {
    /// Creates an empty posting cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current mutation epoch; every FTS write bumps it.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Atomically invalidates the cached snapshot. `next_commit_ts` is the
    /// smallest MVCC timestamp whose readers may reuse a future snapshot.
    pub fn invalidate(&self, next_commit_ts: u64) {
        self.epoch_watermark
            .fetch_max(next_commit_ts, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let mut guard = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    /// Returns a usable snapshot for `read_ts`, or `None` on a miss/stale epoch.
    pub fn get(&self, table_id: u32, index_id: u32, read_ts: u64) -> Option<Arc<FtsSnapshot>> {
        let epoch = self.epoch.load(Ordering::SeqCst);
        let guard = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = Arc::clone(guard.as_ref()?);
        drop(guard);
        if snapshot.table_id != table_id
            || snapshot.index_id != index_id
            || snapshot.epoch != epoch
            || snapshot.watermark_ts < self.epoch_watermark.load(Ordering::SeqCst)
            || snapshot.watermark_ts > read_ts
        {
            return None;
        }
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(snapshot)
    }

    /// Publishes a freshly decoded snapshot when it is still current.
    pub fn insert(&self, snapshot: FtsSnapshot) {
        if snapshot.epoch != self.epoch.load(Ordering::SeqCst)
            || snapshot.watermark_ts < self.epoch_watermark.load(Ordering::SeqCst)
        {
            return;
        }
        let mut guard = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let replace = guard.as_ref().map_or(true, |current| {
            snapshot.watermark_ts >= current.watermark_ts
        });
        if replace {
            *guard = Some(Arc::new(snapshot));
            self.fills.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Cache counters.
    #[must_use]
    pub fn stats(&self) -> FtsCacheStats {
        FtsCacheStats {
            fills: self.fills.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            epoch: self.epoch(),
        }
    }
}

/// Persistent inverted index with BM25 ranking.
#[derive(Clone, Debug)]
pub struct FullTextIndex {
    table_id: TableId,
    index_id: u32,
    analyzer: Analyzer,
    k1: f64,
    b: f64,
    cache: Option<Arc<FtsPostingCache>>,
}

impl FullTextIndex {
    /// Creates an index accessor for a table and index id.
    #[must_use]
    pub fn new(table_id: TableId, index_id: u32) -> Self {
        Self {
            table_id,
            index_id,
            analyzer: Analyzer::new(),
            k1: DEFAULT_K1,
            b: DEFAULT_B,
            cache: None,
        }
    }

    /// Attaches a shared posting cache; all writes invalidate it atomically.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<FtsPostingCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Counters of the attached posting cache (zero when unattached).
    #[must_use]
    pub fn cache_stats(&self) -> FtsCacheStats {
        self.cache
            .as_ref()
            .map_or_else(FtsCacheStats::default, |cache| cache.stats())
    }

    /// Overrides the analyzer.
    #[must_use]
    pub fn with_analyzer(mut self, analyzer: Analyzer) -> Self {
        self.analyzer = analyzer;
        self
    }

    /// Overrides the BM25 parameters.
    #[must_use]
    pub const fn with_params(mut self, k1: f64, b: f64) -> Self {
        self.k1 = k1;
        self.b = b;
        self
    }

    fn prefix(&self) -> Vec<u8> {
        let mut prefix = FTS_PREFIX.to_vec();
        prefix.extend_from_slice(&self.table_id.as_u32().to_be_bytes());
        prefix.push(b'/');
        prefix.extend_from_slice(&self.index_id.to_be_bytes());
        prefix.push(b'/');
        prefix
    }

    fn count_key(&self) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(b"meta/count");
        key
    }

    fn total_key(&self) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(b"meta/total");
        key
    }

    fn doc_key(&self, record_key: &[u8]) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(b"d/");
        key.extend_from_slice(&hex(record_key));
        key
    }

    fn posting_key(&self, term: &str, record_key: &[u8]) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(b"p/");
        key.extend_from_slice(term.as_bytes());
        key.push(b'/');
        key.extend_from_slice(&hex(record_key));
        key
    }

    fn read_u64(tx: &Transaction, key: &[u8]) -> Result<u64> {
        match tx.get(key)? {
            Some(bytes) if bytes.len() == 8 => Ok(u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])),
            Some(_) => Err(IndexError::Corrupt {
                message: "invalid FTS counter".into(),
            }),
            None => Ok(0),
        }
    }

    fn write_u64(tx: &mut Transaction, key: Vec<u8>, value: u64) -> Result<()> {
        tx.put(key, value.to_le_bytes().to_vec())?;
        Ok(())
    }

    /// Adds or replaces a document, updating corpus counters atomically.
    pub fn index_document(
        &self,
        tx: &mut Transaction,
        record_key: &[u8],
        fields: &[&str],
    ) -> Result<()> {
        if let Some(cache) = &self.cache {
            cache.invalidate(tx.read_ts().saturating_add(1));
        }
        let mut frequencies: BTreeMap<String, u32> = BTreeMap::new();
        for field in fields {
            for token in self.analyzer.tokenize(field) {
                *frequencies.entry(token).or_default() += 1;
            }
        }
        let doc_len: u32 = frequencies.values().sum();
        if tx.get(&self.doc_key(record_key))?.is_none() {
            let count = Self::read_u64(tx, &self.count_key())?;
            let total = Self::read_u64(tx, &self.total_key())?;
            Self::write_u64(tx, self.count_key(), count.saturating_add(1))?;
            Self::write_u64(
                tx,
                self.total_key(),
                total.saturating_add(u64::from(doc_len)),
            )?;
        }
        let mut doc = Vec::new();
        for (term, tf) in &frequencies {
            doc.extend_from_slice(&(term.len() as u32).to_le_bytes());
            doc.extend_from_slice(term.as_bytes());
            doc.extend_from_slice(&tf.to_le_bytes());
        }
        tx.put(self.doc_key(record_key), doc)?;
        for (term, tf) in frequencies {
            let mut posting = Vec::with_capacity(8);
            posting.extend_from_slice(&tf.to_le_bytes());
            posting.extend_from_slice(&doc_len.to_le_bytes());
            tx.put(self.posting_key(&term, record_key), posting)?;
        }
        Ok(())
    }

    /// Removes a document from the inverted index and corpus counters.
    pub fn delete_document(&self, tx: &mut Transaction, record_key: &[u8]) -> Result<()> {
        let Some(doc) = tx.get(&self.doc_key(record_key))? else {
            return Ok(());
        };
        if let Some(cache) = &self.cache {
            cache.invalidate(tx.read_ts().saturating_add(1));
        }
        let mut cursor = 0;
        let mut doc_len = 0_u64;
        while cursor < doc.len() {
            let len = u32::from_le_bytes([
                doc[cursor],
                doc[cursor + 1],
                doc[cursor + 2],
                doc[cursor + 3],
            ]) as usize;
            cursor += 4;
            let term = std::str::from_utf8(doc.get(cursor..cursor + len).ok_or_else(|| {
                IndexError::Corrupt {
                    message: "truncated FTS document".into(),
                }
            })?)
            .map_err(|_| IndexError::Corrupt {
                message: "invalid FTS term".into(),
            })?;
            let tf = u32::from_le_bytes([
                doc[cursor + len],
                doc[cursor + len + 1],
                doc[cursor + len + 2],
                doc[cursor + len + 3],
            ]);
            cursor += len + 4;
            doc_len += u64::from(tf);
            tx.delete(self.posting_key(term, record_key))?;
        }
        tx.delete(self.doc_key(record_key))?;
        let count = Self::read_u64(tx, &self.count_key())?.saturating_sub(1);
        let total = Self::read_u64(tx, &self.total_key())?.saturating_sub(doc_len);
        Self::write_u64(tx, self.count_key(), count)?;
        Self::write_u64(tx, self.total_key(), total)?;
        Ok(())
    }

    /// Decodes all corpus postings once into an epoch-stamped MVCC snapshot.
    fn load_snapshot(&self, tx: &Transaction) -> Result<FtsSnapshot> {
        let count = Self::read_u64(tx, &self.count_key())?;
        let total = Self::read_u64(tx, &self.total_key())?;
        let mut postings: HashMap<String, Vec<FtsPosting>> = HashMap::new();
        if count > 0 {
            let mut prefix = self.prefix();
            prefix.extend_from_slice(b"p/");
            for entry in tx.prefix_scan(&prefix, usize::MAX)? {
                let bytes = entry.value.ok_or_else(|| IndexError::Corrupt {
                    message: "missing FTS posting".into(),
                })?;
                if bytes.len() != 8 {
                    return Err(IndexError::Corrupt {
                        message: "bad FTS posting".into(),
                    });
                }
                let tf = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let doc_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                let suffix = entry
                    .key
                    .get(prefix.len()..)
                    .ok_or_else(|| IndexError::Corrupt {
                        message: "bad FTS posting key".into(),
                    })?;
                let split = suffix
                    .iter()
                    .rposition(|byte| *byte == b'/')
                    .ok_or_else(|| IndexError::Corrupt {
                        message: "bad FTS posting key".into(),
                    })?;
                let term =
                    std::str::from_utf8(&suffix[..split]).map_err(|_| IndexError::Corrupt {
                        message: "invalid FTS term".into(),
                    })?;
                let record_key = hex_decode_suffix(&entry.key)?;
                postings
                    .entry(term.to_owned())
                    .or_default()
                    .push(FtsPosting {
                        record_key,
                        tf,
                        doc_len,
                    });
            }
        }
        Ok(FtsSnapshot {
            table_id: self.table_id.as_u32(),
            index_id: self.index_id,
            epoch: self.cache.as_ref().map_or(0, |cache| cache.epoch()),
            watermark_ts: tx.read_ts(),
            count,
            total,
            postings,
        })
    }

    /// Returns the top-`k` documents ranked by Okapi BM25.
    pub fn search(&self, tx: &Transaction, query: &str, k: usize) -> Result<Vec<FtsHit>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let terms: Vec<String> = self.analyzer.tokenize(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = match &self.cache {
            Some(cache) => match cache.get(self.table_id.as_u32(), self.index_id, tx.read_ts()) {
                Some(snapshot) => snapshot,
                None => {
                    let snapshot = self.load_snapshot(tx)?;
                    cache.insert(snapshot.clone());
                    Arc::new(snapshot)
                }
            },
            None => Arc::new(self.load_snapshot(tx)?),
        };
        let count = snapshot.count;
        if count == 0 {
            return Ok(Vec::new());
        }
        let avgdl = snapshot.total as f64 / count as f64;
        let mut term_data: Vec<(f64, f64, &Vec<FtsPosting>)> = Vec::new();
        for term in &terms {
            let Some(postings) = snapshot.postings.get(term) else {
                continue;
            };
            let df = postings.len() as f64;
            let idf = ((count as f64 - df + 0.5) / (df + 0.5) + 1.0).ln();
            // BM25 saturation bounds each contribution by `idf * (k1 + 1)`.
            term_data.push((idf * (self.k1 + 1.0), idf, postings));
        }
        term_data.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut remaining: f64 = term_data.iter().map(|item| item.0).sum();
        let mut scores: HashMap<Vec<u8>, f64> = HashMap::new();
        for (bound, idf, postings) in term_data {
            remaining -= bound;
            if scores.len() > k {
                let mut ranked: Vec<f64> = scores.values().copied().collect();
                ranked.sort_by(|left, right| {
                    right.partial_cmp(left).unwrap_or(std::cmp::Ordering::Equal)
                });
                let kth = ranked.get(k - 1).copied().unwrap_or(0.0);
                let upper = bound + remaining;
                scores.retain(|_, score| *score + upper >= kth);
            }
            for posting in postings {
                let tf = f64::from(posting.tf);
                let dl = f64::from(posting.doc_len);
                let denominator = tf + self.k1 * (1.0 - self.b + self.b * dl / avgdl.max(1.0));
                let contribution = idf * (tf * (self.k1 + 1.0)) / denominator;
                *scores.entry(posting.record_key.clone()).or_default() += contribution;
            }
        }
        let mut hits: Vec<FtsHit> = scores
            .into_iter()
            .map(|(record_key, score)| FtsHit { record_key, score })
            .collect();
        hits.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.record_key.cmp(&right.record_key))
        });
        hits.truncate(k);
        Ok(hits)
    }
}

fn hex_decode_suffix(key: &[u8]) -> Result<Vec<u8>> {
    let suffix = key
        .iter()
        .rposition(|byte| *byte == b'/')
        .map(|position| &key[position + 1..])
        .unwrap_or(key);
    if suffix.len() % 2 != 0 {
        return Err(IndexError::Corrupt {
            message: "odd hex key".into(),
        });
    }
    let value = |byte: u8| -> Result<u8> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            _ => Err(IndexError::Corrupt {
                message: "invalid hex digit".into(),
            }),
        }
    };
    let mut out = Vec::with_capacity(suffix.len() / 2);
    for pair in suffix.chunks_exact(2) {
        out.push((value(pair[0])? << 4) | value(pair[1])?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use takyonic_storage::StorageEngine;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp() -> std::result::Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("takyonic-fts-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[test]
    fn analyzer_normalises_and_stems() {
        let analyzer = Analyzer::new();
        assert_eq!(
            analyzer.tokenize("The Running dogs RUN"),
            vec!["runn", "dog", "run"]
        );
    }

    #[test]
    fn bm25_ranking_and_mvcc_deletes() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = temp()?;
        let engine = StorageEngine::open(&dir)?;
        let index = FullTextIndex::new(TableId::new(1), 2);
        {
            let mut tx = engine.begin_read_write();
            index.index_document(&mut tx, b"doc1", &["the quick brown fox"])?;
            index.index_document(&mut tx, b"doc2", &["quick quick quick fox"])?;
            index.index_document(&mut tx, b"doc3", &["lazy dog"])?;
            tx.commit()?;
        }
        let tx = engine.begin_read_only();
        let hits = index.search(&tx, "quick fox", 3)?;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].record_key, b"doc2".to_vec());
        assert!(hits[0].score > hits[1].score);
        tx.rollback()?;

        {
            let mut tx = engine.begin_read_write();
            index.delete_document(&mut tx, b"doc2")?;
            tx.rollback()?;
        }
        let tx = engine.begin_read_only();
        assert_eq!(
            index.search(&tx, "quick", 5)?[0].record_key,
            b"doc2".to_vec()
        );
        tx.rollback()?;
        {
            let mut tx = engine.begin_read_write();
            index.delete_document(&mut tx, b"doc2")?;
            tx.commit()?;
        }
        let tx = engine.begin_read_only();
        let hits = index.search(&tx, "quick", 5)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record_key, b"doc1".to_vec());
        tx.rollback()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
