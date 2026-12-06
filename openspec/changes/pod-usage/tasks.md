# Tasks

## 1. Skatelet

- [x] 1.1 Parse `podman stats --format json` output into `ContainerUsage` (cores from `cpu_percent`, bytes from `mem_usage` and `mem_limit`, no limit when it equals host memory) (D1). Verify with unit tests on recorded output, including a container over 100%, units from B to GiB, and malformed rows skipped
- [x] 1.2 Add `containers` to `NodeDetails` with `#[serde(default)]`, filled by `sudo podman stats --no-stream --format json`; a failure leaves it empty (D1). Verify with gateway tests on the recording executor that `GetNodeDetails` runs the command and still answers when it fails

## 2. CLI

- [x] 2.1 Add `api::usage` matching containers to pods (D2), and `api::refreshed_with_details` as the single sender of `GetNodeDetails`, used by `refreshed_state_per_node` (D3). Verify with unit tests: sums per pod, infra containers skipped, unknown when the node sent nothing or the container is missing, and the memory limit only when every container has one
- [x] 2.2 Add `skate top pods` and `skate top nodes` with table, JSON and YAML output (D4). Verify with tests: the columns and units, `<unknown>` usage, filters by namespace and name, `PodMetrics` and `NodeMetrics` shapes with no Pod fields, and that `top nodes` sends no details request
- [x] 2.3 Extend `scoped-refresh`'s per-command test so every command but `skate ui`'s refresh and `skate top pods` is shown to send no `GetNodeDetails`. Verify it passes, and fails if `apply` is made to send it

## 3. UI

- [x] 3.1 Let `views::section` take several extra columns, and add CPU and MEMORY to pod tables, the detail card fields, workload totals and `/api/pods` usage (D5). Verify with view and router tests: values, `–` for unknown, the total and its unknown note, sorting values, and the JSON field

## 4. Docs and checks

- [x] 4.1 Add `skate top` to the README, and pod usage to its Web UI section. Verify by reading it against the specs
- [x] 4.2 Run `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), `npm run lint` and CI's end-to-end tests. Then, with the user's approval to upgrade `home`'s skatelets to this branch, check read-only:
  - `skate top pods -A` and `skate top nodes` against `podman stats` and `top` on one node, including whether the first sample reads CPU correctly
  - how long `podman stats --no-stream` takes
  - the Pods page and a Deployment's total in the UI
  Note what the check found. Checked on 2026-12-06. fmt, tests (694) and `npm run lint` pass; clippy flags nothing in the changed files. With the user's approval, `home`'s three skatelets were upgraded to this branch's build, then, read-only:
  - `skate top pods -A`, `skate top nodes` and `skate get pods -A` each took about 0.6s
  - running pods showed usage (the `homepage` servers at 3m and 6 to 8 Mi), and exited pods `<unknown>`
  - `top pods -o yaml` printed `PodMetrics` with each container's usage and no Pod fields
  - `top nodes` showed slop at 0.07 cores (2%) and 667Mi (9%), slim at 0.27 cores (7%) and 1.1Gi (14%), and flim at 0.06 cores (1%) and 1.0Gi (14%)
  - podman's single `--no-stream` sample reports CPU (non-zero for the `homepage` servers), so no second sample is needed
  - `test-move/dpl-db-0` read 0 cores and 208Ki over three samples: its container is crash-looping (restarts went from 54 to 56 during the check)
  - flim's load average now matches its `/proc/loadavg`; its earlier `0.00` was the node being idle
  - not done: a side-by-side with `sudo podman stats` on a node, as `skate node-shell` doesn't pass stdin for `sudo -S`

## Workflow follow-up

- Open the PR against `main`.
- Archive the change once it has merged.
