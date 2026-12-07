# Planned Parallel Apply Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `skate apply` plans every placement first, then runs the plan in stages with one queue per node, nodes concurrently and up to 4 operations at once per node.

**Architecture:** Planning reuses the dry-run path of `DefaultScheduler::schedule_one` (node calls off, printing off) to produce an ordered list of planned operations. A new executor runs them stage by stage, keeping per-object order across nodes, using a pool of gateway sessions per node. Concurrency is async (one task, `FuturesUnordered`), since node calls are async I/O.

**Tech Stack:** Rust, tokio, futures, existing `NodeClient`/`GatewaySession` types.

**Spec:** `openspec/changes/planned-parallel-apply/` (proposal, design D1–D7, specs/apply-execution/spec.md). Read design D7 for the ordering rules.

## Global Constraints

- `NODE_CONCURRENCY = 4` operations at once per node; at most 4 gateway sessions per node.
- Stage = `SupportedResources::apply_rank` of the operation's own resource; stages run in ascending order, each finishing on every node first; moves (`run_moves`) after the last stage.
- Per object key (kind, namespace, name): operations start only after every earlier planned operation with the same key has finished, on any node.
- A failure is reported and the plan carries on; the apply's exit status is non-zero if anything failed (unchanged reporting via `ScheduleResult`).
- Admin-session operations (`needs_admin_path`) run one at a time across the whole apply.
- Output lines keep today's wording (`"{symbol} {kind} {name} {applied} on node {node}"`, failure lines likewise); they may interleave.
- `--dry-run` behaviour and output are unchanged.
- No gateway protocol change.

## Review Focus

- A Deployment whose replacement pod lands on another node during a rolling update: delete must finish before create (cross-node key ordering) — test in Task 3.
- An object that fails to plan (no feasible node) among others: reported, none of its ops run, the rest apply — test in Task 2.
- A pod create that fails while later replicas of the same Deployment were planned: the others still run and are reported — test in Task 3.
- Applying only cluster-wide objects (Secrets/ConfigMaps/Services): still one stage, all nodes concurrently — covered by Task 3's "nodes run concurrently".
- A node whose gateway session dies mid-apply: other sessions in its pool keep working; the failed op is reported (existing `GatewayConnection` reopen logic) — test in Task 1.

---

### Task 1: Gateway session pool per node

**Files:**
- Modify: `src/gateway_session.rs` (add `GatewayPool`), `src/node_client.rs` (`RealSsh.gateway: Arc<GatewayPool>`; `gateway_apply`/`gateway_remove*` take `&GatewayPool`)
- Test: `src/gateway_session.rs` tests, `src/node_client.rs` tests

**Interfaces:**
- Produces: `pub struct GatewayPool`; `GatewayPool::new(deployer_id: &str, size: usize) -> Self`; `async fn collect(&self, transport: &dyn ExecTransport, request: Request) -> Result<Collected, GatewayError>` (takes an idle `GatewayConnection`, waits if all `size` are busy; returns it after). `pub const NODE_CONCURRENCY: usize = 4;` in `src/gateway_session.rs`.

- [ ] **Step 1: Write failing tests** `pool_runs_up_to_size_requests_at_once` (MockTransport with 5 scripted channels whose events arrive after a delay; 5 concurrent `collect` calls on a pool of size 4 → `t.calls().len() == 4` while in flight and all 5 succeed, the 5th reusing a session) and `a_dead_session_in_the_pool_doesnt_affect_the_others` (one channel exits mid-request → that call errors; the next calls succeed).
- [ ] **Step 2: Run** `SQLX_OFFLINE=true direnv exec . cargo test --lib gateway_session::tests::pool` → fails (no `GatewayPool`).
- [ ] **Step 3: Implement** `GatewayPool` with a `tokio::sync::Semaphore(size)` plus a `Mutex<Vec<GatewayConnection>>` of idle connections (create a new one when none idle). Switch `RealSsh` and the three `gateway_*` helpers to it; update existing helper tests to pass `&GatewayPool::new("deploy", 1)`. If MockTransport needs delayed events, add an opt-in delay to `MockChannel` like `MockNodeClient::with_apply_overlap`.
- [ ] **Step 4: Run** `SQLX_OFFLINE=true direnv exec . cargo test --lib` → all pass.
- [ ] **Step 5: Commit** `perf(gateway): a pool of up to 4 gateway sessions per node`.

### Task 2: Plan first

**Files:**
- Modify: `src/scheduler.rs`
- Test: `src/scheduler.rs` tests

**Interfaces:**
- Consumes: existing `schedule_one(.., dry_run: bool)`, `apply(.., dry_run)`.
- Produces: `pub(crate) struct PlannedOp { pub op: ScheduledOperation, pub stage: u8, pub key: (String, String, String), pub seq: usize }` and `fn plan_all(&self, state: &mut ClusterState, objects: Vec<SupportedResources>) -> (Vec<PlannedOp>, Vec<ScheduledOperation> /* plan-time failures, already reported */)`. A `quiet` flag (field or parameter) on the dry-run path so planning prints nothing.

- [ ] **Step 1: Write failing tests** `planning_calls_no_node_and_orders_stages` (mock nodes recording calls; plan a Secret + a 2-replica Deployment → no node calls; ops are Secret×nodes with the Secret's `apply_rank` as stage, before pods with the Deployment's `apply_rank`, `seq` strictly increasing, pods have `node` set) and `an_object_that_cant_be_planned_runs_none_of_its_ops` (a pod requesting 1000 CPUs among two ConfigMaps → one plan-time failure returned, no `PlannedOp` for it, ConfigMaps planned).
- [ ] **Step 2: Run** the two tests → fail (no `plan_all`).
- [ ] **Step 3: Implement** `plan_all`: for each object in `apply_order`, call `schedule_one(conns_none, state, obj, siblings, dry_run=true)` quietly; on `Err`, record a failed `Info` op (as `schedule` does today) and drop any ops already produced for that object; on `Ok`, wrap each op as `PlannedOp` (stage from the op's own resource kind, key from kind/namespace/name, increasing `seq`). Keep `--dry-run` printing by turning `quiet` off for real dry runs.
- [ ] **Step 4: Run** `SQLX_OFFLINE=true direnv exec . cargo test --lib scheduler` → all pass.
- [ ] **Step 5: Commit** `refactor(scheduler): plan every placement before calling nodes`.

### Task 3: Staged, per-node execution

**Files:**
- Modify: `src/scheduler.rs` (new `execute_plan`; `schedule` = `plan_all` then `execute_plan` then `run_moves`; remove `broadcast_results`)
- Test: `src/scheduler.rs` tests (extend `overlapping_nodes` from shared-ipvsmon)

**Interfaces:**
- Consumes: `PlannedOp`, `plan_all` (Task 2); `NODE_CONCURRENCY` (Task 1); existing `remove_existing`, `apply_on_node`, `record_home_node`, `needs_admin_path`.
- Produces: `async fn execute_plan(&self, conns: &NodeClients, state: &mut ClusterState, plan: Vec<PlannedOp>) -> Vec<ScheduledOperation>` (results in `seq` order).

- [ ] **Step 1: Write failing tests:**
  - `nodes_run_concurrently_and_at_most_4_per_node`: 3 nodes × 12 single-pod Deployments with 50 ms applies → overall max in flight > 3, and per node ≤ 4 (track per-node overlap).
  - `a_secret_reaches_every_node_before_any_pod`: record call start times; every Secret apply ends before the first pod apply starts.
  - `ops_on_one_object_stay_ordered_across_nodes`: a plan with Delete(pod X on node-1) then Create(pod X on node-2) → the create starts after the delete ends.
  - `a_failed_pod_is_reported_and_the_rest_apply`: node-2 rejects one pod (`rejecting_apply`) → that op has `error`, the other 11 succeed.
  - `admin_ops_run_one_at_a_time`: two skate-namespace objects on 3 nodes → admin overlap max 1, prompt asked once.
- [ ] **Step 2: Run** them → fail.
- [ ] **Step 3: Implement** `execute_plan`: for each stage ascending, run its ops with a `FuturesUnordered` scheduler that starts an op when (a) its node has < 4 running, (b) no earlier `seq` with the same `key` is pending or running, (c) for admin ops, no admin op is running; each op does what `apply`'s non-dry-run branch does today for its `OpType` (delete via `remove_existing`, create via `apply_on_node`, then `state.reconcile_*`, then `record_home_node(.., dry_run=false)` for mounting pods, only on success), printing its line on completion. Ops that carry `error` from planning are reported and skipped. Make `schedule` use `plan_all` + `execute_plan` when not dry-run.
- [ ] **Step 4: Run** `SQLX_OFFLINE=true direnv exec . cargo test --lib` → all pass (existing shared-ipvsmon concurrency tests still hold).
- [ ] **Step 5: Commit** `perf(scheduler): run the plan per node, nodes in parallel and 4 at once per node`.

### Task 4: Pod DNS under concurrent starts

**Files:**
- Modify (if confirmed): `src/skatelet/services/dns.rs`
- Test: `src/skatelet/services/dns.rs` tests

- [ ] **Step 1: Reproduce** on sind or home (throwaway namespace only): apply one Deployment with 8 replicas, then on each node compare `dig +short <app>.<ns>.pod.cluster.skate` with the pods' IPs, and read `/var/log/skate.log` for `dns add` hook errors. Repeat 3×.
- [ ] **Step 2: If entries go missing**, identify the cause from the logs. Leading hypothesis: `timeout 0.2` on `podman inspect` / `podman pod inspect` in `DnsService::add` times out on every retry under load. Write a failing unit test with a `RecordingExec` that fails the first N inspect calls as a timeout would and assert the entry is still written; then fix (e.g. per-call timeout 5 s, keep 10 retries).
- [ ] **Step 3: Verify** the reproduction no longer loses entries; e2e passes.
- [ ] **Step 4: Commit** `fix(dns): register every pod's DNS entry when pods start together` (only if a fix was needed; otherwise record "not reproduced" in the PR).

### Task 5: End-to-end

- [ ] **Step 1:** Build CLI + x86_64 skatelet from the branch (lima builder, see memory note), upgrade home, apply the 200 single-pod Deployments file and time it, then `hack/loadtest run home`. Compare with rc2 (apply 99 s at 200).
- [ ] **Step 2:** Tick the OpenSpec tasks in `openspec/changes/planned-parallel-apply/tasks.md` and commit.
