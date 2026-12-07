//! Group commit of proposals (faberline/core#738).
//!
//! Before the change, every proposal held the node lock across its own
//! `save` (fsync). Concurrent proposals then queued saves in front of the tick
//! task and of `flush`, so a leader went silent for more than one election
//! timeout under load. These tests use a store whose `save` sleeps, so the
//! queueing becomes visible.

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

/// A real store whose `save` sleeps, and which records each save.
struct SlowStore {
    inner: RaftStore,
    delay_ms: AtomicU64,
    saves: AtomicU64,
    /// Set once the host exists, so `save` can check the node lock.
    shared: std::sync::OnceLock<Arc<Shared>>,
    /// True when some save ran while the node lock was free.
    lock_free_during_save: AtomicBool,
}

impl RaftStorage for SlowStore {
    fn load(&self) -> std::io::Result<Option<PersistedState>> {
        RaftStorage::load(&self.inner)
    }

    fn save(&self, state: &PersistedStateRef<'_>) -> std::io::Result<()> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        if let Some(shared) = self.shared.get() {
            if shared.node.try_lock().is_ok() {
                self.lock_free_during_save.store(true, Ordering::SeqCst);
            }
        }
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

/// A single-voter host that is leader, over a store whose save sleeps 20 ms.
async fn slow_leader() -> (Arc<RaftHost>, Arc<SlowStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let inner = RaftStore::open(
        dir.path().to_str().unwrap(),
        NodeId::new(0),
        FsyncPolicy::Os,
    )
    .unwrap();
    let slow = Arc::new(SlowStore {
        inner,
        delay_ms: AtomicU64::new(0),
        saves: AtomicU64::new(0),
        shared: std::sync::OnceLock::new(),
        lock_free_during_save: AtomicBool::new(false),
    });
    let host = RaftHost::spawn_with_ports(
        NodeId::new(0),
        GroupId::new(LEGACY_GROUP_ID),
        Membership::new(vec![NodeId::new(0)], vec![]),
        HashMap::new(),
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
    );
    let host = Arc::new(host);
    assert!(slow.shared.set(host.shared.clone()).is_ok());
    {
        let mut node = host.shared.node.lock().await;
        for _ in 0..raft_core::ELECTION_TIMEOUT_FLOOR_TICKS {
            node.tick();
        }
    }
    // Let the first tick persist the fresh leader before the save delay starts.
    tokio::time::sleep(Duration::from_millis(100)).await;
    slow.delay_ms.store(20, Ordering::SeqCst);
    (host, slow, dir)
}

/// `ordered_apply.rs` saves once for each applied entry. Group commit batches
/// only the proposal saves, so the applier saves stay one per entry (#738).
const APPLIER_SAVES: u64 = 64;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_proposals_share_few_saves() {
    let (host, slow, _dir) = slow_leader().await;
    let base = host.shared.node.lock().await.last_index().get();
    let before = slow.saves.load(Ordering::SeqCst);
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..64u8 {
        let host = host.clone();
        tasks.spawn(async move { host.propose(vec![i]).await });
    }
    let mut indices = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        indices.push(joined.unwrap().unwrap().get());
    }
    indices.sort_unstable();
    assert_eq!(indices, (base + 1..=base + 64).collect::<Vec<u64>>());
    let saves = slow.saves.load(Ordering::SeqCst) - before;
    assert!(
        saves <= APPLIER_SAVES + 16,
        "64 concurrent proposals made {saves} saves; the proposal path must add at most 16 on top of the {APPLIER_SAVES} applier saves"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_lock_wait_stays_short_during_a_proposal_burst() {
    let (host, _slow, _dir) = slow_leader().await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..64u8 {
        let host = host.clone();
        tasks.spawn(async move { host.propose(vec![i]).await });
    }
    let shared = host.shared.clone();
    let probe = tokio::spawn(async move {
        let mut max = Duration::ZERO;
        for _ in 0..60 {
            let start = Instant::now();
            drop(shared.node.lock().await);
            max = max.max(start.elapsed());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        max
    });
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap().unwrap();
    }
    let max = probe.await.unwrap();
    assert!(
        max < Duration::from_millis(400),
        "the tick task waited {max:?} for the node lock during a burst of 64 proposals"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_save_holds_the_node_lock() {
    let (host, slow, _dir) = slow_leader().await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..16u8 {
        let host = host.clone();
        tasks.spawn(async move { host.propose(vec![i]).await });
    }
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap().unwrap();
    }
    assert!(
        !slow.lock_free_during_save.load(Ordering::SeqCst),
        "a save ran without the node lock; an entry could ship before it is durable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_saves_and_tick_lock_waits_are_counted() {
    let (host, slow, _dir) = slow_leader().await;
    slow.delay_ms.store(150, Ordering::SeqCst);
    let proposer = host.clone();
    let task = tokio::spawn(async move { proposer.propose(vec![1]).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        host.shared.slow_saves.load(Ordering::SeqCst) >= 1,
        "a 150 ms save was not counted as a slow save"
    );
    assert!(
        host.shared.tick_lock_waits.load(Ordering::SeqCst) >= 1,
        "the tick task waited behind a 150 ms save but no tick lock wait was counted"
    );
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_host_counts_no_slow_save_and_no_tick_wait() {
    let (host, slow, _dir) = slow_leader().await;
    slow.delay_ms.store(0, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        host.shared.slow_saves.load(Ordering::SeqCst),
        0,
        "an idle host with fast saves counted a slow save"
    );
    assert_eq!(
        host.shared.tick_lock_waits.load(Ordering::SeqCst),
        0,
        "an idle host counted a tick lock wait"
    );
}
