use std::collections::HashSet;

use super::RaftNode;
use crate::domain::election_reason::ElectionReason;
use crate::domain::entry::{EntryKind, RaftEntry};
use crate::domain::ids::{Index, NodeId, Term};
use crate::domain::message::{RaftMsg, VoteReq, VoteResp};
use crate::domain::role::Role;
use crate::domain::timing::{base_election_timeout_ticks, ELECTION_TIMEOUT_FLOOR_TICKS};

impl RaftNode {
    fn base_election_timeout(&self) -> u64 {
        base_election_timeout_ticks(self.id)
    }

    fn retry_election_timeout(&self) -> u64 {
        let mut x = self.current_term.get().wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ self.id.get().wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 31;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 29;
        self.base_election_timeout() + 1 + x % ELECTION_TIMEOUT_FLOOR_TICKS
    }

    pub(super) fn start_election(&mut self, reason: ElectionReason) {
        self.election_reason = Some(reason);
        self.election_silence = self.leader_silence;
        let retry = self.role == Role::Candidate;
        self.current_term = self.current_term.next();
        self.role = Role::Candidate;
        self.voted_for = Some(self.id);
        self.leader_id = None;
        self.votes.clear();
        self.votes.insert(self.id);
        self.pre_votes.clear();
        self.election_elapsed = 0;
        // A candidate is not a leader, so it resets the heartbeat clock itself;
        // otherwise its first vote resend would come at tick 1, not at the interval.
        self.heartbeat_elapsed = 0;
        self.election_timeout = if retry {
            self.retry_election_timeout()
        } else {
            self.base_election_timeout()
        };
        let (lli, llt) = (self.last_index(), self.last_term());
        let term = self.current_term;
        for v in self.vote_peers() {
            self.send(
                v,
                RaftMsg::Vote(VoteReq {
                    term,
                    candidate: self.id,
                    last_log_index: lli,
                    last_log_term: llt,
                    pre_vote: false,
                    leader_transfer: self.election_reason == Some(ElectionReason::TimeoutNow),
                }),
            );
        }
        // A sole voter wins immediately.
        self.maybe_become_leader();
    }

    /// The voters that a campaign asks: the membership and the outgoing
    /// configuration, sorted, deduplicated, without this node.
    fn vote_peers(&self) -> Vec<NodeId> {
        let mut vote_targets = self.conf_state.membership.voters().to_vec();
        if let Some(outgoing) = &self.conf_state.outgoing {
            vote_targets.extend(outgoing);
        }
        vote_targets.sort_unstable();
        vote_targets.dedup();
        vote_targets.into_iter().filter(|v| *v != self.id).collect()
    }

    // Safe to repeat: a voter grants again only when voted_for == Some(candidate)
    // in the same term (handle_vote), and handle_vote_resp inserts into a set,
    // so a duplicate request or a duplicate grant changes nothing.
    pub(super) fn resend_votes(&mut self) {
        if self.role != Role::Candidate {
            return;
        }
        let (lli, llt) = (self.last_index(), self.last_term());
        let term = self.current_term;
        for v in self.vote_peers() {
            if !self.votes.contains(&v) {
                self.send(
                    v,
                    RaftMsg::Vote(VoteReq {
                        term,
                        candidate: self.id,
                        last_log_index: lli,
                        last_log_term: llt,
                        pre_vote: false,
                        leader_transfer: self.election_reason == Some(ElectionReason::TimeoutNow),
                    }),
                );
            }
        }
    }

    fn quorum_of(&self, set: &HashSet<NodeId>) -> bool {
        let incoming_granted = set
            .iter()
            .filter(|v| self.conf_state.membership.voters().contains(v))
            .count();
        let incoming_maj = self.conf_state.membership.voters().len() / 2 + 1;
        let outgoing_satisfied = match &self.conf_state.outgoing {
            Some(outgoing) => {
                let outgoing_granted = set.iter().filter(|v| outgoing.contains(v)).count();
                let outgoing_maj = outgoing.len() / 2 + 1;
                outgoing_granted >= outgoing_maj
            }
            None => true,
        };
        incoming_granted >= incoming_maj && outgoing_satisfied
    }

    fn maybe_become_leader(&mut self) {
        if self.role != Role::Candidate {
            return;
        }
        if self.quorum_of(&self.votes) {
            self.become_leader();
        }
    }

    fn lease_fresh(&self) -> bool {
        self.pre_vote_enabled
            && (self.role != Role::Leader || !self.peers.is_empty())
            && self.leader_heard
            && self.leader_silence < ELECTION_TIMEOUT_FLOOR_TICKS
    }

    pub(super) fn start_pre_vote(&mut self) {
        self.pre_votes.clear();
        self.pre_votes.insert(self.id);
        self.election_elapsed = 0;
        let (lli, llt) = (self.last_index(), self.last_term());
        let term = self.current_term.next();
        for v in self.vote_peers() {
            self.send(
                v,
                RaftMsg::Vote(VoteReq {
                    term,
                    candidate: self.id,
                    last_log_index: lli,
                    last_log_term: llt,
                    pre_vote: true,
                    leader_transfer: false,
                }),
            );
        }
        if self.quorum_of(&self.pre_votes) {
            self.pre_votes.clear();
            self.start_election(ElectionReason::Timeout);
        }
    }

    pub(super) fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader_id = Some(self.id);
        let next = self.last_index().next();
        self.next_index.clear();
        self.match_index.clear();
        self.read_acks.clear();
        for p in self.peers.clone() {
            self.next_index.insert(p, next);
            self.match_index.insert(p, Index::new(0));
        }
        self.heartbeat_elapsed = 0;
        self.leader_heard = true;
        self.leader_silence = 0;
        self.election_timeout = self.base_election_timeout();
        self.transfer_in_flight = None;
        self.transfer_elapsed = 0;
        if self.leader_noop {
            let index = self.last_index().next();
            self.log.push(RaftEntry {
                term: self.current_term,
                index,
                command: Vec::new(),
                kind: EntryKind::Noop,
            });
        }
        self.broadcast_append();
        self.maybe_commit();
        if self.is_joint() {
            self.check_leave_joint();
        }
    }

    pub(super) fn step_down(&mut self, term: Term) {
        if term > self.current_term {
            self.current_term = term;
            self.voted_for = None;
        }
        self.role = Role::Follower;
        self.election_elapsed = 0;
        self.election_timeout = self.base_election_timeout();
        self.transfer_in_flight = None;
        self.transfer_elapsed = 0;
    }

    pub(super) fn handle_vote(&mut self, from: NodeId, req: VoteReq) {
        let up_to_date0 = req.last_log_term > self.last_term()
            || (req.last_log_term == self.last_term() && req.last_log_index >= self.last_index());
        if req.pre_vote {
            let grant = req.term > self.current_term && up_to_date0 && !self.lease_fresh();
            let term = if grant { req.term } else { self.current_term };
            self.send(
                from,
                RaftMsg::VoteResp(VoteResp {
                    term,
                    granted: grant,
                    pre_vote: true,
                }),
            );
            return;
        }
        if !req.leader_transfer && self.lease_fresh() && req.term > self.current_term {
            let term = self.current_term;
            self.send(
                from,
                RaftMsg::VoteResp(VoteResp {
                    term,
                    granted: false,
                    pre_vote: false,
                }),
            );
            return;
        }
        if req.term > self.current_term {
            self.step_down(req.term);
        }
        let up_to_date = req.last_log_term > self.last_term()
            || (req.last_log_term == self.last_term() && req.last_log_index >= self.last_index());
        let grant = req.term == self.current_term
            && (self.voted_for.is_none() || self.voted_for == Some(req.candidate))
            && up_to_date;
        if grant {
            self.voted_for = Some(req.candidate);
            self.election_elapsed = 0;
        }
        let term = self.current_term;
        self.send(
            from,
            RaftMsg::VoteResp(VoteResp {
                term,
                granted: grant,
                pre_vote: false,
            }),
        );
    }

    pub(super) fn handle_vote_resp(&mut self, from: NodeId, resp: VoteResp) {
        if resp.pre_vote {
            if self.role == Role::Follower && resp.granted && resp.term == self.current_term.next()
            {
                self.pre_votes.insert(from);
                if self.quorum_of(&self.pre_votes) {
                    self.pre_votes.clear();
                    self.start_election(ElectionReason::Timeout);
                }
            }
            return;
        }
        if resp.term > self.current_term {
            self.step_down(resp.term);
            return;
        }
        if self.role == Role::Candidate && resp.term == self.current_term && resp.granted {
            self.votes.insert(from);
            self.maybe_become_leader();
        }
    }
}
