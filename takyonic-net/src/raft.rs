//! Deterministic, tick-driven Raft consensus with pluggable transports.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::embedded::Takyonic;
use crate::error::{NetError, Result};
use crate::protocol::{crc32, Frame, MessageType};

/// Node identifier.
pub type NodeId = u64;

/// Raft role.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// Follower.
    Follower,
    /// Candidate.
    Candidate,
    /// Leader.
    Leader,
}

/// One replicated log entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// Election term when the entry was created.
    pub term: u64,
    /// One-based log index.
    pub index: u64,
    /// TQL command to apply to the state machine.
    pub command: String,
}

/// Raft RPC message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RaftMessage {
    /// Vote request.
    RequestVote {
        /// Candidate term.
        term: u64,
        /// Candidate id.
        candidate: NodeId,
        /// Candidate's last log index.
        last_log_index: u64,
        /// Candidate's last log term.
        last_log_term: u64,
    },
    /// Vote response.
    VoteResponse {
        /// Responding term.
        term: u64,
        /// Voter id.
        voter: NodeId,
        /// Whether the vote was granted.
        granted: bool,
    },
    /// Log replication / heartbeat.
    AppendEntries {
        /// Leader term.
        term: u64,
        /// Leader id.
        leader: NodeId,
        /// Index preceding the new entries.
        prev_index: u64,
        /// Term at `prev_index`.
        prev_term: u64,
        /// New entries (empty for heartbeat).
        entries: Vec<LogEntry>,
        /// Leader's commit index.
        leader_commit: u64,
    },
    /// Replication acknowledgement.
    AppendResponse {
        /// Responding term.
        term: u64,
        /// Follower id.
        follower: NodeId,
        /// Whether the append was accepted.
        success: bool,
        /// Follower's matched log index.
        match_index: u64,
    },
    /// Chunked state-machine snapshot installation.
    InstallSnapshot {
        /// Leader term.
        term: u64,
        /// Leader id.
        leader_id: NodeId,
        /// Index included in the snapshot.
        last_included_index: u64,
        /// Term of the included index.
        last_included_term: u64,
        /// Byte offset of this chunk.
        offset: u64,
        /// Chunk bytes.
        data: Vec<u8>,
        /// Whether this is the final chunk.
        done: bool,
        /// CRC32 of the complete snapshot.
        crc32: u32,
    },
    /// Snapshot installation acknowledgement.
    InstallSnapshotResponse {
        /// Responding term.
        term: u64,
        /// Follower id.
        follower: NodeId,
        /// Snapshot index acknowledged.
        index: u64,
        /// Byte offset acknowledged.
        offset: u64,
        /// Whether the chunk was accepted.
        success: bool,
        /// Whether the complete snapshot was installed.
        done: bool,
    },
}

/// Delivery abstraction for Raft RPCs.
pub trait RaftTransport {
    /// Sends `message` from `from` to `to`.
    fn send(&self, from: NodeId, to: NodeId, message: RaftMessage);
}

/// Raft tuning parameters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RaftConfig {
    /// Number of newly applied entries that triggers log compaction.
    pub snapshot_threshold_entries: u64,
    /// Maximum payload bytes per `InstallSnapshot` chunk.
    pub snapshot_chunk_bytes: usize,
}

impl Default for RaftConfig {
    fn default() -> Self {
        Self {
            snapshot_threshold_entries: 16,
            snapshot_chunk_bytes: 256,
        }
    }
}

/// State machine updated by committed Raft entries.
pub trait StateMachine {
    /// Applies one committed command.
    fn apply(&mut self, command: &str) -> Result<()>;

    /// Exports a consistent snapshot; defaults to an empty image.
    fn export_snapshot(&self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }

    /// Installs a snapshot; defaults to a no-op.
    fn install_snapshot(&mut self, _bytes: &[u8]) -> Result<u64> {
        Ok(0)
    }
}

/// Applies committed TQL commands to an embedded database.
pub struct QueryStateMachine {
    db: Takyonic,
}

impl QueryStateMachine {
    /// Wraps a database handle.
    #[must_use]
    pub const fn new(db: Takyonic) -> Self {
        Self { db }
    }
}

impl StateMachine for QueryStateMachine {
    fn apply(&mut self, command: &str) -> Result<()> {
        self.db.execute(command)?;
        Ok(())
    }

    fn export_snapshot(&self) -> Result<Vec<u8>> {
        self.db.engine().export_snapshot().map_err(Into::into)
    }

    fn install_snapshot(&mut self, bytes: &[u8]) -> Result<u64> {
        self.db.engine().install_snapshot(bytes).map_err(Into::into)
    }
}

/// A Raft consensus participant.
pub struct RaftNode {
    id: NodeId,
    peers: Vec<NodeId>,
    role: Role,
    current_term: u64,
    voted_for: Option<NodeId>,
    leader: Option<NodeId>,
    log: Vec<LogEntry>,
    commit_index: u64,
    last_applied: u64,
    votes: HashSet<NodeId>,
    next_index: HashMap<NodeId, u64>,
    match_index: HashMap<NodeId, u64>,
    election_elapsed: u64,
    heartbeat_elapsed: u64,
    election_timeout: u64,
    heartbeat_interval: u64,
    config: RaftConfig,
    snapshot_last_index: u64,
    snapshot_last_term: u64,
    snapshot_data: Vec<u8>,
    snapshot_offset: u64,
    snapshot_crc: u32,
    pending_snapshot: Option<(Vec<u8>, u64, u64)>,
}

impl RaftNode {
    /// Creates a follower with deterministic election timing derived from `id`.
    #[must_use]
    pub fn new(id: NodeId, peers: Vec<NodeId>) -> Self {
        Self::new_with_config(id, peers, RaftConfig::default())
    }

    /// Creates a follower with explicit compaction tuning.
    #[must_use]
    pub fn new_with_config(id: NodeId, peers: Vec<NodeId>, config: RaftConfig) -> Self {
        let mut next_index = HashMap::new();
        let mut match_index = HashMap::new();
        for peer in &peers {
            next_index.insert(*peer, 1);
            match_index.insert(*peer, 0);
        }
        Self {
            id,
            peers,
            role: Role::Follower,
            current_term: 0,
            voted_for: None,
            leader: None,
            log: Vec::new(),
            commit_index: 0,
            last_applied: 0,
            votes: HashSet::new(),
            next_index,
            match_index,
            election_elapsed: 0,
            heartbeat_elapsed: 0,
            // Deterministic "randomised" timeout: unique per node.
            election_timeout: 12 + id * 3,
            heartbeat_interval: 4,
            config,
            snapshot_last_index: 0,
            snapshot_last_term: 0,
            snapshot_data: Vec::new(),
            snapshot_offset: 0,
            snapshot_crc: 0,
            pending_snapshot: None,
        }
    }

    /// Node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.id
    }

    /// Current role.
    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// Current term.
    #[must_use]
    pub const fn term(&self) -> u64 {
        self.current_term
    }

    /// Known leader, if any.
    #[must_use]
    pub const fn leader(&self) -> Option<NodeId> {
        self.leader
    }

    /// Index included in the latest local snapshot.
    #[must_use]
    pub const fn snapshot_last_index(&self) -> u64 {
        self.snapshot_last_index
    }

    /// Highest log index applied to the state machine.
    #[must_use]
    pub const fn last_applied(&self) -> u64 {
        self.last_applied
    }

    /// Committed log entries.
    #[must_use]
    pub fn committed(&self) -> &[LogEntry] {
        &self.log[..self.commit_index as usize]
    }

    /// Commit index.
    #[must_use]
    pub const fn commit_index(&self) -> u64 {
        self.commit_index
    }

    fn last_index(&self) -> u64 {
        self.log.last().map_or(0, |entry| entry.index)
    }

    fn last_term(&self) -> u64 {
        self.log.last().map_or(0, |entry| entry.term)
    }

    fn log_at(&self, index: u64) -> Option<&LogEntry> {
        self.log.get(index.checked_sub(1)? as usize)
    }

    fn majority(&self) -> usize {
        self.peers.len() / 2 + 1
    }

    /// Advances one deterministic tick, potentially sending RPCs.
    pub fn tick<T: RaftTransport + ?Sized>(&mut self, transport: &T) {
        match self.role {
            Role::Leader => {
                self.heartbeat_elapsed += 1;
                if self.heartbeat_elapsed >= self.heartbeat_interval {
                    self.heartbeat_elapsed = 0;
                    self.broadcast_entries(transport);
                }
            }
            Role::Follower | Role::Candidate => {
                self.election_elapsed += 1;
                if self.election_elapsed >= self.election_timeout {
                    self.start_election(transport);
                }
            }
        }
    }

    fn start_election<T: RaftTransport + ?Sized>(&mut self, transport: &T) {
        self.role = Role::Candidate;
        self.current_term += 1;
        self.voted_for = Some(self.id);
        self.leader = None;
        self.votes.clear();
        self.votes.insert(self.id);
        self.election_elapsed = 0;
        let request = RaftMessage::RequestVote {
            term: self.current_term,
            candidate: self.id,
            last_log_index: self.last_index(),
            last_log_term: self.last_term(),
        };
        for peer in &self.peers {
            transport.send(self.id, *peer, request.clone());
        }
        if self.votes.len() >= self.majority() {
            self.become_leader(transport);
        }
    }

    fn become_leader<T: RaftTransport + ?Sized>(&mut self, transport: &T) {
        self.role = Role::Leader;
        self.leader = Some(self.id);
        for peer in &self.peers {
            self.next_index.insert(*peer, self.last_index() + 1);
            self.match_index.insert(*peer, 0);
        }
        self.broadcast_entries(transport);
    }

    fn broadcast_entries<T: RaftTransport + ?Sized>(&mut self, transport: &T) {
        let commit = self.commit_index;
        for peer in &self.peers {
            let next = self.next_index.get(peer).copied().unwrap_or(1);
            if next <= self.snapshot_last_index && !self.snapshot_data.is_empty() {
                self.send_snapshot_chunks(*peer, transport);
                continue;
            }
            let prev_index = next.saturating_sub(1);
            let prev_term =
                if prev_index == self.snapshot_last_index && self.log_at(prev_index).is_none() {
                    self.snapshot_last_term
                } else {
                    self.log_at(prev_index).map_or(0, |entry| entry.term)
                };
            let entries = self
                .log
                .iter()
                .filter(|entry| entry.index >= next)
                .cloned()
                .collect();
            transport.send(
                self.id,
                *peer,
                RaftMessage::AppendEntries {
                    term: self.current_term,
                    leader: self.id,
                    prev_index,
                    prev_term,
                    entries,
                    leader_commit: commit,
                },
            );
        }
    }

    fn send_snapshot_chunks<T: RaftTransport + ?Sized>(&self, peer: NodeId, transport: &T) {
        let checksum = crc32(&self.snapshot_data);
        let chunk = self.config.snapshot_chunk_bytes.max(1);
        for (index, part) in self.snapshot_data.chunks(chunk).enumerate() {
            let offset = (index * chunk) as u64;
            let done = offset as usize + part.len() >= self.snapshot_data.len();
            transport.send(
                self.id,
                peer,
                RaftMessage::InstallSnapshot {
                    term: self.current_term,
                    leader_id: self.id,
                    last_included_index: self.snapshot_last_index,
                    last_included_term: self.snapshot_last_term,
                    offset,
                    data: part.to_vec(),
                    done,
                    crc32: checksum,
                },
            );
        }
    }

    /// Proposes a command; only the leader may do so.
    pub fn propose<T: RaftTransport + ?Sized>(
        &mut self,
        command: &str,
        transport: &T,
    ) -> Result<u64> {
        if self.role != Role::Leader {
            return Err(NetError::Raft {
                message: "not the leader".into(),
            });
        }
        let index = self.last_index() + 1;
        self.log.push(LogEntry {
            term: self.current_term,
            index,
            command: command.to_owned(),
        });
        self.broadcast_entries(transport);
        Ok(index)
    }

    /// Handles an incoming Raft RPC.
    pub fn handle<T: RaftTransport + ?Sized>(&mut self, message: RaftMessage, transport: &T) {
        match message {
            RaftMessage::RequestVote {
                term,
                candidate,
                last_log_index,
                last_log_term,
            } => {
                if term > self.current_term {
                    self.become_follower(term);
                }
                let up_to_date = last_log_term > self.last_term()
                    || (last_log_term == self.last_term() && last_log_index >= self.last_index());
                let granted = term == self.current_term
                    && self.voted_for.map_or(true, |voted| voted == candidate)
                    && up_to_date;
                if granted {
                    self.voted_for = Some(candidate);
                    self.election_elapsed = 0;
                }
                transport.send(
                    self.id,
                    candidate,
                    RaftMessage::VoteResponse {
                        term: self.current_term,
                        voter: self.id,
                        granted,
                    },
                );
            }
            RaftMessage::VoteResponse {
                term,
                voter,
                granted,
            } => {
                if term != self.current_term || self.role != Role::Candidate {
                    return;
                }
                if granted {
                    self.votes.insert(voter);
                    if self.votes.len() >= self.majority() {
                        self.become_leader(transport);
                    }
                }
            }
            RaftMessage::AppendEntries {
                term,
                leader,
                prev_index,
                prev_term,
                entries,
                leader_commit,
            } => {
                if term > self.current_term {
                    self.become_follower(term);
                }
                let consistent = prev_index == 0
                    || (prev_index == self.snapshot_last_index
                        && prev_term == self.snapshot_last_term)
                    || self
                        .log_at(prev_index)
                        .is_some_and(|entry| entry.term == prev_term);
                let success = term == self.current_term && consistent;
                if success {
                    self.leader = Some(leader);
                    self.election_elapsed = 0;
                    for entry in &entries {
                        if self
                            .log_at(entry.index)
                            .is_some_and(|existing| existing.term == entry.term)
                        {
                            continue;
                        }
                        if let Some(position) = self
                            .log
                            .iter()
                            .position(|existing| existing.index == entry.index)
                        {
                            self.log[position] = entry.clone();
                        } else {
                            self.log.push(entry.clone());
                        }
                    }
                    self.log.sort_by_key(|entry| entry.index);
                    let target = entries.last().map_or(prev_index, |entry| entry.index);
                    if leader_commit > self.commit_index {
                        self.commit_index = self
                            .commit_index
                            .min(self.last_index())
                            .max(leader_commit.min(self.last_index()));
                    }
                    let _ = target;
                }
                transport.send(
                    self.id,
                    leader,
                    RaftMessage::AppendResponse {
                        term: self.current_term,
                        follower: self.id,
                        success,
                        match_index: self.last_index(),
                    },
                );
            }
            RaftMessage::AppendResponse {
                term,
                follower,
                success,
                match_index,
            } => {
                if self.role != Role::Leader || term != self.current_term {
                    return;
                }
                if success {
                    self.match_index.insert(follower, match_index);
                    self.next_index.insert(follower, match_index + 1);
                    self.advance_commit();
                } else {
                    let next = self.next_index.get(&follower).copied().unwrap_or(1);
                    self.next_index
                        .insert(follower, next.saturating_sub(1).max(1));
                    // Retries happen on the next periodic heartbeat; broadcasting
                    // here would amplify a single rejection into a message storm.
                }
            }
            RaftMessage::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                offset,
                data,
                done,
                crc32: expected_crc,
            } => {
                if term > self.current_term {
                    self.become_follower(term);
                }
                let accepted = term == self.current_term;
                if accepted {
                    self.leader = Some(leader_id);
                    self.election_elapsed = 0;
                    if offset == 0 {
                        self.snapshot_data.clear();
                        self.snapshot_offset = 0;
                        self.snapshot_crc = expected_crc;
                    }
                    if expected_crc == self.snapshot_crc
                        && offset as usize <= self.snapshot_data.len()
                    {
                        // Retried chunks can arrive out of order; rewrite from
                        // the acknowledged offset so reassembly stays exact.
                        self.snapshot_data.truncate(offset as usize);
                        self.snapshot_data.extend_from_slice(&data);
                        self.snapshot_offset = (offset as usize + data.len()) as u64;
                        if done && crc32(&self.snapshot_data) == expected_crc {
                            self.pending_snapshot = Some((
                                self.snapshot_data.clone(),
                                last_included_index,
                                last_included_term,
                            ));
                        }
                    }
                }
                let success = accepted && expected_crc == self.snapshot_crc;
                transport.send(
                    self.id,
                    leader_id,
                    RaftMessage::InstallSnapshotResponse {
                        term: self.current_term,
                        follower: self.id,
                        index: last_included_index,
                        offset: self.snapshot_offset,
                        success,
                        done: success && done && self.pending_snapshot.is_some(),
                    },
                );
            }
            RaftMessage::InstallSnapshotResponse {
                term,
                follower,
                index,
                offset: _,
                success,
                done,
            } => {
                if self.role != Role::Leader || term != self.current_term {
                    return;
                }
                if success {
                    self.match_index.insert(follower, index);
                    // Partial chunk acknowledgements must not advance the
                    // replication cursor: the remaining chunks still need to
                    // be resent until `done` is reported.
                    if done {
                        // Resume replication immediately after the snapshot
                        // boundary so subsequent log entries are still sent.
                        self.next_index.insert(follower, index + 1);
                        self.match_index.insert(follower, index);
                        self.broadcast_entries(transport);
                    }
                } else {
                    // Retry from the first chunk on the next heartbeat.
                    self.next_index.insert(follower, self.snapshot_last_index);
                }
            }
        }
    }

    fn become_follower(&mut self, term: u64) {
        self.current_term = term;
        self.role = Role::Follower;
        self.voted_for = None;
        self.election_elapsed = 0;
    }

    fn advance_commit(&mut self) {
        let mut updated = self.commit_index;
        let last = self.last_index();
        while updated < last {
            let candidate = updated + 1;
            let votes = 1 + self
                .match_index
                .values()
                .filter(|matched| **matched >= candidate)
                .count();
            if votes < self.majority() {
                break;
            }
            updated = candidate;
        }
        self.commit_index = updated;
    }

    /// Applies newly committed entries to `state_machine`, returning commands.
    pub fn apply_to<S: StateMachine + ?Sized>(
        &mut self,
        state_machine: &mut S,
    ) -> Result<Vec<String>> {
        let mut applied = Vec::new();
        if let Some((bytes, index, term)) = self.pending_snapshot.take() {
            state_machine.install_snapshot(&bytes)?;
            self.snapshot_data = bytes;
            self.snapshot_crc = crc32(&self.snapshot_data);
            self.snapshot_last_index = index;
            self.snapshot_last_term = term;
            self.commit_index = self.commit_index.max(index);
            self.last_applied = index;
            self.log.retain(|entry| entry.index > index);
        }
        while self.last_applied < self.commit_index {
            let index = self.last_applied + 1;
            let Some(entry) = self.log_at(index).cloned() else {
                break;
            };
            state_machine.apply(&entry.command)?;
            self.last_applied = index;
            applied.push(entry.command);
        }

        // Deterministic log compaction once enough entries have been applied.
        if self.last_applied.saturating_sub(self.snapshot_last_index)
            >= self.config.snapshot_threshold_entries
        {
            let bytes = state_machine.export_snapshot()?;
            self.snapshot_last_term = self
                .log_at(self.last_applied)
                .map_or(self.current_term, |entry| entry.term);
            self.snapshot_data = bytes;
            self.snapshot_crc = crc32(&self.snapshot_data);
            self.snapshot_last_index = self.last_applied;
            self.log
                .retain(|entry| entry.index > self.snapshot_last_index);
        }
        Ok(applied)
    }
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn get_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let end = cursor.checked_add(8).ok_or_else(|| NetError::Raft {
        message: "raft length overflow".into(),
    })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| NetError::Raft {
        message: "truncated raft message".into(),
    })?;
    let mut out = [0_u8; 8];
    out.copy_from_slice(slice);
    *cursor = end;
    Ok(u64::from_le_bytes(out))
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_u64(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, value: &[u8]) {
    put_u64(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn get_bytes(bytes: &[u8], cursor: &mut usize) -> Result<Vec<u8>> {
    let len = get_u64(bytes, cursor)? as usize;
    let end = cursor.checked_add(len).ok_or_else(|| NetError::Raft {
        message: "raft length overflow".into(),
    })?;
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| NetError::Raft {
            message: "truncated raft bytes".into(),
        })?
        .to_vec();
    *cursor = end;
    Ok(value)
}

fn get_string(bytes: &[u8], cursor: &mut usize) -> Result<String> {
    let len = get_u64(bytes, cursor)? as usize;
    let end = cursor.checked_add(len).ok_or_else(|| NetError::Raft {
        message: "raft length overflow".into(),
    })?;
    let value = bytes.get(*cursor..end).ok_or_else(|| NetError::Raft {
        message: "truncated raft string".into(),
    })?;
    *cursor = end;
    String::from_utf8(value.to_vec()).map_err(|_| NetError::Raft {
        message: "invalid raft string".into(),
    })
}

/// Serialises a Raft RPC for TCP delivery.
pub fn serialize_message(message: &RaftMessage) -> Vec<u8> {
    let mut out = Vec::new();
    match message {
        RaftMessage::RequestVote {
            term,
            candidate,
            last_log_index,
            last_log_term,
        } => {
            out.push(1);
            put_u64(&mut out, *term);
            put_u64(&mut out, *candidate);
            put_u64(&mut out, *last_log_index);
            put_u64(&mut out, *last_log_term);
        }
        RaftMessage::VoteResponse {
            term,
            voter,
            granted,
        } => {
            out.push(2);
            put_u64(&mut out, *term);
            put_u64(&mut out, *voter);
            out.push(u8::from(*granted));
        }
        RaftMessage::AppendEntries {
            term,
            leader,
            prev_index,
            prev_term,
            entries,
            leader_commit,
        } => {
            out.push(3);
            put_u64(&mut out, *term);
            put_u64(&mut out, *leader);
            put_u64(&mut out, *prev_index);
            put_u64(&mut out, *prev_term);
            put_u64(&mut out, *leader_commit);
            put_u64(&mut out, entries.len() as u64);
            for entry in entries {
                put_u64(&mut out, entry.term);
                put_u64(&mut out, entry.index);
                put_string(&mut out, &entry.command);
            }
        }
        RaftMessage::AppendResponse {
            term,
            follower,
            success,
            match_index,
        } => {
            out.push(4);
            put_u64(&mut out, *term);
            put_u64(&mut out, *follower);
            out.push(u8::from(*success));
            put_u64(&mut out, *match_index);
        }
        RaftMessage::InstallSnapshot {
            term,
            leader_id,
            last_included_index,
            last_included_term,
            offset,
            data,
            done,
            crc32: checksum,
        } => {
            out.push(5);
            put_u64(&mut out, *term);
            put_u64(&mut out, *leader_id);
            put_u64(&mut out, *last_included_index);
            put_u64(&mut out, *last_included_term);
            put_u64(&mut out, *offset);
            put_bytes(&mut out, data);
            out.push(u8::from(*done));
            out.extend_from_slice(&checksum.to_le_bytes());
        }
        RaftMessage::InstallSnapshotResponse {
            term,
            follower,
            index,
            offset,
            success,
            done,
        } => {
            out.push(6);
            put_u64(&mut out, *term);
            put_u64(&mut out, *follower);
            put_u64(&mut out, *index);
            put_u64(&mut out, *offset);
            out.push(u8::from(*success));
            out.push(u8::from(*done));
        }
    }
    out
}

/// Deserialises a Raft RPC produced by [`serialize_message`].
pub fn deserialize_message(bytes: &[u8]) -> Result<RaftMessage> {
    let tag = *bytes.first().ok_or_else(|| NetError::Raft {
        message: "empty raft message".into(),
    })?;
    let mut cursor = 1;
    Ok(match tag {
        1 => RaftMessage::RequestVote {
            term: get_u64(bytes, &mut cursor)?,
            candidate: get_u64(bytes, &mut cursor)?,
            last_log_index: get_u64(bytes, &mut cursor)?,
            last_log_term: get_u64(bytes, &mut cursor)?,
        },
        2 => RaftMessage::VoteResponse {
            term: get_u64(bytes, &mut cursor)?,
            voter: get_u64(bytes, &mut cursor)?,
            granted: *bytes.get(cursor).ok_or_else(|| NetError::Raft {
                message: "missing vote flag".into(),
            })? != 0,
        },
        3 => {
            let term = get_u64(bytes, &mut cursor)?;
            let leader = get_u64(bytes, &mut cursor)?;
            let prev_index = get_u64(bytes, &mut cursor)?;
            let prev_term = get_u64(bytes, &mut cursor)?;
            let leader_commit = get_u64(bytes, &mut cursor)?;
            let count = get_u64(bytes, &mut cursor)?;
            let mut entries = Vec::with_capacity(count as usize);
            for _ in 0..count {
                entries.push(LogEntry {
                    term: get_u64(bytes, &mut cursor)?,
                    index: get_u64(bytes, &mut cursor)?,
                    command: get_string(bytes, &mut cursor)?,
                });
            }
            RaftMessage::AppendEntries {
                term,
                leader,
                prev_index,
                prev_term,
                entries,
                leader_commit,
            }
        }
        4 => {
            let term = get_u64(bytes, &mut cursor)?;
            let follower = get_u64(bytes, &mut cursor)?;
            let success = *bytes.get(cursor).ok_or_else(|| NetError::Raft {
                message: "missing append flag".into(),
            })? != 0;
            cursor += 1;
            let match_index = get_u64(bytes, &mut cursor)?;
            RaftMessage::AppendResponse {
                term,
                follower,
                success,
                match_index,
            }
        }
        5 => {
            let term = get_u64(bytes, &mut cursor)?;
            let leader_id = get_u64(bytes, &mut cursor)?;
            let last_included_index = get_u64(bytes, &mut cursor)?;
            let last_included_term = get_u64(bytes, &mut cursor)?;
            let offset = get_u64(bytes, &mut cursor)?;
            let data = get_bytes(bytes, &mut cursor)?;
            let done = *bytes.get(cursor).ok_or_else(|| NetError::Raft {
                message: "missing done flag".into(),
            })? != 0;
            cursor += 1;
            let end = cursor.checked_add(4).ok_or_else(|| NetError::Raft {
                message: "raft length overflow".into(),
            })?;
            let slice = bytes.get(cursor..end).ok_or_else(|| NetError::Raft {
                message: "truncated checksum".into(),
            })?;
            let checksum = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            RaftMessage::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                offset,
                data,
                done,
                crc32: checksum,
            }
        }
        6 => {
            let term = get_u64(bytes, &mut cursor)?;
            let follower = get_u64(bytes, &mut cursor)?;
            let index = get_u64(bytes, &mut cursor)?;
            let offset = get_u64(bytes, &mut cursor)?;
            let success = *bytes.get(cursor).ok_or_else(|| NetError::Raft {
                message: "missing success flag".into(),
            })? != 0;
            let done = *bytes.get(cursor + 1).ok_or_else(|| NetError::Raft {
                message: "missing done flag".into(),
            })? != 0;
            RaftMessage::InstallSnapshotResponse {
                term,
                follower,
                index,
                offset,
                success,
                done,
            }
        }
        other => {
            return Err(NetError::Raft {
                message: format!("unknown raft tag {other}"),
            })
        }
    })
}

/// Raft transport delivering messages over framed TCP connections.
pub struct TcpRaftTransport {
    addresses: HashMap<NodeId, SocketAddr>,
    listener: Option<TcpListener>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TcpRaftTransport {
    /// Creates a client-only transport with a static node-to-address map.
    #[must_use]
    pub fn new(addresses: HashMap<NodeId, SocketAddr>) -> Self {
        Self {
            addresses,
            listener: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    /// Creates a transport bound to `address` that can serve inbound RPCs.
    pub fn bind(address: SocketAddr, addresses: HashMap<NodeId, SocketAddr>) -> Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            addresses,
            listener: Some(listener),
            shutdown: Arc::new(AtomicBool::new(false)),
            worker: None,
        })
    }

    /// Bound local address.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .as_ref()
            .ok_or_else(|| NetError::Raft {
                message: "transport is not bound".into(),
            })?
            .local_addr()
            .map_err(Into::into)
    }

    /// Replaces the node address map (used to connect peers after binding).
    pub fn set_addresses(&mut self, addresses: HashMap<NodeId, SocketAddr>) {
        self.addresses = addresses;
    }

    /// Spawns an accept loop that decodes framed RPCs and dispatches them to
    /// the registered nodes.
    pub fn start_server(
        &mut self,
        nodes: Arc<Mutex<HashMap<NodeId, Arc<Mutex<RaftNode>>>>>,
    ) -> Result<()> {
        let listener = match &self.listener {
            Some(listener) => listener.try_clone()?,
            None => {
                return Err(NetError::Raft {
                    message: "transport is not bound".to_owned(),
                })
            }
        };
        let shutdown = Arc::clone(&self.shutdown);
        let transport = TcpRaftTransport {
            addresses: self.addresses.clone(),
            listener: None,
            shutdown: Arc::clone(&shutdown),
            worker: None,
        };
        self.worker = Some(
            thread::Builder::new()
                .name("takyonic-raft-tcp".into())
                .spawn(move || {
                    while !shutdown.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                // Sockets accepted from a non-blocking listener
                                // may inherit non-blocking mode (Windows), which
                                // would drop frames that arrive after accept.
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                                let header = read_frame_bytes(&mut stream, 18);
                                let Some(header) = header else { continue };
                                let len = u32::from_le_bytes([
                                    header[14], header[15], header[16], header[17],
                                ]) as usize;
                                let Some(tail) = read_frame_bytes(&mut stream, len + 4) else {
                                    continue;
                                };
                                let mut bytes = header;
                                bytes.extend_from_slice(&tail);
                                let Ok(frame) = Frame::decode(&bytes) else {
                                    continue;
                                };
                                if frame.payload.len() < 8 {
                                    continue;
                                }
                                let to = u64::from_le_bytes([
                                    frame.payload[0],
                                    frame.payload[1],
                                    frame.payload[2],
                                    frame.payload[3],
                                    frame.payload[4],
                                    frame.payload[5],
                                    frame.payload[6],
                                    frame.payload[7],
                                ]);
                                let Ok(message) = deserialize_message(&frame.payload[8..]) else {
                                    continue;
                                };
                                let node = {
                                    let map = nodes
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    map.get(&to).cloned()
                                };
                                if let Some(node) = node {
                                    let mut guard = node
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard.handle(message, &transport);
                                }
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            // Keep accepting after transient errors; only the
                            // shutdown flag ends the loop.
                            Err(_) => thread::sleep(Duration::from_millis(20)),
                        }
                    }
                })?,
        );
        Ok(())
    }

    /// Signals the accept loop to stop and waits for it.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(listener) = &self.listener {
            if let Ok(address) = listener.local_addr() {
                let _ = TcpStream::connect(address);
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_frame_bytes(stream: &mut TcpStream, len: usize) -> Option<Vec<u8>> {
    let mut out = vec![0_u8; len];
    let mut filled = 0;
    while filled < len {
        match stream.read(&mut out[filled..]) {
            Ok(0) => return None,
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(out)
}

impl RaftTransport for TcpRaftTransport {
    fn send(&self, _from: NodeId, to: NodeId, message: RaftMessage) {
        if let Some(address) = self.addresses.get(&to) {
            if let Ok(mut stream) = TcpStream::connect(address) {
                let mut payload = to.to_le_bytes().to_vec();
                payload.extend_from_slice(&serialize_message(&message));
                if let Ok(bytes) = Frame::encode(MessageType::Execute, to, &payload) {
                    let _ = stream.write_all(&bytes);
                    let _ = stream.flush();
                }
            }
        }
    }
}

#[derive(Default)]
struct SimulatedState {
    nodes: HashMap<NodeId, Arc<Mutex<RaftNode>>>,
    pending: Vec<(NodeId, RaftMessage, u64)>,
    tick: u64,
    delay: u64,
    drop_rate: u64,
    partition: Option<HashSet<NodeId>>,
}

/// Deterministic in-memory Raft network for consensus tests.
#[derive(Clone, Default)]
pub struct SimulatedRaftNetwork {
    state: Arc<Mutex<SimulatedState>>,
}

impl SimulatedRaftNetwork {
    /// Creates an empty network.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a node.
    pub fn register(&self, node: Arc<Mutex<RaftNode>>) {
        let id = {
            let guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.id()
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.nodes.insert(id, node);
    }

    /// Sets deterministic delivery delay in ticks.
    pub fn set_delay(&self, delay: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.delay = delay;
    }

    /// Sets a deterministic drop percentage (0..=100).
    pub fn set_drop_rate(&self, rate: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.drop_rate = rate.min(100);
    }

    /// Partitions a node group from the rest (cross-group messages are dropped).
    pub fn partition(&self, group: HashSet<NodeId>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.partition = Some(group);
    }

    /// Heals all partitions.
    pub fn heal(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.partition = None;
    }

    /// Current logical tick.
    pub fn tick_count(&self) -> u64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.tick
    }

    /// Advances one tick, delivers due messages, then ticks every node.
    pub fn step(&self) {
        let due = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.tick += 1;
            let mut ready = Vec::new();
            let mut remaining = Vec::new();
            let now = state.tick;
            for pending in state.pending.drain(..) {
                if pending.2 <= now {
                    ready.push((pending.0, pending.1));
                } else {
                    remaining.push(pending);
                }
            }
            state.pending = remaining;
            ready
        };
        for (to, message) in due {
            let node = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.nodes.get(&to).cloned()
            };
            if let Some(node) = node {
                let mut guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.handle(message, self);
            }
        }
        let nodes: Vec<Arc<Mutex<RaftNode>>> = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut nodes: Vec<_> = state.nodes.values().cloned().collect();
            nodes.sort_by_key(|node| {
                let guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.id()
            });
            nodes
        };
        for node in nodes {
            let mut guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.tick(self);
        }
    }

    /// Advances `count` ticks.
    pub fn steps(&self, count: usize) {
        for _ in 0..count {
            self.step();
        }
    }

    /// Finds the current leader id, if elected.
    pub fn leader(&self) -> Option<NodeId> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .nodes
            .values()
            .filter_map(|node| {
                let guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.role() == Role::Leader).then(|| (guard.term(), guard.id()))
            })
            .max_by_key(|(term, _)| *term)
            .map(|(_, id)| id)
    }

    /// Proposes a command through the current leader.
    pub fn propose(&self, command: &str) -> Result<()> {
        let leader = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .nodes
                .values()
                .filter_map(|node| {
                    let guard = node
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (guard.role() == Role::Leader).then(|| (guard.term(), Arc::clone(node)))
                })
                .max_by_key(|(term, _)| *term)
                .map(|(_, node)| node)
        };
        match leader {
            Some(node) => {
                let mut guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.propose(command, self).map(|_| ())
            }
            None => Err(NetError::Raft {
                message: "no leader available".into(),
            }),
        }
    }

    /// Applies committed entries on every node using a factory for state machines.
    pub fn apply_all<F, S>(&self, mut factory: F) -> Result<()>
    where
        F: FnMut(NodeId) -> S,
        S: StateMachine,
    {
        let nodes: Vec<Arc<Mutex<RaftNode>>> = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.nodes.values().cloned().collect()
        };
        for node in nodes {
            let mut guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut machine = factory(guard.id());
            guard.apply_to(&mut machine)?;
        }
        Ok(())
    }

    fn deliver(
        &self,
        from: NodeId,
        to: NodeId,
        message: RaftMessage,
    ) -> MutexGuard<'_, SimulatedState> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cross_partition = match &state.partition {
            Some(group) => group.contains(&from) != group.contains(&to),
            None => false,
        };
        let drop = state.drop_rate > 0 && (state.tick + from + to) % 100 < state.drop_rate;
        if drop || cross_partition {
            return state;
        }
        let deliver_at = state.tick.saturating_add(state.delay).saturating_add(1);
        state.pending.push((to, message, deliver_at));
        state
    }
}

impl RaftTransport for SimulatedRaftNetwork {
    fn send(&self, from: NodeId, to: NodeId, message: RaftMessage) {
        let _guard = self.deliver(from, to, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default, Clone)]
    struct Recording {
        applied: Vec<String>,
    }

    impl StateMachine for Recording {
        fn apply(&mut self, command: &str) -> Result<()> {
            self.applied.push(command.to_owned());
            Ok(())
        }

        fn export_snapshot(&self) -> Result<Vec<u8>> {
            Ok(self.applied.join("|").into_bytes())
        }

        fn install_snapshot(&mut self, bytes: &[u8]) -> Result<u64> {
            let text = String::from_utf8_lossy(bytes);
            self.applied = text
                .split('|')
                .filter(|command| !command.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            Ok(self.applied.len() as u64)
        }
    }

    #[test]
    fn message_serialisation_round_trip() -> Result<()> {
        let messages = [
            RaftMessage::RequestVote {
                term: 2,
                candidate: 1,
                last_log_index: 3,
                last_log_term: 2,
            },
            RaftMessage::VoteResponse {
                term: 2,
                voter: 3,
                granted: true,
            },
            RaftMessage::AppendEntries {
                term: 2,
                leader: 1,
                prev_index: 1,
                prev_term: 2,
                entries: vec![LogEntry {
                    term: 2,
                    index: 2,
                    command: "SELECT 1".into(),
                }],
                leader_commit: 1,
            },
            RaftMessage::AppendResponse {
                term: 2,
                follower: 2,
                success: true,
                match_index: 2,
            },
            RaftMessage::InstallSnapshot {
                term: 3,
                leader_id: 1,
                last_included_index: 8,
                last_included_term: 2,
                offset: 0,
                data: b"chunk".to_vec(),
                done: true,
                crc32: crate::protocol::crc32(b"chunk"),
            },
            RaftMessage::InstallSnapshotResponse {
                term: 3,
                follower: 2,
                index: 8,
                offset: 5,
                success: true,
                done: true,
            },
        ];
        for message in messages {
            let bytes = serialize_message(&message);
            assert_eq!(deserialize_message(&bytes)?, message);
        }
        assert!(deserialize_message(&[99]).is_err());
        Ok(())
    }

    #[test]
    fn election_replication_and_failover() -> Result<()> {
        let network = SimulatedRaftNetwork::new();
        for id in 1..=3 {
            let peers: Vec<NodeId> = (1..=3).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new(id, peers))));
        }
        network.steps(80);
        let leader = network.leader().ok_or("no leader elected")?;
        network.propose("INSERT INTO t (id) VALUES ('a')")?;
        network.propose("INSERT INTO t (id) VALUES ('b')")?;
        network.steps(80);
        let mut applied = Vec::new();
        network.apply_all(|_| Recording::default())?;
        // apply_all uses fresh state machines, so inspect committed logs instead.
        let state = network
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for node in state.nodes.values() {
            let guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(guard.committed().len(), 2);
        }
        drop(state);
        applied.push(leader);
        assert!(!applied.is_empty());
        Ok(())
    }

    #[test]
    fn minority_partition_cannot_commit() -> Result<()> {
        let network = SimulatedRaftNetwork::new();
        for id in 1..=5 {
            let peers: Vec<NodeId> = (1..=5).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new(id, peers))));
        }
        network.steps(100);
        let leader = network.leader().ok_or("no leader")?;
        // Isolate the leader with one follower: that side is a minority and
        // cannot commit, while the healthy majority elects a new leader.
        let minority: HashSet<NodeId> = std::iter::once(leader)
            .chain((1..=5).filter(|id| *id != leader).take(1))
            .collect();
        network.partition(minority);
        network.propose("SELECT 1")?;
        network.steps(60);
        {
            let state = network
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let leader_node = state.nodes.get(&leader).expect("leader node");
            let guard = leader_node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(guard.commit_index(), 0);
        }
        network.heal();
        network.steps(80);
        network.propose("SELECT 2")?;
        network.steps(80);
        {
            let state = network
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for node in state.nodes.values() {
                let guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert_eq!(guard.committed().len(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn leader_failover_replicates_new_entries() -> Result<()> {
        let network = SimulatedRaftNetwork::new();
        for id in 1..=5 {
            let peers: Vec<NodeId> = (1..=5).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new(id, peers))));
        }
        network.steps(100);
        let old_leader = network.leader().ok_or("no initial leader")?;
        // Isolate the old leader so the healthy majority elects a new one.
        let mut isolated = HashSet::new();
        isolated.insert(old_leader);
        network.partition(isolated);
        network.steps(150);
        let new_leader = network.leader().ok_or("no leader after failover")?;
        assert_ne!(new_leader, old_leader);
        network.propose("SELECT 7")?;
        network.steps(100);
        {
            let state = network
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, node) in state.nodes.iter() {
                if *id == old_leader {
                    continue;
                }
                let guard = node
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert_eq!(guard.committed().len(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn append_entries_commit_advances_and_applies() -> Result<()> {
        let network = SimulatedRaftNetwork::new();
        for id in 1..=3 {
            let peers: Vec<NodeId> = (1..=3).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new(id, peers))));
        }
        network.steps(80);
        network.propose("SELECT 42")?;
        network.steps(80);
        let state = network
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut machines: HashMap<NodeId, Recording> = HashMap::new();
        for node in state.nodes.values() {
            let mut guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = guard.id();
            let machine = machines.entry(id).or_default();
            guard.apply_to(machine)?;
        }
        assert!(machines
            .values()
            .all(|machine| machine.applied == vec!["SELECT 42".to_owned()]));
        Ok(())
    }

    fn compacting_network(threshold: u64) -> SimulatedRaftNetwork {
        let config = RaftConfig {
            snapshot_threshold_entries: threshold,
            snapshot_chunk_bytes: 3,
        };
        let network = SimulatedRaftNetwork::new();
        for id in 1..=3 {
            let peers: Vec<NodeId> = (1..=3).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new_with_config(
                id, peers, config,
            ))));
        }
        network
    }

    fn apply_persistent(
        network: &SimulatedRaftNetwork,
        machines: &mut HashMap<NodeId, Recording>,
    ) -> Result<()> {
        let nodes: Vec<Arc<Mutex<RaftNode>>> = {
            let state = network
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.nodes.values().cloned().collect()
        };
        for node in nodes {
            let mut guard = node
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = guard.id();
            let machine = machines.entry(id).or_default();
            guard.apply_to(machine)?;
        }
        Ok(())
    }

    #[test]
    fn compaction_truncates_log_and_preserves_boundary_term() -> Result<()> {
        let network = compacting_network(3);
        network.steps(80);
        for index in 0..10 {
            network.propose(&format!("SET {index}"))?;
            network.steps(6);
        }
        let mut machines = HashMap::new();
        apply_persistent(&network, &mut machines)?;
        let leader = network.leader().ok_or("no leader")?;
        let state = network
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let node = state.nodes.get(&leader).ok_or("leader node")?;
        let guard = node
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let boundary = guard.snapshot_last_index();
        assert!(boundary >= 3, "no compaction: {boundary}");
        assert!(guard.log.iter().all(|entry| entry.index > boundary));
        assert!(guard.log_at(boundary).is_none());
        Ok(())
    }

    #[test]
    fn partitioned_follower_installs_chunked_snapshot_and_converges() -> Result<()> {
        let config = RaftConfig {
            snapshot_threshold_entries: 3,
            snapshot_chunk_bytes: 3,
        };
        let network = SimulatedRaftNetwork::new();
        for id in 1..=2_u64 {
            let peers: Vec<NodeId> = (1..=2).filter(|peer| *peer != id).collect();
            network.register(Arc::new(Mutex::new(RaftNode::new_with_config(
                id, peers, config,
            ))));
        }
        network.steps(80);
        let leader = network.leader().ok_or("no leader")?;
        let follower = (1..=2).find(|id| *id != leader).ok_or("no follower")?;

        for index in 0..6 {
            network.propose(&format!("A{index}"))?;
            network.steps(6);
        }
        let mut machines = HashMap::new();
        apply_persistent(&network, &mut machines)?;

        // Isolate one follower while the leader compacts past its log.
        let mut group = HashSet::new();
        group.insert(follower);
        network.partition(group);
        network.steps(20);
        apply_persistent(&network, &mut machines)?;

        network.heal();
        // Simulate lossy chunk delivery; leader retries on each heartbeat.
        network.set_drop_rate(35);
        for _ in 0..80 {
            network.steps(4);
            apply_persistent(&network, &mut machines)?;
        }
        let leader_state = machines.get(&leader).ok_or("leader machine")?;
        let follower_state = machines.get(&follower).ok_or("follower machine")?;
        assert_eq!(follower_state.applied, leader_state.applied);
        assert_eq!(follower_state.applied.len(), 6);
        Ok(())
    }
}
