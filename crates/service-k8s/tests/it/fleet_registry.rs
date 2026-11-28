//! Fleet cluster registry: named remote clusters, their credential source, and the
//! checks that every remote entry names a registered cluster (issue #683).

#![cfg(feature = "controller")]

use serde_json::json;
use service_k8s::fleet::{validate_cluster_registry, FleetEntry, FleetPlanError, FleetTarget};
use service_k8s::{FleetClusterCredential, FleetSpec};

fn entry(target: FleetTarget) -> FleetEntry {
    FleetEntry {
        target,
        name: Some("svc".into()),
        spec: json!({}),
    }
}

#[test]
fn local_and_omitted_cluster_need_no_registry() {
    let entries = vec![
        entry(FleetTarget::local("a")),
        entry(FleetTarget::new(Some("local".into()), "b")),
    ];

    assert_eq!(validate_cluster_registry(&[], &entries), Ok(()));
}

#[test]
fn remote_entry_with_registered_cluster_is_accepted() {
    let entries = vec![entry(FleetTarget::new(Some("uat-1".into()), "ns"))];

    assert_eq!(validate_cluster_registry(&["uat-1"], &entries), Ok(()));
}

#[test]
fn unknown_cluster_is_rejected() {
    let entries = vec![entry(FleetTarget::new(Some("uat-1".into()), "ns"))];

    assert_eq!(
        validate_cluster_registry(&[], &entries),
        Err(FleetPlanError::UnknownCluster("uat-1".into()))
    );
}

#[test]
fn duplicate_and_reserved_names_are_rejected() {
    assert_eq!(
        validate_cluster_registry(&["a", "a"], &[]),
        Err(FleetPlanError::DuplicateCluster("a".into()))
    );
    assert_eq!(
        validate_cluster_registry(&["local"], &[]),
        Err(FleetPlanError::ReservedClusterName("local".into()))
    );
}

#[test]
fn registry_round_trips_in_camel_case() {
    let spec: FleetSpec<serde_json::Value> = serde_json::from_value(json!({
        "instances": [],
        "clusters": [{
            "name": "uat-1",
            "server": "https://10.0.0.1",
            "certificateAuthorityData": "QUJD"
        }]
    }))
    .unwrap();

    assert_eq!(spec.clusters.len(), 1);
    assert_eq!(spec.clusters[0].name, "uat-1");
    assert_eq!(
        spec.clusters[0].credential,
        FleetClusterCredential::WorkloadIdentity
    );

    let out = serde_json::to_value(&spec).unwrap();
    assert_eq!(
        out["clusters"],
        json!([{
            "name": "uat-1",
            "server": "https://10.0.0.1",
            "certificateAuthorityData": "QUJD",
            "credential": "WorkloadIdentity"
        }])
    );
}

#[test]
fn fleet_without_clusters_key_has_no_clusters_in_json() {
    let spec: FleetSpec<serde_json::Value> =
        serde_json::from_value(json!({"instances": []})).unwrap();

    assert!(spec.clusters.is_empty());
    let out = serde_json::to_value(&spec).unwrap();
    assert!(!out.as_object().unwrap().contains_key("clusters"));
}
