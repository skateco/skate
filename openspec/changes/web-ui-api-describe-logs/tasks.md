# Tasks

## 1. Pin current output

- [x] 1.1 Add a test that pins `describe node`'s YAML for a fixture node (design D5). Verify: it passes on the unmodified code, beside the existing `describe_pvc` and `describe_configmap` tests
- [x] 1.2 Let `MockNodeClient` fail `logs`, and add tests that pin the request `skate logs` sends every node for each identifier form, and its error when one or all nodes fail (D5). Today's output can't be pinned in a test: only the real gateway path prints, straight to stdout; 3.1 and 3.2 check the chunks through the channel instead. Verify: they pass on the unmodified code

## 2. Move pod_source

- [x] 2.1 Move `get/pod_source.rs` to `api/pod_source.rs` and update its users (D4). Verify with `cargo test` and that nothing under `src/api/` imports `crate::get`, apart from `api::Filter`'s `From<&GetObjectArgs>` and `pod_source`'s tests (which use `get::lister::to_manifest`)

## 3. Logs

- [x] 3.1 Add `api::LogRequest` and `api::LogChunk`, and change `NodeClient::logs` and `gateway_logs` to send chunks on a channel (D1). Verify with the `gateway_logs` test extended to check the chunks it sends
- [x] 3.2 Add `api::logs`, which fans out to every node and returns each node's result (D2), and make `skate logs` one path that prints the stream while it runs. Verify with the pinned tests from 1.2

## 4. Describe

- [x] 4.1 Add `api::describe_node`, `api::describe_pvc` and `api::describe_configmap` (D3), make `skate describe` print from them, and remove the `Describer` trait. Verify with the pinned test from 1.1 and the existing describe tests

## 5. Checks

- [ ] 5.1 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`). Verify they pass, with nothing new from clippy
