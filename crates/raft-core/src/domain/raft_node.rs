//! The step-driven Raft node: its state, and one `impl RaftNode` block per
//! responsibility in the child modules.

mod accessors;
mod apply;
mod commit_advance;
mod conf_adoption;
mod election;
mod leadership_transfer;
mod learner_readiness;
mod membership_change;
mod persistence;
mod proposal;
mod read_round;
mod replication;
mod snapshot;
mod step;

use std::collections::{HashMap, HashSet};

use super::conf_state::ConfState;
use super::election_reason::ElectionReason;
use super::entry::RaftEntry;
use super::ids::{Index, NodeId, Term};
use super::membership::Membership;
use super::message::Outgoing;
use super::role::Role;
use super::timing::base_election_timeout_ticks;

/// A single Raft-group participant.
pub struct RaftNode {
    id: NodeId,
    peers: Vec<NodeId>, // all other members (voters + learners)
    is_voter: bool,
    conf_state: ConfState,

    role: Role,
    current_term: Term,
    voted_for: Option<NodeId>,
    /// In-memory log; `log[0]` has index `snapshot_index + 1`.
    log: Vec<RaftEntry>,
    resident_log_bytes: usize,
    commit_index: Index,
    last_applied: Index,

    // compaction
    snapshot_index: Index,
    snapshot_term: Term,
    snapshot: Vec<u8>,
    installed_snapshot: Option<Vec<u8>>,

    // leader-only, per peer
    next_index: HashMap<NodeId, Index>,
    match_index: HashMap<NodeId, Index>,
    learner_read_targets: HashMap<NodeId, Index>,

    // read rounds (leader-only)
    read_round: u64,
    read_acked_round: u64,
    read_acks: HashSet<NodeId>,

    // election
    votes: HashSet<NodeId>,
    pre_votes: HashSet<NodeId>,
    pre_vote_enabled: bool,
    election_elapsed: u64,
    election_timeout: u64,
    heartbeat_elapsed: u64,
    /// Last known leader for this term (drives producer redirect-to-leader).
    leader_id: Option<NodeId>,
    /// Ticks since the last valid leader message (reset on Append or InstallSnapshot).
    leader_silence: u64,
    /// Whether a valid leader message was ever heard.
    leader_heard: bool,
    /// Reason of the last election this node started.
    election_reason: Option<ElectionReason>,
    /// Value of `leader_silence` when the last election started.
    election_silence: u64,

    // leadership transfer
    transfer_in_flight: Option<NodeId>,
    transfer_elapsed: u64,
    /// When true, `become_leader` appends a `Noop` entry for the new term
    /// (Raft §5.4.2) so earlier-term entries commit without a proposal.
    leader_noop: bool,

    outbox: Vec<Outgoing>,
}

impl RaftNode {
    /// Create a node `id` within `membership` (starts as Follower at term 0).
    pub fn new(id: NodeId, membership: &Membership) -> RaftNode {
        let mut members: Vec<NodeId> = membership
            .voters()
            .iter()
            .chain(membership.learners().iter())
            .copied()
            .collect();
        members.sort_unstable();
        let peers = members.into_iter().filter(|m| *m != id).collect();
        let mut learner_read_targets = HashMap::new();
        for &l in membership.learners() {
            learner_read_targets.insert(l, Index::new(0));
        }
        RaftNode {
            id,
            peers,
            is_voter: membership.voters().contains(&id),
            conf_state: ConfState {
                membership: membership.clone(),
                outgoing: None,
                generation: 0,
            },
            role: Role::Follower,
            current_term: Term::new(0),
            voted_for: None,
            log: Vec::new(),
            resident_log_bytes: 0,
            commit_index: Index::new(0),
            last_applied: Index::new(0),
            snapshot_index: Index::new(0),
            snapshot_term: Term::new(0),
            snapshot: Vec::new(),
            installed_snapshot: None,
            next_index: HashMap::new(),
            match_index: HashMap::new(),
            learner_read_targets,
            read_round: 0,
            read_acked_round: 0,
            read_acks: HashSet::new(),
            votes: HashSet::new(),
            pre_votes: HashSet::new(),
            pre_vote_enabled: false,
            election_elapsed: 0,
            // distinct and 5 ticks apart per node, so one voter times out first and wins before the next one starts.
            election_timeout: base_election_timeout_ticks(id),
            heartbeat_elapsed: 0,
            leader_id: None,
            leader_silence: 0,
            leader_heard: false,
            election_reason: None,
            election_silence: 0,
            transfer_in_flight: None,
            transfer_elapsed: 0,
            leader_noop: false,
            outbox: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests;
