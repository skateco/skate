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

The client sets it only when the delete can't reach every node in the cluster's config (a node didn't connect). When every configured node is connected, the delete removes every copy and nothing is left to resurrect, so no tombstone is written. In the usual case a delete therefore costs no storage at all. A node whose delete fails is reported as an error, as today.

The node can't tell these apart by itself: a Deployment record removed from a node during a reschedule looks like a user delete, and a tombstone there would mark the Deployment dead on every node.

### D3: The tombstone's generation is the latest + 1
When a tombstone is needed, before deleting, the command refreshes the object's kind (`InfoScope` for that kind, under the lease it already holds) and sends `latest generation + 1`, where latest is the highest generation of any copy or tombstone in that state, or 1 if there is none. Every node records the same number. A copy written before the delete therefore has a generation at or below the tombstone's, including a copy that reached only an offline node at the same generation a reachable node had.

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

### D8: Pruning once every node has seen the delete
A tombstone is only needed while some node may still hold an older copy. A write command (`apply`, `delete`, `cluster reschedule`, `create node`, `drain`) that holds the lease, connected to every node in the cluster's config and refreshed a kind, checks each tombstone of that kind: when no node reports a copy at or below its generation (after D7 has finished any pending delete), it sends `Request::ForgetTombstones { objects }` to every node, which removes them. So a tombstone normally lives only until the offline node comes back and the next write command runs. Removing a node from the config counts: it is no longer waited for.

Once forgotten, a re-created object starts at generation 1 again, which is safe because no copy is left anywhere.

As a backstop for a node that stays in the config but never comes back, skatelet drops tombstones older than 90 days when it records a new one and when the gateway starts. A node offline for longer than that comes back as it does today; `UPGRADING.md` says so. Reads (`get`, the UI refresh) never prune, since they take no lease.

Size: a tombstone is about 150 bytes in `GetInfo` and in `<cluster>.state`, per node that holds it. They only exist for deletes that missed a node, and only until that node is back, so even a CI pipeline creating and deleting preview namespaces adds nothing while every node is up.

Alternatives: age only (90 days of deletes from a busy CI pipeline would sit in every refresh and in the cached state); keep tombstones out of `GetInfo` and query them separately (more requests, and the catalogue needs them on every read anyway).

### D9: Version 4
The new `Request::Delete` field and `Request::ForgetTombstones` are refused by an older gateway (`deny_unknown_fields`), so the protocol goes to 4. `SystemInfo.tombstones` alone wouldn't need it. Existing generations are unchanged and there are no tombstones until the first delete after the upgrade.

## Risks / Trade-offs

- `apply` and `reschedule` may now delete things on a returning node. They only delete copies a user already deleted, and print each one.
- Deletes made before the upgrade left no tombstone, so their leftovers still show as live until deleted again.
- A node offline for more than 90 days can still bring objects back.
- A delete with a node unreachable now refreshes one kind first, and the next write command that reaches every node sends one more request to forget tombstones.
