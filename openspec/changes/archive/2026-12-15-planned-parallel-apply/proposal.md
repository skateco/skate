# Proposal

## Why

Applying 200 single-pod Deployments to the 3-node home cluster takes about 100 s: `skate apply` places and applies one object at a time, and every pod is one node call after the previous one, even though the pods land on different nodes and each node is mostly idle. Planning alone is now cheap (a dry run of 800 objects takes 7.5 s), so the time is in sending the work one call at a time.

## What Changes

- `skate apply` plans every placement first, against the cluster state it read, exactly as `--dry-run` does today, and only then calls the nodes.
- The plan is carried out in stages by apply order (Secrets and ConfigMaps, then PVCs, then Services and workloads, ...). Within a stage, each node works through its own share of the plan, all nodes at the same time, and each node runs up to 4 operations at once. A stage finishes on every node before the next starts; volume moves still run last.
- Operations on the same object (for example a rolling update's delete and create of one pod) still run in plan order.
- A failed operation is reported against its object and the rest of the plan carries on, as today; placements made after it are not re-planned.
- If running pods concurrently on a node exposes the missing-pod-DNS-entry bug (seen twice in CI), it is fixed as part of this change.

## Capabilities

### New Capabilities
<!-- none -->

### Modified Capabilities
- `apply-execution`: objects are no longer applied one by one; the whole plan is made first and then carried out per node, concurrently within stages.

## Impact

- CLI: `src/scheduler.rs` (split planning from execution; per-node queues), `src/node_client.rs` / `src/gateway_session.rs` (several gateway sessions per node).
- skatelet: possibly `src/skatelet/services/dns.rs` (pod DNS registration under concurrent starts).
- No protocol change: concurrency within a node uses several of today's sessions.
