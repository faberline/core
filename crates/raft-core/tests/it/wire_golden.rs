//! Golden bytes for raft-core's serialized and persisted shapes.
//!
//! Every expected value is a literal captured from the pre-P2 code. The
//! newtype-id and private-field changes must leave each one byte-identical.

use std::collections::BTreeMap;
use std::fmt::Debug;

use raft_core::{
    AppendReq, AppendResp, ConfState, EntryKind, Index, InstallSnapshotReq, InstallSnapshotResp,
    Membership, NodeId, PersistedState, PromotionRefused, RaftEntry, Term, TimeoutNowReq,
    TransferRefused, VoteReq, VoteResp,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

fn membership() -> Membership {
    Membership::new(
        vec![NodeId::new(1), NodeId::new(2), NodeId::new(3)],
        vec![NodeId::new(4)],
    )
}

fn joint_conf() -> ConfState {
    ConfState {
        membership: membership(),
        outgoing: Some(vec![NodeId::new(1), NodeId::new(2)]),
        generation: 7,
    }
}

fn entry(index: u64, kind: EntryKind, command: Vec<u8>) -> RaftEntry {
    RaftEntry {
        term: Term::new(2),
        index: Index::new(index),
        command,
        kind,
    }
}

/// Encode gives `json`, and decoding `json` gives a value whose `Debug`
/// (and re-encoding) matches the original.
fn pin_json<T: Serialize + DeserializeOwned + Debug>(value: &T, json: &str) {
    assert_eq!(serde_json::to_string(value).unwrap(), json);
    let decoded: T = serde_json::from_str(json).unwrap();
    assert_eq!(format!("{decoded:?}"), format!("{value:?}"));
    assert_eq!(serde_json::to_string(&decoded).unwrap(), json);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

#[test]
fn membership_and_conf_state_json_are_pinned() {
    pin_json(&membership(), r#"{"voters":[1,2,3],"learners":[4]}"#);
    assert_eq!(
        serde_json::from_str::<Membership>(r#"{"voters":[1,2,3],"learners":[4]}"#).unwrap(),
        membership()
    );
    pin_json(
        &joint_conf(),
        r#"{"membership":{"voters":[1,2,3],"learners":[4]},"outgoing":[1,2],"generation":7}"#,
    );
    assert_eq!(
        serde_json::from_str::<ConfState>(
            r#"{"membership":{"voters":[1,2,3],"learners":[4]},"outgoing":[1,2],"generation":7}"#
        )
        .unwrap(),
        joint_conf()
    );
}

#[test]
fn raft_entry_and_persisted_state_json_are_pinned() {
    let command = entry(5, EntryKind::Command, vec![1, 2, 255]);
    pin_json(
        &command,
        r#"{"term":2,"index":5,"command":[1,2,255],"kind":"Command"}"#,
    );
    let state = PersistedState {
        term: Term::new(3),
        voted_for: Some(NodeId::new(2)),
        log: vec![
            entry(5, EntryKind::Command, vec![9]),
            entry(6, EntryKind::Config, joint_conf().encode()),
        ],
        commit_index: Index::new(5),
        snapshot_index: Index::new(4),
        snapshot_term: Term::new(1),
        snapshot: vec![7, 8],
        conf: Some(joint_conf()),
    };
    let json = concat!(
        r#"{"term":3,"voted_for":2,"log":[{"term":2,"index":5,"command":[9],"kind":"Command"},"#,
        r#"{"term":2,"index":6,"command":[7,0,0,0,0,0,0,0,3,0,0,0,0,0,0,0,1,0,0,0,0,0,0,0,2,0,0,0,0,0,0,0,3,0,0,0,0,0,0,0,1,0,0,0,0,0,0,0,4,0,0,0,0,0,0,0,2,0,0,0,0,0,0,0,1,0,0,0,0,0,0,0,2,0,0,0,0,0,0,0],"kind":"Config"}],"#,
        r#""commit_index":5,"snapshot_index":4,"snapshot_term":1,"snapshot":[7,8],"#,
        r#""conf":{"membership":{"voters":[1,2,3],"learners":[4]},"outgoing":[1,2],"generation":7}}"#,
    );
    pin_json(&state, json);
    assert_eq!(serde_json::from_str::<PersistedState>(json).unwrap(), state);
}

#[test]
fn raft_messages_json_are_pinned() {
    pin_json(
        &VoteReq {
            term: Term::new(3),
            candidate: NodeId::new(1),
            last_log_index: Index::new(9),
            last_log_term: Term::new(2),
            pre_vote: false,
            leader_transfer: false,
        },
        r#"{"term":3,"candidate":1,"last_log_index":9,"last_log_term":2}"#,
    );
    pin_json(
        &VoteResp {
            term: Term::new(3),
            granted: true,
            pre_vote: false,
        },
        r#"{"term":3,"granted":true}"#,
    );
    pin_json(
        &AppendReq {
            term: Term::new(3),
            leader: NodeId::new(1),
            prev_log_index: Index::new(4),
            prev_log_term: Term::new(2),
            entries: vec![entry(5, EntryKind::Command, vec![6])],
            leader_commit: Index::new(4),
            read_round: 0,
        },
        r#"{"term":3,"leader":1,"prev_log_index":4,"prev_log_term":2,"entries":[{"term":2,"index":5,"command":[6],"kind":"Command"}],"leader_commit":4}"#,
    );
    pin_json(
        &AppendResp {
            term: Term::new(3),
            success: false,
            match_index: Index::new(4),
            read_round: 0,
        },
        r#"{"term":3,"success":false,"match_index":4}"#,
    );
    pin_json(
        &InstallSnapshotReq {
            term: Term::new(3),
            leader: NodeId::new(1),
            snapshot_index: Index::new(8),
            snapshot_term: Term::new(2),
            data: vec![1, 2],
        },
        r#"{"term":3,"leader":1,"snapshot_index":8,"snapshot_term":2,"data":[1,2]}"#,
    );
    pin_json(
        &InstallSnapshotResp {
            term: Term::new(3),
            accepted: true,
            snapshot_index: Index::new(8),
        },
        r#"{"term":3,"accepted":true,"snapshot_index":8}"#,
    );
    pin_json(
        &TimeoutNowReq {
            term: Term::new(3),
            leader: NodeId::new(1),
        },
        r#"{"term":3,"leader":1}"#,
    );
}

#[test]
fn refusals_and_node_keyed_maps_json_are_pinned() {
    pin_json(
        &TransferRefused::NotCaughtUp {
            target: NodeId::new(2),
            matched: Index::new(4),
            last_index: Index::new(9),
        },
        r#"{"NotCaughtUp":{"target":2,"matched":4,"last_index":9}}"#,
    );
    pin_json(
        &PromotionRefused::NotCaughtUp {
            matched: Index::new(4),
            target: Index::new(9),
        },
        r#"{"NotCaughtUp":{"matched":4,"target":9}}"#,
    );
    let keyed: BTreeMap<NodeId, u64> = [(NodeId::new(1), 5), (NodeId::new(22), 6)]
        .into_iter()
        .collect();
    assert_eq!(serde_json::to_string(&keyed).unwrap(), r#"{"1":5,"22":6}"#);
    assert_eq!(
        serde_json::from_str::<BTreeMap<NodeId, u64>>(r#"{"1":5,"22":6}"#).unwrap(),
        keyed
    );
}

#[test]
fn conf_state_binary_encoding_is_pinned() {
    let bytes = concat!(
        "0700000000000000",
        "0300000000000000",
        "0100000000000000",
        "0200000000000000",
        "0300000000000000",
        "0100000000000000",
        "0400000000000000",
        "0200000000000000",
        "0100000000000000",
        "0200000000000000",
    );
    assert_eq!(hex(&joint_conf().encode()), bytes);
    assert_eq!(ConfState::decode(&unhex(bytes)), Some(joint_conf()));
}

#[test]
fn debug_output_is_pinned() {
    assert_eq!(
        format!("{:?}", membership()),
        "Membership { voters: [1, 2, 3], learners: [4] }"
    );
    assert_eq!(
        format!(
            "{:?}",
            TransferRefused::NotCaughtUp {
                target: NodeId::new(2),
                matched: Index::new(4),
                last_index: Index::new(9),
            }
        ),
        "NotCaughtUp { target: 2, matched: 4, last_index: 9 }"
    );
}

#[test]
fn noop_entry_json_is_pinned() {
    pin_json(
        &entry(8, EntryKind::Noop, vec![]),
        r#"{"term":2,"index":8,"command":[],"kind":"Noop"}"#,
    );
    // Old encodings still decode: an explicit Command kind and a missing kind.
    let explicit: RaftEntry =
        serde_json::from_str(r#"{"term":2,"index":5,"command":[1],"kind":"Command"}"#).unwrap();
    assert_eq!(explicit.kind, EntryKind::Command);
    let missing: RaftEntry = serde_json::from_str(r#"{"term":2,"index":5,"command":[1]}"#).unwrap();
    assert_eq!(missing.kind, EntryKind::Command);
}

#[test]
fn read_round_wire_is_pinned_and_old_encodings_decode() {
    pin_json(
        &AppendReq {
            term: Term::new(3),
            leader: NodeId::new(1),
            prev_log_index: Index::new(4),
            prev_log_term: Term::new(2),
            entries: vec![entry(5, EntryKind::Command, vec![6])],
            leader_commit: Index::new(4),
            read_round: 7,
        },
        r#"{"term":3,"leader":1,"prev_log_index":4,"prev_log_term":2,"entries":[{"term":2,"index":5,"command":[6],"kind":"Command"}],"leader_commit":4,"read_round":7}"#,
    );
    pin_json(
        &AppendResp {
            term: Term::new(3),
            success: false,
            match_index: Index::new(4),
            read_round: 7,
        },
        r#"{"term":3,"success":false,"match_index":4,"read_round":7}"#,
    );
    let old_req: AppendReq = serde_json::from_str(
        r#"{"term":3,"leader":1,"prev_log_index":4,"prev_log_term":2,"entries":[{"term":2,"index":5,"command":[6],"kind":"Command"}],"leader_commit":4}"#,
    )
    .unwrap();
    assert_eq!(old_req.read_round, 0);
    let old_resp: AppendResp =
        serde_json::from_str(r#"{"term":3,"success":false,"match_index":4}"#).unwrap();
    assert_eq!(old_resp.read_round, 0);
}

#[test]
fn vote_flags_are_pinned_and_old_json_still_decodes() {
    pin_json(
        &VoteReq {
            term: Term::new(3),
            candidate: NodeId::new(1),
            last_log_index: Index::new(9),
            last_log_term: Term::new(2),
            pre_vote: true,
            leader_transfer: false,
        },
        r#"{"term":3,"candidate":1,"last_log_index":9,"last_log_term":2,"pre_vote":true}"#,
    );
    pin_json(
        &VoteReq {
            term: Term::new(3),
            candidate: NodeId::new(1),
            last_log_index: Index::new(9),
            last_log_term: Term::new(2),
            pre_vote: false,
            leader_transfer: true,
        },
        r#"{"term":3,"candidate":1,"last_log_index":9,"last_log_term":2,"leader_transfer":true}"#,
    );
    pin_json(
        &VoteResp {
            term: Term::new(3),
            granted: true,
            pre_vote: true,
        },
        r#"{"term":3,"granted":true,"pre_vote":true}"#,
    );
    let old: VoteReq =
        serde_json::from_str(r#"{"term":3,"candidate":1,"last_log_index":9,"last_log_term":2}"#)
            .unwrap();
    assert!(!old.pre_vote);
    assert!(!old.leader_transfer);
}
