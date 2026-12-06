use super::*;
use crate::domain::election_reason::ElectionReason;
use crate::domain::entry::EntryKind;
use crate::domain::membership::auto_membership;
use crate::domain::message::{AppendReq, AppendResp, RaftMsg, TimeoutNowReq, VoteReq, VoteResp};
use crate::domain::timing::{
    base_election_timeout_ticks, ELECTION_STAGGER_TICKS, ELECTION_TIMEOUT_FLOOR_TICKS,
    HEARTBEAT_INTERVAL_TICKS,
};

#[test]
fn new_derives_election_timeout_from_floor_node_id_and_stagger() {
    let membership = auto_membership(3);
    let id = NodeId::new(7);

    let node = RaftNode::new(id, &membership);

    assert_eq!(
        node.election_timeout,
        ELECTION_TIMEOUT_FLOOR_TICKS + id.get() * ELECTION_STAGGER_TICKS
    );
}

#[test]
fn leader_sends_first_periodic_heartbeat_at_public_interval() {
    let membership = Membership::new(vec![NodeId::new(1), NodeId::new(2)], Vec::new());
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.become_leader();
    assert_eq!(
        node.take_outgoing().len(),
        1,
        "leader sends its initial append"
    );

    for _ in 0..HEARTBEAT_INTERVAL_TICKS - 1 {
        node.tick();
        assert!(
            node.take_outgoing().is_empty(),
            "heartbeat must not be early"
        );
    }

    node.tick();
    assert_eq!(
        node.take_outgoing().len(),
        1,
        "heartbeat is due at the interval"
    );
}

fn committed_pair() -> RaftNode {
    let membership = Membership::new(vec![NodeId::new(1)], vec![]);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.become_leader();
    assert_eq!(node.propose(vec![11]), Some(Index::new(1)));
    assert_eq!(node.propose(vec![22]), Some(Index::new(2)));
    node
}

#[test]
fn committed_identity_is_stable_until_exact_completion() {
    let mut node = committed_pair();
    let term = node.current_term();
    assert_eq!(
        node.peek_next_committed_identity(),
        Some((Index::new(1), term, EntryKind::Command))
    );
    assert_eq!(
        node.peek_next_committed_identity(),
        Some((Index::new(1), term, EntryKind::Command))
    );
    assert!(!node.finish_committed_identity(Index::new(2), term));
    assert!(!node.finish_committed_identity(Index::new(1), term.next()));
    assert_eq!(node.last_applied, Index::new(0));
    assert!(node.finish_committed_identity(Index::new(1), term));
    assert_eq!(
        node.peek_next_committed_identity(),
        Some((Index::new(2), term, EntryKind::Command))
    );
    assert!(!node.finish_committed_identity(Index::new(1), term));
    assert!(node.finish_committed_identity(Index::new(2), term));
    assert_eq!(node.peek_next_committed_identity(), None);
    assert!(!node.finish_committed_identity(Index::new(3), term));
}

#[test]
fn unfinished_committed_head_survives_durable_recovery() {
    let node = committed_pair();
    let membership = node.conf_state().membership.clone();
    let restored = RaftNode::from_persisted(NodeId::new(1), &membership, node.persisted());
    assert_eq!(
        restored.peek_next_committed_identity(),
        Some((Index::new(1), node.current_term(), EntryKind::Command))
    );
    assert_eq!(restored.last_applied, Index::new(0));
}

#[test]
fn configuration_changes_only_when_its_exact_identity_finishes() {
    let mut node = committed_pair();
    let term = node.current_term();
    assert!(node.finish_committed_identity(Index::new(1), term));
    assert!(node.finish_committed_identity(Index::new(2), term));
    let mut next = node.conf_state().clone();
    next.generation += 1;
    let (voters, mut learners) = next.membership.into_parts();
    learners.push(NodeId::new(9));
    next.membership = Membership::new(voters, learners);
    node.log.push(RaftEntry {
        index: Index::new(3),
        term,
        kind: EntryKind::Config,
        command: next.encode(),
    });
    node.commit_index = Index::new(3);
    assert_eq!(
        node.peek_next_committed_identity(),
        Some((Index::new(3), term, EntryKind::Config))
    );
    assert!(!node
        .conf_state()
        .membership
        .learners()
        .contains(&NodeId::new(9)));
    assert!(!node.finish_committed_identity(Index::new(3), term.next()));
    assert!(!node
        .conf_state()
        .membership
        .learners()
        .contains(&NodeId::new(9)));
    assert!(node.finish_committed_identity(Index::new(3), term));
    assert!(node
        .conf_state()
        .membership
        .learners()
        .contains(&NodeId::new(9)));
    assert_eq!(node.peek_next_committed_identity(), None);
}

#[test]
fn public_timing_constants_are_nonzero_and_ordered() {
    const {
        assert!(ELECTION_TIMEOUT_FLOOR_TICKS != 0);
        assert!(HEARTBEAT_INTERVAL_TICKS != 0);
        assert!(HEARTBEAT_INTERVAL_TICKS < ELECTION_TIMEOUT_FLOOR_TICKS);
    }
}

#[test]
fn committed_noop_is_not_returned_by_take_committed() {
    let mut node = committed_pair();
    let term = node.current_term();
    node.log.push(RaftEntry {
        index: Index::new(3),
        term,
        kind: EntryKind::Noop,
        command: Vec::new(),
    });
    node.commit_index = Index::new(3);

    let out = node.take_committed();
    let indexes: Vec<Index> = out.iter().map(|e| e.index).collect();
    assert_eq!(indexes, vec![Index::new(1), Index::new(2)]);
    assert!(out.iter().all(|e| e.kind == EntryKind::Command));
    assert_eq!(node.last_applied, Index::new(3));
}

#[test]
fn committed_noop_identity_finishes_without_effect() {
    let mut node = committed_pair();
    let term = node.current_term();
    node.log.push(RaftEntry {
        index: Index::new(3),
        term,
        kind: EntryKind::Noop,
        command: Vec::new(),
    });
    node.commit_index = Index::new(3);

    assert!(node.finish_committed_identity(Index::new(1), term));
    assert!(node.finish_committed_identity(Index::new(2), term));
    assert_eq!(
        node.peek_next_committed_identity(),
        Some((Index::new(3), term, EntryKind::Noop))
    );
    let conf_before = node.conf_state().clone();
    assert!(node.finish_committed_identity(Index::new(3), term));
    assert_eq!(node.last_applied, Index::new(3));
    assert_eq!(node.conf_state(), &conf_before);
    assert_eq!(node.peek_next_committed_identity(), None);
}

/// Node 1 of voters {1,2,3} holding an uncommitted term-1 entry at index 1,
/// elected leader of term 2 with the vote of node 2.
fn elected_with_old_entry(noop: bool) -> RaftNode {
    let membership = Membership::new(
        vec![NodeId::new(1), NodeId::new(2), NodeId::new(3)],
        Vec::new(),
    );
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.set_leader_noop(noop);
    node.current_term = Term::new(1);
    node.log.push(RaftEntry {
        term: Term::new(1),
        index: Index::new(1),
        command: vec![7],
        kind: EntryKind::Command,
    });
    node.start_election(ElectionReason::Timeout);
    node.handle(
        NodeId::new(2),
        RaftMsg::VoteResp(VoteResp {
            term: Term::new(2),
            granted: true,
            pre_vote: false,
        }),
    );
    assert_eq!(node.role(), Role::Leader);
    node
}

#[test]
fn leader_noop_is_off_by_default() {
    let mut node = RaftNode::new(NodeId::new(1), &auto_membership(3));
    assert!(!node.leader_noop());
    node.set_leader_noop(true);
    assert!(node.leader_noop());
}

#[test]
fn leader_noop_appends_one_noop_for_the_new_term() {
    let node = elected_with_old_entry(true);
    assert_eq!(node.last_index(), Index::new(2));
    assert_eq!(node.log.len(), 2);
    assert_eq!(node.log[1].kind, EntryKind::Noop);
    assert_eq!(node.log[1].term, Term::new(2));
    assert_eq!(node.log[1].index, Index::new(2));
    assert!(node.log[1].command.is_empty());
}

#[test]
fn leader_noop_sends_the_noop_to_both_peers() {
    let mut node = elected_with_old_entry(true);
    let appends: Vec<_> = node
        .take_outgoing()
        .into_iter()
        .filter_map(|out| match out.msg {
            RaftMsg::Append(req) => Some((out.to, req)),
            _ => None,
        })
        .collect();
    assert_eq!(appends.len(), 2, "one append to each peer");
    for (to, req) in &appends {
        assert!(
            req.entries
                .iter()
                .any(|e| e.kind == EntryKind::Noop && e.index == Index::new(2)),
            "append to {to:?} carries the no-op at index 2"
        );
    }
}

#[test]
fn leader_noop_commits_previous_term_entries_without_a_proposal() {
    let mut node = elected_with_old_entry(true);
    assert_eq!(node.commit_index(), Index::new(0));

    node.handle(
        NodeId::new(2),
        RaftMsg::AppendResp(AppendResp {
            term: Term::new(2),
            success: true,
            match_index: Index::new(2),
            read_round: 0,
        }),
    );
    assert_eq!(node.commit_index(), Index::new(2));

    let applied = node.take_committed();
    assert_eq!(applied.len(), 1, "the no-op is withheld from the consumer");
    assert_eq!(applied[0].index, Index::new(1));
    assert_eq!(applied[0].command, vec![7]);
    assert_eq!(applied[0].kind, EntryKind::Command);
    assert_eq!(node.last_applied, Index::new(2));
}

#[test]
fn without_leader_noop_previous_term_entries_stay_uncommitted() {
    let mut node = elected_with_old_entry(false);
    assert_eq!(node.last_index(), Index::new(1));

    node.handle(
        NodeId::new(2),
        RaftMsg::AppendResp(AppendResp {
            term: Term::new(2),
            success: true,
            match_index: Index::new(1),
            read_round: 0,
        }),
    );
    assert_eq!(
        node.commit_index(),
        Index::new(0),
        "an earlier-term entry cannot commit by counting replicas"
    );
}

#[test]
fn sole_voter_commits_its_leader_noop_at_once() {
    let membership = Membership::new(vec![NodeId::new(1)], Vec::new());
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.set_leader_noop(true);
    node.become_leader();

    assert_eq!(node.last_index(), Index::new(1));
    assert_eq!(node.commit_index(), Index::new(1));
    assert!(node.take_committed().is_empty());
    assert_eq!(node.propose(vec![5]), Some(Index::new(2)));
}

#[test]
fn first_election_keeps_the_base_timeout() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    node.start_election(ElectionReason::Timeout);

    assert_eq!(
        node.election_timeout,
        base_election_timeout_ticks(NodeId::new(1))
    );
    assert_eq!(node.role(), Role::Candidate);
}

#[test]
fn retry_election_uses_the_jittered_timeout() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    node.start_election(ElectionReason::Timeout);
    node.start_election(ElectionReason::Timeout);

    assert_eq!(node.election_timeout, 95);
}

#[test]
fn adjacent_ids_get_different_retry_timeouts() {
    let membership = auto_membership(3);
    let mut one = RaftNode::new(NodeId::new(1), &membership);
    let mut two = RaftNode::new(NodeId::new(2), &membership);

    one.start_election(ElectionReason::Timeout);
    one.start_election(ElectionReason::Timeout);
    two.start_election(ElectionReason::Timeout);
    two.start_election(ElectionReason::Timeout);

    assert_eq!(one.election_timeout, 95);
    assert_eq!(two.election_timeout, 106);
}

#[test]
fn step_down_restores_the_base_timeout() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    node.start_election(ElectionReason::Timeout);
    node.start_election(ElectionReason::Timeout);
    assert_ne!(
        node.election_timeout,
        base_election_timeout_ticks(NodeId::new(1))
    );

    node.step_down(node.current_term().next());

    assert_eq!(
        node.election_timeout,
        base_election_timeout_ticks(NodeId::new(1))
    );
}

#[test]
fn become_leader_restores_the_base_timeout() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    node.start_election(ElectionReason::Timeout);
    node.start_election(ElectionReason::Timeout);
    assert_ne!(
        node.election_timeout,
        base_election_timeout_ticks(NodeId::new(1))
    );

    node.become_leader();

    assert_eq!(
        node.election_timeout,
        base_election_timeout_ticks(NodeId::new(1))
    );
}

#[test]
fn adjacent_node_ids_time_out_at_least_a_stagger_apart() {
    let membership = auto_membership(3);
    let n0 = RaftNode::new(NodeId::new(0), &membership);
    let n1 = RaftNode::new(NodeId::new(1), &membership);
    let n2 = RaftNode::new(NodeId::new(2), &membership);

    assert!(n1.election_timeout - n0.election_timeout >= ELECTION_STAGGER_TICKS);
    assert!(n2.election_timeout - n1.election_timeout >= ELECTION_STAGGER_TICKS);
}

#[test]
fn base_election_timeout_ticks_is_floor_plus_id_times_stagger() {
    assert_eq!(base_election_timeout_ticks(NodeId::new(0)), 50);
    assert_eq!(base_election_timeout_ticks(NodeId::new(1)), 55);
    assert_eq!(base_election_timeout_ticks(NodeId::new(2)), 60);
    assert_eq!(base_election_timeout_ticks(NodeId::new(u64::MAX)), u64::MAX);
}

#[test]
fn a_second_candidate_cannot_split_the_vote_within_a_stagger() {
    let membership = auto_membership(3);
    let mut first = RaftNode::new(NodeId::new(1), &membership);
    let mut second = RaftNode::new(NodeId::new(2), &membership);

    for _ in 0..54 {
        second.tick();
    }
    assert_eq!(second.role(), Role::Follower);

    for _ in 0..55 {
        first.tick();
    }
    assert_eq!(first.role(), Role::Candidate);
    let vote = first
        .take_outgoing()
        .into_iter()
        .find(|o| o.to == NodeId::new(2))
        .expect("first candidate sends Vote to node 2");
    second.handle(NodeId::new(1), vote.msg);

    let replies = second.take_outgoing();
    assert!(replies.iter().any(|o| {
        o.to == NodeId::new(1) && matches!(&o.msg, RaftMsg::VoteResp(r) if r.granted)
    }));
    assert_eq!(second.role(), Role::Follower);
}

#[test]
fn election_after_timeout_reports_timeout_and_silence() {
    let membership = auto_membership(3);
    let id = NodeId::new(1);
    let mut node = RaftNode::new(id, &membership);

    for _ in 0..base_election_timeout_ticks(id) {
        node.tick();
    }

    assert_eq!(node.election_reason(), Some(ElectionReason::Timeout));
    assert_eq!(
        node.election_silence_ticks(),
        base_election_timeout_ticks(id)
    );
}

#[test]
fn timeout_now_reports_timeout_now() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    node.handle(
        NodeId::new(0),
        RaftMsg::TimeoutNow(TimeoutNowReq {
            term: Term::new(0),
            leader: NodeId::new(0),
        }),
    );

    assert_eq!(node.election_reason(), Some(ElectionReason::TimeoutNow));
}

#[test]
fn valid_append_resets_leader_silence() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);

    for _ in 0..10 {
        node.tick();
    }
    node.handle(NodeId::new(2), append_from_leader(Term::new(1)));
    assert_eq!(node.leader_silence_ticks(), 0);

    for _ in 0..4 {
        node.tick();
    }
    assert_eq!(node.leader_silence_ticks(), 4);
}

#[test]
fn stale_append_does_not_reset_leader_silence() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.step_down(Term::new(2));

    for _ in 0..10 {
        node.tick();
    }
    node.handle(NodeId::new(2), append_from_leader(Term::new(1)));

    assert_eq!(node.leader_silence_ticks(), 10);
}

#[test]
fn follower_commit_does_not_pass_the_last_new_entry() {
    // Entries 4 and 5 are a stale tail from an old leader of term 2. The new
    // leader's request below covers only up to index 3, so the follower may
    // commit up to 3 and no further, even though its leader_commit is 5.
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    let entry = |index: u64, term: u64| crate::domain::entry::RaftEntry {
        term: Term::new(term),
        index: Index::new(index),
        command: vec![index as u8],
        kind: EntryKind::Command,
    };
    node.handle(
        NodeId::new(2),
        RaftMsg::Append(AppendReq {
            term: Term::new(2),
            leader: NodeId::new(2),
            prev_log_index: Index::new(0),
            prev_log_term: Term::new(0),
            entries: vec![
                entry(1, 1),
                entry(2, 1),
                entry(3, 1),
                entry(4, 2),
                entry(5, 2),
            ],
            leader_commit: Index::new(0),
            read_round: 0,
        }),
    );
    node.handle(
        NodeId::new(2),
        RaftMsg::Append(AppendReq {
            term: Term::new(3),
            leader: NodeId::new(2),
            prev_log_index: Index::new(3),
            prev_log_term: Term::new(1),
            entries: Vec::new(),
            leader_commit: Index::new(5),
            read_round: 0,
        }),
    );

    assert_eq!(node.commit_index(), Index::new(3));
}

#[test]
fn election_reason_names_are_fixed() {
    assert_eq!(ElectionReason::Timeout.as_str(), "election timeout");
    assert_eq!(ElectionReason::TimeoutNow.as_str(), "timeout-now");
}

fn append_from_leader(term: Term) -> RaftMsg {
    RaftMsg::Append(AppendReq {
        term,
        leader: NodeId::new(2),
        prev_log_index: Index::new(0),
        prev_log_term: Term::new(0),
        entries: Vec::new(),
        leader_commit: Index::new(0),
        read_round: 0,
    })
}

fn pre_vote_req(term: u64) -> VoteReq {
    VoteReq {
        term: Term::new(term),
        candidate: NodeId::new(2),
        last_log_index: Index::new(0),
        last_log_term: Term::new(0),
        pre_vote: true,
        leader_transfer: false,
    }
}

fn first_vote_resp(node: &mut RaftNode) -> VoteResp {
    node.take_outgoing()
        .into_iter()
        .find_map(|o| match o.msg {
            RaftMsg::VoteResp(r) => Some(r),
            _ => None,
        })
        .expect("a vote reply")
}

#[test]
fn pre_vote_changes_no_state() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.set_pre_vote(true);

    node.handle(NodeId::new(2), RaftMsg::Vote(pre_vote_req(5)));

    let resp = first_vote_resp(&mut node);
    assert!(resp.granted);
    assert!(resp.pre_vote);
    assert_eq!(node.current_term(), Term::new(0));
    assert_eq!(node.voted_for, None);
    assert_eq!(node.role(), Role::Follower);
}

#[test]
fn fresh_lease_refuses_pre_vote_and_vote() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.set_pre_vote(true);
    node.handle(NodeId::new(0), append_from_leader(Term::new(1)));
    node.take_outgoing();
    node.tick();

    node.handle(NodeId::new(2), RaftMsg::Vote(pre_vote_req(9)));
    let resp = first_vote_resp(&mut node);
    assert!(!resp.granted);
    assert!(resp.pre_vote);

    let mut real = pre_vote_req(9);
    real.pre_vote = false;
    node.handle(NodeId::new(2), RaftMsg::Vote(real.clone()));
    let resp = first_vote_resp(&mut node);
    assert!(!resp.granted);
    assert_eq!(node.current_term(), Term::new(1));

    real.leader_transfer = true;
    node.handle(NodeId::new(2), RaftMsg::Vote(real));
    let resp = first_vote_resp(&mut node);
    assert!(resp.granted);
    assert_eq!(node.current_term(), Term::new(9));
}

#[test]
fn pre_vote_off_keeps_the_plain_election() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    for _ in 0..55 {
        node.tick();
    }
    assert_eq!(node.role(), Role::Candidate);
    assert_eq!(node.current_term(), Term::new(1));
}

#[test]
fn pre_vote_on_asks_first_and_keeps_the_term() {
    let membership = auto_membership(3);
    let mut node = RaftNode::new(NodeId::new(1), &membership);
    node.set_pre_vote(true);
    for _ in 0..55 {
        node.tick();
    }
    assert_eq!(node.role(), Role::Follower);
    assert_eq!(node.current_term(), Term::new(0));
    let sent: Vec<_> = node.take_outgoing();
    assert!(sent
        .iter()
        .all(|o| matches!(&o.msg, RaftMsg::Vote(v) if v.pre_vote && v.term == Term::new(1))));
    assert_eq!(sent.len(), 2);
    node.handle(
        NodeId::new(0),
        RaftMsg::VoteResp(VoteResp {
            term: Term::new(1),
            granted: true,
            pre_vote: true,
        }),
    );
    assert_eq!(node.role(), Role::Candidate);
    assert_eq!(node.current_term(), Term::new(1));
}
