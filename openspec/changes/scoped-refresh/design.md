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
- `Request` has `deny_unknown_fields`, so an older gateway rejects any operation it doesn't know.
- `Refresh::cached_state` calls `ClusterState::load`, which opens the file with `File::create`. That empties it, so the parse always fails and returns an empty state. `persist` has no callers.

## Goals / Non-Goals

**Goals:**
- Each command fetches only what it uses, with output and plans unchanged.
- One place maps commands to what they need, so a new command or kind can't silently fetch too little.
- Older gateways keep working.
- Remove the unused state file.

**Non-Goals:**
- Caching between commands, or a long-lived daemon.
- Changing `SystemInfo`, `HostInfo` or what `skate ui` fetches.

## Decisions

### D1. `GetInfoScoped`

- **Request:** the protocol gains `GetInfoScoped { kinds: Vec<String>, pods: bool, host: bool }`. `kinds` holds `ResourceType` names, and `Secret` among them means read Secrets. A node action like `GetInfo`, it's allowed for the deploy user.
- **Response:** the same `HostFacts` event and `SystemInfo` JSON as `GetInfo`, with what wasn't asked for left empty:
  - `resources` holds only the listed kinds.
  - `pods` is `None` without `pods`.
  - Without `host`: no memory, CPU or disk figures, no internal IP, and no version commands in `HostFacts`.
- **Why a new operation:** a field on `GetInfo` would make older gateways reject the whole request. A new operation fails cleanly there, and D4 falls back.
- **Alternative considered:** separate requests per part (pods, objects, host). That means more round trips per refresh for the common case of needing two or three parts.

### D2. The skatelet does only what's asked

- `info_json` takes a `Scope` and runs each part only when needed:
  - `sysinfo` only with `host`, and then `RefreshKind::nothing().with_memory(..).with_cpu(..)`
  - `podman pod ps` and the container inspect only with `pods`
  - the database read filtered to `kinds`
  - the `podman secret` calls only with `Secret` in `kinds`
  - the IP and disk lookups only with `host`
- `GetInfo` becomes `info_json(Scope::everything())`. It also drops the process scan, since no `SystemInfo` field comes from processes.
- `cordoned` is a file check and always included, since placement and every node list read it.

### D3. One table of scopes

- A `Scope` type (`kinds: BTreeSet<ResourceType>`, `pods`, `host`, `all`) lives in `src/refresh.rs`.
- One function per need builds it:
  - `Scope::listing(kind)` for `get` and `describe`: the kind, plus pods for Deployments, DaemonSets, CronJobs, Pods and PVCs, and host for nodes
  - `Scope::placing(kinds)` for `apply`, `rollout` and `create job`: the kinds, plus, when any is a workload or PVC, pods, host, PVCs and StorageClasses
  - `Scope::removing(kinds)` for `delete`: the kinds, plus pods for workloads and PVCs, since a PVC delete checks its mounts
  - `Scope::everything()`
- `Refresh::refreshed_state` takes a `Scope`, so each caller has to choose one. `refreshed_state_with_secret_values` and `refreshed_state_per_node` stay full.
- **Why a table:** the scheduler's needs aren't obvious from its call site. Tests pin them (D5), and new code fails to compile until it picks a scope.

### D4. Fallback

- `gateway_host_info` sends `GetInfoScoped` unless the scope is everything.
- If the gateway answers with a failed status whose error names an unknown operation (serde's `unknown variant`), it sends `GetInfo {}` once and uses that. The result holds more than asked, which is harmless.
- Other errors are returned as today.

### D5. Proving results match

- For each `Scope` builder there are tests that run the command's real logic (the scheduler's plan, the `get` rows, the delete targets) on a fixture cluster twice: once with the full state, and once with the state filtered to the scope. The results must be equal.
- A filter helper in tests (`ClusterState::scoped(&Scope)`) does what the skatelet would leave out.
- The fixtures cover a Deployment with a PVC, a DaemonSet, a CronJob, a Service with an Ingress, a Secret and a ConfigMap.

### D6. Remove the state file

- `Refresh::cached_state` returns a new empty `ClusterState` for the cluster, which is what it already does in effect. `ClusterState::load`, `persist` and `path` are deleted.
- Existing `<cluster>.state` files are left alone. They're empty, and nothing reads them.

## Risks / Trade-offs

- **[A scope that's too narrow changes a plan.]** → D5's equivalence tests, one per command family. Placement-related kinds are included whenever any workload or PVC is involved.
- **[A wasted round trip to older gateways.]** → Only until their skatelet is upgraded. Each command run pays it once per old node.
- **[The UI's actions use narrower refreshes than its pages.]** → Pages keep their own full refresh. An action only uses its refresh to plan.

## Migration Plan

- One PR. New CLIs work with old skatelets through D4. Old CLIs never send `GetInfoScoped`.
- Rolling back means reverting it.
