# Tasks

## 1. Inverse of fixup

- [x] 1.1 Add `SupportedResources::unfixup` in `src/supported_resources.rs`, following design D1. It unqualifies Secret refs (env `secretKeyRef`, `envFrom` `secretRef`, `secret` volumes, in containers and initContainers), unqualifies Secret names, and strips `skate.io/*` labels and annotations, `io.skate` and `generation`. It also strips the filled-in pod-template namespace and name, and the StorageClass namespace. Verify with `cargo test supported_resources`.
- [x] 1.2 Add round-trip tests for each exported kind (Deployment, DaemonSet, CronJob, Secret, Service, Ingress, PVC, StorageClass, ClusterIssuer), reusing `secret_refs_spec`. Check that `unfixup(fixup(x)) == x`, and that `calc_k8s_resource_hash(fixup(unfixup(stored)))` equals the hash of `stored`. Verify the tests pass.
- [x] 1.3 Test that a ref without a `.<ns>` suffix, and user labels and annotations, survive `unfixup` unchanged. Verify the test passes.

## 2. Apply input: Lists and dependency order

- [x] 2.1 Extend `read_manifests` in `src/apply.rs` to expand `kind: List` `items` (design D5). Add a test that a List of two Services gives two `SupportedResources`. Verify with `cargo test apply`.
- [x] 2.2 Add `SupportedResources::apply_rank` and use it as the stable sort key in `DefaultScheduler::schedule` (design D7), replacing the StorageClass/PVC/other buckets. Add a scheduler test where a Deployment that comes before its Secret in the input is planned after it, and a test that two Deployments keep their input order. Check that the existing StorageClass/PVC ordering tests still pass with `cargo test scheduler`.

## 3. Cleaned single-kind output

- [x] 3.1 Add `export_manifest(&Value) -> Value` (design D2): parse it, `unfixup` it, serialize it, and fall back to the stored manifest with a stderr warning if that fails. Use it for the `manifest` field in the Deployment, DaemonSet, CronJob, Service, Ingress, Secret and PVC list items, while the table columns keep reading the stored manifest. Verify with a test that `get deployment -o yaml` serializes unqualified Secret refs and no `skate.io/*` labels.
- [x] 3.2 Update the existing secret-redaction test in `src/get/secret.rs` to expect the unqualified name, and verify `cargo test get` passes.

## 4. All-namespaces flag

- [x] 4.1 Add `-A/--all-namespaces` to `GetObjectArgs` with `conflicts_with = "namespace"` (design D4). Verify with a clap parse test that `get pod -A -n web` errors, and that `get pod -A` parses.

## 5. `get all`

- [x] 5.1 Add `GetCommands::All(GetAllArgs)`, which flattens `GetObjectArgs` and adds `--show-values`. Reject a positional name. Verify with a parse test.
- [x] 5.2 Implement the single refresh: the admin path with `SecretValues::Include` when `--show-values` is set, the deploy path otherwise. Collect the cleaned items per kind in `apply_rank` order. Include StorageClasses and ClusterIssuers from namespace `skate` when `-n` is absent, and skip implicit PVCs (design D3). Verify with a `MockNodeClient` test like `show_values_reads_secrets_over_the_admin_path`, checking that `--show-values` uses `Include` and that the default does not.
- [x] 5.3 Implement the output: per-kind titled tables, a `---`-joined YAML stream for `-o yaml`, and one `kind: List` for `-o json`. Print `No resources found…` when nothing is listed. Verify with a unit test of the formatter on fixture items, checking the order and that no `kind: List` appears in the YAML.
- [x] 5.4 Print the stderr warning for redacted exports (design D6) only for `-o yaml|json` without `--show-values` when a Secret was printed. Verify with a unit test of the condition.
- [x] 5.5 Add a round-trip test: build state from fixtures that went through `fixup`, render `get all -o yaml`, feed it to `read_manifests` and then `fixup`, and check that every resource's hash matches the stored one. Verify the test passes.

## 6. Docs and integration

- [x] 6.1 Document `skate get all [-A|-n ns] [-o yaml|json] [--show-values]` in README.md near the `get secret --show-values` section, including the backup/restore example, and note that `get -o yaml` no longer shows `skate.io/*` labels. Verify that the documented commands match the `--help` output.
- [x] 6.2 Run `cargo test`, `cargo clippy` and `cargo fmt --check`, and verify they all pass.
- [x] 6.3 On a sind or dev cluster with a Deployment using `envFrom` Secrets, run `skate get all -A -o yaml --show-values > all.yaml`, then `skate apply -f all.yaml`. Verify that apply reports no changes and no admission errors, and that a second export diffs clean against `all.yaml`.
- [x] 6.4 Look into whether `apply` should refuse Secrets whose values are all `<redacted>` (design risk). Record the decision as a follow-up issue or TODO.md entry instead of implementing it here.

## 7. Opt-in cleanup with `--neat`

- [x] 7.1 Add `--neat` to `GetObjectArgs` and thread it to the manifest-producing listers and `get all`, so `export_manifest` runs only with the flag (design D2). Verify with tests that `get deployment -o yaml` prints the stored record by default (qualified refs, `skate.io/*` labels) and the cleaned manifest with `--neat`, and update the existing 3.1/3.2/5.5 tests to pass `--neat`.
- [x] 7.2 Print the stderr hint when `get all` prints yaml or json without `--neat` (design D6). Verify with a unit test of the condition.
- [x] 7.3 Update README's "Exporting resources" section and backup example, and the `get all` / `--neat` help text, to use `--neat`. Drop the note that `get -o yaml` no longer shows `skate.io/*` labels. Verify that the README commands match `--help`.
- [x] 7.4 Run `cargo test`, `cargo fmt --check` and `cargo clippy`. Then, only after the user confirms again, re-run the round-trip with `--neat` on a fresh `sind-e2e` cluster with an isolated HOME: export, re-apply unchanged, identical re-export, and the raw export showing the hint.

## Workflow follow-up

- Archive the change after review and merge.
