# Design

## Context

- `GetNodeDetails` (from `web-ui-node-detail`) is sent only by `api::refreshed_state_per_node`, which `skate ui`'s poller uses, in parallel with `GetInfo`. The skatelet answers with `NodeDetails` (load average, uptime and kernel) from static `sysinfo` calls. The UI keeps the answers in its `Snapshot` as `node_details`.
- Pods come from `GetInfo`: `sudo podman pod ps`, plus `podman container inspect`, which gives each `PodmanPodInfo` its `containers` (id, names, status, and the infra container).
- `skate get pods` prints `PodListItem` rows, or Pod manifests with `-o json` or `-o yaml`. `--neat` exports originals that can be re-applied.
- The UI's tables come from `views::section`, which appends at most one extra column to the `skate get` columns. `ui.ts` sorts columns as numbers or ages, else as text.
- `scoped-refresh` gives each command an `InfoScope`. `InfoScope::listing(Pod)` asks for pods and their workloads, and `listing(Node)` for pods and host figures.
- Gateway protocol changes aren't kept compatible with older skatelets; the user upgrades both together.

## Goals / Non-Goals

**Goals:**
- Find which pod uses a node's CPU or memory, in the UI and the CLI.
- Keep `GetInfo`, `skate get` and Pod manifests unchanged, and other commands no slower.

**Non-Goals:**
- History, averages over time, network or disk I/O.
- Usage-based scheduling or alerts.

## Decisions

### D1. Container usage rides in `NodeDetails`

- `NodeDetails` gains `containers: Vec<ContainerUsage>`, with `#[serde(default)]` so an older skatelet's answer still parses (to an empty list):
  - `id`: the container id, as in `PodmanContainerInfo.id`
  - `cpu_cores`: `f64`
  - `memory_bytes`: `u64`
  - `memory_limit_bytes`: `Option<u64>`, `None` when the limit is the host's memory, meaning no limit was set
- The skatelet runs `sudo podman stats --no-stream --format json`. It parses `cpu_percent` (podman's share of one core, so `200%` is two cores) into cores, and `mem_usage` and `mem_limit` into bytes. It drops nothing here; matching to pods happens in the CLI.
- **If `podman stats` fails,** `containers` is empty and the rest of the answer is sent, so load and uptime still show.
- **Why `podman stats`, not `podman pod stats`:** it reports containers, which `PodMetrics` needs, and the pod figure is their sum. It's the same single call.
- **Why in `NodeDetails`:** it's already the UI-only request. A second one would add a round trip per node per refresh.

### D2. Matching usage to pods

- `api::usage` builds a `PodUsage` (CPU, memory, a memory limit when every container has one, and each container's usage) for each pod in the state. It matches a pod's `containers` to `ContainerUsage` by id, and skips infra containers (`PodmanContainerInfo::is_infra`).
- A pod whose node sent no details, or whose containers aren't in the answer (a pod started since), gets `None`, shown as unknown.

### D3. Who asks for details

- `skate ui`'s refresh, as before.
- `skate top pods`: `Refresh::refreshed_state` with `InfoScope::listing(Pod)`, plus `GetNodeDetails` to every node in parallel. The `top` code does this through one new function, `api::refreshed_with_details(deps, config, context, scope)`, which `refreshed_state_per_node` also uses, so there's one place that sends `GetNodeDetails`.
- `skate top nodes`: only `InfoScope::listing(Node)`. Node CPU and memory come from `GetInfo`'s host figures, so it sends no details request.
- **Tests** check that the other commands still never send `GetNodeDetails`. This extends `scoped-refresh`'s per-command test to include the details request.

### D4. `skate top`

- `src/top.rs` adds `Top` with `TopCommands::{Pods(TopPodArgs), Nodes(TopNodeArgs)}`, registered in `skate.rs` beside `Get`.
- **`top pods`** takes the same filter as `get pods` (`-n`, `-A`, an optional name).
  - The table columns are NAMESPACE, NAME, NODE, CPU(cores) and MEMORY, with cores to two decimals and memory in Kubernetes units (`64Mi`, `1.2Gi`).
  - Unknown usage shows as `<unknown>`, as `kubectl top` does.
- **`top nodes`** has the columns NAME, CPU(cores), CPU%, MEMORY and MEMORY%.
- **`-o json` and `-o yaml`:**
  - Pods print as `metrics.k8s.io/v1beta1` `PodMetrics`: `metadata` (name, namespace), `timestamp` (the refresh time), `window: 0s`, and `containers` (name and `usage` with `cpu` like `250m` and `memory` like `64Mi`).
  - Nodes print as `NodeMetrics` with `usage`.
  - A pod with unknown usage is left out of structured output, as metrics APIs do.
  - These are local serde structs; no new dependency.
- Container names in `PodMetrics` come from the container's name in the pod (podman's `<pod>-<container>` with the pod prefix removed).

### D5. In the UI

- **Columns:** `views::section` takes a list of extra columns instead of at most one. Pods get NODE (as today), then CPU and MEMORY.
- **Units in tables:** CPU shows as cores with two decimals (`0.25`), and memory always in MiB (`64 MiB`). A single unit lets `ui.ts`'s numeric collation sort it correctly with no TS change.
- **Detail card:** a pod's card adds CPU and MEMORY fields. Memory reads `64 MiB of 256 MiB` when the pod has a limit.
- **Workload pages:** the pods section gains a total line under the table, such as `Total: 0.75 cores, 192 MiB`, summing only pods with known usage, with a note when some are unknown.
- **Node page:** its pods table uses the same columns.
- **JSON:** `/api/pods` items gain `usage`: `null`, or `{cpu_cores, memory_bytes, memory_limit_bytes, containers: [...]}`.

## Risks / Trade-offs

- **[`podman stats --no-stream` takes about a second.]** → It runs only in `skate ui`'s refresh, in parallel with `GetInfo`, and in `skate top`. A task measures it on `home`, read-only.
- **[A first `--no-stream` sample may read 0% CPU.]** → A task checks it against `top` on a busy pod. If podman needs two samples, the skatelet passes `--interval 1`.
- **[Rootless or other podman instances aren't covered.]** → Skate's pods run under root podman, the same as `podman pod ps` in `GetInfo`.

## Migration Plan

- One PR. Nodes show usage after `skate upgrade node`. Before that, usage shows as unknown and everything else works.
- Rolling back means reverting it.
