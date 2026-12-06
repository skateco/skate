# Proposal

## Why

Every command that reads the cluster asks each node's gateway for `GetInfo`, which gathers everything the node knows:
- a full `sysinfo` refresh, including every process
- `podman pod ps` and an inspect of each pod's containers
- `podman secret ls` and `podman secret inspect` of every Secret
- the internal IP lookup
- every stored object

`skate get pods` pays for the Secrets, and deploying a Deployment pays for Ingresses and Secrets it never looks at. Commands are slower than they need to be, mostly on the podman calls.

The refresh also loads a per-cluster state file that's never used: it's opened with `File::create`, which empties it, so every refresh already starts from nothing.

## What Changes

- **Scoped requests.** The gateway protocol gains `GetInfoScoped`. It names what to gather: which object kinds, whether to list pods, whether to read Secrets, and whether to report host figures. The skatelet skips the work for anything not asked for.
- **Each command asks for what it needs:**
  - `skate get <kind>` and `describe`: that kind, plus pods where its columns count them
  - `apply` and `delete`: the kinds in the manifest, plus pods, PVCs, StorageClasses and node capacity when placing or removing workloads
  - `rollout restart` and `create job --from`: their workload and what placing it needs
  - The UI's actions do the same per action.
- **Everything still where needed:** `skate get all`, `skate ui`'s refresh, `cluster` commands, node creation and the admin paths keep the full `GetInfo`.
- **No process scan.** `GetInfo` and `GetInfoScoped` refresh only memory and CPU in `sysinfo`, not processes, which nothing reads.
- **Older gateways.** A gateway that rejects `GetInfoScoped` is asked for the full `GetInfo` instead, so commands keep working against older skatelets.
- **No state file.** The refresh no longer reads or creates `~/.skate/cache/<cluster>.state`, and `ClusterState::load` and `persist` go.
- **Out of scope:** caching across commands, and changing `SystemInfo`'s shape.

## Capabilities

### New Capabilities

- `cluster-refresh`: what each command fetches from the nodes, the fallback for older gateways, and that results match a full refresh.

### Modified Capabilities

None.

## Impact

- **Protocol and skatelet (`src/skatelet/protocol.rs`, `gateway.rs`, `system.rs`):** the new request, and `info_json` split so each part runs only when asked.
- **CLI:**
  - `src/node_client.rs`: a scoped call with the fallback.
  - `src/refresh.rs`: a `Scope` argument, and no state file.
  - Each refreshing command chooses its scope: `get`, `describe`, `apply`, `delete`, `rollout`, `create`, and the UI's actions.
- **`src/state/state.rs`:** `load`, `persist` and `path` removed.
- **No change** to command output, the UI's refresh, or the admin path.
