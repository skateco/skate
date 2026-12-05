# Tasks

## 1. Module and filter

- [x] 1.1 Turn `api.rs` into `api/mod.rs` and move nodes to `api/nodes.rs` (design D4). Verify with `cargo test`: no test changes needed
- [x] 1.2 Add `api::Filter` with `From<&GetObjectArgs>`, carrying over the `NameFilters` matching rules, including hiding the `skate` namespace, and make `NameFilters` delegate to it (D3). Verify with unit tests for the namespace, name, all-namespaces and no-filter cases

## 2. Pin current output

- [x] 2.1 For each kind (deployment, daemonset, cronjob, pod, service, ingress, PVC, secret, configmap), add a test that pins its current table and its `-o json` output, using a fixed `created_at` (design D5). Verify: the tests pass on the unmodified code

## 3. Move kinds onto api

- [x] 3.1 Services and ingresses: add their summaries in `api/network.rs` (D1, D2) and build `ServiceListItem` and `IngressListItem` from them. Verify with the pinned tests from 2.1
- [x] 3.2 PVCs: add their summary in `api/storage.rs` and build `PvcListItem` from it. Verify with the pinned tests
- [x] 3.3 Secrets and configmaps: add their summaries in `api/config.rs`, with secret keys only and no values. Build the list items from them. Verify with the pinned tests and a test that a secret summary's JSON contains no data values
- [x] 3.4 Deployments, daemonsets and cronjobs: add their summaries in `api/workloads.rs` and build the list items from them. Verify with the pinned tests
- [x] 3.5 Pods: add `PodSummary` in `api/workloads.rs` and build `PodListItem` from it, leaving `--neat` export in `get` (see the pods risk in design.md). Verify with the pinned tests, including a pod with no stored source and a cronjob pod

## 4. get all and cleanup

- [x] 4.1 Build `get all` sections from the moved list items. Verify with the existing `get/all.rs` tests unchanged
- [x] 4.2 Remove listers and `GetObjectArgs` plumbing that no kind uses any more (`PodLister`, `DeploymentLister`, `DaemonsetLister` and `get_resource_objects`; `NodeLister` and `ResourceLister` stay for nodes, StorageClasses, ClusterIssuers and `get secret --show-values`). Verify that `cargo clippy --all-targets` reports nothing new in the changed files

## 5. Checks

- [ ] 5.1 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`). Verify they pass
