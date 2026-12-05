# Proposal

## Why

This finishes the plan's groundwork phase. The web UI's detail and log views need typed
data, but `skate describe` finds and prints in one step, and `skate logs` can only print:
`NodeClient::logs` writes each node's output straight to stdout, so nothing else can read a
log stream. Pod manifests (`pod_source`, the live and `--neat` views) also still live under
`get`, which `api` has to reach into.

## What Changes

- `api` gains describe functions returning typed values: a node, a PVC with the pods that
  mount it, and a ConfigMap. `skate describe node|pvc|configmap` prints them exactly as
  today.
- `api` gains a log stream. `NodeClient::logs` delivers output chunks (node, stdout or
  stderr, text) to a sink instead of printing, and `api::logs` streams a pod's, a
  Deployment's or DaemonSet's pods', or a CronJob's logs from every node, with `follow`
  and `tail`. `skate logs` prints the stream; its output and errors don't change.
- The three identical log paths in `logs.rs` (pod, child pods, journalctl) become one.
- `get/pod_source.rs` (live and `--neat` pod manifests) moves into `api`, so `api` no
  longer depends on `get`.
- No change to CLI output, the skatelet, the gateway protocol or the UI.
- `describe pod` and `describe deployment` stay no-ops, as today; filling them in is not
  part of a refactor.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

(none). This is a refactor with no change in behaviour, so the change sets
`skip_specs: true`.

## Impact

- Client: `api/` (new `describe.rs`, `logs.rs`, and `pod_source.rs` moved from `get/`),
  `describe.rs`, `logs.rs`, `node_client.rs` (`NodeClient::logs` and `gateway_logs` take a
  sink), `get/pod.rs` and `test_helpers/ssh_mocks.rs`.
- No new dependencies.
- Stacked on PR #340 (`web-ui-api-groundwork`).
