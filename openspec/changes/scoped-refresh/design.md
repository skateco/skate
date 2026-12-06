# Design

## Context

- `NodeClient::get_node_system_info(Redacted)` sends `GetInfo {}`. The skatelet's `info_json` (`src/skatelet/system.rs`) then always:
  - runs `System::new_with_specifics(RefreshKind::everything())`, which reads every process
  - runs `podman pod ps` and inspects every pod's containers
  - lists all stored objects from its database
  - runs `podman secret ls` and `podman secret inspect --showsecret` on every Secret
  - looks up the internal IP with `ip` or `ifconfig`
  - reads the root disk
- The gateway also sends `HostFacts`, which runs `podman --version` and `ovs-vsctl --version`.
- `Refresh::refreshed_state` is used by `apply`, `delete`, `rollout`, `create`, `describe`, the UI's actions and node creation, and through `api::refreshed_state` by `get`. `refreshed_state_with_secret_values` (admin) serves `cluster`, `get all` and node creation. `skate ui` uses `api::refreshed_state_per_node`.
- The scheduler reads the catalogue for the kind it plans. Placement also reads pods (`least_pods`), node memory and CPU (`node_resources_fit`), cordon state (`unschedulable`), and PVCs and StorageClasses (`volume_locality`, `plan_pvc`).
- `Request` has `deny_unknown_fields`, so a gateway rejects fields it doesn't know.
- `Refresh::cached_state` calls `ClusterState::load`, which opens the file with `File::create`. That empties it, so the parse always fails and returns an empty state. `persist` has no callers.

## Goals / Non-Goals

**Goals:**
- Each command fetches only what it uses, with output and plans unchanged.
- One place maps commands to what they need, so a new command or kind can't silently fetch too little.
- Remove the unused state file.

**Non-Goals:**
- Caching between commands, or a long-lived daemon.
- Changing `SystemInfo`, `HostInfo` or what `skate ui` fetches.

## Decisions

### D1. `GetInfo` names its scope

- **Request:** `GetInfo {}` becomes `GetInfo { scope: InfoScope }`, with `InfoScope { kinds: Option<Vec<ResourceType>>, pods: bool, host: bool }` and no defaults. `kinds: None` means every kind, so a kind added later is part of a full refresh without changes here. `Secret` among the kinds means read Secrets. It stays a node action, allowed for the deploy user.
- **Response:** the same `HostFacts` event and `SystemInfo` JSON as today, with what wasn't asked for left empty:
  - `resources` holds only the listed kinds.
  - `pods` is `None` without `pods`.
  - Without `host`: no memory, CPU or disk figures, no internal IP, and no version commands in `HostFacts`.
- **Not upgrade safe, by choice:** with `deny_unknown_fields`, older gateways reject the new fields, and newer ones reject `{}`. The CLI and the skatelets must run the same version. A mismatch fails the command with the gateway's error, and `skate upgrade node` fixes it.
- **Alternative considered:** a new operation with a fallback to the old `GetInfo`. It's safe across versions, but adds a round trip and code that the user chose not to carry.

### D2. The skatelet does only what's asked

- `info_json` takes a `Scope` and runs each part only when needed:
  - `sysinfo` only with `host`, and then `RefreshKind::nothing().with_memory(..).with_cpu(..)`
  - `podman pod ps` and the container inspect only with `pods`
  - the database read filtered to `kinds`
  - the `podman secret` calls only with `Secret` in `kinds`
  - the IP and disk lookups only with `host`
- A full scope runs every part, as `GetInfo` does today, minus the process scan: no `SystemInfo` field comes from processes.
- `cordoned` is a file check and always included, since placement and every node list read it.

### D3. One table of scopes

- The protocol's `InfoScope` is the scope type. `InfoScope::everything()` is in the protocol, and the builders are in `src/refresh.rs`.
- One function per need builds it:
  - `Scope::listing(kind)` for `get` and `describe`: the kind, plus pods for Deployments, DaemonSets, CronJobs, Pods and PVCs, and host for nodes
  - `Scope::placing(kinds)` for `apply`, `rollout` and `create job`: the kinds, plus, when any is a workload or PVC, pods, host, PVCs and StorageClasses
  - `Scope::removing(kinds)` for `delete`: the kinds, plus pods for workloads and PVCs, since a PVC delete checks its mounts
  - `Scope::everything()`
- `Refresh::refreshed_state` takes a `Scope`, so each caller has to choose one. `refreshed_state_with_secret_values` and `refreshed_state_per_node` stay full.
- **Why a table:** the scheduler's needs aren't obvious from its call site. Tests pin them (D5), and new code fails to compile until it picks a scope.

### D4. The node client sends the scope

- `gateway_host_info` takes the scope and sends it in `GetInfo`.
- `SecretValues::Redacted` carries the scope, so `get_node_system_info(Redacted(&scope))` is scoped. The admin path with Secret values isn't.
- Gateway errors are returned as today. There's no retry.

### D5. Proving results match

- For each builder there are tests that run the command's real logic on a fixture cluster twice: once with the full state, and once with the state filtered to the scope. The results must be equal. The logic covered is:
  - the scheduler's plan, plus each new pod's placement scores
  - the `get` rows
  - the PVC mounts a delete checks
  - restart targets
- Two things vary between any two runs, scoped or not, so they're left out of the comparison: the order of a Recreate plan's operations (they're merged from a `HashMap`), and the random choice between nodes with equal scores. The tests compare operations as a set, and compare scores rather than the chosen node.
- Each operation embeds its node's whole state, which a scope trims by design, so operations are compared with the node by name.
- A filter helper in tests (`ClusterState::scoped(&Scope)`) does what the skatelet would leave out.
- The fixtures cover a Deployment with a PVC, a DaemonSet, a CronJob, a Service with an Ingress, a Secret and a ConfigMap.

### D6. Remove the state file

- `Refresh::cached_state` returns a new empty `ClusterState` for the cluster, which is what it already does in effect. `ClusterState::load`, `persist` and `path` are deleted.
- Existing `<cluster>.state` files are left alone. They're empty, and nothing reads them.

## Risks / Trade-offs

- **[A scope that's too narrow changes a plan.]** → D5's equivalence tests, one per command family. Placement-related kinds are included whenever any workload or PVC is involved.
- **[Mismatched versions fail.]** → Accepted: upgrade the skatelets with the CLI. The error names the node and the gateway's rejection.
- **[The UI's actions use narrower refreshes than its pages.]** → Pages keep their own full refresh. An action only uses its refresh to plan.

## Migration Plan

- One PR. After it, run `skate upgrade node` on every node with the new CLI. Until then, commands that read the cluster fail on the nodes not yet upgraded, and an older CLI fails on upgraded nodes.
- Rolling back means reverting it.
