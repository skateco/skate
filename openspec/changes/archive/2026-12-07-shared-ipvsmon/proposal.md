# Proposal

## Why

A load test on a 3-node cluster (`hack/loadtest`) showed that `skate apply` time is dominated by Services: each one took 11-14 s at ~120 Services, and the cost grew with every Service already on the cluster. Every Service installs its own systemd service and timer on every node (two `daemon-reload`s, ~0.85 s each and growing with the unit count), the timer re-runs `skatelet ipvs sync` every 2 s forever (29,301 runs in 8 minutes on one node at ~140 Services), and the CLI applies to the nodes one after another. Deleting Services also left orphan timers and keepalived configs behind (#373).

## What Changes

- One shared `skate-ipvsmon.timer` per node runs `skatelet ipvs sync-all` every 2 s. It syncs every Service in skatelet's database, reloads keepalived at most once per pass, and removes keepalived configs of Services that no longer exist.
- **BREAKING (node layout)**: per-Service `skate-ipvsmon-<svc>.{service,timer}` units are removed. `skatelet admin setup` (run by `skate upgrade node`) migrates existing Services, keeping their virtual IPs.
- A Service's virtual IP is stored in its stored manifest's `spec.clusterIP` on each node. Re-applying a Service keeps its IP (today every re-apply allocates a new one). A `clusterIP` in the applied manifest is ignored. `skate get ... --neat` drops `clusterIP`.
- Applying or deleting a Service no longer touches systemd units, so no `daemon-reload`.
- `skate apply` sends objects that go to every node (Secrets, ConfigMaps, Services) to all nodes concurrently. Pod placement stays sequential.

## Capabilities

### New Capabilities
- `service-load-balancing`: how a Service gets its per-node virtual IP and how the node keeps keepalived/IPVS in step with the Service's pods.
- `apply-execution`: how `skate apply` carries a plan out across nodes (ordering and concurrency).

### Modified Capabilities
<!-- none: no existing spec covers Services or apply execution -->

## Impact

- skatelet: `src/skatelet/ipvs.rs` (new `sync-all`), `src/controllers/service.rs` (apply/delete), `src/controllers/pod.rs` (pod delete triggers the shared sync), `src/skatelet/admin/setup.rs` + `src/node_spec.rs` (shared units, migration), `src/resources/skate-ipvsmon.{service,timer}`.
- CLI: `src/scheduler.rs` (concurrent per-node ops), `src/api/manifest.rs` / Service `unfixup` (`--neat` drops `clusterIP`).
- Nodes must be upgraded with `skate upgrade node` (CLI and skatelets together); no fallback for old skatelets.
