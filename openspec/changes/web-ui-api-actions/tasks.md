# Tasks

## 1. Pin current behaviour

- [x] 1.1 Add tests with mock nodes that pin, for cordon, uncordon, rollout restart, `create job --from cronjob/…` and `delete <kind>` (including a mounted PVC), what each sends to which node and its errors (design D5). Verify: they pass on the unmodified code

## 2. Actions in api

- [x] 2.1 Add `api::cordon` and make `skate cordon`/`uncordon` call it, honouring `--context` (D1, D4). Verify with the pinned tests and a `--context` test
- [x] 2.2 Add `api::restart_targets` and `api::restart`, and make `skate rollout restart` call them, keeping its list and prompt and honouring `--context` (D2–D4). Verify with the pinned tests and a `--context` test
- [ ] 2.3 Add `api::run_cronjob` and make `skate create job --from cronjob/…` call it when not waiting (D2). Verify with the pinned tests
- [ ] 2.4 Add `api::delete` returning a `DeleteOutcome`, and make `skate delete <kind>` (including pvc) print from it (D2, D3). Verify with the pinned tests

## 3. Checks

- [ ] 3.1 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`). Verify they pass
