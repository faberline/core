# service-k8s status

## Scope

This document describes the current source contract for the reusable
`service-k8s` crate. It does not claim that the named gate ran in this working
session.

Use the [README](README.md) for the public composition workflow. Use the
[roadmap](ROADMAP.md) for future outcomes and explicit non-goals.

## State definitions

| State | Meaning |
|---|---|
| Supported | The current source has a public contract, an implementation, and a named executable gate for the stated scope. |
| Limited | The current source supports the stated scope, but the Limits cell names a material boundary. |
| Not supported | The behavior is not part of the current product contract. The Evidence cell points to a future outcome or a non-goal. |

## Support matrix

| Surface | ID | State | Supported scope | Limits | Evidence |
|---|---|---|---|---|---|
| Managed service reconciliation | `managed-service-reconciliation` | Supported | A namespaced `ManagedService` CR can use the generic watch, leader-election, apply, readiness, Event, metric, prune, and status loop. The watch can be limited to a list of namespaces. Children can live in another namespace, with finalizer cleanup and prune. | The service supplies its CRD, child plan, external admission, and domain status meaning. The consumer grants RBAC in each other namespace. | `cargo test -p service-k8s` |
| Workload render toolkit | `workload-render-toolkit` | Supported | Callers can compose common Deployment and StatefulSet envelopes, Services, identity, security, disruption, storage, and rollout fields. | The caller owns service-specific topology and values. | `cargo test -p service-k8s` |
| Projected token and RBAC rendering | `projected-token-rbac-rendering` | Supported | Callers can render an audience-bound projected ServiceAccount token plus explicit ClusterRoleBinding, Role, and RoleBinding object shapes. | The caller supplies the audience, mount, subjects, rule semantics, names, ownership labels, and lifecycle. Rendering alone does not grant access until Kubernetes accepts the objects. | `cargo test -p service-k8s` |
| Lifecycle and condition projection | `lifecycle-condition-projection` | Supported | Callers can validate termination budgets, render standard probes, and project condition facts with stable transition times. | The caller decides which facts mean Ready or Degraded for its service. | `cargo test -p service-k8s` |
| Stateful planning and PVC growth | `stateful-planning-pvc-growth` | Supported | Pure helpers plan shard or replica changes. The resize helper can grow scoped PVCs when the StorageClass permits it. | The library does not execute Raft membership. Kubernetes PVC shrink is unsupported. | `cargo test -p service-k8s` |
| Certificate lifecycle | `certificate-lifecycle` | Supported | An injected issuer and Kubernetes store can drive request, rotation, projection, ownership, and status behavior. | The deployment supplies the certificate authority and its authorization. | `cargo test -p service-k8s` |
| Service profile engine | `service-profile-engine` | Supported | An app declares a `ServiceProfile` and gets a generic CRD, a one-shard render, the standard conditions plus its own domain readiness dimensions, operator install manifests with RBAC derived from the rendered children, and a static render that calls the same renderer as the operator. | The first release supports one shard (`Partitioning::Single`); a `Bucketed` profile is refused. The app supplies its product config, domain readiness and alert rules. Each app still owns its own adoption and lumen's `operator_render` proof lives in the lumen repository. | `cargo test -p service-k8s` |
| Per-shard topology | `per-shard-topology` | Not supported | The shared sharded StatefulSet render places every shard in one StatefulSet of `shard_count * replicas_per_shard` pods, and raft-runtime derives each pod's shard and membership from its ordinal and environment. | Replica changes and splits cannot target one shard's workload. | [Per-shard topology](ROADMAP.md#per-shard-topology) |
| Membership controller | `membership-controller` | Not supported | No shared controller changes Raft membership when replicas change, and the library offers no scale subresource for a service CR. | Membership is fixed at startup from the topology environment. `plan_replica_layer` only plans. | [Membership controller](ROADMAP.md#membership-controller) |
| Bucketed resharding | `bucketed-resharding` | Not supported | No shared controller splits a shard or owns a shard map. | `plan_shard_split` only plans. Apps run their own reshard flow. | [Bucketed resharding](ROADMAP.md#bucketed-resharding) |
| Shard routing | `shard-routing` | Not supported | No shared crate routes, scatters, or fences requests across shards. | Each app keeps its own routing. Lumen's lives in `lumen-index`. | [Shard routing](ROADMAP.md#shard-routing) |
| Shared Fleet controller | `shared-fleet-controller` | Not supported | No `service_k8s::fleet` module currently owns multi-namespace Fleet watch, adoption, prune, rollout, or status projection. Remote cluster targets exist in code; they have no live evidence. | Lumen keeps its current Fleet materializer in app code. | [Shared Fleet controller](ROADMAP.md#shared-fleet-controller) |
| Declarative access RBAC convergence | `declarative-access-rbac-convergence-surface` | Supported | Apps can apply, adopt, refuse on owner conflict, prune, and project status for app-declared access Roles and RoleBindings through `reconcile_access` and `KubernetesAccessStore`. | The library does not create namespaces, ServiceAccounts, or token Secrets, and does not write ClusterRoles or ClusterRoleBindings. The caller supplies the grants, the owner identity, the stale candidates, and the access CRD. | `cargo test -p service-k8s` |
| Public trust-bundle convergence | `public-trust-bundle-convergence` | Supported | Apps can publish, adopt, rotate, prune, and project status for public CA ConfigMaps across declared client namespaces. | The library handles public bytes and generic object convergence only. It does not create namespaces, ServiceAccounts, Deployments, token Secrets, certificate identities, or CA policy. | `cargo test -p service-k8s` |
| Failure-domain placement primitives | `failure-domain-placement-primitives` | Supported | Apps can compose typed selectors, tolerations, topology intent, and group-scoped hard anti-affinity without writing raw Kubernetes expressions. | The app supplies the group identity and topology intent; the library renders standard scheduling fields without cloud-specific assumptions. | `cargo test -p service-k8s` |
| Controlled StatefulSet member rollout | `controlled-statefulset-member-rollout` | Not supported | The shared controller does not drive one selected StatefulSet member at a time behind membership, quorum, and readiness gates. | PDB rendering alone does not constrain a StatefulSet rolling update. | [Controlled StatefulSet member rollout](ROADMAP.md#controlled-statefulset-member-rollout) |
| Managed certificate lifecycle | `managed-certificate-lifecycle` | Not supported | The certificate module reconciles material for a profile the caller injects, but no engine derives instance identities or rotates serving and peer certificates on its own. | Apps compose the issuer, identities, Secrets, and readiness gate themselves. | [Managed certificate lifecycle](ROADMAP.md#managed-certificate-lifecycle) |
| Instance data retention | `instance-data-retention` | Not supported | No shared retention policy separates Fleet child deletion from instance data deletion. | PVC cleanup depends on each app and on the StorageClass reclaim policy. | [Instance data retention](ROADMAP.md#instance-data-retention) |

## Evidence policy

The commands above are required gates for each supported scope. This document
does not store execution output. CI and local test logs own run evidence.

Update a row with any public API, behavior, or evidence change. Move a future
outcome into current support only after the implementation and executable gate
exist.
