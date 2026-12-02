# Tasks

## 1. Resolve original Pod sources

- [x] 1.1 Persist directly applied Pod manifests in the node's SQLite resource records on successful apply, and verify apply/update stores the applied form.
- [x] 1.2 Remove standalone Pod records on successful deletion and verify deleted Pods no longer resolve to stale manifests.
- [x] 1.3 Resolve workload Pods from `skate.io/deployment`, `skate.io/daemonset`, and `skate.io/cronjob` labels to the stored manifest in the cluster state catalogue, project the template to a Pod with the running Pod's name and namespace, apply `unfixup`, and verify skate-added metadata and qualified Secret references are removed.
- [x] 1.4 When planning a Deployment, DaemonSet, or CronJob, hash its Pod template once, store it as a `skate.io/template-hash` annotation on the workload, and stamp it as a `skate.io/template-hash` label on generated Pods, excluded from the Pod hash. Verify unchanged re-apply and replica-only changes keep the value and restart no Pods, and a template change alters it.
- [x] 1.5 Treat a workload source as current only when the Pod's template-hash label equals the stored workload's annotation, and a standalone record only when its hash equals the Pod's `skate.io/hash`. Verify Pods left over from a rollout and Pods without the label resolve as unavailable.

## 2. Capture and merge live Pod specifications

- [x] 2.1 Extend `PodmanContainerInfo` with optional, serde-defaulted container configuration with a faithful Kubernetes form (image, command, args, working directory; env, mounts and ports are left to the source, since runtime env holds resolved Secret values and image defaults), and verify an older skatelet's `system_info` still parses.
- [x] 2.2 Build the live Pod from runtime data and fill empty fields from the current source, matching containers by name with runtime values winning, and verify the precedence, no-source, and older-skatelet scenarios.
- [x] 2.3 Verify resolved Secret values from the runtime never appear in the live view.
- [x] 2.4 Cover live Pod YAML and JSON for single-Pod output and multi-Pod lists, and verify existing table output remains unchanged.

## 3. Wire output selection

- [x] 3.1 Remove the `args.neat = false` override in `get_pod`, select the merged live view by default and the current source for `--neat`, and verify both branches for `-o yaml` and `-o json`.
- [x] 3.2 Verify `--neat` reports original-manifest unavailability for missing and stale sources without returning live output.
- [x] 3.3 Update CLI help or user documentation for Pod output and `--neat` semantics, and verify examples match the implemented output.
- [x] 3.4 Run the relevant Rust test suite and CLI checks, measure `system_info` size for a node with many containers, and verify all Pod export scenarios pass.
