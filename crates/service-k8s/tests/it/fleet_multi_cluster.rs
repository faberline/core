//! Multi-cluster Fleet pass: each cluster has its own port, its own rollout slots
//! and its own `Unreachable` marking (issue #684).

#![cfg(feature = "controller")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use serde_json::json;
use service_k8s::fleet::{
    desired_hash, AdoptionPolicy, ChildKey, FleetEntryPhase, FleetTarget, ObservedChild,
    PrunePolicy,
};
use service_k8s::{
    reconcile_fleet_clusters, reconcile_fleet_clusters_under, Election, FleetChildKind,
    FleetCluster, FleetClusterCredential, FleetClusterError, FleetClusterSpec, FleetClusters,
    FleetInstance, FleetPassError, FleetPassOutcome, FleetPassReport, FleetRollout, FleetSpec,
};

#[derive(Default)]
struct FakeCluster {
    observed: Vec<ObservedChild>,
    calls: Vec<String>,
    /// When true, the read of this cluster fails.
    fail_observed: bool,
}

impl FleetCluster for FakeCluster {
    fn observed(
        &mut self,
        _owner: &str,
        _keys: &[ChildKey],
    ) -> Result<Vec<ObservedChild>, FleetClusterError> {
        self.calls.push("observed".into());
        if self.fail_observed {
            return Err(FleetClusterError("read refused by fake".into()));
        }
        Ok(std::mem::take(&mut self.observed))
    }

    fn apply(
        &mut self,
        key: &ChildKey,
        _spec: &serde_json::Value,
        _desired_hash: &str,
        _owner: &str,
        _manager: &str,
    ) -> Result<(), FleetClusterError> {
        self.calls.push(format!("apply {key}"));
        Ok(())
    }

    fn adopt(
        &mut self,
        key: &ChildKey,
        _desired_hash: &str,
        _owner: &str,
    ) -> Result<(), FleetClusterError> {
        self.calls.push(format!("adopt {key}"));
        Ok(())
    }

    fn delete(&mut self, key: &ChildKey) -> Result<(), FleetClusterError> {
        self.calls.push(format!("delete {key}"));
        Ok(())
    }

    fn is_ready(&mut self, _key: &ChildKey) -> Result<bool, FleetClusterError> {
        Ok(false)
    }
}

/// Clusters by name. `unreachable` names fail at `cluster(name)`, before any call.
#[derive(Default)]
struct FakeClusters {
    clusters: BTreeMap<String, FakeCluster>,
    unreachable: BTreeSet<String>,
    asked: Vec<String>,
}

impl FleetClusters for FakeClusters {
    fn cluster(&mut self, name: &str) -> Result<&mut dyn FleetCluster, FleetClusterError> {
        self.asked.push(name.to_string());
        if self.unreachable.contains(name) {
            return Err(FleetClusterError(format!("{name} refused the connection")));
        }
        match self.clusters.get_mut(name) {
            Some(cluster) => Ok(cluster),
            None => Err(FleetClusterError(format!("no fake cluster {name}"))),
        }
    }
}

fn kind() -> FleetChildKind {
    FleetChildKind {
        api_version: "apps/v1".into(),
        kind: "StatefulSet".into(),
        default_name: "svc".into(),
    }
}

fn key(name: &str) -> ChildKey {
    ChildKey::namespaced("apps/v1", "StatefulSet", "tenant-a", name)
}

fn hash_of_a() -> String {
    desired_hash(&json!({"replicas": 1}))
}

/// `"local"` is the control-plane cluster; any other name is a registry cluster.
fn target(cluster: &str) -> FleetTarget {
    if cluster == "local" {
        FleetTarget::local("tenant-a")
    } else {
        FleetTarget::new(Some(cluster.to_string()), "tenant-a")
    }
}

/// A Fleet of `(cluster, name)` entries with `Delete` pruning and `uat-1` registered.
fn fleet(entries: &[(&str, &str)], max_concurrent: u32) -> FleetSpec<serde_json::Value> {
    FleetSpec {
        instances: entries
            .iter()
            .map(|(cluster, name)| FleetInstance {
                target: target(cluster),
                name: Some((*name).to_string()),
                spec: json!({"replicas": 1}),
            })
            .collect(),
        rollout: FleetRollout { max_concurrent },
        prune: PrunePolicy::Delete,
        adoption: AdoptionPolicy::Refuse,
        clusters: vec![FleetClusterSpec {
            name: "uat-1".into(),
            server: "https://uat-1.example.invalid".into(),
            certificate_authority_data: None,
            credential: FleetClusterCredential::WorkloadIdentity,
        }],
    }
}

fn run(
    clusters: &mut FakeClusters,
    spec: &FleetSpec<serde_json::Value>,
) -> Result<FleetPassReport, FleetPassError> {
    reconcile_fleet_clusters(
        clusters,
        spec,
        &kind(),
        "fleet-a",
        "faberline-fleet",
        &[],
        1,
        "2026-01-01T00:00:00Z",
    )
}

fn applies(cluster: &FakeCluster) -> usize {
    cluster
        .calls
        .iter()
        .filter(|call| call.starts_with("apply"))
        .count()
}

#[test]
fn unreachable_cluster_does_not_block_the_others() {
    let spec = fleet(&[("local", "a"), ("uat-1", "a")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());
    clusters.unreachable.insert("uat-1".into());

    let report = run(&mut clusters, &spec).expect("the pass returns Ok");

    assert_eq!(
        clusters.clusters["local"].calls,
        vec!["observed".to_string(), format!("apply {}", key("a"))]
    );
    assert_eq!(report.status.entries[0].phase, FleetEntryPhase::Applying);
    assert_eq!(report.status.entries[1].phase, FleetEntryPhase::Unreachable);
    let message = report.status.entries[1]
        .message
        .as_deref()
        .expect("the unreachable entry has a message");
    assert!(message.contains("uat-1"), "{message}");
    let ready = report
        .status
        .conditions
        .iter()
        .find(|condition| condition.type_ == "Ready")
        .expect("a Ready condition");
    assert_eq!(ready.status, "False");
    assert!(
        ready.message.starts_with("Unreachable entry uat-1/"),
        "{}",
        ready.message
    );
}

#[test]
fn each_cluster_has_its_own_rollout_slots() {
    let spec = fleet(
        &[
            ("local", "a"),
            ("local", "b"),
            ("uat-1", "a"),
            ("uat-1", "b"),
        ],
        1,
    );
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());
    clusters
        .clusters
        .insert("uat-1".into(), FakeCluster::default());

    run(&mut clusters, &spec).expect("the pass returns Ok");

    assert_eq!(applies(&clusters.clusters["local"]), 1);
    assert_eq!(applies(&clusters.clusters["uat-1"]), 1);
}

#[test]
fn unreachable_cluster_makes_no_apply_or_delete_call() {
    let spec = fleet(&[("local", "a"), ("uat-1", "a")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());
    clusters
        .clusters
        .insert("uat-1".into(), FakeCluster::default());
    clusters.unreachable.insert("uat-1".into());

    run(&mut clusters, &spec).expect("the pass returns Ok");

    assert!(
        clusters.clusters["uat-1"].calls.is_empty(),
        "{:?}",
        clusters.clusters["uat-1"].calls
    );
}

#[test]
fn owned_child_is_pruned_in_a_remote_cluster_by_label() {
    let spec = fleet(&[("uat-1", "a")], 1);
    let mut clusters = FakeClusters::default();
    let remote = FakeCluster {
        observed: vec![
            ObservedChild::owned(key("a"), hash_of_a()),
            ObservedChild::owned(key("gone"), "old"),
        ],
        ..FakeCluster::default()
    };
    clusters.clusters.insert("uat-1".into(), remote);

    run(&mut clusters, &spec).expect("the pass returns Ok");

    let deletes: Vec<&String> = clusters.clusters["uat-1"]
        .calls
        .iter()
        .filter(|call| call.starts_with("delete"))
        .collect();
    assert_eq!(deletes, vec![&format!("delete {}", key("gone"))]);
    assert_eq!(clusters.asked, vec!["uat-1".to_string()]);
}

#[test]
fn status_carries_the_cluster_name_per_entry() {
    let spec = fleet(&[("local", "a"), ("uat-1", "b"), ("local", "c")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());
    clusters
        .clusters
        .insert("uat-1".into(), FakeCluster::default());

    let report = run(&mut clusters, &spec).expect("the pass returns Ok");

    let names: Vec<&str> = report
        .status
        .entries
        .iter()
        .map(|entry| entry.target.cluster_name())
        .collect();
    assert_eq!(names, vec!["local", "uat-1", "local"]);
    assert_eq!(report.status.entries[0].target.cluster, None);
    assert_eq!(
        report.status.entries[1].target.cluster.as_deref(),
        Some("uat-1")
    );
}

#[test]
fn read_error_in_one_cluster_isolates_that_cluster() {
    let spec = fleet(&[("local", "a"), ("uat-1", "a")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());
    let remote = FakeCluster {
        fail_observed: true,
        ..FakeCluster::default()
    };
    clusters.clusters.insert("uat-1".into(), remote);

    let report = run(&mut clusters, &spec).expect("a read error does not stop the pass");

    assert_eq!(report.status.entries[0].phase, FleetEntryPhase::Applying);
    assert_eq!(report.status.entries[1].phase, FleetEntryPhase::Unreachable);
    assert!(clusters.clusters["uat-1"]
        .calls
        .iter()
        .all(|call| !call.starts_with("apply")));
}

fn election(leads: bool) -> std::sync::Arc<Election> {
    let election = Election::new("fleet-gate".to_string());
    election.is_leader.store(leads, Ordering::Relaxed);
    election
}

#[test]
fn follower_makes_no_cluster_call() {
    let spec = fleet(&[("local", "a")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());

    let outcome = reconcile_fleet_clusters_under(
        election(false),
        &mut clusters,
        &spec,
        &kind(),
        "fleet-a",
        "faberline-fleet",
        &[],
        1,
        "2026-01-01T00:00:00Z",
    )
    .expect("a follower returns Ok");

    assert!(
        matches!(outcome, FleetPassOutcome::Requeue(_)),
        "{outcome:?}"
    );
    assert!(clusters.asked.is_empty(), "{:?}", clusters.asked);
}

#[test]
fn leader_runs_the_multi_cluster_pass() {
    let spec = fleet(&[("local", "a")], 1);
    let mut clusters = FakeClusters::default();
    clusters
        .clusters
        .insert("local".into(), FakeCluster::default());

    let outcome = reconcile_fleet_clusters_under(
        election(true),
        &mut clusters,
        &spec,
        &kind(),
        "fleet-a",
        "faberline-fleet",
        &[],
        1,
        "2026-01-01T00:00:00Z",
    )
    .expect("a leader runs the pass");

    assert!(matches!(outcome, FleetPassOutcome::Ran(_)), "{outcome:?}");
    assert_eq!(clusters.asked, vec!["local".to_string()]);
}
