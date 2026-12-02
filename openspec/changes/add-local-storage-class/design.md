# Design

## Context

- Pods are played with `podman kube play --replace` and `--userns=auto` unless admission grants host identity (rootless-hybrid-hardening D1; `util.rs` builds the argument from admission's result).
- `plan_pod` (`scheduler.rs`) recreates a changed or non-running pod with `node: None`, so it is re-scored (`LeastPods`) and can land on any node.
- Admission allows `persistentVolumeClaim.claimName`, which podman turns into a named volume on whatever node runs the pod. Skate keeps no record of it.
- Secrets are already planned onto every node. Cluster state comes from refreshing every reachable node.
- Nodes run Ubuntu 24.04 with podman 4.9.3 and Fedora with podman 5.8.x. `/etc/subuid` holds `containers:<base>:1000000`, and the base differs per node (165536 on slop and slim, 655360 on flim).

## Spike results (home cluster, 2026-12-01)

| Test | Result |
|---|---|
| Plain `auto`, pod re-played 3× on an idle node | same block (165536) each time: stable only by luck |
| Plain `auto`: start a (writes file), start b, delete a, start c, start a again | c took a's old block (166560), a got 168608, a's file showed `65534:65534`, append denied |
| `podman volume export` on slop, import on slim, plain `auto` | tar holds host IDs (165536), pod on slim got 166560, old files `nobody`, append denied |
| `auto:uidmapping=0:2000000:1024,gidmapping=0:2000000:1024` on 4.9.3 (slop) and 5.8.7 (flim) | exact map `0 2000000 1024`, stable across re-plays, works outside the `containers` subuid range without a subuid entry |
| Same pinned base on two nodes, volume export on slop and import on slim | pod on slim sees `0:0`, appends to old files succeed |
| Empty new volume | podman chowns the volume root to the pod's container root on first mount |

## Goals / Non-Goals

**Goals:** a pod's volume stays writable across recreation; volumes are tracked, listed and namespaced; existing manifests keep working.

**Non-Goals:**
- Moving volumes between nodes (see `add-movable-storage-class`), surviving node loss, network or replicated storage, size quotas, `ReadWriteMany`.
- Migrating data from v1.0 volumes. Pods start with new, empty namespaced volumes; UPGRADING.md explains a manual export, import and ownership fix.
- Claims in DaemonSets and CronJobs. They stay bare podman volumes named after the `claimName`, played with plain `--userns=auto`, and get no PVC record. A DaemonSet has one pod per node, so one home node can't serve it, and CronJob pods are short-lived and played by a timer. This is a known limitation: their volumes still change owner when podman hands the pod a different block.

## Decisions

### D1. Pin a UID base per volume, cluster-wide

The CLI picks the base when it first plans a PVC. It chooses the lowest 1024-ID block in the pinned region that no PVC record on any node uses.

A pod runs in one UID range, so the PVCs it mounts must share a base. When a new PVC is mounted by a pod (in the applied set) together with PVCs that already have a base, it takes that base instead of a new block. PVCs applied in the same set as their pods are planned first, so a PVC planned later sees the base an earlier one got. Apply refuses a pod that mounts existing PVCs with different bases, and a new PVC whose pods' other PVCs have different bases, with an error naming each PVC and its base. Bases are never changed after allocation, because that would mean rewriting ownership. The base is stored on the PVC record and as a `skate.io/uid-base` label on the podman volume. A pod mounting the PVC is played with `--userns=auto:uidmapping=0:B:1024,gidmapping=0:B:1024`.

- The base is cluster-wide, not per node, so the same volume has the same host IDs everywhere. `add-movable-storage-class` can then copy it with plain export and import.
- Alternative, a per-node table in skatelet: it fixes recreation on the same node, but a move would need a remap step that rewrites ownership. Rejected.
- Alternative, refusing any pod that mounts two PVCs: breaks ordinary manifests with a data and a log claim. Rejected.
- Alternative, idmapped mounts or `:U`: the kube API that `kube play` reads can't express either (rootless-hybrid-hardening design), and `:U` rewrites ownership. Rejected.

### D2. A dedicated subuid region

Node setup appends `skate-pinned:<base>:<size>` to `/etc/subuid` and `/etc/subgid`. The region is allocated with the same non-overlapping logic as the `containers` entry (`setup.rs`), and it must be the same on every node, because bases are cluster-wide. The CLI chooses one region for the cluster, above every node's existing entries. By default the region starts at 102,400,000 and holds 1024 blocks of 1024 IDs (1,048,576 IDs); if a node already has entries above that, the region starts after the highest one, rounded up to a block. The cluster config records it, and the node spec carries it. Podman doesn't need the entry in rootful mode. The entry exists to stop `useradd` or another allocator from handing the same IDs to something else.

- Alternative, pinning inside the `containers` region: `auto` would hand a pinned block to another pod while the volume's pod is stopped. Rejected.

### D3. The PVC is a cluster-wide record

A PVC is planned onto every node, like a Secret, and stored in the skatelet database. Its fields are namespace and name, class, home node (empty until first use), UID base, and the requested size (informational). Every reachable node can therefore answer "where does this volume live" when the home node is down. The CLI also sees every UID base in use when allocating one.

Two applies running at once can both pick the same free block. Each record therefore also names the claim that allocated its block (`skate.io/uid-owner`); PVCs a pod mounts together share the block and its owner. A node refuses a PVC record whose base another record there holds for a different owner, so the later apply fails and is retried. On the retry, a PVC whose block clashes and that has no volumes yet (no home node) takes a fresh block; a PVC with volumes keeps its block over an unused one. Two clashing PVCs that both have volumes are refused with an error, since the volumes' file ownership can't be fixed automatically. Records without an owner are never counted as clashing.

### D4. `skate-local` placement

The `skate-local` class is built in, and it's the default unless another StorageClass carries `storageclass.kubernetes.io/is-default-class: "true"`. In `plan_pod`, a pod that mounts a PVC with a home node is created on that node, whatever the scores say. If the home node is cordoned or not in the refreshed state, the pod's operation fails with an error naming the PVC and its home node, and nothing is created elsewhere. The first pod to use a PVC is scored normally, and the chosen node becomes the PVC's home node.

### D5. Implicit PVCs and naming

When admission sees a `claimName` with no matching PVC in the manifest set or the cluster state, the CLI plans an implicit PVC in the default class, labelled `skate.io/implicit: "true"`. The podman volume name is `skate-<namespace>_<claim>`, or `skate-<namespace>_<claim>_<ordinal>` for Deployment replicas (from `_0`, even with one replica). Skate rewrites `claimName` to that name before `kube play`. The parts are separated by `_` because no Kubernetes namespace or object name may contain it, so a name parses back to exactly one (namespace, claim, ordinal); with `-`, `skate-a-b-c` could be namespace `a` and claim `b-c`, or namespace `a-b` and claim `c`.

### D6. Lifecycle

Deleting a pod or Deployment leaves its volumes in place. Deleting a PVC removes the record on every node and the podman volume on the home node, and is refused while a pod mounts it, and while its home node is unreachable (otherwise the volume would outlive its record and its block could be handed to another PVC). Deleting a namespace deletes its PVCs last, after the pods that use them. Scaling a Deployment down leaves the higher ordinals' volumes in place, and scaling back up reuses them.

### D7. Nodes check the UID base

The UID base reaches the node as the pod's `skate.io/uid-base` label, which anyone with deploy access could set. Before playing a pod that mounts PVC volumes, the node reads its own `/etc/subuid` and refuses the pod unless the base is a whole, aligned 1024 block inside its `skate-pinned` region, or if it has no such entry. Without this check, a deployer bypassing the CLI could set the base to 0 and map container root onto host root.

### D8. Other choices

- StorageClasses are cluster-wide, so their records are stored under the `skate` namespace and applied through the admin path.
- A PVC's class can't change after it's created; apply refuses the change.
- When a pod can't be placed because its home node is cordoned or unreachable, the pod already running (if any) is left alone, and only the new pod's operation fails.
- `skate create node` copies the existing PVC (and StorageClass) records to the new node unchanged, keeping their home nodes and UID bases.

## Risks / Trade-offs

- [The home node is down, so pods using its volumes can't be created anywhere] → Intended for `skate-local`, the same as k3s local-path. The error names the node.
- [UIDs above 1024 inside a container fall outside the pinned map] → The same 1024-ID size as podman's `auto` default, so behaviour doesn't change. A class parameter can raise it later.
- [Pods of one Deployment, or pods mounting PVCs that share a base, run on one node with the same host IDs] → They're the same workload's data, so sharing IDs between them is intended. Different workloads' PVCs never share a base unless a pod mounts them together.
- [The CLI allocates bases while some nodes are unreachable, and two allocations collide] → Bases come from PVC records on every reachable node. One reachable node is enough to see every base. If no node is reachable, nothing is applied anyway.
- [The pinned region overlaps an ID range another tool hands out later] → The subuid entry reserves it. Node setup refuses to proceed if an existing entry overlaps.

## Migration Plan

`skate upgrade node` adds the subuid region on every node. Volumes from v1.0 are not adopted: pods using a `claimName` get implicit PVCs and new, empty namespaced volumes on first apply, and the old bare volumes stay on their nodes untouched. UPGRADING.md explains how to copy an old volume's data into the new one by hand (`podman volume export`, `podman volume import` into `skate-<ns>_<claim>` on the home node, then shifting ownership to the PVC's UID base).

Rollback: an older CLI ignores PVC records, and pods fall back to plain `auto` with bare volume names, so they see the v1.0 volumes again, not the namespaced ones.
