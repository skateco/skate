# Proposal

## Why

Before maintenance an operator wants a node empty. Today they can cordon it, but its pods stay put until each owning object happens to be reapplied. They have to find every Deployment, DaemonSet, CronJob and bare pod on the node and restart each one by hand.

## What Changes

- New `skate drain <node> [--dry-run] [-y] [--force]` command. It cordons the node, then reschedules every object that has a pod on it: Deployments, CronJobs and bare pods.
- DaemonSet pods on the drained node keep running, as with Kubernetes' `--ignore-daemonsets`: DaemonSets run on cordoned nodes.
- Bare pods are moved to another node.
- Deployments are rescheduled with their own strategy, as apply does (Recreate: all stopped first; RollingUpdate: replica by replica).
- Pods that can't leave the node (a `skate-local` PVC homed there, or movable volumes that other pods also mount) are left running. The rest of the drain still goes ahead, and the command exits with an error naming each one.
- `--force` stops those pinned pods on the node instead of leaving them running. Their volumes stay where they are.
- Before changing anything, drain lists what it will move, including each volume move with its size and estimated time, and asks for confirmation unless `-y` or `--dry-run` is given.
- The web UI gets a Drain action on each node, which does what `skate drain` does.

Out of scope: true RollingUpdate (maxSurge/maxUnavailable, create before delete). Drain inherits apply's current behaviour, and fixing that is a separate change.

## Capabilities

### New Capabilities
- `node-drain`: emptying a node of workloads by cordoning it and rescheduling what runs there.

### Modified Capabilities
- `web-ui`: the "Everyday actions" requirement gains drain on each node.

## Impact

- CLI: new `drain` subcommand (`src/skate.rs`, new `src/drain.rs`).
- `src/api`: a drain function shared by the CLI and the UI, next to `cordon` and `restart`.
- Scheduler: reused as is. Drain relies on pods on a cordoned node counting as changed, and on movable volumes leaving a cordoned home.
- Web UI: new `Action::Drain`, a node action link, and the confirm and outcome pages.
- No protocol change: drain uses the existing cordon request and normal apply operations.
