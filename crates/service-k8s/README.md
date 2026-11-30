# service-k8s

## Brief

`service-k8s` is the reusable Kubernetes operator toolkit for Axiom services.
A service supplies its CRD type, child-object render plan, readiness targets,
and domain status meaning. The library watches resources, elects one active
controller, applies Kubernetes objects, observes workloads, and projects
status.

The crate also provides workload rendering, projected ServiceAccount tokens,
scoped RBAC objects, lifecycle policy, stateful planning, PVC growth,
controller metrics, and certificate lifecycle mechanisms. It does not define
a service's schema, its operation-to-verb access mapping, or domain health
meaning. Topology, scaling, and rollout policy are moving into core under
[ADR 0002](../../docs/adr/0002-core-owned-service-operations.md); until the
[roadmap outcomes](ROADMAP.md) land, each service still supplies them.

## Primary workflow

1. Implement `ManagedService` on a namespaced service CRD.
2. Render the service's desired child objects with the shared helpers.
3. Name the workloads whose ready replica counts matter.
4. Project domain conditions and status from the observed facts.
5. Run `service_k8s::run::<Service>()` in the operator process.

The shared controller watches the CR cluster-wide. Only the leader-election
Lease holder applies changes. A follower keeps watching and can take over.

### Limit the watch to namespaces

To watch the CR only in a list of namespaces, call `run_in_namespaces` with a
`WatchScope`. The crate reads no fixed variable name; the operator process picks
one. For example, `WATCH_NAMESPACES=team-a,team-b`:

```rust
service_k8s::run_in_namespaces::<Service>(WatchScope::from_env("WATCH_NAMESPACES")).await
```

An empty or unset list watches cluster-wide, the same as `run::<Service>()`.
An object in a namespace that is not listed is never watched and gets no
reconcile. The RBAC that each mode needs:

| Mode | Needed rights |
|---|---|
| `run::<Service>()` (cluster-wide) | A ClusterRole and ClusterRoleBinding with `get, list, watch` on the CR kind, and `patch, update` on the CR and its status. The child kinds as today. |
| `run_in_namespaces` (listed namespaces) | For each listed namespace, a Role and RoleBinding with the same verbs on the CR and its namespaced children. No ClusterRole for the CR or the namespaced children. A cluster-scoped child, such as a `ClusterRoleBinding`, still needs cluster rights. The leader-election Lease needs a Role for `leases` in the `POD_NAMESPACE` namespace. |

## Reconcile a managed service

`ManagedService` is the main composition point.

| Hook | Service supplies | Library does next |
|---|---|---|
| `render` | Pure child objects derived from the CR | Server-side applies each object in the CR namespace. |
| `reconcile_plan` | Optional async planning facts and opaque context | Applies children, observes readiness, then returns the context to status projection. |
| `readiness_targets` | Deployment or StatefulSet names | Reads ready replica counts. |
| `status_patch_with_context` | Domain status fields | Patches the status subresource. |
| `conditions` | Clock-free condition facts | Preserves transition times and stamps observed generation. |
| `prunes` | Owned child objects that are no longer desired | Rechecks owner UID before deletion. |
| `other_namespace_children` | Children that live in another namespace | Applies them to that namespace, stamps the owner UID label, removes owner references, installs a finalizer, deletes them with the owner or when no longer desired. |

The controller uses server-side apply. The service remains responsible for
valid child identity, domain admission, and any external data used by its plan.

## Children in another namespace

A service declares a child in another namespace with
`other_namespace_children`. The library:

- applies the child in that namespace and stamps the owner UID label on it;
- gives the child no owner reference, because the child is in another namespace;
- installs a finalizer on the owner, so the owner waits until its children are gone;
- deletes a child with its owner, or when the child is no longer desired;
- deletes a child only when the child proves that this owner created it. A
  child that does not prove it fails the pass with `NamespacedOwnership`.

The consumer grants the RBAC in each other namespace. The Role of
`run_in_namespaces` covers only its own namespace, not the other namespaces.
In each other namespace, grant the operator ServiceAccount a Role and a
RoleBinding with the verbs `get`, `create`, `patch` and `delete` on the child
kinds. `create` and `patch` apply the child. `get` and `delete` clean it up.
Without the grant, the pass fails with `Forbidden`, and the finalizer keeps
the owner until the grant exists.

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: grouped-children
  namespace: other-a
rules:
  - apiGroups: [""]
    resources: ["configmaps"]
    verbs: ["get", "create", "patch", "delete"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: grouped-children
  namespace: other-a
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: grouped-children
subjects:
  - kind: ServiceAccount
    name: my-operator
    namespace: operators
```

## Data retention on deletion

The default is `DataRetention::Retain`: deleting an instance stops its
workloads and deletes no PVC. `DataRetention::Delete` removes only the PVCs
that carry the label `service-k8s.axiom.dev/instance-uid` with the UID of the
instance.

```rust,ignore
impl ManagedService for Search {
    fn data_retention(&self) -> Option<RetentionPlan> {
        Some(RetentionPlan {
            policy: DataRetention::Retain, // or DataRetention::Delete
            workloads: vec![("StatefulSet", self.name_any())],
            pvc_labels: BTreeMap::from([(
                "app.kubernetes.io/instance".to_string(),
                self.name_any(),
            )]),
        })
    }
}
```

To make the PVCs provable, render the StatefulSet with
`RenderCtx::new(...).with_instance_uid(uid)`, where `uid` is `metadata.uid` of
the CR.

## Compose Kubernetes mechanisms

The public modules are independent mechanisms:

| Module | Use it for |
|---|---|
| `controller`, `service`, `lease`, `metrics` | Watch, reconcile, elect a leader, emit Events, and expose control-plane metrics. |
| `render::common` | Pod composition, labels, owner references, Services, ServiceAccounts, PDBs, resources, and security contexts. |
| `render::deployment` | Deployment envelope and rollout policy without stateful identity. |
| `render::projected_token` | One audience-bound ServiceAccount token volume, mount, and derived file path. |
| `render::rbac` | ClusterRoleBinding, namespaced Role and RoleBinding shapes, explicit subjects, named rules, and wildcard detection. |
| `render` root | StatefulSet compatibility surface, headless Services, PVC templates, shard and ordinal identity, and maintenance jobs. |
| `lifecycle` | Validate termination budgets and render standard probes. |
| `stateful` | Plan shard splitting and whole replica layers without changing membership. |
| `resize` | Compare Kubernetes storage quantities and grow eligible PVCs. It never shrinks. |
| `certificate` | Reconcile certificate requests, rotation, projection, and status through an injected issuer and Kubernetes store. |
| `fleet`, `controller::run_fleet` | Plan, apply, adopt, prune, and roll out Fleet children, and run the leader-gated Fleet watch loop. |

The Fleet module ships today: `service_k8s::fleet` holds the plan, ownership,
adoption, prune, and rollout types. `service_k8s::controller::run_fleet` runs
the leader-gated watch loop for a Fleet custom resource, and
`service_k8s::KubeFleetCluster` is its Kubernetes adapter. `run_fleet` takes a
`WatchScope`. With `WatchScope::Namespaces` it watches the Fleet resource in
each listed namespace only, with no cluster-wide list or watch of it. It
watches the Fleet resource, not its children. Child drift is found by the
requeue: every 15 seconds (`FLEET_PROGRESS_REQUEUE`) while a rollout runs, and
every 300 seconds (`FLEET_REPAIR_REQUEUE`) when all entries are ready.

The example [examples/fleet-role.yaml](examples/fleet-role.yaml) holds only
`Role` and `RoleBinding` objects for one target namespace. It grants no
cluster-wide write on workloads.

The Fleet outcome is not complete. Its second consumer in another repository
is still open, so `STATUS.md` still lists `shared-fleet-controller` as
`Not supported`. See the
[shared Fleet outcome](ROADMAP.md#shared-fleet-controller).

## Remote cluster targets

The `clusters` field lists remote target clusters. Each entry has a server,
a certificate authority and a workload identity credential:

```yaml
clusters:
  - name: uat-1
    server: https://203.0.113.10
    certificateAuthorityData: <base64 PEM>
    credential: WorkloadIdentity
instances:
  - target: { cluster: uat-1, namespace: tape-app }
    spec: { ... }
```

An entry with `cluster: uat-1` goes to that cluster. An entry with no
`cluster`, or with `cluster: local`, goes to the control-plane cluster, which
is the cluster of the controller. The controller applies the rendered child
directly. No operator runs in the target.

Each remote child has the label `faberline.dev/fleet-owner` and the annotation
`faberline.dev/desired-hash`. A remote child has no ownerReference, because an
ownerReference cannot cross clusters. Removing an entry prunes its child.
Removing a whole cluster from `clusters` leaves its children in place. A
cluster that cannot be reached gives its entries the phase `Unreachable`. The
other clusters go on.

Blast radius. A compromise of the control plane reaches every target namespace
that grants the Role. The Role allows `apps/statefulsets` only (get, list,
create, patch, delete). So the controller has no RBAC write and no Secret
write in a target. Every remote write is recorded by the `fleet_audit` log
target: one event per write, with the cluster, verb, key, owner and outcome.
The event never holds the spec or a token.

The owner of the target cluster makes the namespace and applies
[examples/fleet-remote-role.yaml](examples/fleet-remote-role.yaml). The
controller does not make namespaces or Roles.

Remote cluster targets have no live evidence yet.

The certificate module is a current reusable mechanism. It does not make any
app operator own certificates until that app composes an issuer, identities,
Secrets, readiness, and a gate. Public CA ConfigMap convergence,
failure-domain-scoped placement helpers, controller-driven member rollout, the
service profile engine, per-shard topology, membership changes, resharding,
shard routing, managed certificates, and instance data retention are future
shared outcomes.

## Contract discovery

| Need | Source of truth |
|---|---|
| Public Rust API | `cargo doc -p service-k8s --no-deps` |
| Crate surface | `crates/service-k8s/src/lib.rs` |
| Managed service contract | `crates/service-k8s/src/application/operator/managed_service.rs` |
| Controller order and failure behavior | `crates/service-k8s/src/interfaces/operator.rs` and its submodules |
| Operator entry points and leadership | `crates/service-k8s/src/app/operator.rs`, `crates/service-k8s/src/application/operator/leadership.rs` |
| Workload render inputs | `crates/service-k8s/src/infrastructure/manifest.rs` and its submodules |
| Executable behavior | `cargo test -p service-k8s` |
| Planned engine, topology, scaling, trust, placement, and rollout outcomes | [ROADMAP.md](ROADMAP.md), [ADR 0002](../../docs/adr/0002-core-owned-service-operations.md) |

## Capabilities

Every entry below is an equal library capability. Each source states its direct
contribution.

### Capability index

| Capability | ID | User promise | Sources |
|---|---|---|---|
| Managed reconciliation | `managed-reconciliation` | Reconcile a namespaced service CR into owned Kubernetes children with leader failover and status. | `crates/service-k8s`, `external:kubernetes` |
| Workload rendering | `workload-rendering` | Compose common Deployment and StatefulSet workload contracts without duplicating Kubernetes envelopes. | `crates/service-k8s`, `external:kubernetes` |
| Identity and access rendering | `identity-access-rendering` | Render an audience-bound projected token and scoped RBAC object shapes from app-owned policy inputs. | `crates/service-k8s`, `external:kubernetes` |
| Lifecycle and status projection | `lifecycle-status-projection` | Validate shutdown budgets and publish stable Kubernetes conditions from service facts. | `crates/service-k8s`, `external:kubernetes` |
| Stateful planning and PVC growth | `stateful-planning-pvc-growth` | Plan shard or replica changes and grow eligible PVC objects without hiding unsupported shrink. | `crates/service-k8s`, `external:kubernetes` |
| Certificate lifecycle | `certificate-lifecycle` | Reconcile scoped certificate material, rotation, projection, and status through an injected issuer. | `crates/service-k8s`, `external:kubernetes`, `external:certificate-authority` |

The shared stateful-instance render adapter preserves service-owned identity,
image, storage, and lifecycle. The library does not adopt a runtime or choose
the service's persistence policy.

### Managed reconciliation

- ID: `managed-reconciliation`
- Promise: Watch a service CR, apply its owned children under one field manager,
  observe readiness, publish Events and metrics, and update status through one
  active leader.
- Sources:
  - [`crates/service-k8s`](./) provides `ManagedService`, the generic controller,
    dynamic server-side apply, ownership-checked prune, leader election,
    readiness observation, Events, and controller metrics.
  - `external:kubernetes` stores CRs and children, enforces RBAC and field
    ownership, provides Leases, and reports workload readiness.
- Gate: `cargo test -p service-k8s`

### Workload rendering

- ID: `workload-rendering`
- Promise: Render common workload, Service, identity, storage, security,
  disruption, and rollout envelopes from service-owned inputs.
- Sources:
  - [`crates/service-k8s`](./) provides workload-neutral helpers plus separate
    Deployment and StatefulSet composition surfaces.
  - `external:kubernetes` defines and executes the rendered workload API.
- Gate: `cargo test -p service-k8s`

### Identity and access rendering

- ID: `identity-access-rendering`
- Promise: Render a matching projected-token volume and mount plus explicit
  Role, RoleBinding, and ClusterRoleBinding object shapes from caller inputs.
- Sources:
  - [`crates/service-k8s`](./) provides one-value token projection, explicit
    ServiceAccount subjects, named RBAC rules, owner-safe object shapes, and
    wildcard detection.
  - `external:kubernetes` issues and rotates the projected token, stores the
    RBAC objects, and evaluates their permissions.
- Gate: `cargo test -p service-k8s`

### Lifecycle and status projection

- ID: `lifecycle-status-projection`
- Promise: Reject invalid termination budgets, render standard probes, and
  preserve condition transition times while observed state is unchanged.
- Sources:
  - [`crates/service-k8s`](./) provides lifecycle validation, probe rendering,
    clock-free condition facts, and deterministic condition projection.
  - `external:kubernetes` runs probes and stores the conventional condition
    fields consumed by `kubectl wait` and other controllers.
- Gate: `cargo test -p service-k8s`

### Stateful planning and PVC growth

- ID: `stateful-planning-pvc-growth`
- Promise: Return explicit shard and replica plans and grow only PVCs whose
  current StorageClass permits expansion.
- Sources:
  - [`crates/service-k8s`](./) provides pure planners, quantity parsing, grow,
    no-op, shrink-refusal decisions, scoped listing, and PVC patching.
  - `external:kubernetes` supplies StatefulSet, PVC, and StorageClass semantics
    and enforces expansion support.
- Gate: `cargo test -p service-k8s`

### Certificate lifecycle

- ID: `certificate-lifecycle`
- Promise: Reconcile certificate requests and rotation without coupling a
  service to one certificate authority implementation.
- Sources:
  - [`crates/service-k8s`](./) provides certificate profiles, state transition,
    digest, rotation, projection, status, issuer interface, and Kubernetes
    storage adapter.
  - `external:kubernetes` stores projected certificate material and scoped
    reconciliation state.
  - `external:certificate-authority` verifies requests and issues the signed
    certificate through the injected issuer contract.
- Gate: `cargo test -p service-k8s`

## Supporting documents

| Document | Use it for |
|---|---|
| [STATUS.md](STATUS.md) | Current support boundaries and evidence |
| [ROADMAP.md](ROADMAP.md) | Future shared outcomes and non-goals |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Edit rules and required verification |
