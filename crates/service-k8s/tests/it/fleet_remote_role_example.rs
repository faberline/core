//! The Fleet remote target Role example is namespaced and grants no cluster-wide write (#686).
//!
//! `examples/fleet-remote-role.yaml` is the RBAC that the owner of a remote
//! target cluster applies for one target namespace. These tests read the
//! example, the README, the roadmap and the status table as text. They need no
//! cluster and no network.

use serde::Deserialize;

const EXAMPLE: &str = include_str!("../../examples/fleet-remote-role.yaml");
const README: &str = include_str!("../../README.md");
const ROADMAP: &str = include_str!("../../ROADMAP.md");
const STATUS: &str = include_str!("../../STATUS.md");

fn documents() -> Vec<serde_yaml::Value> {
    serde_yaml::Deserializer::from_str(EXAMPLE)
        .map(|doc| serde_yaml::Value::deserialize(doc).expect("each document parses"))
        .collect()
}

fn str_at<'a>(value: &'a serde_yaml::Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}

#[test]
fn remote_role_example_has_only_role_and_rolebinding() {
    let docs = documents();
    let kinds: Vec<&str> = docs
        .iter()
        .map(|doc| str_at(doc, &["kind"]).expect("every document has a kind"))
        .collect();
    assert_eq!(kinds, ["Role", "RoleBinding"]);

    assert!(
        !EXAMPLE.contains("ClusterRole"),
        "the example must not name a ClusterRole or a ClusterRoleBinding"
    );
}

#[test]
fn remote_role_example_has_no_wildcard_secret_or_rbac_write() {
    const FORBIDDEN: [&str; 5] = [
        "secrets",
        "roles",
        "rolebindings",
        "clusterroles",
        "clusterrolebindings",
    ];

    for doc in documents() {
        let Some(rules) = doc.get("rules").and_then(|rules| rules.as_sequence()) else {
            continue;
        };
        for rule in rules {
            for field in ["verbs", "resources", "apiGroups"] {
                let values = rule
                    .get(field)
                    .and_then(|values| values.as_sequence())
                    .into_iter()
                    .flatten();
                for value in values {
                    assert_ne!(value.as_str(), Some("*"), "wildcard in {field}");
                }
            }
            let resources = rule
                .get("resources")
                .and_then(|resources| resources.as_sequence())
                .into_iter()
                .flatten();
            for resource in resources {
                let name = resource.as_str().unwrap_or("");
                assert!(
                    !FORBIDDEN.contains(&name),
                    "the example must not grant {name}"
                );
            }
        }
    }

    let docs = documents();
    let role = docs
        .iter()
        .find(|doc| str_at(doc, &["kind"]) == Some("Role"))
        .expect("the example has a Role");
    let rules = role
        .get("rules")
        .and_then(|rules| rules.as_sequence())
        .expect("the Role has rules");
    assert_eq!(rules.len(), 1, "the Role has exactly one rule");
    let resources = rules[0]
        .get("resources")
        .and_then(|resources| resources.as_sequence())
        .expect("the rule names resources");
    assert_eq!(resources.len(), 1, "the rule names one resource");
    assert_eq!(resources[0].as_str(), Some("statefulsets"));
}

#[test]
fn remote_role_example_binds_a_user_subject_in_the_same_namespace() {
    let docs = documents();
    let role = docs
        .iter()
        .find(|doc| str_at(doc, &["kind"]) == Some("Role"))
        .expect("the example has a Role");
    let binding = docs
        .iter()
        .find(|doc| str_at(doc, &["kind"]) == Some("RoleBinding"))
        .expect("the example has a RoleBinding");

    let namespace = str_at(role, &["metadata", "namespace"]).unwrap_or("");
    assert!(!namespace.is_empty(), "the Role names its namespace");
    assert_eq!(
        str_at(binding, &["metadata", "namespace"]),
        Some(namespace),
        "the RoleBinding is in the namespace of the Role"
    );
    assert_eq!(str_at(binding, &["roleRef", "kind"]), Some("Role"));
    assert_eq!(
        str_at(binding, &["roleRef", "name"]),
        str_at(role, &["metadata", "name"]),
        "the RoleBinding names the Role"
    );

    let subjects = binding
        .get("subjects")
        .and_then(|subjects| subjects.as_sequence())
        .expect("the RoleBinding has subjects");
    assert_eq!(subjects.len(), 1, "the RoleBinding has one subject");
    let subject = &subjects[0];
    assert_eq!(str_at(subject, &["kind"]), Some("User"));
    assert_eq!(
        str_at(subject, &["apiGroup"]),
        Some("rbac.authorization.k8s.io")
    );
    let name = str_at(subject, &["name"]).unwrap_or("");
    assert!(
        name.ends_with(".iam.gserviceaccount.com"),
        "the subject is a Google identity"
    );
    assert!(
        name.contains("example-project"),
        "the subject is a placeholder"
    );
    assert!(
        subject.get("namespace").is_none(),
        "a User subject has no namespace"
    );
}

#[test]
fn readme_roadmap_and_status_name_cluster_targets() {
    assert!(
        README.contains("Remote cluster targets"),
        "README has the section Remote cluster targets"
    );
    assert!(
        README.contains("fleet_audit"),
        "README names the audit target"
    );
    assert!(
        README.contains("faberline.dev/desired-hash"),
        "README names the desired-hash annotation"
    );
    assert!(
        README.contains("examples/fleet-remote-role.yaml"),
        "README links the remote example"
    );
    assert!(
        !README.contains("reported `Unreachable` today"),
        "README no longer says a remote target is Unreachable today"
    );

    let start = ROADMAP
        .find("### Shared Fleet controller")
        .expect("ROADMAP has the Shared Fleet controller section");
    let section = ROADMAP[start..]
        .split("\n### ")
        .next()
        .expect("the section has a body");
    assert!(
        section.contains("#640"),
        "the Shared Fleet controller section tracks #640"
    );

    let row = STATUS
        .lines()
        .find(|line| line.contains("shared-fleet-controller"))
        .expect("STATUS has the Shared Fleet controller row");
    assert!(row.contains("Not supported"), "the row keeps Not supported");
    assert!(
        row.contains("no live evidence"),
        "the row says remote targets have no live evidence"
    );
}
