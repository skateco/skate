# Design

## Context

See proposal.md for why. Today each action command:
- loads the config and picks the cluster. `cordon.rs` and `rollout.rs` pass
  `config.current_context`, so they ignore `--context`.
- connects, refreshes the state where it needs it, and acts:
  - cordon calls `NodeClient::cordon(bool)` on one node
  - restart clears the manifest hash of the chosen objects and their pods, then runs
    `apply::schedule_resources`, after a terminal `Confirm` unless `--yes` or `--dry-run`
  - `create job` calls `NodeClient::create_job(namespace, "cronjob/<name>", name, wait)`
    on the CronJob's first node
  - `delete <kind>` calls `NodeClient::remove_resource` on every connected node and
    prints each node's output, then "deleted …". A PVC is first checked with
    `check_pvc_deletable`.

## Goals / Non-Goals

**Goals:**
- One typed, non-printing function per action in `api`, usable by the UI with the
  cluster it has chosen.
- CLI output and prompts unchanged, apart from `--context` now working.

**Non-Goals:**
- Any UI. That's `web-ui-actions`.
- Apply, and the delete forms the UI won't offer (node, cluster, namespace, stale copy).
- Silencing `schedule_resources`, which prints its progress. It's shared with `apply`, and
  quieting it belongs with the apply change.

## Decisions

### D1. Actions take connections, not args

Each function takes `&ClusterConnections` (and `&mut ClusterState` where it needs one),
the way `api::logs` does, so the caller decides which cluster, connects once, and owns
the prompts. Config loading and `Confirm` stay in the CLI command.
`cordon` is the exception: it acts on one node, so it takes the `SshManager` and the
`Cluster` and connects to that node itself, as `skate cordon` did.

### D2. Typed outcomes

- `cordon` returns `()`.
- `restart` returns the names it rescheduled, and errors "No resources found" as today.
- `run_cronjob` returns the node it started the job on. It takes `wait`, which the CLI
  passes from `--wait` and the UI always passes as `false`, since the UI can't hold a
  request for a job's whole run.
- `delete` returns a `DeleteOutcome` holding each node's result: its output lines, or its
  error. The CLI prints them exactly as now and errors if any node failed.

### D3. The CLI keeps its prompts and messages

`rollout restart` still lists the resources and asks for confirmation before calling
`api::restart`, so the list comes from a selection step `api` exposes
(`restart_targets`). `delete` still prints `<node> - <line>` and the final "deleted"
line.

### D4. `--context` honoured

`cordon`, `uncordon` and `rollout restart` pass `args.config.context` to
`active_cluster`, as the other commands do. A test per command sets `--context` to a
cluster other than the current context and checks which one it connected to.

### D5. Pin first

As in the earlier refactors: before each command moves, tests with mock nodes pin what it
sends to which node and its error cases. Printed text that can be captured is pinned too.

## Risks / Trade-offs

- [`--context` starts working for three commands, which changes which cluster they act
  on for anyone relying on the bug] → That's the documented meaning of `--context`. The
  README and the PR call it out.
- [`restart` still prints through `schedule_resources`] → In the UI that output goes to
  the terminal running `skate ui`. That's acceptable until the apply change.
