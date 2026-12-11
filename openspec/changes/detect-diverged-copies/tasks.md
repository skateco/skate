# Tasks

## 1. Detect (D1, D2, D4)

- [x] 1.1 `ConflictReason::Diverged`; `catalogue` groups same-generation copies by hash, keeps the newest as latest, and warns. Verify: state tests "same generation with other content is a conflict", "diverged latest does not depend on node order", "newer generation wins over diverged copies", "copies without a hash do not diverge".

## 2. Repair (D3)

- [x] 2.1 `generation_for` keeps the generation when the new hash matches the latest or a diverged copy. Verify: scheduler tests "diverged configmap converges at its generation", "new content over diverged configmap gets the next generation"; full `cargo test` passes.
