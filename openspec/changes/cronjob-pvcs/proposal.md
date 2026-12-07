# Proposal

## Why

A `claimName` in a CronJob skips PVC handling. Each run mounts a plain podman volume named after the claim, which is shared with any namespace using the same name and runs under plain `--userns=auto`. So a run can get a different UID block from the last run and lose write access to its own files. That is the bug PVCs were added to fix. A PVC the user applies for the claim is stored and then silently ignored. A CronJob runs on one node, so nothing stops it from following a PVC's home node like a pod. DaemonSets can't do that, because they run on every node and a PVC has one home node.

## What Changes

- **CronJob claims are PVCs.** A claim in a CronJob's pod template:
  - gets an implicit PVC when it has none
  - is played from volume `skate-<namespace>_<claim>` with the PVC's pinned UID base, like a pod's claim
  - shares the UID-base rules with the pods and PVCs applied with it
- **CronJobs run on the PVC's home node.** The first apply places the CronJob normally and makes its node the home of PVCs that have none. Later applies keep it on the home node. A `skate-local` CronJob fails, as a pod does, when its home node can't take it.
- **CronJobs move with `skate-movable` volumes.** A CronJob is placed by the same volume-aware scoring and `moveMargin` as a pod. A move goes in four steps:
  1. Suspend the CronJob on the source, which also stops any active run.
  2. Copy the volumes.
  3. Remove the CronJob from the source.
  4. Create it on the target.

  A failure before step 3 resumes it on the source.
- **`spec.suspend` works.** Skate ignores it today. A suspended CronJob keeps its record but has no running timer, doesn't run at apply, and has any active run stopped. `skate get cronjob` shows the real `SUSPEND` value. As with pods, nothing moves while another pod or CronJob mounts the same PVCs.
- **A PVC a CronJob mounts can't be deleted.** `skate delete pvc` and the web UI refuse while a CronJob mounts the PVC, naming the CronJob.
- **DaemonSet claims stay bare, with a warning.** `skate apply` prints a warning for each claim a DaemonSet mounts. The warning says it's a plain podman volume on each node, not a PVC. Nothing else changes for DaemonSets.
- **BREAKING:** after upgrading, a CronJob's next apply moves it to a new, empty `skate-<namespace>_<claim>` volume. The old bare volume stays on its node untouched, and UPGRADING.md's restore steps cover it.

## Capabilities

### New Capabilities

- `cronjobs`: how a node runs CronJobs. This change adds `spec.suspend`.

### Modified Capabilities

- `persistent-volumes`: CronJob claims become PVCs, and DaemonSet claims get an apply warning. Deleting a PVC is also refused while a CronJob mounts it. This capability's spec is still in the unarchived change `add-local-storage-class`, so archive that change before this one.
- `volume-moves`: CronJobs are placed and moved like pods. A CronJob mounting a PVC also blocks moves of it, as another pod does. This capability's spec is still in the unarchived change `add-movable-storage-class`, so archive that change before this one.

## Impact

- `src/scheduler.rs`: CronJob planning binds claims, adds implicit PVCs and uses `pvc_placement`, including moves. A CronJob mounting a PVC counts as sharing it. The DaemonSet warning is added here.
- `src/volume_move.rs`: a move suspends, removes, resumes and creates a CronJob as well as stopping and starting a pod.
- `src/controllers/cronjob.rs` and `src/get/cronjob.rs`: `spec.suspend` on the node and in `skate get cronjob`.
- `src/controllers/cronjob.rs` and `src/util.rs`: a cron run creates the PVC volumes and plays with the pinned UID range, sharing the code that `kube play` of a pod uses.
- `src/api/actions.rs` and `src/refresh.rs`: the PVC delete check also looks at CronJobs, and the refresh for removing a PVC fetches CronJobs.
- README.md and UPGRADING.md.
