//! A three-voter cluster writes the election log lines at `info`, under the
//! `raft_runtime::election` target, when it elects its first leader.

use crate::support::cluster::{await_leader, cluster};
use crate::support::log_capture::{capture, captured};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forced_election_logs_start_vote_and_leader_lines() {
    capture();
    let nodes = cluster(3).await;
    await_leader(&nodes).await.expect("a leader is elected");
    let log = captured();
    eprintln!("{log}");
    for needle in [
        "raft: election started",
        "old_term=0",
        "new_term=1",
        "raft: vote answered",
        "granted=true",
        "raft: vote result received",
        "raft: leader changed",
        "new_leader=Some(",
        "reason=\"election timeout\"",
        "ticks_since_leader_message=",
        "ms_since_leader_message=",
    ] {
        assert!(log.contains(needle), "missing {needle:?} in:\n{log}");
    }
    assert!(
        !log.contains("election timeout or timeout-now"),
        "the old merged reason is still logged in:\n{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lines_follow_the_raft_runtime_election_target() {
    capture();
    let nodes = cluster(3).await;
    await_leader(&nodes).await.expect("a leader is elected");
    let log = captured();
    let messages = [
        "raft: election started",
        "raft: vote answered",
        "raft: vote result received",
        "raft: term changed",
        "raft: leader changed",
    ];
    let election: Vec<&str> = log
        .lines()
        .filter(|line| messages.iter().any(|m| line.contains(m)))
        .collect();
    assert!(!election.is_empty(), "no election lines in:\n{log}");
    for line in election {
        assert!(line.contains("raft_runtime::election"), "{line}");
    }
}
