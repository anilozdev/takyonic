//! Bidirectional graph edge index with multi-hop traversal.

use std::collections::HashSet;

use takyonic_core::{RecordEncoder, RecordView, Value};
use takyonic_storage::Transaction;

use crate::error::{IndexError, Result};
use crate::secondary::{decode_hex, hex};

/// Root prefix of outgoing adjacency entries.
pub const GRAPH_OUT_PREFIX: &[u8] = b"_idx/graph/out/";
/// Root prefix of incoming adjacency entries.
pub const GRAPH_IN_PREFIX: &[u8] = b"_idx/graph/in/";

/// Decoded edge: peer record key, label, and properties.
pub type EdgeRecord = (Vec<u8>, String, Vec<(String, Value)>);
/// One adjacency result: peer record key and edge properties.
pub type Neighbor = (Vec<u8>, Vec<(String, Value)>);

/// One directed step of a graph traversal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphStep {
    /// Edge label to follow.
    pub label: String,
    /// When true, follow incoming edges instead of outgoing ones.
    pub reverse: bool,
    /// Optional target table filter applied in storage key space.
    pub target_table: Option<u32>,
}

fn edge_value(peer: &[u8], label: &str, props: &[(String, Value)]) -> Result<Vec<u8>> {
    let mut encoder = RecordEncoder::new();
    encoder.push_bytes(peer)?;
    encoder.push_str(label)?;
    for (name, value) in props {
        encoder.push_str(name)?;
        encoder.push(value)?;
    }
    Ok(encoder.finish()?)
}

fn decode_edge_value(bytes: &[u8]) -> Result<EdgeRecord> {
    let view = RecordView::new(bytes)?;
    if view.len() < 2 || view.len() % 2 != 0 {
        return Err(IndexError::Corrupt {
            message: "bad edge record".into(),
        });
    }
    let peer = view
        .get(0)?
        .as_bytes()
        .ok_or_else(|| IndexError::Corrupt {
            message: "edge peer is not bytes".into(),
        })?
        .to_vec();
    let label = view
        .get(1)?
        .as_str()
        .ok_or_else(|| IndexError::Corrupt {
            message: "edge label is not a string".into(),
        })?
        .to_owned();
    let mut props = Vec::new();
    let mut index = 2;
    while index < view.len() {
        let name = view
            .get(index)?
            .as_str()
            .ok_or_else(|| IndexError::Corrupt {
                message: "edge property name".into(),
            })?
            .to_owned();
        props.push((name, view.get(index + 1)?.to_owned()));
        index += 2;
    }
    Ok((peer, label, props))
}

fn out_key(src: &[u8], label: &str, dst: &[u8]) -> Vec<u8> {
    let mut key = GRAPH_OUT_PREFIX.to_vec();
    key.extend_from_slice(&hex(src));
    key.push(b'/');
    key.extend_from_slice(label.as_bytes());
    key.push(b'/');
    key.extend_from_slice(&hex(dst));
    key
}

fn in_key(dst: &[u8], label: &str, src: &[u8]) -> Vec<u8> {
    let mut key = GRAPH_IN_PREFIX.to_vec();
    key.extend_from_slice(&hex(dst));
    key.push(b'/');
    key.extend_from_slice(label.as_bytes());
    key.push(b'/');
    key.extend_from_slice(&hex(src));
    key
}

fn node_out_prefix(node: &[u8]) -> Vec<u8> {
    let mut key = GRAPH_OUT_PREFIX.to_vec();
    key.extend_from_slice(&hex(node));
    key.push(b'/');
    key
}

fn node_in_prefix(node: &[u8]) -> Vec<u8> {
    let mut key = GRAPH_IN_PREFIX.to_vec();
    key.extend_from_slice(&hex(node));
    key.push(b'/');
    key
}

/// Bidirectional adjacency index operating inside an MVCC transaction.
#[derive(Copy, Clone, Debug, Default)]
pub struct GraphIndex;

impl GraphIndex {
    /// Creates a graph index accessor.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Stores forward and reverse edge entries atomically in `tx`.
    pub fn relate(
        &self,
        tx: &mut Transaction,
        src: &[u8],
        label: &str,
        dst: &[u8],
        props: &[(String, Value)],
    ) -> Result<()> {
        tx.put(out_key(src, label, dst), edge_value(dst, label, props)?)?;
        tx.put(in_key(dst, label, src), edge_value(src, label, props)?)?;
        Ok(())
    }

    /// Removes both directions of an edge.
    pub fn unrelate(
        &self,
        tx: &mut Transaction,
        src: &[u8],
        label: &str,
        dst: &[u8],
    ) -> Result<()> {
        tx.delete(out_key(src, label, dst))?;
        tx.delete(in_key(dst, label, src))?;
        Ok(())
    }

    fn neighbors(
        tx: &Transaction,
        prefix: Vec<u8>,
        table_filter: Option<u32>,
    ) -> Result<Vec<Neighbor>> {
        let mut out = Vec::new();
        for entry in tx.prefix_scan(&prefix, usize::MAX)? {
            let Some(bytes) = entry.value else { continue };
            let (peer, label, props) = decode_edge_value(&bytes)?;
            if let Some(table) = table_filter {
                if !peer.starts_with(&table.to_be_bytes()) {
                    continue;
                }
            }
            out.push((peer, props));
            let _ = label;
        }
        Ok(out)
    }

    /// Decodes only peer record keys from adjacency keys, skipping edge values,
    /// property decoding, and any primary row fetch on intermediate hops.
    fn neighbor_keys(
        tx: &Transaction,
        prefix: &[u8],
        table_filter: Option<u32>,
    ) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        for entry in tx.prefix_scan(prefix, usize::MAX)? {
            let suffix = match entry.key.iter().rposition(|byte| *byte == b'/') {
                Some(position) => &entry.key[position + 1..],
                None => continue,
            };
            let peer = decode_hex(suffix)?;
            if table_filter.is_some_and(|table| !peer.starts_with(&table.to_be_bytes())) {
                continue;
            }
            out.push(peer);
        }
        Ok(out)
    }

    /// Outgoing neighbours of `src` following `label`.
    pub fn forward(
        &self,
        tx: &Transaction,
        src: &[u8],
        label: &str,
        target_table: Option<u32>,
    ) -> Result<Vec<Neighbor>> {
        let mut prefix = node_out_prefix(src);
        prefix.extend_from_slice(label.as_bytes());
        prefix.push(b'/');
        Self::neighbors(tx, prefix, target_table)
    }

    /// Incoming neighbours of `dst` following `label`.
    pub fn reverse(
        &self,
        tx: &Transaction,
        dst: &[u8],
        label: &str,
        source_table: Option<u32>,
    ) -> Result<Vec<Neighbor>> {
        let mut prefix = node_in_prefix(dst);
        prefix.extend_from_slice(label.as_bytes());
        prefix.push(b'/');
        Self::neighbors(tx, prefix, source_table)
    }

    /// Follows a sequence of steps breadth-first, returning reached record keys.
    pub fn multi_hop(
        &self,
        tx: &Transaction,
        source: &[u8],
        steps: &[GraphStep],
    ) -> Result<Vec<Vec<u8>>> {
        let mut frontier = vec![source.to_vec()];
        for step in steps {
            let base: &[u8] = if step.reverse {
                GRAPH_IN_PREFIX
            } else {
                GRAPH_OUT_PREFIX
            };
            let mut next = Vec::new();
            let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(frontier.len());
            for node in &frontier {
                let mut node_prefix = base.to_vec();
                node_prefix.extend_from_slice(&hex(node));
                node_prefix.push(b'/');
                node_prefix.extend_from_slice(step.label.as_bytes());
                node_prefix.push(b'/');
                // Convergent paths must not rescan a node's adjacency prefix.
                for peer in Self::neighbor_keys(tx, &node_prefix, step.target_table)? {
                    if seen.insert(peer.clone()) {
                        next.push(peer);
                    }
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        Ok(frontier)
    }

    /// Cascading cleanup of every edge incident to `node`.
    pub fn delete_node(&self, tx: &mut Transaction, node: &[u8]) -> Result<usize> {
        let mut removed = 0;
        let outs = tx.prefix_scan(&node_out_prefix(node), usize::MAX)?;
        for entry in outs {
            if let Some(bytes) = entry.value {
                let (peer, label, _) = decode_edge_value(&bytes)?;
                tx.delete(entry.key)?;
                tx.delete(in_key(&peer, &label, node))?;
                removed += 1;
            }
        }
        let ins = tx.prefix_scan(&node_in_prefix(node), usize::MAX)?;
        for entry in ins {
            if let Some(bytes) = entry.value {
                let (peer, label, _) = decode_edge_value(&bytes)?;
                tx.delete(entry.key)?;
                tx.delete(out_key(&peer, &label, node))?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use takyonic_core::RecordId;
    use takyonic_storage::StorageEngine;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp() -> std::result::Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("takyonic-graph-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn key(name: &str) -> Vec<u8> {
        RecordId::new(takyonic_core::TableId::new(1), name.as_bytes())
            .encode_key()
            .map_err(|err| format!("{err:?}"))
            .unwrap_or_default()
    }

    #[test]
    fn diamond_multihop_deduplicates_convergent_frontiers(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = temp()?;
        let engine = StorageEngine::open(&dir)?;
        let graph = GraphIndex::new();
        {
            let mut tx = engine.begin_read_write();
            graph.relate(&mut tx, b"a", "to", b"b", &[])?;
            graph.relate(&mut tx, b"a", "to", b"c", &[])?;
            graph.relate(&mut tx, b"b", "to", b"d", &[])?;
            graph.relate(&mut tx, b"c", "to", b"d", &[])?;
            tx.commit()?;
        }
        let tx = engine.begin_read_only();
        let steps = [
            GraphStep {
                label: "to".to_owned(),
                reverse: false,
                target_table: None,
            },
            GraphStep {
                label: "to".to_owned(),
                reverse: false,
                target_table: None,
            },
        ];
        let reached = graph.multi_hop(&tx, b"a", &steps)?;
        assert_eq!(
            reached,
            vec![b"d".to_vec()],
            "diamond must not repeat node d"
        );
        tx.rollback()?;
        drop(engine);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn relate_traverse_rollback_and_cascade_cleanup(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = temp()?;
        let engine = StorageEngine::open(&dir)?;
        let graph = GraphIndex::new();
        let alice = key("alice");
        let bob = key("bob");
        let carol = key("carol");

        {
            let mut tx = engine.begin_read_write();
            graph.relate(
                &mut tx,
                &alice,
                "follows",
                &bob,
                &[("since".into(), Value::Int64(2020))],
            )?;
            graph.relate(&mut tx, &bob, "follows", &carol, &[])?;
            // Rolled-back edge must never become visible.
            graph.relate(&mut tx, &carol, "follows", &alice, &[])?;
            tx.rollback()?;
        }
        {
            let mut tx = engine.begin_read_write();
            graph.relate(
                &mut tx,
                &alice,
                "follows",
                &bob,
                &[("since".into(), Value::Int64(2020))],
            )?;
            graph.relate(&mut tx, &bob, "follows", &carol, &[])?;
            tx.commit()?;
        }

        let tx = engine.begin_read_only();
        assert_eq!(graph.forward(&tx, &alice, "follows", None)?.len(), 1);
        assert_eq!(graph.reverse(&tx, &bob, "follows", None)?.len(), 1);
        let hops = graph.multi_hop(
            &tx,
            &alice,
            &[
                GraphStep {
                    label: "follows".into(),
                    reverse: false,
                    target_table: None,
                },
                GraphStep {
                    label: "follows".into(),
                    reverse: false,
                    target_table: None,
                },
            ],
        )?;
        assert_eq!(hops, vec![carol.clone()]);
        let back = graph.multi_hop(
            &tx,
            &carol,
            &[
                GraphStep {
                    label: "follows".into(),
                    reverse: true,
                    target_table: None,
                },
                GraphStep {
                    label: "follows".into(),
                    reverse: true,
                    target_table: None,
                },
            ],
        )?;
        assert_eq!(back, vec![alice.clone()]);
        tx.rollback()?;

        let mut tx = engine.begin_read_write();
        let removed = graph.delete_node(&mut tx, &bob)?;
        assert!(removed >= 2);
        tx.commit()?;
        let tx = engine.begin_read_only();
        assert!(graph.forward(&tx, &alice, "follows", None)?.is_empty());
        assert!(graph.forward(&tx, &bob, "follows", None)?.is_empty());
        tx.rollback()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
