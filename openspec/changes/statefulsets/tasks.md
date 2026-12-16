# Tasks

Run tests with `SQLX_OFFLINE=true direnv exec . cargo test <filter>`. Run only the targeted tests in each task.

## 1. Resource kind plumbing

- [ ] 1.1 Add `SupportedResources::StatefulSet` in `src/supported_resources.rs`: parse `apps/v1` `StatefulSet`, give it apply rank 5, and add fixup (namespace, template hash) with the D9 checks; verify with unit tests for parsing, rank, each rejected field, the name-length limits, a volume that has the same name as a claim template, and the retention-policy warning
- [ ] 1.2 Add `ResourceType::StatefulSet` to `src/skatelet/database/resource.rs` and `src/skatelet/protocol.rs`, add `SkateLabels::StatefulSet` (`skate.io/statefulset`) in `src/util.rs`, add the kind to refresh scoping (`src/refresh.rs`, `src/state/state.rs`, `locate_*_pods`), and add a StatefulSet builder to `src/test_helpers/objects.rs`; verify that the protocol proptests and the refresh scope tests pass
- [ ] 1.3 Admit StatefulSet pod templates in `src/admission/` as Deployments are admitted, and add the kind to `template_metadata` in `src/skatelet/gateway.rs`; verify with an admission test that a template with a forbidden field is rejected and a plain one passes without grants, and with a gateway test that a template in another namespace is rejected

## 2. Skatelet

- [ ] 2.1 Add `src/controllers/statefulset.rs` (store on apply, remove pods by `skate.io/statefulset` label on delete, keep PVCs), wire it into `src/skatelet/apply.rs` and `src/skatelet/delete.rs`, and make `is_standalone_pod` (`src/controllers/pod.rs`) and `PodParent` (`src/skatelet/system/podman.rs`) know the label; verify with controller tests modeled on the DaemonSet controller tests, and a test that a StatefulSet pod is not stored as a standalone Pod
- [ ] 2.2 Add a namespace-deletion test that a StatefulSet's pods go before its PVCs (no code change is expected); verify that the test passes
- [ ] 2.3 Fix `dns enable` (D3): collect the statuses into a `Vec`, keep polling while a container is `starting` or `unhealthy`, and poll for up to 5 minutes; in `DnsService::add`, write the two D3 lines for a pod with the `skate.io/statefulset` label; verify with unit tests that a `starting` container keeps the line disabled, that both lines are written, that `enable` activates both, and that `remove` by container ID or pod ID deletes both
- [ ] 2.4 On a sind cluster, resolve a pod name before the pod exists, start the pod, and resolve it again; if the NXDOMAIN answer stays in the cache, add `disable denial` to the pod zone in `manifests/coredns.yaml` and `src/create/node.rs` and update the coredns template test; verify that the second lookup returns the address

## 3. Planning

- [ ] 3.1 Move the per-replica pod builder out of `plan_deployment_generic` into a shared helper that takes the ordinal for each claim (D1), and change `bind_claims` to take the ordinal for each claim (D4); verify that the existing Deployment and PVC scheduler tests pass unchanged
- [ ] 3.2 Add `plan_statefulset` with pod names, hostname, subdomain and labels (D2), and the D7 classification from `plan_pod` results (missing, replaced, OnDelete, partition, Move, Info error, scale-down); verify with planner tests for a new set, scale 3→1, scale 1→3 with an image change, an image change, partition 2, OnDelete with a lost pod, a tainted (`rollout restart`) pod, and a pod on a cordoned node; on a sind node, check what `kube play` does with `hostname` and `hostNetwork: true`, and record the result in the README task
- [ ] 3.3 Make PVCs from `volumeClaimTemplates` in `schedule_one` next to `implicit_pvcs`, with `fixup()`, reusing existing records (D4); change `mounted_claims` to return one group for each pod, and update `claim_siblings`, `implicit_pvcs` and the UID-base check; verify with tests that two ordinals get PVCs `data-db-0` and `data-db-1` with their own home nodes, that a second apply keeps both records and does not fail the UID-base check, that one pod's PVCs share a UID base, and that a directly mounted claim still gets one volume for each ordinal
- [ ] 3.4 Add the readiness gate to `ScheduledOperation`, set it in `plan_statefulset` for OrderedReady (not for Parallel, not in drain), and turn it into a link to the predecessor's operations in `plan_all` (D5); verify with tests that OrderedReady gates the operations in the D7 order, that Parallel and drain set no gates, and that Move operations are not gated

## 4. Execution

- [ ] 4.1 Add `health` to `ContainerRuntimeSpec`, read from `podman inspect` `State.Health.Status`, and add an optional pod filter to `InfoScope` (D6); verify with podman parsing tests for `healthy`, `starting`, `unhealthy` and no health check, and a protocol test for the filter
- [ ] 4.2 Add the readiness check (D6): a pod-filtered info request every 2 seconds, `Running` with each non-infra container `running` and `healthy` or no health check, a 5 minute timeout, skipped on `--dry-run`; verify with unit tests of the check for each container state and an exited pod, and a test with a short timeout for the error text
- [ ] 4.3 In `execute_plan`, wait for a gated operation's predecessor operations, report it as not run when one of them failed or had an error, otherwise run the readiness check on the predecessor pod (also when the predecessor is Unchanged or not in the plan), and free the node slot during the wait (D5); verify with executor tests that a failed predecessor stops the chain, that an Unchanged unready predecessor blocks its successor, that other objects in the stage still run, and that no operation is left pending

## 5. CLI and web UI

- [ ] 5.1 Add `skate get statefulsets` (alias `sts`) in a new `src/get/statefulset.rs`, and add StatefulSets to `skate get all`, `src/get.rs`, `src/get/pinned.rs`, `skate describe statefulset`, `skate delete statefulset` and `skate logs`; verify with the get, describe, delete and logs unit tests and with `skate get all` table output
- [ ] 5.2 Make `skate rollout restart statefulset/<name>` work through `crate::api::restartable` and `src/rollout.rs`; verify with a rollout test that the restart plans a rolling update from the highest ordinal down
- [ ] 5.3 Add StatefulSets to `drain_scope` and `owner()` in `src/api/drain.rs`, to the drain help text and scope tests in `src/skate.rs`, and plan them without gates; verify with drain tests for a pod without PVCs that moves, a pod with a `skate-local` PVC that stays and is reported, and a pinned ordinal that does not hold back a higher one
- [ ] 5.4 Show StatefulSets in the web UI and its API (`src/api/workloads.rs`, `src/api/actions.rs`, `src/api/overview.rs`, `src/api/manifest.rs`, `src/api/pod_source.rs`, `src/ui/`); verify with the UI and API unit tests, and check that `--neat` export of a StatefulSet pod names its StatefulSet

## 6. Docs and example

- [ ] 6.1 Document StatefulSets in `README.md` (names, hostname with `hostNetwork`, DNS records, PVCs kept, ordering, moves and drain without ordering, unsupported fields), and in `UPGRADING.md` the upgrade step and the `dns enable` change for Deployment pods; verify that the documented commands match the CLI help
- [ ] 6.2 Add `tests/manifests/test-statefulset.yaml` (3 replicas, a volume claim template, a health check) and an e2e test in `tests/e2e_test.rs` that checks pod names, the ordered start, the per-pod DNS record from another pod, and that a recreated pod sees its PVC data; verify that `cargo build --tests` compiles it

## 7. Integration check

- [ ] 7.1 On a sind cluster, run the e2e test, then scale the test StatefulSet 3→1→3, change its image, run `skate rollout restart`, and drain a node; verify each spec scenario by hand. Do not use the `home` context without confirmation from the user
