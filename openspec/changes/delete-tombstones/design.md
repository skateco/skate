# Design

## Context

Each node stores applied objects in its SQLite `resources` table (Secrets in podman) with a client-computed `generation` and `skate.io/hash`, and reports them in `SystemInfo.resources`. The catalogue groups copies by kind and name, takes the highest generation as latest, and flags same-generation copies with different hashes (`ConflictReason::Diverged`) and lower generations (`LesserVersion`). `skate delete` takes the write lease and sends `Request::Delete` (kind, namespace, name) to every connected node through `api::delete` / `remove_everywhere`. The handler runs `DELETE FROM resources`. Nothing is recorded.

The scheduler sends `Request::Delete` (with a manifest) for its own work too: culling replicas, moving pods and rolling updates.

## Goals / Non-Goals

**Goals:** a copy left on a node that missed a delete is never reported as live or spread again; the delete is finished when a write command next reaches that node; a re-created object always beats a stale copy; no change to how live objects are compared.

**Non-Goals:** version vectors or any change to how concurrent writes are ordered; deletes made before the upgrade; nodes that come back after the tombstone has been pruned; skatelets learning tombstones from each other.

## Decisions

### D1: A separate `tombstones` table
`tombstones (resource_type, namespace, name, generation, deleted_at, deleted_by)`, unique on `(resource_type, namespace, name)`, in a new migration. A table, not a `deleted_at` column on `resources`, so the controllers, DNS, IPVS and every `list_resources_*` query are unchanged. It covers Secrets too, though they live in podman. `deleted_by` is the deployer from the session's hello id, or `admin` on the admin path.

Alternatives: a `deleted_at` column (every reader of `resources` would have to filter it); a tombstone in podman for Secrets (two stores to read).

### D2: Only user deletes write a tombstone, and the client says so
`Request::Delete` gains `tombstone: Option<i64>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`), the generation to record. The gateway writes it, in the same transaction where the store allows, after the handler succeeds. `api::delete`, `delete -f`, namespace deletes (one tombstone per object deleted, and one for the namespace), `delete_pvc` and the UI's delete action set it. Scheduler deletes don't.

The node can't tell these apart by itself: a Deployment record removed from a node during a reschedule looks like a user delete, and a tombstone there would mark the Deployment dead on every node.

### D3: The tombstone's generation is the latest + 1
Before deleting, the command refreshes the object's kind (`InfoScope` for that kind, under the lease it already holds) and sends `latest generation + 1`, where latest is the highest generation of any copy or tombstone in that state, or 1 if there is none. Every node records the same number. A copy written before the delete therefore has a generation at or below the tombstone's, including a copy that reached only an offline node at the same generation a reachable node had.

Alternative: each node records its own copy's generation. Simpler (no refresh), but nodes then disagree and the equal case can't be told apart from a later write.

### D4: Reporting
`SystemInfo` gains `tombstones: Vec<Tombstone>` with `#[serde(default)]`, filtered by `InfoScope` like `resources`. An older node reports none.

### D5: Catalogue rule
For each object, T is the highest tombstone generation on any reporting node.

- A copy with generation <= T is dead. It is left out of the live items and returned in a new list of deleted copies (`ConflictReason::Deleted`), with the nodes holding it and the tombstone's time and deployer. Commands that read the catalogue with warnings print: `WARNING: web/api: Deployment was deleted by <deployer> at <time> but is still on n3; run skate delete again, or apply it to bring it back`.
- A copy with generation > T is live and compared as today. If every reachable node holds a tombstone and only an unreachable-during-the-delete node holds the higher copy, it also warns that the copy is newer than a delete seen elsewhere.
- An object with tombstones and no live copy has no live item.

`quiet_catalogue` and `catalogue_mut` follow the same rule. Since dead copies are not live items, `cluster reschedule`, `create node` and `apply` never plan them.

### D6: Generations after a delete
`generation_for` and `next_generation` take `max(latest live copy, T) + 1` when the object has a tombstone, so re-creating starts above any stale copy. Applying an object on a node removes that node's tombstone for it.

### D7: Finishing deletes
`apply` and `cluster reschedule` hold the lease and refresh every kind they plan. For each dead copy in that state they add a delete of it on its node, with `tombstone: Some(T)` so the node also records the tombstone. `apply` does this only for the kinds it was asked to apply. Reads (`get`, the UI refresh) only warn, since they take no lease.

### D8: Pruning
skatelet removes tombstones older than 90 days when it records a new one and when the gateway starts. A tombstone is otherwise removed only by D6. A node offline for longer comes back as it does today; `UPGRADING.md` says so.

Alternative: drop a tombstone once every configured node reports no older copy. Possible later; the rows are small enough that age alone is fine.

### D9: Version 4
The new `Request::Delete` field is refused by an older gateway (`deny_unknown_fields`), so the protocol goes to 4. `SystemInfo.tombstones` alone wouldn't need it. Existing generations are unchanged and there are no tombstones until the first delete after the upgrade.

## Risks / Trade-offs

- A delete now refreshes one kind first: one more `GetInfo` round per node.
- `apply` and `reschedule` may now delete things on a returning node. They only delete copies a user already deleted, and print each one.
- Deletes made before the upgrade left no tombstone, so their leftovers still show as live until deleted again.
- A node offline for more than 90 days can still bring objects back.
