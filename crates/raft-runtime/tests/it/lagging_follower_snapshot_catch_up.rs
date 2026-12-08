//! A follower that lags behind a compacted log must catch up through
//! `InstallSnapshot` also when the snapshot is larger than the 2 MiB default
//! body limit of the axum `Json` extractor.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use raft_runtime::{HostConfig, Index, NodeId};

use crate::support::cluster::{await_leader, bind, cluster, leader_base, leader_wait_budget};
use crate::support::log_capture::{capture, captured};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lagging_follower_catches_up_through_a_large_snapshot() {
    capture();
    let nodes = cluster(3).await;
    let leader = await_leader(&nodes).await.expect("a leader is elected");
    let base = leader_base(&nodes[leader].host).await;
    let offline = (0..nodes.len()).find(|index| *index != leader).unwrap();
    let live = (0..nodes.len())
        .find(|index| *index != leader && *index != offline)
        .unwrap();
    for node in &nodes {
        node.sm
            .snapshot_bytes
            .store(3 * 1024 * 1024, Ordering::Release);
    }

    // Point the leader at a closed port for the offline voter, so that every
    // send to it fails at once and the voter lags behind the compacted log.
    let (listener, closed_url) = bind().await;
    drop(listener);
    nodes[leader]
        .host
        .upsert_peer(NodeId::new(offline as u64), closed_url)
        .await;

    // Three compaction rounds. Each one sends a 3 MiB snapshot to the live
    // voter, which is the quorum with the leader.
    for round in 1_u64..=3 {
        for value in 0_u8..8 {
            nodes[leader].host.propose([value].to_vec()).await.unwrap();
        }
        let target = leader_commit(&nodes[leader].host).await;
        let apply_deadline = Instant::now() + Duration::from_secs(10);
        while nodes[live].sm.applied.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < apply_deadline,
                "the live voter did not apply index {target}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if round == 1 {
            assert!(
                nodes[offline].sm.applied.load(Ordering::Acquire) < base + 8,
                "the offline voter must lag behind the compacted log"
            );
        }
        let compaction = tokio::time::timeout(
            Duration::from_secs(20),
            nodes[leader]
                .host
                .snapshot_and_compact_through_quorum_outcome(Index::new(target)),
        )
        .await;
        match compaction {
            Ok(Ok(outcome)) => assert_eq!(outcome.snapshot_index, Index::new(target)),
            other => panic!(
                "compaction round {round} to index {target} did not finish: {:?}; log:\n{}",
                other.map(|result| result.map(|outcome| outcome.snapshot_index)),
                captured()
            ),
        }
    }

    // Restore the real address. The leader must now catch the voter up with
    // the compacted snapshot.
    nodes[leader]
        .host
        .upsert_peer(NodeId::new(offline as u64), nodes[offline].url.clone())
        .await;
    let target = nodes[leader].host.status().await.snapshot_index;
    let tick = HostConfig::default().tick();
    let election_ticks = leader_wait_budget(tick, nodes.len()).max_election_ticks;
    let budget = tick * u32::try_from(10 * election_ticks).unwrap();
    let deadline = Instant::now() + budget;
    loop {
        let status = nodes[offline].host.status().await;
        if status.snapshot_index >= target && status.commit_index >= target {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the lagging voter did not reach snapshot index {target} within {budget:?} (snapshot_index={}, commit_index={}); log:\n{}",
            status.snapshot_index,
            status.commit_index,
            captured()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The leader `commit_index` after it applied everything it committed.
async fn leader_commit(host: &raft_runtime::RaftHost) -> u64 {
    host.status().await.commit_index
}
