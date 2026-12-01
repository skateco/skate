# Proposal

## Why

Under `--userns=auto`, podman gives a pod the first free 1024-ID block each time it starts. A pod recreated after an edit or crash can get a different block, and then can't write its own volume's files. This was reproduced on a v1.0 node: the old files showed as `65534:65534` and appends failed with `Permission denied`. Skate also doesn't track volumes. A `claimName` silently becomes a node-local podman volume that nothing records, lists or protects. A recreated pod can be re-scored onto another node and start with an empty volume.

## What Changes

- Add the `PersistentVolumeClaim` and `StorageClass` kinds. A PVC is recorded on every node, the way Secrets are, so any reachable node knows a volume's home node and UID base.
- Add the built-in `skate-local` class, which is the default (`storageclass.kubernetes.io/is-default-class`). A volume is created on the node where its first pod lands, and every later pod using it is placed on that node only. If the home node is cordoned or unreachable, the pod isn't created and apply reports why.
- A pod `claimName` with no PVC object gets an implicit PVC in the default class, so existing manifests keep working.
- Every pod that mounts a PVC runs with a UID range that skate picks once per PVC, cluster-wide, from a dedicated subuid region. It passes the range as `--userns=auto:uidmapping=0:<base>:1024,gidmapping=0:<base>:1024`. A pod runs in one range, so a new PVC mounted together with PVCs that already have a range takes theirs. Pods without volumes keep plain `--userns=auto`.
- Each node checks that a pod's UID base is a block of its pinned region before playing it, so a manifest that bypasses the CLI can't map container root onto a host account.
- Node setup adds a `/etc/subuid` and `/etc/subgid` region reserved for pinned ranges, separate from the `containers` region.
- Podman volumes for PVCs get namespaced names, `skate-<ns>_<claim>`, so `claimName: data` in two namespaces no longer shares one volume. `_` separates the parts because no Kubernetes name may contain it, so the name is unambiguous.
- Each Deployment replica gets its own volume per claim, `skate-<ns>_<claim>_<i>`.
- Claims in DaemonSets and CronJobs stay bare podman volumes named after the `claimName`, with plain `--userns=auto` and no PVC.
- Deleting a pod never deletes its volume. Deleting the PVC does.
- `skate get pvc` and `skate describe pvc` show the class, home node, UID base and size.
- **BREAKING**: data in v1.0 bare podman volumes (named after a bare `claimName`) is not migrated. Pods start with new, empty namespaced volumes, and the old volumes are left on their nodes untouched. UPGRADING.md explains how to back up an old volume and restore it into the new one by hand.

## Capabilities

### New Capabilities
- `persistent-volumes`: PVC and StorageClass resources, the `skate-local` class, implicit claims, volume placement, stable UID ownership, and the volume lifecycle.

### Modified Capabilities

## Impact

- Code: `supported_resources.rs` (new kinds), `scheduler.rs` (`plan_pod` placement on the home node, PVC planning copied to every node), `util.rs` (`--userns` argument), `admission/` (PVC references), `skatelet/admin/setup.rs` and `node_spec.rs` (subuid region), the skatelet database (PVC records), `get` and `describe`.
- Nodes: one new subuid/subgid entry per node, written by `skate create node` and `skate upgrade node`.
- Docs: README storage section, UPGRADING note on restoring v1.0 volume data by hand.
- Unlocks `add-movable-storage-class`.
