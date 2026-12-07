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
- Reuse the pod code paths instead of a second copy for CronJobs, including volume moves.

**Non-Goals:**
- DaemonSet PVCs, whether one per node or otherwise.
- Adopting the old bare volumes.
- Replaying a run that a move stopped (beyond what resuming does, see Risks).
- A `skate` command for suspending. Users set `spec.suspend` and apply.

## Decisions

### D1. Bind claims in the stored template

`plan_cronjob` builds a pod from the job template (the template's metadata with the CronJob's namespace) and runs `bind_claims` on it with no ordinal. It then writes the rewritten spec and labels back into the template before hashing.

- The stored manifest then carries `claimName: skate-<ns>_<claim>`, `skate.io/uid-base` and `pvc.skate.io/<claim>`. `cronjob_pod` already copies template labels onto each run's pod, so the node needs nothing from the CLI at run time.
- `mounted_claims` returns a CronJob's template claims. That covers implicit PVCs, the UID-base sharing between the claims a pod mounts (`claim_siblings`), and planning PVCs before the CronJob.
- **Alternative:** resolve the claims on the node at each run. This was rejected because the node doesn't plan PVCs or UID bases, and the CLI already does it for pods.

### D2. Placement goes through `pvc_placement`

`plan_cronjob` calls `pvc_placement` on its template pod (built as `cronjob_pod` builds it, so the claim labels are present) and maps the result as `plan_pod` does:

- **`Free`:** placement is as today, and after the create `record_home_node` runs with the template pod, as it does for pods.
- **`Home(n)`:** the create operation's node is `n`. The existing CronJob stays unchanged only if it already runs on `n` and its hash is unchanged. An existing CronJob on another node is deleted first.
- **`Move(mv, target)`:** see D6.
- **Error** (cordoned, unhealthy, unreachable or missing home, or claims on different nodes): the CronJob gets one `Info` operation carrying the error, like a pod. No delete is planned, so an existing CronJob is left in place.

The create path in `schedule` stops choosing a node from scratch for a CronJob without one. It uses `pvc_home` on the template pod first, as it already does for pods, because an earlier operation of the same apply may have set a home.

### D6. Moving a CronJob

A move reuses `VolumeMove` and `run_move`. `op.resource` is the CronJob, and `start_on` already applies any resource.

**`stop` becomes an enum, `Stop::Pod(Pod)` or `Stop::CronJob(CronJob)`**, holding the existing object on the source. `run_move` then runs these steps:

| Step | Pod | CronJob |
|---|---|---|
| before the copy | remove the pod (as now) | apply the stored CronJob with `spec.suspend: true` (D7) |
| copy | send the volumes | send the volumes |
| after the copy | (nothing) | remove the CronJob from the source |
| start | `start_on` the target | `start_on` the target |
| failure before the removal | `start_on` the source with `op.resource` (as now) | re-apply the CronJob on the source with `op.resource`, which isn't suspended, so its schedule resumes |
| failure after the removal | n/a | `start_on` the source, as for a pod |

- **Why suspend, not remove, before the copy:** the source keeps its record and units until the data is safely on the target. Resuming on failure is then one apply, the same call as re-creating.
- **Why not wait for an active run:** runs have no upper bound, and a move already stops a running pod.
- **`switch_home`:** it calls `record_home_node` for a CronJob's template pod as well as for a pod. Its messages say "CronJob" or "pod" from the resource kind.

### D7. `spec.suspend` on the node

`CronjobController::apply` stores the manifest either way. Then:

- **`suspend: true`:**
  - It writes the unit files, then runs `systemctl stop` and `systemctl disable` on the timer.
  - It runs `systemctl stop` on the service, to end a `kube play -w` run.
  - It runs `podman pod rm -f crn-<name>.<ns>`, ignoring "no such pod", so no run is left writing even if the service stop didn't end it.
  - It skips the run at apply.
- **Otherwise:** it behaves as today, running the job at apply and enabling and starting the timer.

Other details:
- The manifest hash includes `suspend`, so suspending and resuming plan as changes. The CLI recreates the CronJob as for any edit, with delete then create on the same node.
- `skate get cronjob` reads `SUSPEND` from the manifest.
- **Deviation from Kubernetes:** Kubernetes lets active jobs finish on suspend. Skate stops them, so that suspend can guarantee the volumes are still. This is documented in the README.

The `shared` check in `pvc_placement` counts two kinds of user:
- pods mounting the claims, other than the one being placed and other than the CronJob's own run pod
- CronJobs in the namespace whose template labels name any of the claims, other than the one being placed

This keeps a pod from moving a PVC out from under a CronJob, and the other way round.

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
- **Killed runs:** a move kills an active run partway through → the plan shows the move before it happens (`--dry-run`), and the next scheduled run starts on the target.
- **Runs the CLI doesn't know about:** a run may start between the refresh and the move → suspend works on the node, not from the CLI's state, so it stops whatever runs there.
- **Resume runs the job:** resuming after a failed move is an apply, so the job runs once at once → it is the run the move stopped, so this is acceptable.

## Migration Plan

- Upgrade the CLI and skatelets together. An older skatelet's cron run ignores the labels and plays the `skate-<ns>_<claim>` volume with plain `--userns=auto`.
- On rollback, an older CLI's next apply rewrites the template back to the bare claim name.
