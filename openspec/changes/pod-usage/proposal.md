# Proposal

## Why

Skate shows each node's CPU and memory, but not which pod uses them. When a node is busy there's no way, short of `podman stats` on the node, to find the pod responsible. Podman reports per-container usage cheaply, in one call per node.

## What Changes

- **Usage per container and pod.** The skatelet adds each container's CPU, in cores, and memory to the `GetNodeDetails` answer, from one `sudo podman stats --no-stream` per node. Pods' figures are their containers' sums.
- **Who asks.** Only `skate ui`'s refresh and the new `skate top` send `GetNodeDetails`. Other commands and actions don't.
- **`skate top pods` and `skate top nodes`.** New commands, like `kubectl top`:
  - `top pods` lists each pod's namespace, name, node, CPU in cores and memory, with `-n`, `-A` and a name filter.
  - `top nodes` lists each node's CPU and memory use against its capacity.
  - With `-o json` or `-o yaml` they print metrics-style objects (`PodMetrics` and `NodeMetrics`, with each pod's containers), never Pods.
  - `skate get` and the Pod manifests it prints are unchanged.
- **Web UI:**
  - the Pods page gains CPU and MEMORY columns, which sort by value
  - a pod's detail card shows its CPU and memory, with memory against its limit when it has one
  - workload and node pages show usage in their pods tables, and a workload's total
  - `/api/pods` includes each pod's usage
  - The overview is unchanged.
- **Not upgrade safe.** `GetNodeDetails`' answer gains a field. Older skatelets don't send it, so their pods show usage as unknown, and the CLI and skatelets are upgraded together as usual.
- **Out of scope:** usage history, network and disk I/O, and alerts.

## Capabilities

### New Capabilities

- `top-command`: `skate top pods` and `skate top nodes`, and their output formats.

### Modified Capabilities

- `web-ui`:
  - The UI shows pod usage.
  - The requirement that only the UI's refresh asks for node details now also allows `skate top`.

## Impact

- **skatelet (`src/skatelet/system.rs`, `podman.rs`):** `NodeDetails` gains `containers`, from parsing `podman stats` JSON.
- **CLI:**
  - `src/api/`: a usage view matching containers to pods.
  - `src/top.rs`: the new command, registered in `src/skate.rs`.
- **UI:** `src/ui/views.rs` and templates for the columns, the card fields and the totals. The JSON gains a field.
- **No change** to `GetInfo`, `skate get`, or what other commands fetch.
