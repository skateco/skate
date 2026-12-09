# Tasks

## 1. Drain planning (api)

- [x] 1.1 Add `api::drain_targets(state, node)`: mark the node cordoned in a copy of the state, then map each pod on it to its owner (Deployment / DaemonSet / CronJob by skate labels, otherwise the bare pod) with its stored manifest. Also include owners stored on the node with no pod there (CronJobs). Pods with no owner manifest are reported as pinned. Verify with unit tests covering each owner kind, deduplication and an untracked pod.
- [x] 1.2 Add `api::drain_plan(...)`: plan the targets with `DefaultScheduler` on the cordoned state. Split the result into the operations to apply and the pinned pods on the node (error ops with their reasons). With `force`, add a `Delete` on the node for each pinned pod. Verify with scheduler-level tests: a Deployment replica moves and other replicas stay unchanged, a DaemonSet pod is deleted, a movable PVC produces a `Move`, a local PVC is pinned, a shared movable PVC is pinned, and `force` adds the deletes.
- [x] 1.3 Add `api::drain(conns, state, node, force, dry_run)`: cordon the node for real, apply the planned operations through the existing apply path, then return an error naming each pinned pod (none with `force`). Verify with mock-node tests that cordon is sent before any pod operation, a dry run sends nothing, and pinned pods give an error after the other operations have run.

## 2. CLI

- [x] 2.1 Add the `skate drain <node> [--dry-run] [-y] [--force]` subcommand (`src/drain.rs`, wired in `src/skate.rs` like `cordon`), honouring `--context`. Verify with a CLI test against mock nodes that only the named node is cordoned and drained.
- [x] 2.2 Print the plan before confirming: operations, each `VolumeMove::describe` line, and the pinned pods with what `--force` would do. Prompt as `rollout restart` does. Verify with tests that declining sends nothing (no cordon either) and that `-y` skips the prompt.
- [x] 2.3 After a `--force` drain, print the objects whose pods were stopped and say they need reapplying after uncordon. Document `skate drain` in the README next to cordon. Verify that the output test and the README example match.

## 3. Web UI

- [x] 3.1 Add `Action::Drain { node, force }` and run it through `api::drain` in the SSH action runner. Verify with a test in `ui.rs` that a confirmed drain posts `Action::Drain` for the shown cluster.
- [x] 3.2 Add a Drain link next to Cordon/Uncordon on the nodes page and node detail. Its confirm step shows the dry-run plan (moves with estimates, pinned pods) and a force checkbox. Add Drain to the README's UI actions list. Verify with tests that the confirm page escapes node names and lists a volume move and a pinned pod.
- [x] 3.3 Show pinned pods as errors on the action outcome page. Verify with a test that the outcome page lists each pinned pod and its reason.

## 4. Integration

- [x] 4.1 Run the change's tests (`SQLX_OFFLINE=true direnv exec . cargo test drain`) and `openspec validate drain-nodes --strict`, and confirm both pass.
- [x] 4.2 On a sind / throwaway cluster (not `home`), drain a node running a Deployment, a DaemonSet, a bare pod and a pod with a movable PVC. Confirm that only pinned pods remain and that uncordon followed by reapply restores placement.
