# Design

## Context

The scheduler replicates Ingresses, while node setup writes both source defaults and metrics to /etc/skate/ingress.json. The renderer reads that file and checks each Ingress for an override. The CLI independently hardcodes the class. The completed but unarchived private-ingress-by-default change describes that earlier selection and upgrade contract. Its peer checks, challenge handling and activation safeguards still apply.

## Goals / Non-Goals

Keep class selection deterministic on each node, support shared policy edits and make exported resources sufficient to reproduce access. Keep the existing listeners, peer-address checks and metrics configuration. Exclude new controllers, trusted proxies, automatic policy conversion and changes to who may select a public class.

## Decisions

### Store independent class resources

Use the Kubernetes IngressClass type and a single policy annotation. For example, an administrator can apply this class and select it with `spec.ingressClassName: vpn` in any namespace.

```yaml
apiVersion: networking.k8s.io/v1
kind: IngressClass
metadata:
  name: vpn
  annotations:
    skate.io/allow-source-ranges: "10.13.13.0/24,fd00:13::/64"
spec:
  controller: skate.io/ingress
```

A separate parameters resource would introduce a second reference and deletion lifecycle for one list. Reuse typed CIDR parsing, trimming, canonicalization and deduplication. Reject empty entries and unsupported controllers on both client and node. Preserve the policy key specifically on this kind throughout validation, hashing, edit and neat export. All other internal metadata cleanup stays intact.

Follow StorageClass for cluster scope, internal storage under `skate`, admin writes, SQLite replication, generation tracking and conflict reporting. Extend kind registration, catalogue, CLI and node dispatch. Resolve one class name from the Ingress spec for both summaries and rendering. Leave omission intact on export. A fixed default avoids ambiguous default annotations and allows an offline reader to show the selected name.

### Provision before activating routes

Seed protected records on first node provisioning or explicit cluster resource creation only after a full refresh proves every node has no classes using the ranges in the ingress-classes spec. On an existing cluster with no class resources, initialize the same records explicitly through cluster resource creation. Never derive them from legacy settings. Repeated provisioning retains stored edits. A joining node must import current records, including edited protected classes, before copying Ingresses. Move this ahead of the existing late StorageClass copy. If the class catalogue cannot be established, defer dependent routes. Never recreate a missing class with broader seed values during rendering.

Order classes before Ingresses across files and Lists. Resolve references against accepted classes in the same apply and existing state. A failed class write must block dependent activation on that node. Require the selected class to have the same generation and manifest hash on every node before scheduling an Ingress. During initial setup, release the write lease before asking for confirmation and recheck the preview under the lease before writing. Allow unattended acknowledgement with `--accept-ingress-classes`.

### Serialize reference checks and policy activation

Use the cluster write lease for mutations. Reject protected names on every deletion path before scheduling or tombstone creation. For custom deletes, require a complete, refreshed cluster view and scan all namespaces before any delete. An offline node could hold the sole reference. Recheck locally under the ingress lock, including manifest deletes and reconciliation of stale copies. Reject references created concurrently with deletion.

Reuse the ingress controller's lock, pending marker, staged OpenResty validation and generation verification. Resolve stored classes once per render. For a proposed Ingress reject unknown names before storage. For an already stored route with an unresolved policy render a deny-all application guard, preserving the isolated challenge handler. Never silently omit the host and let a default virtual host serve it.

Validate class fields and render the candidate before changing policy for existing routes. When the proxy is running, run `nginx -t` before persistence. When it is stopped, save the desired class as pending, report the failure and require staged validation on retry before activation. For a valid class edit mark pending, persist the desired generation, regenerate routes from stored manifests and verify activation. Retain pending state on failure for the routes timer. Report failed and unreachable nodes explicitly. Replay even an unchanged class to verify activation and allow convergence after partial success. An invalid edit fails before persistence. Avoid rewriting Ingress records to embed ranges, which would leave stale copies after edits.

### Remove both legacy policy inputs

Keep only metrics settings in cluster and node ingress configuration. Remove the old range field, override parsing, setup diagnostics and upgrade expectations. Treat the old Ingress annotation as inert metadata. The closed cluster configuration schema rejects the removed key. Replace node settings during setup without importing old ranges. Keep the metrics allowlist and capability checks independent.

## Risks / Trade-offs

- A narrower old override may have protected a sensitive route. Document the breaking change and require an operator review of class assignments before exposing updated nodes.
- A disconnected node or failed reload may keep serving an older, broader policy. Report incomplete activation and advise operators to keep affected nodes out of traffic until verified. Cluster writes cannot make worker reloads atomic across hosts.
- Editing a protected class changes every consumer, including implicit users of `internal`. Show the actual ranges in class listings and document that names alone do not guarantee exposure.

## Rollout

There is no migration or compatibility mode. Document a coordinated CLI and skatelet update with traffic drained, removal of obsolete configuration, class initialization and explicit application of desired policies. Verify access on each node before restoring traffic. If rolling back, keep traffic drained until the older configuration and routes have been independently verified. Reconcile the superseded source-selection and migration deltas when archiving the earlier ingress work so they cannot restore the removed behavior.

## Review safeguards

Require ingress-classes-v1 from all configured nodes for class writes, Ingress apply and cluster resource provisioning. Keep node upgrades possible. Before seeding, show stored Ingress selections and ranges. Stop for unresolved names until corrected or explicitly acknowledged. Only copy consistent peer records on join. Fail on divergent peers. Run reference checks against every node before deletion, including UI dispatch. Report partial deletes and allow retry after correcting stale references. Ignore the obsolete field solely when reading existing node settings so a timer racing setup can render denial. Write metrics settings before setup reconciliation. Keep routes denied until classes exist.
