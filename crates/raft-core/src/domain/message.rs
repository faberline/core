use serde::{Deserialize, Serialize};

use super::entry::RaftEntry;
use super::ids::{Index, NodeId, Term};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VoteReq {
    pub term: Term,
    pub candidate: NodeId,
    pub last_log_index: Index,
    pub last_log_term: Term,
    /// True for a pre-vote: the candidate has not raised its term yet.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pre_vote: bool,
    /// True when the vote follows a leadership transfer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub leader_transfer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VoteResp {
    pub term: Term,
    pub granted: bool,
    /// True when this answers a pre-vote.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pre_vote: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppendReq {
    pub term: Term,
    pub leader: NodeId,
    pub prev_log_index: Index,
    pub prev_log_term: Term,
    pub entries: Vec<RaftEntry>,
    pub leader_commit: Index,
    /// Leader read round; 0 means no read round. Echoed by the follower.
    #[serde(default, skip_serializing_if = "is_zero_round")]
    pub read_round: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppendResp {
    pub term: Term,
    pub success: bool,
    /// Highest log index the follower now matches the leader on.
    pub match_index: Index,
    /// Leader read round; 0 means no read round. Echoed by the follower.
    #[serde(default, skip_serializing_if = "is_zero_round")]
    pub read_round: u64,
}

fn is_zero_round(round: &u64) -> bool {
    *round == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Ship a state-machine snapshot to a follower whose needed entries have been
/// compacted away. `data` is opaque (the consumer's serialized state machine).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallSnapshotReq {
    pub term: Term,
    pub leader: NodeId,
    pub snapshot_index: Index,
    pub snapshot_term: Term,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallSnapshotResp {
    pub term: Term,
    /// True only when this voter accepted the requested snapshot identity, or
    /// already holds a snapshot that supersedes it. Older peers omit this
    /// field and therefore fail closed.
    #[serde(default)]
    pub accepted: bool,
    /// The snapshot index the follower now holds.
    pub snapshot_index: Index,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimeoutNowReq {
    pub term: Term,
    pub leader: NodeId,
}

#[derive(Clone, Debug)]
pub enum RaftMsg {
    Vote(VoteReq),
    VoteResp(VoteResp),
    Append(AppendReq),
    AppendResp(AppendResp),
    InstallSnapshot(InstallSnapshotReq),
    InstallSnapshotResp(InstallSnapshotResp),
    TimeoutNow(TimeoutNowReq),
}

/// A message the driver must deliver to node `to`.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub to: NodeId,
    pub msg: RaftMsg,
}
