# Proposal

## Why

`skate delete namespace` on the home load test (200 Deployments, Services, Secrets and ConfigMaps on 3 nodes) took 207 s. On each node, `skatelet delete namespace` deletes the namespace's resources one after another, and each pod delete runs about a dozen commands in sequence (DNS cleanup, `podman pod inspect`, kill, wait up to the grace period, rm). The node spends almost all of that time waiting on one podman command at a time.

## What Changes

- On each node, the resources of a namespace are deleted several at a time (at most 8 at once), keeping today's order between groups: tracked resources first, then untracked pods, then secrets, then PVCs.
- A Deployment's, DaemonSet's or CronJob's pods are also removed several at a time.
- A failed resource no longer stops the rest: every resource is attempted, and the command fails at the end, naming each one that failed.

Stacked on #371 (namespace delete removes untracked pods and secrets).

## Capabilities

### New Capabilities
- `namespace-deletion`: what `skate delete namespace` removes from each node, in what order, how much at once, and how failures are reported.

### Modified Capabilities
<!-- none -->

## Impact

- skatelet: `src/skatelet/delete.rs` (namespace branch of `manifest_delete`), `src/controllers/pod.rs` (`delete_podman_pods`).
- No protocol or CLI change.
