# Tasks

## 1. Needs attention (D1, D2, D3)

- [x] 1.1 `quiet_catalogue`; `Attention::Copies` from it, filtered and sorted. Verify: overview test "copies that disagree need attention in the filtered namespace".
- [x] 1.2 `Snapshot::unpinned` set by `poll_once`; `Attention::Unpinned`. Verify: ui test "a refresh lists the nodes without a pinned host key", overview test "unpinned nodes need attention after nodes and before pods".
- [x] 1.3 Titles, details and links on the overview. Verify: views test "diverged copies and unpinned keys link to their pages".

## 2. Lost lease (D4)

- [x] 2.1 `api::restart` takes a `LeaseWatch`; UI actions check the lease before each write and watch it while scheduling; `skate rollout restart` passes its watch. Verify: full `cargo test` passes.
