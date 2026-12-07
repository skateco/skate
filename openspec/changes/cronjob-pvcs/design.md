# Design

## Context

- Pods and Deployment replicas get PVC handling at plan time in `DefaultScheduler`:
  - `implicit_pvcs` adds PVCs for claims that have none, using `mounted_claims`, which covers only Pods and Deployments.
  - `bind_claims` rewrites each `claimName` to `skate-<ns>_<claim>[_<ordinal>]`, and labels the pod with `skate.io/uid-base` and `pvc.skate.io/<claim>`.
  - `pvc_placement` and `pvc_home` pick the node.
  - `record_home_node` gives PVCs without a home the node the pod was created on.
- On the node, `apply_play_with_subuid` reads those labels and rewritten names (`pinned_volumes`), and checks that the base is a block of the node's `skate-pinned` region. It creates missing volumes with their labels (`ensure_pvc_volumes`), then plays with `--userns=auto:uidmapping=0:<base>:1024,…`.
- A CronJob is planned by `plan_cronjob`:
  - With no node set, the create operation goes to `pod_scheduler.choose_node` on a pod built from the CronJob's metadata.
  - The skatelet stores the manifest and writes systemd units.
  - Each run (`CronjobController::run`) builds the pod with `admission::cronjob_pod`, which copies the template's labels onto it, then runs `podman kube play` with plain `admit_pod` userns. It skips the pinned path and never creates labelled volumes.
- `check_pvc_deletable` looks only at running pods' `pvc.skate.io/<claim>` labels, so a CronJob between runs doesn't count. `InfoScope::removing(&[PersistentVolumeClaim])` fetches pods and PVCs but not CronJobs.
- Namespace delete on the skatelet already deletes PVCs last, after CronJobs.

## Goals / Non-Goals

**Goals:**
- A CronJob run gets the same volume name, UID range and home node as a pod mounting the claim.
- Reuse the pod code paths instead of a second copy for CronJobs.

**Non-Goals:**
- DaemonSet PVCs, whether one per node or otherwise.
- Moving a CronJob's volumes to another node.
- Adopting the old bare volumes.

## Decisions

### D1. Bind claims in the stored template

`plan_cronjob` builds a pod from the job template (the template's metadata with the CronJob's namespace) and runs `bind_claims` on it with no ordinal. It then writes the rewritten spec and labels back into the template before hashing.

- The stored manifest then carries `claimName: skate-<ns>_<claim>`, `skate.io/uid-base` and `pvc.skate.io/<claim>`. `cronjob_pod` already copies template labels onto each run's pod, so the node needs nothing from the CLI at run time.
- `mounted_claims` returns a CronJob's template claims. That covers implicit PVCs, the UID-base sharing between the claims a pod mounts (`claim_siblings`), and planning PVCs before the CronJob.
- **Alternative:** resolve the claims on the node at each run. This was rejected because the node doesn't plan PVCs or UID bases, and the CLI already does it for pods.

### D2. Placement follows `pvc_home`, never `pvc_placement`

- A CronJob is placed with `pvc_home` on its template pod (built as `cronjob_pod` builds it, so the claim labels are present).
- **When a home exists:** `plan_cronjob` sets the create operation's node to it. It keeps the existing CronJob unchanged only if the CronJob already runs there and its hash is unchanged.
- **When no PVC has a home:** placement is as today, and after the create `record_home_node` runs with the template pod, as it does for pods.
- **When `pvc_home` fails** (cordoned, unhealthy, unreachable or missing node, or claims on different nodes): the CronJob's operations carry that error, like a pod's. No delete is planned, so an existing CronJob is left in place.
- **Why not `pvc_placement`:** a move copies volumes while a pod is stopped. A CronJob has no running pod to stop, and its runs are short, so a move rarely pays off. Moves can be added later.
- **Movable PVCs:** in `pvc_placement`, a CronJob in the namespace that mounts any of the claims counts as sharing, alongside pods that mount them. The pod then stays on the home node, so the CronJob is never stranded on the old node.

### D3. Cron runs use the pinned play path

- Split the userns and volume part of `apply_play_with_subuid` into `pinned_userns_arg(execer, mode, object, subuid_path)`. It returns the podman userns argument and creates missing PVC volumes.
- `CronjobController::run` calls it with the run's pod, so runs get the same subuid region check, labelled volumes and pinned mapping as `kube play`.
- The controller takes the subuid path as a field: `/etc/subuid` by default, and a temp file in tests.

### D4. Deleting a PVC checks CronJobs

- `check_pvc_deletable` also lists CronJobs in the PVC's namespace whose template labels include `pvc.skate.io/<claim>`. It refuses, naming each one as `<ns>/<name> on node <node>`.
- `InfoScope::removing` adds `CronJob` to the kinds whenever it removes PVCs.

### D5. DaemonSet warning at plan time

`plan_daemonset` prints one line to stderr for each claim in its template:

> warning: DaemonSet web/agent mounts claim data as a plain podman volume on each node; DaemonSet claims aren't PersistentVolumeClaims, so the volume is shared with other namespaces using that name and gets no stable owner

- It is printed whether or not a PVC with that name exists, because the claim behaves the same either way.
- Dry runs print it too.

## Risks / Trade-offs

- **Old data:** existing CronJobs move to a new, empty volume on their next apply → listed as **BREAKING** in the proposal. UPGRADING.md's restore steps apply, with the CronJob's node as the home node.
- **Implicit PVC on another node:** the CronJob's first placement may pick a different node from the one holding its old bare volume → the restore steps already import on the PVC's home node, which `skate describe pvc` shows.
- **Overlapping runs:** concurrent runs of one CronJob share a UID block → this is the same as Deployment replicas sharing a PVC's base, and is intended.

## Migration Plan

- Upgrade the CLI and skatelets together. An older skatelet's cron run ignores the labels and plays the `skate-<ns>_<claim>` volume with plain `--userns=auto`.
- On rollback, an older CLI's next apply rewrites the template back to the bare claim name.
