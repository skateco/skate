# Proposal

## Why

Nothing coordinates two clients changing a cluster at once. Each command refreshes the cluster state, plans from it, and writes to the nodes; two clients (CI and a developer, or two developers) can plan from the same snapshot, pick the same next generation with different content, and leave the nodes disagreeing. Deployments are worse: each client places and removes replicas from its own snapshot. `detect-diverged-copies` reports and repairs the result; this change prevents it.

## What Changes

- **Cluster write lease.** Commands that change the cluster (`apply`, `delete`, `rollout restart`, `drain`, `cluster reschedule`, node propagation in `create node`, and the UI's write actions) take a lease on every node they connected to, in node-name order, before reading the cluster state, and hold it until they finish. The lease is a new gateway request held for the life of its session, so a client that exits, crashes or loses its connection gives it up without any expiry to manage.
- A command that finds the lease held waits for it, printing who holds it (the deploy key's id, the command and since when), and fails after 2 minutes.
- **Compare-and-set on apply.** An `Apply` request can carry the copy the client planned against (its generation and hash, or that there was none). The gateway refuses the write if the node's copy has changed since, so a client that doesn't take the lease (an older CLI is refused by the version check; a client that reached a different set of nodes) can't silently overwrite another's write.
- **BREAKING**: protocol version 3. CLI and skatelets upgrade together, as for every protocol change.

## Capabilities

### New Capabilities
- `cluster-write-lease`: the lease, which commands take it, waiting, and the compare-and-set on apply.

### Modified Capabilities
- `gateway-sessions`: protocol version 3; a `Lease` request ends its session like the streaming requests.

## Impact

- Protocol: `src/skatelet/protocol.rs` (`VERSION`, `Request::Lease`, `Request::Apply.expect`).
- skatelet: `src/skatelet/gateway.rs` (lease and compare-and-set handling), new `src/skatelet/gateway/lease.rs`.
- CLI: `src/node_client.rs`, `src/gateway_session.rs` (holding a lease session), new `src/write_lease.rs`, the commands listed above, `src/scheduler.rs` (expected copies on planned applies).
- Nodes need `skate upgrade node` along with the CLI.
