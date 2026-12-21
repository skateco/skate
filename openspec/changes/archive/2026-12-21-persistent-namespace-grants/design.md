# Design

## Context

The Namespace variant exists for deletion. The manifest parser lacks it, scheduling reaches an unfinished branch and node apply ignores it. Today the client builds a complete policy in NodeSpec, even when reconfiguring peers. Admission reads the root-owned file for each request. The gateway already protects the system namespace, but a Namespace named `monitoring` has no parent namespace to trigger that check.

## Goals / Non-Goals

Preserve deploy-only first use and node-local enforcement. A single resource should describe an empty namespace and its optional grants. Keep the existing grant schema, system isolation and admin password handling. Exclude quotas, user binding, eviction of running pods and changes to IngressClass.

## Decisions

### Persist every Namespace

Use the existing per-node SQLite resource store with one record per name. Give Namespace its own cluster-scoped key distinct from the contents selected during namespace deletion. Keep storage details out of exports. A separate AccessPolicy would introduce two lifecycles for the same name and leave empty namespaces unrepresented.

```yaml
apiVersion: v1
kind: Namespace
metadata:
  name: monitoring
  annotations:
    admission.skate.io/grants: |
      hostPID: true
      hostPath:
        - prefix: /proc
          readOnly: true
```

Parse the annotation into the existing Grants type on both sides. Reject invalid or repeated keys, reserved grant targets (`skate`, `defaults`) and invalid paths. Keep a plain namespace named `defaults` grant-free. Compare normalized grants so formatting does not trigger a rewrite. A plain Namespace needs only a name.

Plan a Namespace stage before existing apply stages, preserving the IngressClass order introduced by #425. Collect every target across files and Lists, prefer explicit documents and reject ambiguous duplicate definitions. Synthesize create-if-absent operations for missing names, including non-pod resources. Persist on every configured node including cordoned ones. Require full connectivity for creation, repair and deletion. Reuse an existing synchronized record without rewriting it. On failure skip dependents across all nodes. Check local existence and deletion state at the node even for direct gateway requests. A missing record cannot confer privileges.

### Authorize transitions using both old and new state

Use a kind-specific decision alongside the reserved-namespace rules. An incoming grants annotation or an existing protected record requires the admin SSH session and password sudo for a replacement, edit or delete. A synthesized first-use operation can only insert an unprivileged record if absent. Applying a full manifest without an annotation to a granted namespace is an explicit revocation. Show that in the plan and require sudo. Ordinary workload operations never send a replacement.

Preflight whole gateway requests, including Lists and all delete forms, and recheck under the node write lock. Reject protected mutations, system record changes and attempts to bypass checks through tombstones, repair or generated metadata. Audit rejection. Never trust a client-supplied protection flag. Redact grants before deploy responses, including refresh, raw get, caches, UI and diagnostic output. Expose protection status and opaque revision for comparison. Use admin reads for full exports and editing. Omit protected documents from ordinary structured exports with a warning so a redacted manifest cannot act as a revocation.

### Activate a verified policy on each node

Keep SQLite authoritative and compile its approved grants with the installed skatelet's built-in policy. This retains the current local admission interface. Under a shared policy lock validate the candidate, stage a root-owned file, commit records with a pending revision, atomically rename the file, verify and clear pending. Serialize mutations and have admission check the marker and active revision under the same lock. Refuse privileged admissions on missing, corrupt or pending effective state. Retry from durable records, including after a crash between commit and rename. Grant-free automatic creation must leave the policy file unchanged.

Acquire the cluster write lease before refreshing all configured nodes. Check compatibility, admin authentication, generation, content and activation state before a grant mutation. Carry per-node expected copies over the admin path, which currently bypasses the scheduler's normal expected-copy check. A missing grant-bearing replica, mismatched grants or pending activation blocks dependent placement and joins. Show per-node state to the admin. Explicitly reapply a reviewed complete Namespace under sudo to repair at a common generation above conflicting copies. Recheck even unchanged copies and verify all activations. Grant-free missing records can be filled from a consistent inventory. Never let generic timestamp selection, reschedule or tombstone cleanup reconcile grants.

### Delete in two stages

Preflight permissions and connectivity before marking the record deleting on every node. Block new admissions and resource creation for that name. Keep the existing cleanup order and error aggregation across contents. After all nodes confirm cleanup, finalize record removal and policy regeneration. A failed operation retains deletion progress for idempotent retry, including when a peer already finalized. Block name reuse until all peers agree. Reuse begins without grants.

## Risks / Trade-offs

- Partial network failure → A write lease cannot make activation atomic across nodes. Report every unverified node and keep it out of service until repaired. An isolated node may still enforce its previous grants. Never claim successful revocation before every node confirms it.
- Increased coordination → First use and policy writes need every node. Existing workloads continue running. Avoid rewriting namespaces on routine applies.
- Stale migration input → Show installed grants and proposed changes to an administrator before applying. An unannotated generated record could revoke a locally installed grant. Resolve mismatches explicitly.
- Concurrent inventory changes → Pause writes during export and upgrade. The three discovery queries do not share a snapshot.

## Migration Plan

1. Back up the old config, node databases and installed policies. With the old CLI still on PATH, run `hack/migrate-access-policy.py --context production --discover > namespaces.yaml` in a Python environment with ruamel.yaml. Add repeated `--namespace` for empty names known only to operators. Inspect the result. The script makes no changes on nodes.
2. Remove the legacy policy key from the active config after backup. Upgrade all nodes before applying Namespace documents. Version setup and reject older policy-bearing specs. On first upgrade backfill local resource names and valid installed custom grants under sudo in a single marked conversion. Rebuild shipped grants from the installed version. Refuse unrepresentable policy, preserving the original file. Never repeat the import after revocation.
3. Compare the union of node records and the generated inventory, including node-only grants. Resolve missing or conflicting records with reviewed manifests. Run `skate apply --context production --dry-run -f namespaces.yaml`, then apply without dry-run and verify all replicas, admin export and representative admission decisions before resuming writes.
4. For new clusters seed system and default records. For joins transfer the verified admin inventory before enabling workload writes or copying dependent resources. Reconfiguration and upgrades retain current records.
5. For rollback pause writes, export current effective grants under sudo and reconcile them with the backup. Restore compatible binaries, database and legacy config together. Verify every node's policy before reopening access so a stale backup cannot restore revoked privileges.
