# Design

## Context

See proposal.md. `DefaultScheduler::schedule` (`src/scheduler.rs`) sorts objects by `apply_rank`, then for each object calls `schedule_one`, which plans it against `state` (`plan_*`, mutating nothing) and immediately runs `apply(plan, conns, state, dry_run)`. `apply` walks the plan's ops in order: deletes (`remove_existing`), creates (pod placement via `pod_scheduler.choose_node` against `state`, or a preset node), `apply_on_node`, then `state.reconcile_object_*`, and `record_home_node` for pods mounting PVCs. With `dry_run`, `apply` does all of that except the node calls, so a dry run is already "plan everything". After all objects, `run_moves` runs volume moves. Secrets/ConfigMaps/Services already go to their nodes concurrently per object (`broadcast_results`). Each node client holds one reusable `GatewayConnection` (#378).

Pod DNS entries are added by the OCI poststart hook (`skatelet dns add`, `src/skatelet/services/dns.rs`), which runs `timeout 0.2 podman inspect` / `podman pod inspect`, retrying up to 10 times a second apart, and writes under `lock_file`. The e2e test twice saw one of two pods started together on a node without an entry.

## Goals / Non-Goals

**Goals:** plan first, then run each node's share concurrently with other nodes and up to 4 at a time per node; same results, output and exit status per operation as today.

**Non-Goals:** a batch request in the protocol; re-planning after failures; readiness-gated rolling updates; changing `--dry-run` output.

## Decisions

**D1. Plan with the existing dry-run pass.** `schedule` first runs the same per-object planning on the real `state` with node calls disabled, recording each operation in order together with its stage (the object's `apply_rank`) and, for creates, the node chosen. This is the code path `--dry-run` uses, so placement logic is unchanged and `--dry-run` stays "plan only, print". Printing moves from the planning pass to execution (D4). The state after planning is what the cluster will look like if every operation succeeds. Alternative: a separate planner. Rejected: it would duplicate placement and PVC-home logic.

**D2. Stages, then per-node queues.** Operations are grouped by stage in apply-rank order. Within a stage, each node gets a queue of its operations in plan order. All nodes' queues run concurrently; the stage ends when every queue is empty. Moves keep running after the last stage via `run_moves`. Broadcast objects (D6 of shared-ipvsmon) become ordinary per-node operations within their stage.

**D3. Up to 4 at once per node, in order per object.** A node runs its queue with up to `NODE_CONCURRENCY = 4` workers, each with its own gateway session (the node client holds a small pool of `GatewayConnection`s, opened lazily). A worker takes the next operation whose object (kind, namespace, name) has no operation running or earlier in the queue still pending; so a rolling update's delete and create of one pod stay ordered while different objects run in parallel. Admin-path operations (the `skate` namespace) keep using the admin session one at a time.

**D4. Results and output.** Each operation's outcome is printed when it completes (lines from different nodes interleave; each names its object and node) and stored as today's `ScheduledOperation` with `error` set on failure. `record_home_node` runs right after the pod create it belongs to. The returned `ScheduleResult` keeps plan order.

**D5. Failures.** A failed operation is reported and the plan carries on (spec). Its effect on later placements is not undone; a later `skate apply` corrects it.

**D6. Pod DNS under concurrency.** First reproduce: a unit/integration test or a sind run applying several replicas per node at once. Leading hypothesis: the hook's `timeout 0.2` on `podman inspect` is too short when several pods start together, so all 10 attempts can time out and the entry is never written. If confirmed, raise the per-call timeout (e.g. 5 s) and keep the retries; if not, follow the evidence. The DNS requirement in the spec is the acceptance bar either way.

**D7. Ordering rules the executor enforces** (builder check, settled as the builder's calls):
- *Stage* is the `apply_rank` of each operation's own resource kind, so a workload's implicit PVCs (rank 1) run in an earlier stage than its pods.
- *Same object, plan order*: operations are keyed by (kind, namespace, name). An operation waits for an earlier planned operation with the same key when both are on the same node, or when one of them is a delete and the other an apply (on any nodes). So a Recreate, a re-homed pod or a rolling update whose replacement lands on another node stays delete-then-create, while an object sent to every node (Secret, ConfigMap, Service) is applied to all nodes at once. Different keys run freely within the stage limits.
- *Recreate group*: a Recreate Deployment's operations share an ordering group (the Deployment's key). A create in the group waits for every earlier delete in it, on any node, so every old pod is gone before any new one starts, even though each replica (`dpl-<name>-<i>`) has its own key. RollingUpdate and other objects have no group.
- *Volume moves* are planned but not written into the planned state: `run_moves` runs after the last stage against the state it expects.
- *A missing node client* fails only the operations for that node, reported like any other failure.
- *PVC home records*: `record_home_node` stays a follow-up of the pod create it belongs to and runs only if that create succeeded, fanning out to every node as today. If the first pod fails, later replicas planned onto that home node still run; a re-apply converges.
- *Plan-time failures*: an object whose planning fails (no feasible node, missing client, CronJob without a pod spec) is reported as today and none of its operations run; the other objects' plans still execute. Operations that already carry `op.error` at plan time are reported and skipped.
- *Admin path*: operations needing the admin session (the `skate` namespace) run one at a time across the whole apply, so the sudo password is asked for once; other operations keep running meanwhile.
- *Session pool*: each node client holds up to 4 independent `GatewayConnection`s (each its own SSH channel on the node's one SSH connection, well under sshd's default `MaxSessions` 10) and a request takes a free one. The `NodeClient` trait doesn't change.
- *DNS acceptance*: a fix is accepted when the node logs show the hook failing under concurrent starts for the cause it fixes, and the e2e test passes repeatedly with several replicas per node; a unit test covers the fixed behaviour where it can be tested off-node.

## Risks / Trade-offs

- [More concurrent podman work per node] → capped at 4; the load test watches node CPU/memory.
- [Planning assumes success] → failures are reported; a re-apply converges, as with today's partial failures.
- [Interleaved output] → every line already names object and node.
- [Several root gateway processes per node during an apply] → at most 4, only while the apply runs.

## Migration Plan

CLI-only apart from the possible DNS fix in skatelet; ship in the next rc and upgrade nodes as usual.
