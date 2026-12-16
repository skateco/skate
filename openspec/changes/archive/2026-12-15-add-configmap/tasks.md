# Tasks

## 1. Resource model

- [x] 1.1 Add `ResourceType::ConfigMap` (serialize `configmaps`, `configmap`, `cm`; to_string `configmap`) in `skatelet/database/resource.rs`, and verify with a strum round-trip unit test
- [x] 1.2 Add `SupportedResources::ConfigMap` to `supported_resources.rs`: parse `v1/ConfigMap`, `metadata_name`, `fixup` (require a name and namespace, add skate labels, reject `binaryData` and data over 1 MiB), the export/`--neat` inverse, `apply_rank` equal to Secret, and the metadata accessors. Verify with unit tests for parse, the fixup errors and the neat round-trip
- [x] 1.3 Add ConfigMap arms everywhere the compiler requires (`validation.rs`, `object_list_item.rs`, `get/lister.rs`, gateway metadata, `admission/mod.rs` non-pod pass-through), and verify that `cargo build` and `cargo test` pass

## 2. Skatelet storage and resolution

- [x] 2.1 Add `controllers/configmap.rs` with `apply` (upsert a DB row with its hash) and `delete` (remove the row), wired into `skatelet/apply.rs`, `skatelet/delete.rs` (including the `configmap` subcommand and namespace delete) and the gateway's allowed kinds. Verify with skatelet unit tests that apply stores the row and delete removes it, with no podman calls
- [x] 2.2 Implement `configmap_args(db, pod, ns)` (design D2): collect the refs from env, envFrom and volumes in containers and initContainers, look them up in the pod's namespace only, error on a missing required ref, skip a missing optional one, and write temp files returning `--configmap` args. Verify with unit tests covering every ref form, same-name isolation across namespaces, missing required and missing optional
- [x] 2.3 Pass `--configmap` args in `util::apply_play_with_subuid`, giving `PodController` a DB handle and threading it through the Deployment and DaemonSet controllers. Verify with a test in `skatelet/apply.rs` that a Deployment referencing a stored ConfigMap plays with `--configmap`, and that a missing required one fails before podman runs
- [x] 2.4 Pass `--configmap` args in the CronJob run path (`CronjobController` play). Verify with an extended `cronjob_run_plays_with_userns_auto`-style test

## 3. Client: scheduling, CLI and propagation

- [x] 3.1 Add `plan_configmap` in `scheduler.rs`, mirroring `plan_secret` without redaction, with a dispatch arm. Verify with scheduler tests for create on all nodes, unchanged on the same hash, clobber on change, delete on cordoned nodes, and ordering ahead of a Deployment in the same apply
- [x] 3.2 Add `skate get configmap|configmaps|cm` with a list item (NAME, NAMESPACE, DATA, AGE) in `get/configmap.rs`, `-o yaml|json`, `--neat`, and inclusion in `get all`. Verify with get/all unit tests, including the `--neat` round-trip
- [x] 3.3 Add `skate delete configmap` and `skate describe configmap`, and verify with unit tests or a CLI parse test
- [x] 3.4 Add `ResourceType::ConfigMap` to `create/node.rs` static propagation and `cluster.rs` reschedule, and verify with the existing propagation and reschedule tests extended to include a ConfigMap
- [x] 3.5 Update the README "You can deploy" list, and add a note that ConfigMap changes need `skate rollout restart` to reach running pods. Add `hack/test-configmap.yaml` as an example

## 4. Integration

- [x] 4.1 Add an e2e test in `tests/e2e_test.rs`: apply a ConfigMap and a Deployment using it via envFrom and a volume, check the env var and file contents in the pod (`skate exec` or logs), update the ConfigMap, run `skate rollout restart`, and check the new values. Run it only against a sind or test cluster, never the `sind` home context
- [x] 4.2 Run `cargo fmt --check`, `cargo clippy` and `cargo test`, and verify they all pass
