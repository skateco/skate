# Design

## Context

See proposal.md for the motivation. What exists today:

- `skate cordon` sets a flag on the skatelet, and `NodeState::schedulable()` is false for a cordoned node.
- `plan_pod` treats a pod as unchanged only if its node is schedulable. Replanning an object whose pod is on a cordoned node therefore deletes that pod there and creates it on another node. No hash needs clearing.
- `plan_daemonset` runs the DaemonSet's pods on cordoned nodes too (as Kubernetes DaemonSets tolerate cordons), and deletes them only on nodes that are unhealthy for another reason.
- `pvc_placement`: a `skate-local` PVC homed on a cordoned node fails with "is cordoned". A movable PVC on a cordoned home moves, because the scheduler filters out the home node. It fails if other pods also mount the same volumes.
- `api::restart` already replans stored manifests from the catalogue through `schedule_resources`. Drain follows the same pattern with a different selector.

## Goals / Non-Goals

**Goals:**
- One shared `api::drain` used by both the CLI and the UI.
- No new scheduler logic for moving pods. Drain uses the plans apply already makes.

**Non-Goals:**
- Changing how Deployment strategies are carried out. RollingUpdate stays replica by replica, as in apply today.
- Waiting for moved pods to become ready, or adding PodDisruptionBudget-like limits.
- Bringing back pods that `--force` stopped when the node is uncordoned. The operator reapplies or restarts them.

## Decisions

### D1: Drain is planned on a cordoned copy of the state, then the node is cordoned and the plan applied
Order: refresh, mark N cordoned in the in-memory state, choose targets, plan, show the plan, confirm, cordon N for real, apply the plan.
Planning before the real cordon means `--dry-run`, or declining the prompt, leaves the node untouched. Cordoning before applying means nothing new lands on N while the drain runs.
*Alternative:* cordon first, then refresh and plan. Simpler, but a dry run or a declined prompt would leave the node cordoned.

### D2: Targets are the owners of the pods on N
For each pod on N, the owner is found from its skate labels: `skate.io/deployment`, `skate.io/daemonset` or `skate.io/cronjob` with its namespace, otherwise the pod itself (a bare pod). Owners are deduplicated, and their stored manifests are read from the catalogue, as `restart` does. DaemonSet pods are not targets: they keep running on N, like `kubectl drain --ignore-daemonsets`, and the plan lists each DaemonSet as kept.
A pod with no owner manifest in the catalogue (for example a legacy untracked bare pod) can't be rescheduled, so it is handled as pinned (D3).
Owners with no pods on N (for example a CronJob object stored on N but with no active run) are also replanned, so that the CronJob record moves off N as well.
CronJob runs on N don't make their CronJob a target: only a CronJob stored on N is replanned, because replanning one stored elsewhere can move it for no reason. A run is recognised by `skate.io/cronjob`, or for older runs by the `crn-` name prefix. A finished run is ignored. A run still going is reported as pinned (it finishes on the node, or `--force` stops it).

### D3: Pinned pods produce errors but don't stop the drain
The plan's error operations (`OpType::Info` with an error) for pods on N are collected as *pinned*. Every other operation is applied. After applying, drain prints each pinned pod with its reason and exits non-zero.
*Alternative:* abort the whole drain if anything is pinned. Rejected: the operator asked for everything else to drain.

### D4: `--force` deletes pinned pods on N
With `--force`, each pinned pod gets an extra `Delete` operation on N, and the drain succeeds. PVCs and volumes are left where they are, so the data is kept. A pinned CronJob (its PVC is local to N) isn't removed: `--force` stops only pods, its active run included, and the CronJob is still reported, because removing it would delete the object rather than stop a pod.

### D5: The confirm step shows the plan, including volume moves
Before the prompt, drain prints every operation it will run, using the dry-run output apply already produces. Each `Move` is shown with `VolumeMove::describe` (PVCs, size, source, target, estimate). The pinned pods follow, along with what `--force` would do to them. `-y` skips the prompt and `--dry-run` stops after printing.

### D6: The UI's Drain action runs `api::drain`
A new `Action::Drain { node, force }` is added. The confirm step shows the same plan as D5, from a dry-run drain run when the dialog opens, and has a "force" checkbox. The outcome page lists pinned pods as errors, like other actions' per-node errors. The Drain link sits next to Cordon/Uncordon and is shown whether or not the node is cordoned.

## Risks / Trade-offs

- [A Deployment with one replica, or with Recreate, has downtime while it moves] → This is apply's existing behaviour, and it's documented. True rolling update is a separate change.
- [DaemonSet pods, cluster infrastructure (ingress, DNS) included, keep running on N] → As in Kubernetes. The plan names them; stopping them is the operator's job (eg shutting the node down).
- [Volume moves can take a long time, and the UI allows one action at a time] → The estimates in the confirm step make this visible. The action can't be cancelled, as for other UI actions.
- [The plan goes stale between confirming and applying] → The window is short, and apply operations are idempotent. A second `skate drain` picks up anything missed.
- [`--force` stops pinned pods, and uncordoning doesn't restart them] → The command output says so and names the objects to reapply.
