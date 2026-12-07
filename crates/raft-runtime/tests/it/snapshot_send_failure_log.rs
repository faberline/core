//! A failed `InstallSnapshot` send from the leader logs one `warn` line with
//! the peer, the snapshot index, the error and a running failure total.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use raft_runtime::Index;

use crate::support::cluster::{await_leader, cluster, leader_base};
use crate::support::log_capture::{capture, captured};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_install_snapshot_logs_peer_index_error_and_total() {
    capture();
    let nodes = cluster(3).await;
    let leader = await_leader(&nodes).await.expect("a leader is elected");
    let base = leader_base(&nodes[leader].host).await;
    let offline = (0..nodes.len()).find(|index| *index != leader).unwrap();
    nodes[offline]
        .sm
        .snapshot_capable
        .store(false, Ordering::Release);
    for value in 1_u8..=8 {
        nodes[leader].host.propose(vec![value]).await.unwrap();
    }
    let live = (0..nodes.len())
        .find(|index| *index != leader && *index != offline)
        .unwrap();
    while nodes[live].sm.applied.load(Ordering::Acquire) < base + 8 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    nodes[leader]
        .host
        .snapshot_and_compact_through_quorum_outcome(Index::new(base + 8))
        .await
        .unwrap();

    let peer = format!("peer={offline}");
    let snapshot_index = format!("snapshot_index={}", base + 8);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = captured();
        if log.contains("raft: snapshot send failed") {
            for needle in [
                "raft: snapshot send failed",
                peer.as_str(),
                snapshot_index.as_str(),
                "failures_total=",
                "error=",
            ] {
                assert!(log.contains(needle), "missing {needle:?} in:\n{log}");
            }
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no snapshot send failure line within 10 s; log:\n{log}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healthy_snapshot_send_logs_no_failure_line() {
    capture();
    let nodes = cluster(3).await;
    let leader = await_leader(&nodes).await.expect("a leader is elected");
    let base = leader_base(&nodes[leader].host).await;
    for value in 1_u8..=8 {
        nodes[leader].host.propose(vec![value]).await.unwrap();
    }
    let live = (0..nodes.len()).find(|index| *index != leader).unwrap();
    while nodes[live].sm.applied.load(Ordering::Acquire) < base + 8 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let before = captured().len();
    nodes[leader]
        .host
        .snapshot_and_compact_through_outcome(Index::new(base + 8))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let log = captured();
    assert!(
        !log[before..].contains("raft: snapshot send failed"),
        "unexpected snapshot send failure in:\n{}",
        &log[before..]
    );
}
