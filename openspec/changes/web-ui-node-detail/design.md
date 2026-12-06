# Design

## Context

- On each refresh, the CLI asks each node's gateway for `GetInfo`. The skatelet answers with `SystemInfo` as JSON (`src/skatelet/system.rs`, read with `sysinfo` 0.38). The gateway also sends `HostFacts`: hostname, arch, the raw `/etc/os-release`, and the skatelet, podman and OVS versions.
- `node_client::gateway_host_info` builds `HostInfo` from both. It reduces `os_release` to a coarse `Distribution`, and keeps the podman and OVS versions, which nothing shows.
- `SystemInfo` already holds swap, the CPU model, vendor and summed clock, the internal IP, the hostname and the root disk's type. It reports an SSD's type as `"sdd"`.
- `api::NodeSummary` feeds the Nodes table, `/api/nodes`, the overview and the table of `skate get node`. `skate get node`'s YAML and JSON come from a Kubernetes `Node` built separately.
- Detail pages (`web-ui-detail-cards`) are a card (`.object`, `.kv`) and `Section`s, rendered by `detail.hbs` for each `Kind`. Nodes aren't a `Kind`: they have no namespace and aren't stored objects.
- Skatelets are upgraded separately from the CLI (spec `node-upgrades`), so a cluster can run older skatelets for a while.

## Goals / Non-Goals

**Goals:**
- One page with everything skate knows about a node, reusing the detail-card layout.
- Load average, uptime and kernel from the skatelet, without slowing CLI commands or actions.
- Mixed skatelet versions keep working, in both directions.

**Non-Goals:**
- Per-pod usage (`podman stats`), history, or alerts on load.
- Changing `GetInfo`, `SystemInfo` or `HostFacts`.
- Moving today's non-essential `SystemInfo` fields onto the new request (a possible follow-up).

## Decisions

### D1. New facts come from their own request, made only by the UI's refresh

- **Request:** the gateway protocol gains `GetNodeDetails {}`. The skatelet answers with a `NodeDetails` JSON:
  - `load_average` with `one`, `five` and `fifteen` as `f64`, from `System::load_average()`
  - `uptime_secs`, from `System::uptime()`
  - `kernel_version`, from `System::kernel_version()`
  - These are static `sysinfo` calls that need no `System` refresh, so the request is cheap. `GetInfo`'s `RefreshKind::everything()` isn't touched.
- **Who asks:** only `api::refreshed_state_per_node`, which `skate ui`'s poller uses. It sends `GetNodeDetails` to each connected node in the same `join_all` as `get_node_system_info`, so a refresh takes as long as the slower of the two, not their sum. `Refresh::refreshed_state`, which every CLI command and UI action uses, is unchanged.
- **Where results go:** `Refreshed` gains `node_details: HashMap<String, NodeDetails>`, and the UI's `Snapshot` keeps them beside the state. They're never written into `ClusterState` or the cached state file.
- **Authorisation:** the gateway allows `GetNodeDetails` to the deploy user, as it does `GetInfo`. It reads nothing but those three figures.
- **Mixed versions:**
  - New CLI, old gateway: the request has `deny_unknown_fields` and no such operation, so the gateway rejects it. The CLI records no details for that node and doesn't fail the refresh; the page shows the upgrade hint.
  - Old CLI, new gateway: never sends it.
- **Why not `SystemInfo`:** `GetInfo` runs on every CLI command and UI action. Non-essential data stays off that path (the user's rule for node data).
- **Alternatives considered:**
  - A `details: bool` field on `GetInfo`: old gateways reject the unknown field, so the whole refresh would fail on them.
  - Fields in `HostFacts`: same path as `GetInfo`.

### D2. The OS name comes from the `os_release` already sent

- `OsRelease` also reads `PRETTY_NAME`, and `HostInfo` gains `os_name: Option<String>` (`#[serde(default)]`), such as `Ubuntu 24.04.1 LTS`. Without `PRETTY_NAME` it falls back to `NAME`.
- No skatelet change: every gateway already sends `/etc/os-release`.

### D3. Disk type

- The skatelet reports `"ssd"`. The UI shows both `"sdd"` and `"ssd"` as `SSD`, so older skatelets read correctly. `hdd` shows as `HDD`, and anything else as unknown.

### D4. `api::NodeDetail`

- A new `node_detail(state, name) -> Option<NodeDetail>` in `src/api/nodes.rs`, holding the `NodeSummary` plus the facts from D1 to D3, each an `Option`. `NodeSummary`, `/api/nodes` and `skate get node` stay as they are.
- `node_detail` takes the node's `NodeDetails` from the snapshot as an `Option`. `skatelet_outdated` is true when the node reported system info but no details. It drives the hint in the spec's "Older skatelets" requirement.
- The pods on the node come from `api::pods` filtered by node name, in all namespaces including `skate`, since the node page is about the machine.

### D5. Routes and page

- **Routes:**
  - The page is at `/cluster/nodes/{name}` and its fragment at `/fragments/nodes/{name}`.
  - The sidebar marks Nodes as current.
  - In the Nodes table, the name links there.
  - Names are percent-encoded in links, as `detail_path` does.
- **Template:** a new `node.hbs` renders the card with `.object`, `.kv` and chips, then the pods `Section`, reusing `section.hbs`.
  - Cordon or Uncordon uses the existing node action links.
  - The page has no manifest card and no logs.
- **Figures** are formatted in `views.rs`:
  - memory and swap as `used of total GiB`, as on the Nodes table
  - load average as `0.42 0.38 0.30`
  - uptime as days, hours and minutes, such as `3d 4h` or `12m`
  - the CPU clock as the mean per CPU in GHz, since the skatelet sends the sum
  - Missing figures show as `–`, and a node without swap shows `None`.
- **Upgrade hint:** with `skatelet_outdated`, a note under the grid reads "Upgrade this node's skatelet to see load, uptime and kernel."
- **No-JS:** the page works fully. The Cordon link falls back to the confirm page, as on the Nodes table.

## Risks / Trade-offs

- **[`sysinfo` on non-Linux nodes.]** → `load_average` is all zeros on some platforms. The skatelet only runs on Linux, so this is accepted.
- **[Summed clock.]** → The existing `cpu_freq_mhz` is a sum across CPUs. Dividing by the CPU count avoids changing what the skatelet sends.
- **[One more request per node per refresh.]** → It runs in parallel with `GetInfo`, only in `skate ui`, and its figures need no `sysinfo` refresh.
- **[A node name that is also a route word.]** → Node pages sit under `/cluster/nodes/`, so a node called `nodes` or `overview` can't clash with another page.

## Migration Plan

- The skatelet, gateway and CLI change in one PR. Nodes show the new facts after `skate upgrade` (or a fresh install) puts the new skatelet on them. Until then they show the hint.
- Rolling back means reverting the PR. Older CLIs never send the new request.
