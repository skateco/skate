# Proposal

## Why

A `claimName` in a CronJob skips PVC handling. Each run mounts a plain podman volume named after the claim, which is shared with any namespace using the same name and runs under plain `--userns=auto`. So a run can get a different UID block from the last run and lose write access to its own files. That is the bug PVCs were added to fix. A PVC the user applies for the claim is stored and then silently ignored. A CronJob runs on one node, so nothing stops it from following a PVC's home node like a pod. DaemonSets can't do that, because they run on every node and a PVC has one home node.

## What Changes

- **CronJob claims are PVCs.** A claim in a CronJob's pod template:
  - gets an implicit PVC when it has none
  - is played from volume `skate-<namespace>_<claim>` with the PVC's pinned UID base, like a pod's claim
  - shares the UID-base rules with the pods and PVCs applied with it
- **CronJobs run on the PVC's home node.** The first apply places the CronJob normally and makes its node the home of PVCs that have none. Later applies keep it on the home node and fail, as for pods, when that node can't take it. CronJobs never trigger a volume move. A `skate-movable` PVC that a CronJob mounts doesn't move when another pod using it is placed.
- **A PVC a CronJob mounts can't be deleted.** `skate delete pvc` and the web UI refuse while a CronJob mounts the PVC, naming the CronJob.
- **DaemonSet claims stay bare, with a warning.** `skate apply` prints a warning for each claim a DaemonSet mounts. The warning says it's a plain podman volume on each node, not a PVC. Nothing else changes for DaemonSets.
- **BREAKING:** after upgrading, a CronJob's next apply moves it to a new, empty `skate-<namespace>_<claim>` volume. The old bare volume stays on its node untouched, and UPGRADING.md's restore steps cover it.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `persistent-volumes`: CronJob claims become PVCs, and DaemonSet claims get an apply warning. Deleting a PVC is also refused while a CronJob mounts it. This capability's spec is still in the unarchived change `add-local-storage-class`, so archive that change before this one.

## Impact

- `src/scheduler.rs`: CronJob planning binds claims, adds implicit PVCs and uses home-node placement. Moves of PVCs a CronJob mounts are blocked, and the DaemonSet warning is added here.
- `src/controllers/cronjob.rs` and `src/util.rs`: a cron run creates the PVC volumes and plays with the pinned UID range, sharing the code that `kube play` of a pod uses.
- `src/api/actions.rs` and `src/refresh.rs`: the PVC delete check also looks at CronJobs, and the refresh for removing a PVC fetches CronJobs.
- README.md and UPGRADING.md.
