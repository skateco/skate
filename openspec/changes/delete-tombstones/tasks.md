# Tasks

## 1. Node store (D1, D8)

- [ ] 1.1 Migration for `tombstones`; `upsert_tombstone`, `delete_tombstone`, `list_tombstones`, `prune_tombstones`; regenerate `.sqlx`. Verify: database tests for upsert, re-create clearing, and 90-day pruning; `SQLX_OFFLINE=1 cargo build`.

## 2. Protocol (D2, D4, D9)

- [ ] 2.1 `Request::Delete.tombstone`, `Request::ForgetTombstones`, `SystemInfo.tombstones` (scoped), `VERSION` 4. Verify: protocol and proptest round trips; version 3 hello refused.
- [ ] 2.2 Gateway records the tombstone after a successful delete with `tombstone` set, by the session's deployer; none without it; an apply removes the node's tombstone. Verify: gateway tests "user delete records a tombstone", "scheduler delete records none", "apply clears the tombstone".

## 3. Client deletes (D2, D3)

- [ ] 3.1 `api::delete`, `delete -f`, namespace deletes, `delete_pvc` and the UI delete send no tombstone when every configured node is connected, otherwise refresh the kind under the lease and send latest + 1. Verify: delete tests for both cases.

## 4. Catalogue and generations (D5, D6)

- [ ] 4.1 `ConflictReason::Deleted`, dead copies left out of live items, warnings. Verify: state tests "copy at the tombstone is dead", "copy above the tombstone is live", "deleted object has no live item".
- [ ] 4.2 `generation_for` and `next_generation` start above the tombstone. Verify: scheduler test "re-created object beats a stale copy".

## 5. Finishing deletes (D7)

- [ ] 5.1 `apply` (asked-for kinds) and `cluster reschedule` delete dead copies with the tombstone. Verify: scheduler and cluster tests; `create node` test that a deleted Service isn't propagated.

## 6. Forgetting tombstones (D8)

- [ ] 6.1 Write commands connected to every configured node forget tombstones with no copy left at or below them. Verify: tests "reschedule forgets the tombstone once the node is back", "tombstone kept while a node is offline", "removed node is not waited for".

## 7. UI and docs

- [ ] 7.1 Needs attention row for deleted copies with the delete action. Verify: UI overview test.
- [ ] 7.2 `UPGRADING.md`: protocol 4 and the 90-day backstop. Full `cargo test` passes.
