# Tasks

## 1. Skatelet

- [ ] 1.1 Add `GetInfoScoped { kinds, pods, host }` to the protocol as a node action (D1). Verify with protocol tests (round trip, unknown fields rejected) and a gateway test that the deploy user may send it
- [ ] 1.2 Split `info_json` by `Scope` and drop the process scan (D2). Verify with gateway tests on the recording executor: a pods-only scope runs `podman pod ps` but no `podman secret` command; a Secret-only scope runs the secret commands but not `podman pod ps`; a scope without host runs no IP or version command; `GetInfo` still runs everything

## 2. CLI

- [ ] 2.1 Add `Scope` and its builders in `src/refresh.rs` (D3), and make `Refresh::refreshed_state` take one. Verify with unit tests of each builder's kinds and flags
- [ ] 2.2 Send `GetInfoScoped` from the node client with the fallback to `GetInfo` (D4). Verify with node client tests: the scoped request is sent; an "unknown variant" failure is followed by one `GetInfo`; other failures are returned
- [ ] 2.3 Give each caller its scope: `get` and `describe` (listing), `apply`, `rollout` and `create job` (placing), `delete` (removing), the UI's actions per verb, and full for `get all`, `cluster`, node creation and admin reads. Verify with the existing command tests, and a test per command that the mock node saw the expected request
- [ ] 2.4 Add `ClusterState::scoped` for tests and the equivalence tests (D5): the scheduler's plan for each fixture kind, `get` rows for each kind, and delete targets. Verify they pass, and that narrowing a builder (for example dropping PVCs from `placing`) makes one fail
- [ ] 2.5 Remove the state file (D6): `cached_state` returns an empty state, and `load`, `persist` and `path` go. Verify with a test that a refresh creates no file in a temporary cache directory

## 3. Docs and checks

- [ ] 3.1 Note in the README's architecture or troubleshooting section that commands fetch only what they use, and that older skatelets get a full request. Verify by reading it against the spec
- [ ] 3.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), and the e2e tests in CI. Then check read-only against `home` (whose skatelets run this branch only after an upgrade the user approves): `skate get pods`, `skate get deployments` and `skate get secrets` match their output before the change. Note what the check found

## Workflow follow-up

- Open the PR against `main`.
- Archive the change once it has merged.
