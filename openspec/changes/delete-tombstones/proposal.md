# Proposal

## Why

A delete leaves no record. `skate delete` removes the object from every node it connected to, so a node that was offline keeps its copy. When that node comes back:

- the catalogue (`src/state/state.rs`) sees the copy on that node alone and reports it as a live object, with no warning;
- `skate cluster reschedule` re-applies the whole catalogue (`src/cluster.rs`), and `skate create node` copies Services, Ingresses, Secrets and ConfigMaps to the new node (`src/create/node.rs`), so the deleted object comes back on every node;
- the node keeps running the object's pods, and a deleted CronJob keeps firing there;
- if the object was re-created while the node was offline, its generation restarted at 1, so the old copy (at the higher generation it had when deleted) wins and the new one is reported as behind.

Version vectors were considered and are not part of this change: the write lease (`cluster-write-lease`) puts every write in one order, so a single generation orders copies correctly, and the case vectors would add (two clients reaching disjoint nodes during a split) is already a non-goal of the lease and is mostly caught by `detect-diverged-copies`.

## What Changes

- When a user delete can't reach every configured node, each node it does reach keeps a tombstone (kind, namespace, name, generation, when, by whom). A delete that reaches every node leaves none, and neither do deletes the scheduler makes (culled replicas, pod moves, rolling updates).
- Each node records the tombstone one generation above its own copy, so the highest tombstone is above every copy written before the delete.
- Nodes report tombstones in `GetInfo`. The catalogue treats a copy at or below the highest tombstone's generation as deleted: it is no longer a live object, it is reported as a conflict with a warning, and reschedule, create node and apply never spread it.
- `apply` and `cluster reschedule` finish a pending delete on a node that still holds a deleted copy.
- Re-creating a deleted object starts at the tombstone's generation + 1, and clears the tombstone on the nodes it is written to.
- `apply` and `cluster reschedule`, when they reach every configured node and no deleted copy is left, remove the tombstones from every node. skatelet also drops any tombstone older than 90 days as a backstop.
- The UI's Needs attention lists deleted objects still on a node.
- **BREAKING**: `Request::Delete` gains a field and there is a new `Request::ForgetTombstones`, so the protocol goes to version 4 and nodes need `skate upgrade node` alongside the new CLI.

## Capabilities

### New Capabilities
<!-- none -->

### Modified Capabilities
- `object-consistency`: deleted copies and tombstones (capability added by `detect-diverged-copies`).
- `gateway-sessions`: protocol version 4 and the delete's tombstone.
- `web-ui`: Needs attention lists deleted copies.

## Impact

- skatelet: a `tombstones` table (new migration and `.sqlx` offline data), the gateway's delete handler, `GetInfo` reporting, tombstone pruning.
- Protocol: `Request::Delete.tombstone`, `Request::ForgetTombstones`, `SystemInfo.tombstones`, `VERSION` 3 to 4.
- CLI: `src/state/state.rs` (catalogue), `src/scheduler.rs` (generations above a tombstone), `src/tombstones.rs` (finishing deletes, forgetting tombstones), `src/api/actions.rs` and `src/delete.rs` (tombstone on delete when a node is unreachable, including namespace deletes and `delete_pvc`), `src/cluster.rs`, `src/create/node.rs`, the UI overview.
- Docs: `UPGRADING.md` (version 4, the 90-day backstop).
