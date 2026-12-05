# Proposal

## Why

The plan's next phase gives the web UI everyday actions: cordon and uncordon a node,
rollout restart a Deployment or DaemonSet, run a CronJob now, and delete an object. The
CLI does all four, but each command takes clap arguments, loads the config itself, prints
its results, and in two cases ignores `--context`. The UI can't call them. As with the
read-only views, a refactor goes first: `api` gains one typed function per action, and the
CLI commands call those.

## What Changes

- `api` gains action functions that take a connected cluster and return a typed outcome,
  printing nothing:
  - `cordon(conns, node, bool)`
  - `restart(conns, state, kind, namespace, name)`
  - `run_cronjob(conns, state, namespace, name, job_name)`
  - `delete(conns, state, kind, namespace, name)`, which refuses a PVC that a pod mounts,
    as `skate delete pvc` does
- `skate cordon`, `uncordon`, `rollout restart`, `create job --from cronjob/…` and
  `delete <kind>` call them, and print what they print today.
- Fix: `skate cordon`, `skate uncordon` and `skate rollout restart` now honour
  `--context`. They used the config's current context whatever `--context` said.
- No change to the skatelet, the gateway protocol or the UI. Other `delete` forms (node,
  cluster, namespace, stale copy) stay as they are.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

(none). Apart from the `--context` fix, behaviour is unchanged, so the change sets
`skip_specs: true`.

## Impact

- Client: a new `api/actions.rs`; `cordon.rs`, `rollout.rs`, `create.rs`, `delete.rs`.
- No new dependencies.
- Stacked on PR #345 (`web-ui-cluster-switcher`).
