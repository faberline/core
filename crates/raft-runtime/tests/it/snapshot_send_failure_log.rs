//! A failed `InstallSnapshot` send from the leader logs one `warn` line with
//! the peer, the snapshot index, the error and a running failure total.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use raft_runtime::{Index, NodeId};

use crate::support::cluster::{await_leader, bind, cluster, leader_base};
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

    // Blackhole the offline voter while the values are proposed, so that it
    // lags behind the log that the leader later compacts.
    let (listener, blackhole_url) = bind().await;
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_in_task = Arc::clone(&accepted);
    let blackhole = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            accepted_in_task.fetch_add(1, Ordering::AcqRel);
            tokio::spawn(async move {
                let _stream = stream;
                std::future::pending::<()>().await;
            });
        }
    });
    nodes[leader]
        .host
        .upsert_peer(NodeId::new(offline as u64), blackhole_url)
        .await;

    // Wait until the leader really talks to the blackhole, so that the switch
    // is in force before the first proposal.
    let switch_deadline = Instant::now() + Duration::from_secs(10);
    while accepted.load(Ordering::Acquire) == 0 {
        assert!(
            Instant::now() < switch_deadline,
            "the leader never used the blackhole address"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    for value in 1_u8..=8 {
        nodes[leader].host.propose(vec![value]).await.unwrap();
    }
    let live = (0..nodes.len())
        .find(|index| *index != leader && *index != offline)
        .unwrap();
    while nodes[live].sm.applied.load(Ordering::Acquire) < base + 8 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        nodes[offline].sm.applied.load(Ordering::Acquire) < base + 8,
        "the offline voter must lag behind the compacted log"
    );
    nodes[leader]
        .host
        .snapshot_and_compact_through_quorum_outcome(Index::new(base + 8))
        .await
        .unwrap();

    // Restore the real address only after the compaction. The leader must now
    // send `InstallSnapshot` to the offline voter, which answers with an error.
    nodes[leader]
        .host
        .upsert_peer(NodeId::new(offline as u64), nodes[offline].url.clone())
        .await;

    let peer = format!("peer={offline}");
    let snapshot_index = format!("snapshot_index={}", base + 8);
    let deadline = Instant::now() + Duration::from_secs(10);
    let needles = [
        "raft: snapshot send failed",
        peer.as_str(),
        snapshot_index.as_str(),
        "failures_total=",
        "error=",
        "invalid capable snapshot reply",
    ];
    loop {
        // The log buffer is shared by every test of this binary. Look for one
        // line that holds every needle, so that the failure lines of another
        // test do not count.
        let log = captured();
        if log
            .lines()
            .any(|line| needles.iter().all(|needle| line.contains(needle)))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no snapshot send failure line with {needles:?} within 10 s; log:\n{log}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    blackhole.abort();
}
