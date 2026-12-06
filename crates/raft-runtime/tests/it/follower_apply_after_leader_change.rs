//! Forwarded writes keep completing across repeated leader changes (#756).
//!
//! A follower forwards each write to the leader and then waits until its own
//! applied index reaches the returned index. After a leader change, the old
//! leader (now a follower) must still apply. This row moves leadership four
//! times while three writers run, one per node, and asserts that no write
//! fails with `follower apply timeout` and that every node catches up.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use raft_runtime::{NodeId, TransferRefused};

use crate::support::cluster;
use cluster::{await_leader, cluster, Node};

/// One line per node: what each one believes when the row fails.
async fn describe_nodes(nodes: &[Node]) -> String {
    let mut out = String::new();
    for (i, n) in nodes.iter().enumerate() {
        let s = n.host.status().await;
        out.push_str(&format!(
            "node {i}: role={} term={} commit_index={} last_index={} applied_index={} \
             durability_error={:?}\n",
            s.role, s.term, s.commit_index, s.last_index, s.applied_index, s.durability_error,
        ));
    }
    out
}

async fn current_leader(nodes: &[Node]) -> usize {
    for (i, n) in nodes.iter().enumerate() {
        if n.host.is_leader().await {
            return i;
        }
    }
    panic!("no node reports itself as leader");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_writes_complete_across_repeated_leader_changes() {
    let nodes = cluster(3).await;
    let leader = await_leader(&nodes)
        .await
        .expect("a three-voter cluster elects a leader");

    for i in 0..5u8 {
        nodes[leader]
            .host
            .propose(vec![i])
            .await
            .expect("the leader accepts a proposal");
    }

    // One writer per node. Each writer forwards through its own host, so a
    // follower that does not apply after a leader change shows up as an error.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut writers = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let host = node.host.clone();
        let stop = stop.clone();
        let errors = errors.clone();
        writers.push(tokio::spawn(async move {
            let mut n: u64 = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Err(e) = host.propose(vec![(n % 251) as u8]).await {
                    errors.lock().unwrap().push(format!("writer {i}: {e:?}"));
                }
                n += 1;
            }
        }));
    }

    // Four handoffs, each to the next node in turn, while the writers run.
    for _ in 0..4 {
        let old = current_leader(&nodes).await;
        let target = (old + 1) % nodes.len();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match nodes[old]
                .host
                .transfer_leadership(NodeId::new(target as u64))
                .await
            {
                Ok(()) => break,
                Err(TransferRefused::NotCaughtUp { .. }) => {
                    assert!(
                        Instant::now() < deadline,
                        "the leader never recorded node {target} as caught up\n{}",
                        describe_nodes(&nodes).await
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(other) => panic!(
                    "a leader handing off to a caught-up voter must accept; got {other:?}\n{}",
                    describe_nodes(&nodes).await
                ),
            }
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while !nodes[target].host.is_leader().await {
            assert!(
                Instant::now() < deadline,
                "leadership never arrived at node {target}\n{}",
                describe_nodes(&nodes).await
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for w in writers {
        w.await.expect("a writer task does not panic");
    }

    // Every node must reach the same commit index and apply all of it.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let statuses: Vec<_> = {
            let mut v = Vec::new();
            for n in &nodes {
                v.push(n.host.status().await);
            }
            v
        };
        let commit = statuses[0].commit_index;
        let converged = statuses
            .iter()
            .all(|s| s.commit_index == commit && s.applied_index == commit);
        if converged {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the nodes did not converge on one commit index and apply it all\n{}",
            describe_nodes(&nodes).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let errors = errors.lock().unwrap().clone();
    let timeouts: Vec<&String> = errors
        .iter()
        .filter(|e| e.contains("follower apply timeout"))
        .collect();
    assert!(
        timeouts.is_empty(),
        "a forwarded write timed out waiting for its follower to apply\n\
         timeouts: {timeouts:#?}\nall write errors: {errors:#?}\n{}",
        describe_nodes(&nodes).await
    );
}
