# Tasks

## 1. Node store (D1, D8)

- [x] 1.1 Migration for `tombstones`; `upsert_tombstone`, `delete_tombstone`, `list_tombstones`, `prune_tombstones`; runtime queries, so no `.sqlx` change. Verify: database tests for upsert, re-create clearing, and 90-day pruning; `SQLX_OFFLINE=1 cargo build`.

## 2. Protocol (D2, D4, D9)

- [x] 2.1 `Request::Delete.tombstone`, `Request::ForgetTombstones`, `SystemInfo.tombstones` (scoped), `VERSION` 4. Verify: protocol and proptest round trips; version 3 hello refused.
- [x] 2.2 Gateway records the tombstone after a successful delete with `tombstone` set, by the session's deployer; none without it; an apply removes the node's tombstone. Verify: gateway tests "user delete records a tombstone above the copy", "scheduler delete records no tombstone", "namespace delete records a tombstone per object", "apply clears the tombstone", "forget tombstones removes the named ones".

## 3. Client deletes (D2, D3)

- [x] 3.1 `api::delete` (namespace deletes included), `delete_pvc` and the UI delete send no tombstone when every configured node is connected, otherwise send a floor of 1. Verify: delete tests "delete removes the object on every node" (no tombstone) and "delete fails when a node is unreachable" (tombstone=1).

## 4. Catalogue and generations (D5, D6)

- [x] 4.1 `ClusterState::deleted_copies`, dead copies left out of live items, warnings. Verify: state tests "copy at or below the tombstone is deleted", "copy above the tombstone is live and older copies are behind", "one node's view still sees a deleted copy".
- [x] 4.2 Planning lifts an object's operations above its tombstone. Verify: scheduler test "re-created configmap starts above its tombstone".

## 5. Finishing deletes (D7)

- [x] 5.1 `apply` (asked-for kinds) and `cluster reschedule` delete dead copies with the tombstone (`src/tombstones.rs`). Verify: tombstones tests "a returning node finishes the delete", "an object being applied is neither deleted nor forgotten", "a failed delete keeps the tombstone"; `create node` and reschedule read the catalogue, which leaves dead copies out.

## 6. Forgetting tombstones (D8)

- [x] 6.1 `apply` and `reschedule` connected to every configured node forget tombstones with no dead copy left. Verify: tombstones tests "a returning node finishes the delete and the tombstones are forgotten", "tombstones are kept while a node is away".

## 7. UI and docs

- [x] 7.1 Needs attention row for deleted copies. Verify: overview test "deleted copies still on a node need attention".
- [x] 7.2 `UPGRADING.md`: protocol 4 and the 90-day backstop. Full `cargo test` passes.
