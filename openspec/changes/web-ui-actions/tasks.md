# Tasks

## 1. Runner and routes

- [x] 1.1 Add the `ActionRunner` trait, the SSH runner, the one-at-a-time lock, the spawned task, and the poller wake-up (design D4, D5). Verify with tests: a second action gets 409, a dropped request still finishes its action, and a finished action triggers a refresh
- [x] 1.2 Add `GET`/`POST /actions/...` with the allowed kind and action pairs, the cluster check and the delete name check (D1–D3). Verify with router tests: 404 for disallowed pairs, 409 after a switch, 400 on a wrong delete name, 403 cross-origin, 401 without a cookie, and each action reaching the runner with the right cluster and object

## 2. Pages

- [x] 2.1 Add the actions bar to detail pages and Cordon/Uncordon to node rows, the confirm step and the outcome fragment, working with and without JS (D1, D2, D5, D6). Verify with router tests of the rendered buttons per kind, the confirm step naming the cluster, and the outcome and per-node errors
- [x] 2.2 Add a spinner while an action runs (htmx's request class, in `skate.css`), the delete styling, and focus on the confirm step or outcome when it appears (`ui.ts`). Verify with `tsc --strict` and the browser check in 3.2

## 3. Docs and checks

- [x] 3.1 Update the README's Web UI section for actions. Verify by reading it against the spec
- [x] 3.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), then check in a browser against `home`, only in a throwaway namespace `skate-ui-test` (a Deployment, a CronJob and a ConfigMap): restart, run now, a wrong then right delete name, and a switch in another tab before confirming. Remove the namespace afterwards. Check cordon in a browser only if the user agrees at the time. Verify they pass and note what the check found. Checked on 2026-12-05 against `home` in `skate-ui-test` (Deployment `echo`, CronJob `hello`, ConfigMap `settings`):
  - Restart named the Deployment and `home`, reported "Restarted …", and its pod came back on slop within seconds.
  - Run now started a run on flim.
  - Delete with `setting` was refused with "Type settings exactly…" and focus back in the field.
  - Switching to `sind` from another tab while the confirm step was open refused the delete with 409, and the step re-rendered for `sind`.
  - After switching back, the delete worked and the next refresh showed the ConfigMap gone.
  - The Nodes tab showed a Cordon button per node; cordon wasn't clicked, since it changes a real node.
  - Clean-up: the Deployment, CronJob and namespace were deleted with the CLI. The exited pod of the manual run (`hello` on flim) stayed: `skate delete cronjob` doesn't remove a manual run's pod, and removing it needs a node shell, so it was left for the user.
