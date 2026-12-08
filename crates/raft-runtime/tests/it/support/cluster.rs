use raft_core::NodeId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

use raft_core::ELECTION_TIMEOUT_FLOOR_TICKS;
use raft_runtime::{
    FsyncPolicy, HostConfig, Index, Membership, RaftHost, RaftStateMachine, RaftStatus, RaftStore,
    StateMachineError,
};

const MIN_LEADER_POLL: Duration = Duration::from_millis(1);
const MAX_LEADER_POLL: Duration = Duration::from_millis(25);

/// The time limits for one leader-election observation.
///
/// A node with ordinal `node_count - 1` can wait for the election floor plus
/// that ordinal. Two such windows cover an election and its observed result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaderWaitBudget {
    pub max_election_ticks: u64,
    pub wait_budget: Duration,
    pub poll_interval: Duration,
}

/// Derive a leader wait budget from the runtime tick and the cluster size.
///
/// The multiplication is checked so a malformed caller size or tick cannot
/// wrap a short wait into a false timeout.
pub fn leader_wait_budget(tick: Duration, node_count: usize) -> LeaderWaitBudget {
    let max_election_ticks = ELECTION_TIMEOUT_FLOOR_TICKS
        .saturating_add(u64::try_from(node_count.saturating_sub(1)).unwrap_or(u64::MAX));
    let two_election_windows = max_election_ticks.saturating_mul(2);
    let wait_budget = u32::try_from(two_election_windows)
        .ok()
        .and_then(|windows| tick.checked_mul(windows))
        .unwrap_or(Duration::MAX);
    let poll_interval = tick.max(MIN_LEADER_POLL).min(MAX_LEADER_POLL);

    LeaderWaitBudget {
        max_election_ticks,
        wait_budget,
        poll_interval,
    }
}

pub struct TestSm {
    pub applied: AtomicU64,
    pub fail_restore: AtomicBool,
    pub restore_attempts: AtomicU64,
    pub snapshot_capable: AtomicBool,
    pub snapshot_bytes: AtomicUsize,
    pub snapshot_capability_calls: AtomicU64,
    pub drop_capability_after_first_probe: AtomicBool,
}

impl TestSm {
    pub fn new() -> Arc<Self> {
        Arc::new(TestSm {
            applied: AtomicU64::new(0),
            fail_restore: AtomicBool::new(false),
            restore_attempts: AtomicU64::new(0),
            snapshot_capable: AtomicBool::new(true),
            snapshot_bytes: AtomicUsize::new(0),
            snapshot_capability_calls: AtomicU64::new(0),
            drop_capability_after_first_probe: AtomicBool::new(false),
        })
    }
}

impl TestSm {
    fn write_blob(&self, writer: &mut dyn std::io::Write) -> Result<(), StateMachineError> {
        let n = self.snapshot_bytes.load(Ordering::Acquire);
        writer
            .write_all(&Vec::from_iter(std::iter::repeat_n(0xAB_u8, n)))
            .map_err(|e| StateMachineError::other(e.to_string()))
    }
}

fn drain(reader: &mut dyn std::io::Read) -> Result<(), StateMachineError> {
    std::io::copy(reader, &mut std::io::sink())
        .map(|_| ())
        .map_err(|e| StateMachineError::other(e.to_string()))
}

impl RaftStateMachine for TestSm {
    fn snapshot_capability(&self) -> Option<&'static str> {
        let call = self
            .snapshot_capability_calls
            .fetch_add(1, Ordering::AcqRel);
        let disappeared = self
            .drop_capability_after_first_probe
            .load(Ordering::Acquire)
            && call > 0;
        (self.snapshot_capable.load(Ordering::Acquire) && !disappeared)
            .then_some("test-snapshot-v1")
    }

    fn apply(&self, index: Index, _command: &[u8]) -> Result<(), StateMachineError> {
        self.applied.store(index.get(), Ordering::Release);
        Ok(())
    }
    fn snapshot(&self, writer: &mut dyn std::io::Write) -> Result<(), StateMachineError> {
        self.write_blob(writer)
    }
    fn snapshot_at(
        &self,
        _index: Index,
        writer: &mut dyn std::io::Write,
    ) -> Result<(), StateMachineError> {
        self.write_blob(writer)
    }
    fn validate_snapshot(&self, reader: &mut dyn std::io::Read) -> Result<(), StateMachineError> {
        drain(reader)?;
        self.restore_attempts.fetch_add(1, Ordering::Relaxed);
        if self.fail_restore.load(Ordering::Acquire) {
            return Err(StateMachineError::other(
                "injected snapshot validation failure",
            ));
        }
        Ok(())
    }
    fn restore(&self, reader: &mut dyn std::io::Read) -> Result<(), StateMachineError> {
        drain(reader)?;
        if self.fail_restore.load(Ordering::Acquire) {
            return Err(StateMachineError::other(
                "injected snapshot restore failure",
            ));
        }
        Ok(())
    }
    fn applied_index(&self) -> Index {
        Index::new(self.applied.load(Ordering::Acquire))
    }
}

pub async fn bind() -> (TcpListener, String) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    (l, format!("http://127.0.0.1:{port}"))
}

pub fn peers_excluding(me: NodeId, all: &[(NodeId, String)]) -> HashMap<NodeId, String> {
    all.iter()
        .filter(|(id, _)| *id != me)
        .map(|(id, url)| (*id, url.clone()))
        .collect()
}

pub struct Node {
    pub host: Arc<RaftHost>,
    pub sm: Arc<TestSm>,
    pub url: String,
    pub _serve: tokio::task::JoinHandle<()>,
    pub _dir: TempDir,
}

pub async fn cluster(n: u64) -> Vec<Node> {
    cluster_with_config(n, HostConfig::default()).await
}

pub async fn cluster_with_config(n: u64, cfg: HostConfig) -> Vec<Node> {
    let mut listeners = Vec::new();
    let mut all = Vec::new();
    for id in 0..n {
        let (l, url) = bind().await;
        listeners.push(l);
        all.push((NodeId::new(id), url));
    }
    let voters: Vec<NodeId> = (0..n).map(NodeId::new).collect();
    let mut nodes = Vec::new();
    for (idx, listener) in listeners.into_iter().enumerate() {
        let id = NodeId::new(idx as u64);
        let peers = peers_excluding(id, &all);
        let sm = TestSm::new();
        let dir = TempDir::new().unwrap();
        let store = RaftStore::open(dir.path().to_str().unwrap(), id, FsyncPolicy::Os).unwrap();
        let host = Arc::new(RaftHost::spawn(
            id,
            Membership::new(voters.clone(), vec![]),
            peers,
            store,
            sm.clone() as Arc<dyn RaftStateMachine>,
            cfg,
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
        let url = all[idx].1.clone();
        nodes.push(Node {
            host,
            sm,
            url,
            _serve: serve,
            _dir: dir,
        });
    }
    nodes
}

/// `last_index` of a node right after it became leader: 0 when no leader
/// no-op is appended, 1 when it is. Waits up to 10 s for leadership.
pub async fn leader_base(host: &RaftHost) -> u64 {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !host.is_leader().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node becomes leader");
    host.status().await.last_index
}

pub async fn await_leader(nodes: &[Node]) -> Option<usize> {
    await_leader_with_tick(nodes, HostConfig::default().tick()).await
}

/// Wait for a leader using the actual tick configured for these hosts.
///
/// Callers that construct a custom [`HostConfig`] must pass that config's
/// `tick`; callers using [`HostConfig::default`] may use [`await_leader`].
pub async fn await_leader_with_tick(nodes: &[Node], tick: Duration) -> Option<usize> {
    let timing = leader_wait_budget(tick, nodes.len());

    match poll_with_step_budget(timing, || async move {
        for (i, n) in nodes.iter().enumerate() {
            if n.host.is_leader().await {
                return Some(i);
            }
        }
        None
    })
    .await
    {
        Ok(i) => Some(i),
        Err(elapsed) => {
            report_election_timeout(nodes, timing, elapsed).await;
            None
        }
    }
}

/// The hard wall-time cap of a step-budget wait, as a multiple of `wait_budget`.
pub const LEADER_WAIT_HARD_CAP_FACTOR: u32 = 10;

/// Poll until `poll` returns `Some`. The budget counts only the sleep
/// steps (`timing.poll_interval` each), not the time the polls take, so
/// scheduler lag stretches wall time but not the budget. A wall-time cap of
/// `timing.wait_budget * LEADER_WAIT_HARD_CAP_FACTOR` ends the wait too.
/// `Err(elapsed)` is the wall time at the timeout.
pub async fn poll_with_step_budget<T, F, Fut>(
    timing: LeaderWaitBudget,
    mut poll: F,
) -> Result<T, Duration>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let started = tokio::time::Instant::now();
    let hard_cap = timing
        .wait_budget
        .saturating_mul(LEADER_WAIT_HARD_CAP_FACTOR);
    let mut counted = Duration::ZERO;
    loop {
        if let Some(found) = poll().await {
            return Ok(found);
        }
        let elapsed = started.elapsed();
        if counted >= timing.wait_budget || elapsed >= hard_cap {
            return Err(elapsed);
        }
        let step = timing.poll_interval.min(timing.wait_budget - counted);
        tokio::time::sleep(step).await;
        counted += step;
    }
}

/// Default budget per node when waiting for state machines to reach an applied index.
pub const DEFAULT_APPLIED_INDEX_BUDGET: Duration = Duration::from_secs(60);

/// Wait for every node in `nodes` to reach `target` applied index.
///
/// Each node gets its own budget of `per_node_budget`; callers should pass at
/// least 60 s (`DEFAULT_APPLIED_INDEX_BUDGET` is 60 s).
/// When the budget is exhausted, the helper panics with a timeout message
/// naming the failing node and the applied index each node reached. It never
/// falls through to value assertions.
pub async fn wait_for_applied_index(nodes: &[Node], target: Index, per_node_budget: Duration) {
    for (i, n) in nodes.iter().enumerate() {
        let deadline = tokio::time::Instant::now() + per_node_budget;
        while n.sm.applied_index() < target {
            if tokio::time::Instant::now() >= deadline {
                let reached: Vec<String> = nodes
                    .iter()
                    .enumerate()
                    .map(|(idx, node)| format!("node {idx}: {}", node.sm.applied_index()))
                    .collect();
                panic!(
                    "timed out waiting for node {i} to reach applied index {target} within {per_node_budget:?}; applied index each node reached: [{}]",
                    reached.join(", ")
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Capture real node state only after the existing election wait has failed.
/// These requests cannot turn a timeout into a pass or change the wait budget.
async fn report_election_timeout(nodes: &[Node], timing: LeaderWaitBudget, elapsed: Duration) {
    eprintln!(
        "leader election timed out: elapsed={elapsed:?} budget={:?} nodes={}",
        timing.wait_budget,
        nodes.len()
    );
    let client = match reqwest::Client::builder()
        .http2_prior_knowledge()
        .timeout(Duration::from_millis(500))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("leader election diagnostics client failed: {error}");
            return;
        }
    };
    for (index, node) in nodes.iter().enumerate() {
        match client.get(format!("{}/raftz", node.url)).send().await {
            Ok(response) => match response.json::<RaftStatus>().await {
                Ok(status) => eprintln!("leader election node {index}: {status:?}"),
                Err(error) => eprintln!("leader election node {index}: invalid status: {error}"),
            },
            Err(error) => eprintln!("leader election node {index}: status unavailable: {error}"),
        }
    }
}
