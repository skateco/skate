# Tasks

## 1. Skatelet

- [x] 1.1 Give `GetInfo` its `kinds`, `pods` and `host` fields (D1). Verify with protocol tests: round trip, unknown fields rejected, and `{"operation":"get-info"}` alone now rejected
- [x] 1.2 Split `info_json` by `Scope` and drop the process scan (D2). Verify with gateway tests on the recording executor: a pods-only scope runs `podman pod ps` but no `podman secret` command; a Secret-only scope runs the secret commands but not `podman pod ps`; a scope without host runs no IP or version command; `GetInfo` still runs everything

## 2. CLI

- [x] 2.1 Add `Scope` and its builders in `src/refresh.rs` (D3), and make `Refresh::refreshed_state` take one. Verify with unit tests of each builder's kinds and flags
- [x] 2.2 Send the scope in `GetInfo` from the node client (D4). Verify with node client tests that the request carries it, and that a gateway's rejection is returned as an error with no retry
- [x] 2.3 Give each caller its scope: `get` and `describe` (listing), `apply`, `rollout` and `create job` (placing), `delete` (removing), the UI's actions per verb, and full for `get all`, `cluster`, node creation and admin reads. Verify with the existing command tests, and a test per command that the mock node saw the expected request
- [x] 2.4 Add `ClusterState::scoped` for tests and the equivalence tests (D5): the scheduler's plan for each fixture kind, `get` rows for each kind, and delete targets. Verify they pass, and that narrowing a builder (for example dropping PVCs from `placing`) makes one fail
- [x] 2.5 Remove the state file (D6): `cached_state` returns an empty state, and `load`, `persist` and `path` go. Verify with a test that a refresh creates no file in a temporary cache directory

## 3. Docs and checks

- [x] 3.1 Note in the README that commands fetch only what they use, and that the CLI and the nodes' skatelets must be upgraded together. Verify by reading it against the spec
- [x] 3.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), and the e2e tests in CI. Then, after the user approves upgrading `home`'s skatelets to this branch, check read-only against `home`: `skate get pods`, `skate get deployments` and `skate get secrets` match their output before the change. Note what the check found. Checked on 2026-12-06. fmt, tests (679) and CI's end-to-end tests pass; clippy's warnings are all in older code. With the user's approval, `home`'s three skatelets were upgraded to this branch's build, then, read-only:
  - `get pods -A` listed the same 12 pods as `skate ui` did before the upgrade, with their ready counts and restarts
  - `get deployments`, `get secrets`, `get services` and `get node` listed `db` and `server`, the 3 `config` Secrets, `server`, and slop, slim and flim (Healthy, with pod counts)
  - each took 0.5 to 0.7s

## Workflow follow-up

- Open the PR against `main`.
- Archive the change once it has merged.
