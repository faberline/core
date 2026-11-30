use super::RaftNode;
use crate::domain::conf_state::ConfState;
use crate::domain::election_reason::ElectionReason;
use crate::domain::ids::{Index, NodeId, Term};
use crate::domain::role::Role;

impl RaftNode {
    pub fn conf_state(&self) -> &ConfState {
        &self.conf_state
    }

    /// Whether this node has a joint configuration in force.
    pub fn is_joint(&self) -> bool {
        self.conf_state.outgoing.is_some()
    }

    pub fn id(&self) -> NodeId {
        self.id
    }
    pub fn role(&self) -> Role {
        self.role
    }
    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }
    pub fn is_voter(&self) -> bool {
        self.is_voter
    }
    /// Whether `become_leader` appends a leader `Noop` entry (default `false`).
    pub fn leader_noop(&self) -> bool {
        self.leader_noop
    }
    /// Enable or disable the leader `Noop` entry for later elections.
    pub fn set_leader_noop(&mut self, enabled: bool) {
        self.leader_noop = enabled;
    }
    /// Turn the pre-vote round and the leader lease on or off. Default off.
    pub fn set_pre_vote(&mut self, enabled: bool) {
        self.pre_vote_enabled = enabled;
    }
    /// Why this node started its last election, if it ever did.
    pub fn election_reason(&self) -> Option<ElectionReason> {
        self.election_reason
    }
    /// Ticks without a leader message when the last election started.
    pub fn election_silence_ticks(&self) -> u64 {
        self.election_silence
    }
    /// Ticks since the last valid leader message.
    pub fn leader_silence_ticks(&self) -> u64 {
        self.leader_silence
    }
    pub fn current_term(&self) -> Term {
        self.current_term
    }
    pub fn commit_index(&self) -> Index {
        self.commit_index
    }
    /// Highest log index (covers compacted prefix): `snapshot_index + log.len()`.
    pub fn last_index(&self) -> Index {
        Index::new(self.snapshot_index.get() + self.log.len() as u64)
    }
    /// Last index folded into a snapshot (0 = none).
    pub fn snapshot_index(&self) -> Index {
        self.snapshot_index
    }

    /// Command payload bytes retained in the resident Raft log.
    pub fn resident_log_bytes(&self) -> usize {
        self.resident_log_bytes
    }

    /// Return the term stored at `index` when that prefix is still known.
    ///
    /// Snapshot coordinators use this before they send a prospective snapshot
    /// to peers. `None` means the requested index is outside this node's known
    /// prefix.
    pub fn term_at_index(&self, index: Index) -> Option<Term> {
        if index == Index::new(0) || index > self.last_index() {
            return None;
        }
        Some(self.term_at(index))
    }
    /// Number of resident log entries (post-compaction).
    pub fn log_len(&self) -> usize {
        self.log.len()
    }
    /// Last known leader for the current term (for producer redirect).
    pub fn leader(&self) -> Option<NodeId> {
        self.leader_id
    }

    pub(super) fn last_term(&self) -> Term {
        self.log
            .last()
            .map(|e| e.term)
            .unwrap_or(self.snapshot_term)
    }

    /// Term of the entry at `index` (snapshot point or a resident entry).
    pub(super) fn term_at(&self, index: Index) -> Term {
        if index == Index::new(0) {
            Term::new(0)
        } else if index <= self.snapshot_index {
            self.snapshot_term
        } else {
            let pos = (index.get() - self.snapshot_index.get() - 1) as usize;
            self.log.get(pos).map(|e| e.term).unwrap_or(Term::new(0))
        }
    }

    /// Per-peer replication progress (`match_index`) for each voter (incoming and
    /// outgoing) and learner other than this node, sorted by [`NodeId`].
    ///
    /// Returns `None` when this node is not the leader.
    pub fn peer_match_index(&self) -> Option<Vec<(NodeId, Index)>> {
        if self.role != Role::Leader {
            return None;
        }
        let mut peers: Vec<NodeId> = self
            .conf_state
            .membership
            .voters()
            .iter()
            .chain(self.conf_state.outgoing.as_deref().unwrap_or(&[]))
            .chain(self.conf_state.membership.learners())
            .copied()
            .filter(|&id| id != self.id)
            .collect();
        peers.sort_unstable();
        peers.dedup();
        let entries = peers
            .into_iter()
            .map(|peer| {
                let index = self
                    .match_index
                    .get(&peer)
                    .copied()
                    .unwrap_or(Index::new(0));
                (peer, index)
            })
            .collect();
        Some(entries)
    }
}
