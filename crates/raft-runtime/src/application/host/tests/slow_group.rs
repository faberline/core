//! A live leader under slow saves (faberline/core#773).
//!
//! The 3-node group below serves real HTTP peers. Each store's `save` sleeps,
//! as an fsync does on a slow disk. Under 64 concurrent proposals the leader
//! must keep its term. No follower may start an election.

use super::*;
use crate::domain::LEGACY_GROUP_ID;
use crate::infrastructure::HttpPeerClient;
use crate::{FsyncPolicy, RaftStore};
use raft_core::{PersistedState, PersistedStateRef, PinnedCommand, Term};
use std::io::{Read, Write};

/// A state machine that only records the applied index.
struct Counter {
    applied: AtomicU64,
}

impl RaftStateMachine for Counter {
    fn apply(&self, index: Index, _command: &[u8]) -> Result<(), StateMachineError> {
        self.applied.store(index.get(), Ordering::SeqCst);
        Ok(())
    }
    fn snapshot(&self, _writer: &mut dyn Write) -> Result<(), StateMachineError> {
        Ok(())
    }
    fn restore(&self, _reader: &mut dyn Read) -> Result<(), StateMachineError> {
        Ok(())
    }
    fn applied_index(&self) -> Index {
        Index::new(self.applied.load(Ordering::SeqCst))
    }
}

/// A real store whose `save` sleeps, and which counts each save.
struct SlowStore {
    inner: RaftStore,
    delay_ms: AtomicU64,
    saves: AtomicU64,
}

impl RaftStorage for SlowStore {
    fn load(&self) -> std::io::Result<Option<PersistedState>> {
        RaftStorage::load(&self.inner)
    }

    fn save(&self, state: &PersistedStateRef<'_>) -> std::io::Result<()> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst)));
        RaftStorage::save(&self.inner, state)
    }

    fn pin_committed_command(
        &self,
        index: Index,
        term: Term,
    ) -> std::io::Result<Box<dyn PinnedCommand>> {
        RaftStorage::pin_committed_command(&self.inner, index, term)
    }
}

/// Gives the host an owned storage handle while the test keeps the counters.
struct SharedSlow(Arc<SlowStore>);

impl RaftStorage for SharedSlow {
    fn load(&self) -> std::io::Result<Option<PersistedState>> {
        RaftStorage::load(self.0.as_ref())
    }

    fn save(&self, state: &PersistedStateRef<'_>) -> std::io::Result<()> {
        RaftStorage::save(self.0.as_ref(), state)
    }

    fn pin_committed_command(
        &self,
        index: Index,
        term: Term,
    ) -> std::io::Result<Box<dyn PinnedCommand>> {
        RaftStorage::pin_committed_command(self.0.as_ref(), index, term)
    }
}

/// A 3-node group. Each store's save sleeps 20 ms once a leader exists.
struct Group {
    hosts: Vec<Arc<RaftHost>>,
    stores: Vec<Arc<SlowStore>>,
    _dirs: Vec<tempfile::TempDir>,
    _serve: Vec<tokio::task::JoinHandle<()>>,
}

async fn slow_group() -> Group {
    let mut listeners = Vec::new();
    let mut urls: Vec<(NodeId, String)> = Vec::new();
    for idx in 0..3u64 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        urls.push((NodeId::new(idx), format!("http://127.0.0.1:{port}")));
        listeners.push(listener);
    }
    let voters: Vec<NodeId> = (0..3).map(NodeId::new).collect();
    let mut group = Group {
        hosts: Vec::new(),
        stores: Vec::new(),
        _dirs: Vec::new(),
        _serve: Vec::new(),
    };
    for (idx, listener) in listeners.into_iter().enumerate() {
        let id = NodeId::new(idx as u64);
        let peers: HashMap<NodeId, String> = urls
            .iter()
            .filter(|(peer, _)| *peer != id)
            .cloned()
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let inner = RaftStore::open(dir.path().to_str().unwrap(), id, FsyncPolicy::Os).unwrap();
        let slow = Arc::new(SlowStore {
            inner,
            delay_ms: AtomicU64::new(0),
            saves: AtomicU64::new(0),
        });
        let host = Arc::new(RaftHost::spawn_with_ports(
            id,
            GroupId::new(LEGACY_GROUP_ID),
            Membership::new(voters.clone(), vec![]),
            peers,
            HostStore {
                storage: Box::new(SharedSlow(slow.clone())),
                path: dir.path().to_path_buf(),
            },
            Arc::new(Counter {
                applied: AtomicU64::new(0),
            }),
            HostConfig::default(),
            |wiring: PeerWiring| {
                Arc::new(HttpPeerClient::connect(
                    wiring.id,
                    wiring.group_id,
                    wiring.peers,
                    None,
                    wiring.rpc_timeout,
                    wiring.propose_timeout,
                    wiring.snapshot_rpc_timeout,
                ))
            },
        ));
        let router = host.router();
        let serve = tokio::spawn(async move {
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    let r = router.clone();
                    tokio::spawn(async move {
                        let _ = transport_h2c::server::serve_connection(stream, r).await;
                    });
                }
            }
        });
        group.hosts.push(host);
        group.stores.push(slow);
        group._dirs.push(dir);
        group._serve.push(serve);
    }
    group
}

/// Waits up to 10 s for exactly one leader, and for its first commit.
async fn ready_leader(group: &Group) -> Arc<RaftHost> {
    let leader = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut leaders = Vec::new();
            for host in &group.hosts {
                if host.is_leader().await {
                    leaders.push(host.clone());
                }
            }
            if leaders.len() == 1 {
                return leaders.remove(0);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a single leader within 10 s");
    tokio::time::timeout(Duration::from_secs(10), async {
        while leader.status().await.commit_index < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the leader commits its first entry within 10 s");
    for store in &group.stores {
        store.delay_ms.store(50, Ordering::SeqCst);
    }
    leader
}

/// The counters of every host, for a failure message.
fn dump_counters(group: &Group) -> String {
    group
        .hosts
        .iter()
        .map(|host| {
            format!(
                "node {}: slow_saves={} tick_lock_waits={} late_ticks={}",
                host.shared.id,
                host.shared.slow_saves.load(Ordering::SeqCst),
                host.shared.tick_lock_waits.load(Ordering::SeqCst),
                host.shared.late_ticks.load(Ordering::SeqCst),
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leader_keeps_leadership_under_64_proposals_with_slow_saves() {
    let group = slow_group().await;
    let leader = ready_leader(&group).await;
    let term = leader.status().await.term;

    let slots = Arc::new(tokio::sync::Semaphore::new(64));
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..256u32 {
        let permit = slots.clone().acquire_owned().await.unwrap();
        let host = leader.clone();
        tasks.spawn(async move {
            let _permit = permit;
            host.propose(vec![i as u8])
                .await
                .map_err(|e| format!("{e:?}"))
        });
    }
    let mut failures = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Err(error) = joined.unwrap() {
            failures.push(error);
        }
    }

    let counters = dump_counters(&group);
    assert!(
        failures.is_empty(),
        "proposal failures: {failures:?}; {counters}"
    );
    let status = leader.status().await;
    assert_eq!(status.term, term, "the leader lost its term; {counters}");
    assert!(
        leader.is_leader().await,
        "the leader lost leadership; {counters}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_slow_group_keeps_its_leader() {
    let group = slow_group().await;
    let leader = ready_leader(&group).await;
    let term = leader.status().await.term;

    tokio::time::sleep(Duration::from_secs(1)).await;

    let counters = dump_counters(&group);
    assert_eq!(
        leader.status().await.term,
        term,
        "an idle leader lost its term; {counters}"
    );
    assert!(
        leader.is_leader().await,
        "an idle leader lost leadership; {counters}"
    );
}
