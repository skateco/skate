# Design

## Context

See proposal.md for the motivation. The requirements are in `specs/statefulsets/spec.md`.

The current state that shapes the approach:

- `DefaultScheduler::plan_deployment_generic` (`src/scheduler.rs`) builds one pod for each replica from the template. It names the pod `dpl-<name>-<i>`, labels it `skate.io/deployment` and `skate.io/replica`, binds its claims, and places it with `plan_pod`. `plan_pod` replaces a pod when its `skate.io/hash` differs, when it is not `Running`, or when its node is not schedulable. It returns Unchanged, Delete+Create, Move, or an Info operation with an error.
- `rollout restart` clears each pod's `skate.io/hash` and the stored manifest hash (`taint_pods` in `src/api/actions.rs`). Drain cordons the node. Neither changes the template hash.
- Planners return `ApplyPlan.actions`, a map from object to operations. `plan_all` gives each operation its `seq` later. `execute_plan` runs a plan stage by stage. Inside a stage, an operation waits only for earlier operations on the same object, or on its ordering group (`ObjectStep::conflicts`). Unchanged and Info operations call no node and are reported as not run (`calls_a_node`, `report_unrun`). `run_moves` runs Move operations after all stages.
- `bind_claims` points a claim at the podman volume `skate-<ns>_<claim>[_<ordinal>]` and needs the PVC record in `state`. `schedule_one` plans implicit PVCs (`implicit_pvcs`) before the object, and checks that each object's claims (`mounted_claims`) share one UID base. A PVC record has one home node (`pvc_home`, `pvc_placement`). All replicas of a Deployment that mount claim `data` must therefore run on one node.
- The skatelet writes a pod's DNS line to the node's `addnhosts` (`DnsService::add`) as `<app>.<ns>.pod.cluster.skate`, commented out. `dns enable` is meant to activate the line when the containers are healthy. It has a bug: `containers.any(...)` uses up the iterator, so the next `containers.all(...)` is always true, and the line is active at the first poll. It also stops after 60 seconds. coredns answers `pod.cluster.skate` by asking every node (`gathersrv`). The `svc.cluster.skate` zone reads only the local `addnhosts`.
- The CLI sees container state from `podman pod ps` (`"running"`, `"exited"`). Health is only in `podman inspect` (`State.Health.Status`), and skate does not read it. `InfoScope` filters by kind only.
- Every workload kind appears in about 40 files (`grep -rl DaemonSet src`). The DaemonSet is the most recent kind added, so its code is the model for the plumbing.

## Goals / Non-Goals

**Goals:**
- Reuse the Deployment planner, the PVC machinery and the DNS hook. Do not make parallel copies of them.
- Keep the ordering and the readiness wait in the CLI, where the plan and its execution are.

**Non-Goals:**
- Headless Services, and per-pod names in the `svc.cluster.skate` zone.
- `--rebalance` for StatefulSets. A StatefulSet pod moves only when it must (drain, unschedulable node, movable PVC).
- `readinessProbe`. Podman runs `livenessProbe` and `startupProbe` as health checks and ignores `readinessProbe`.
- `minReadySeconds`, `ordinals.start`, `maxUnavailable` for rolling updates, and `persistentVolumeClaimRetentionPolicy`.
- Ordering during drain (D5).

## Decisions

### D1. Share the pod builder with the Deployment planner

Move the per-replica pod construction out of `plan_deployment_generic` into a helper that takes the template, the pod name, the parent labels and the claim ordinals. `plan_statefulset` and `plan_deployment_generic` both call it, then `bind_claims` and `plan_pod`. The StatefulSet planner owns its own culling, ordering and update logic (D5 to D7).

Alternative: one planner for both kinds with flags. Rejected: the strategies differ in culling order, partition and OnDelete, and flags would make both paths harder to read.

### D2. Names: `sts-<name>-<n>` and hostname `<name>-<n>`

The skate pod name is `sts-<name>-<n>` (podman name `sts-<name>-<n>.<ns>`), the same pattern as `dpl-` and `dms-`. The prefix keeps a StatefulSet and a Deployment with the same name apart. The planner sets `spec.hostname: <name>-<n>` and `spec.subdomain: <name>`, so the app sees the Kubernetes hostname. The pod gets the labels `skate.io/statefulset: <name>` and `skate.io/replica: <n>`.

Skate uses the StatefulSet name, not `spec.serviceName`, in the hostname subdomain and in DNS (D3), because skate has no headless Services. Skate accepts `serviceName` and ignores it. With `hostNetwork: true`, podman uses the node's hostname. Task 3.2 checks what `kube play` does with `hostname` in that case, and the README states the result.

Alternative: podman name `<name>-<n>.<ns>`, as in Kubernetes. Rejected: it can collide with a bare pod or a Deployment pod, and every other skate code path expects a kind prefix.

### D3. DNS: a second line in the node's `addnhosts`

For a pod with the `skate.io/statefulset` label, `DnsService::add` writes two lines with the same container ID: `<name>.<ns>.pod.cluster.skate` and `<name>-<n>.<name>.<ns>.pod.cluster.skate`. `dns enable` and `dns remove` work by container ID, so both lines become active and go away together. `gathersrv` and the `rewrite name suffix` rules change only the suffix, so the extra label passes through.

The extra `<name>` label keeps the per-pod name apart from a Deployment that is named `db-0` (`db-0.<ns>.pod.cluster.skate`). It also has the same shape as the Kubernetes name `<pod>.<service>.<ns>.svc`.

Two fixes are necessary for the spec's "resolves only after healthy" and "a new pod is found":
- Fix `dns enable`: collect the statuses into a `Vec`, keep polling while a container is `starting` or `unhealthy`, and poll for up to 5 minutes, the same as the CLI wait (D6).
- The pod zone caches only denials (`cache { disable success }`). A peer that asks for `db-1` before it exists can keep the NXDOMAIN answer for up to the cache time. Task 2.4 checks this and adds `disable denial` to the pod zone in `manifests/coredns.yaml` and `src/create/node.rs` if necessary.

Alternative: `<pod>.<service>.<ns>.svc.cluster.skate`. Rejected: the svc zone reads only the local `addnhosts`, so each node would need every pod's line, and it needs headless Services.

### D4. PVCs from volume claim templates are real PVC objects

For each template and ordinal, skate makes a `PersistentVolumeClaim` named `<template>-<sts>-<n>`. It copies the template's spec and labels, adds `skate.io/statefulset: <sts>`, and runs `fixup()` on it. `schedule_one` plans these PVCs before the StatefulSet, next to `implicit_pvcs`, so their records are in `state` when `bind_claims` runs. If a PVC record with that name exists, skate uses it unchanged.

Pod `n` gets a volume `{name: <template>, persistentVolumeClaim: {claimName: <template>-<sts>-<n>}}`. `bind_claims` takes the ordinal for each claim, not one ordinal for the pod: `None` for a template claim, so the volume is `skate-<ns>_<template>-<sts>-<n>`, and `Some(n)` for a claim that the pod template mounts directly. A directly mounted claim keeps the Deployment behaviour: one PVC, one volume for each ordinal, one home node.

`mounted_claims` returns one claim group for each pod (`Vec<(namespace, set)>`). For a StatefulSet, each ordinal is a group: its own template PVCs plus the directly mounted claims. `claim_siblings`, `implicit_pvcs` and the UID-base check in `schedule_one` use the groups. Each ordinal's PVCs then share one UID base, and different ordinals can have different bases.

Each pod thus has its own PVCs, with their own home node, UID base and movable class. The existing placement, move and drain rules apply without change.

Alternative: one PVC record for each template, with per-ordinal volumes, as Deployments do. Rejected: all pods would share one home node, which defeats the purpose of a StatefulSet.

### D5. Ordering through a readiness gate on each ordinal

With OrderedReady, each pod operation of ordinal `n` carries a gate: "pod `sts-<name>-<m>` is ready", where `m` is the ordinal that must come first (D7). The gate is set on `ScheduledOperation` as the predecessor's object name, because planners have no `seq`. `plan_all` turns it into a link to the predecessor's operations.

Before `execute_plan` starts a gated operation:
1. It waits for every operation of the predecessor in the plan to finish.
2. If one of them failed, or was reported as not run because of an error, the gated operation is reported as not run, with the reason "waits for <predecessor>".
3. Otherwise it runs the readiness wait (D6) on the predecessor pod. This also covers an Unchanged predecessor, so a scale-up from 1 to 3 waits for pod 0 to be ready, and a second apply after a timeout does not skip the unready pod.

Every operation of an ordinal carries the same gate. The executor keeps the result of each gate pod's readiness wait, so the ordinal's later operations reuse it: when the wait fails, none of the ordinal's operations runs. After a wait, the executor checks the write lease again.

A gated operation whose predecessor is not in the plan at all (no operation for it) also gets the readiness wait. The executor releases its `NODE_CONCURRENCY` slot while it waits, and takes a slot again to run the operation.

Move operations run in `run_moves`, after all stages. A StatefulSet ordinal that needs a Move is not gated and gates nothing. The next ordinal's gate checks the pod that is still at the old node. The README states that a volume move does not keep the order.

Drain plans StatefulSets without gates, as a Kubernetes eviction does. A pinned ordinal (local PVC) then does not hold back the others, as the node-drain spec requires. With `podManagementPolicy: Parallel`, the planner sets no gates.

Alternative: run each ordinal in its own stage. Rejected: stages are global, so one slow StatefulSet would hold every other workload in the apply.

### D6. Readiness check in the CLI

The skatelet reads each container's health from `podman inspect` (`State.Health.Status`) into a new `health` field of `ContainerRuntimeSpec`. `InfoScope` gets an optional pod filter (namespace and pod names), so the CLI can ask a node about one pod.

The CLI polls the pod's node every 2 seconds. The pod is ready when its status is `Running`, each non-infra container is `running`, and each container's `health` is `healthy` or empty (no health check). After 5 minutes the gated operation fails with "pod <predecessor> not ready after 5m". `--dry-run` skips the wait.

The wait holds the write lease. An OrderedReady rollout can hold it for up to 5 minutes for each ordinal, and another writer fails after `LEASE_WAIT` (120 seconds). See Risks.

Alternative: the skatelet waits before it answers the apply. Rejected: a long call blocks a gateway session and a node's concurrency slot, and the CLI already has the per-node clients and the timeout logic.

### D7. Pod operations and their order

The planner builds each ordinal's desired pod and runs `plan_pod` on it. It then sorts the ordinals by the result:

- **Missing pod** (Create with no existing pod) and **broken pod** (replaced while it is not running, on an unschedulable node, or with a container whose health check reports `unhealthy`; a pod whose check is still `starting` is not broken): with OrderedReady, gated on ordinal `n-1`, and ordinal 0 on the last scale-down delete. These go up from the lowest ordinal, so a broken pod is repaired before a missing pod above it waits for it.
- **Replaced pod** (Delete+Create from `plan_pod` for a pod that is not broken: changed hash, `rollout restart`), RollingUpdate, ordinal ≥ partition: replacements go from the highest ordinal down. Each one is gated on the step before it: the replacement above it, else the last create or repair, else the last scale-down delete.
- **Replaced pod, OnDelete or ordinal < partition**: the planner keeps it Unchanged, and keeps the deletes of its duplicates on other nodes. A broken pod is repaired, so that OnDelete still heals a lost pod.
- **Move**: as `plan_pod` returns it, not gated (D5).
- **Info error** (cannot place): reported. With OrderedReady, the ordinals gated on it are reported as not run.
- **Pod with ordinal ≥ replicas**: delete. Deletes go from the highest ordinal down, each after the one above it is gone. Scale-down runs before creates, repairs and replacements.

`skate rollout restart statefulset/<name>` taints the pods as for a Deployment, and the planner then sees each pod as Replaced.

### D8. Skatelet side

A new `StatefulSetController` (`src/controllers/statefulset.rs`) stores the StatefulSet record after it admits the pod template, as `DeploymentController` does. On delete, it removes the pods with the label `skate.io/statefulset=<name>` and keeps the PVCs. `ResourceType::StatefulSet` is added to the skatelet database and the protocol.

Other skatelet code that lists the workload kinds must also learn the new kind:
- `is_standalone_pod` (`src/controllers/pod.rs`), so StatefulSet pods are not stored as standalone Pods.
- `template_metadata` (`src/skatelet/gateway.rs`), so the gateway checks the template namespace and the namespace grant. Without this, a StatefulSet passes the gateway with no template check.
- Logs (`src/skatelet/gateway.rs`, `src/logs.rs`), `PodParent` and `locate_*_pods` (`src/skatelet/system/podman.rs`).

Namespace deletion already removes PVCs last (`src/skatelet/delete.rs`), so StatefulSets need no change there.

### D9. Validation in `fixup`

`SupportedResources::StatefulSet` fixup stamps the namespace and the template hash, as for a Deployment. It rejects:
- `ordinals.start` other than `0`, an unknown `podManagementPolicy`, and an unknown `updateStrategy.type`.
- A name for which `<name>-<replicas-1>` is longer than 63 characters (hostname and DNS label), or `sts-<name>-<replicas-1>.<ns>` is not a valid pod name.
- A template name for which `<template>-<name>-<n>` is not a valid PVC name, or the label `pvc.skate.io/<template>-<name>-<n>` has a name part longer than 63 characters.
- A pod template volume with the same name as a claim template.

It prints a warning for `persistentVolumeClaimRetentionPolicy` with a `Delete` value.

## Risks / Trade-offs

- [A wrong readiness check blocks an OrderedReady apply for 5 minutes for each ordinal] → Use `Parallel` as an escape. Unit test the check against real `podman inspect` health states.
- [An OrderedReady rollout holds the write lease for minutes, so another writer such as the web UI fails after 120 seconds] → Accept it for this change. The plan output shows which pod skate waits for. A later change can free the lease during waits.
- [An apply with a large OrderedReady StatefulSet takes a long time] → This is how Kubernetes behaves. The executor prints each pod's result as it completes.
- [PVCs from templates stay after scale-down and use disk] → `skate get pvc` lists them with the `skate.io/statefulset` label. The user deletes them with `skate delete pvc`. The README states this.
- [A pod's `skate-local` PVC homed on a dead node blocks that ordinal, and with OrderedReady every ordinal above it] → This matches Kubernetes. The error names the PVC and the node (existing `pvc_home` message).
- [A volume move does not keep the order (D5)] → Documented. Moves happen only for movable PVCs during placement or drain.
- [The `dns enable` fix changes when Deployment pods get their records: a pod with a failing health check no longer gets a record] → This is the intended behaviour. UPGRADING.md states it.
- [The CLI exits during an ordered rollout] → The next apply plans from the cluster state and continues, because each gate checks the real pod.

## Migration Plan

1. Upgrade all skatelets with `skate upgrade node`, and upgrade the CLI. The protocol has a new resource kind, a container `health` field and a pod filter, and no fallback exists for old skatelets.
2. If task 2.4 changes the coredns config, run `skate create cluster-resources`.
3. No data migration is necessary. Existing Deployments do not change.
4. Rollback: delete the StatefulSets (their PVCs stay), then install the old version.
