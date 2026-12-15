# Tasks

## 1. Reproduce the bug

- [x] 1.1 Add a scheduler test that applies a Service, changes it, and plans it again; verify it fails today because the plan is Delete then Create

## 2. Allocation in the CLI

- [x] 2.1 Add `src/scheduler/cluster_ips.rs` with validation, raw record holders, the preferred slot, and the allocation order of design decision 1; verify unit tests for each step, reuse after delete, tombstoned copies, and each validation error
- [x] 2.2 Add the clash rule of design decision 4; verify unit tests for the older Service, a tombstoned holder, and the unsafe-write case
- [x] 2.3 Keep `created_at` when the planned state replaces a copy; verify a state unit test
- [x] 2.4 Call `assign` in `plan_service` before the hash and plan with Clobber; verify the test of 1.1 passes and an unchanged re-apply is Unchanged

## 3. Re-plans keep the IP

- [x] 3.1 Make `from_record` keep `clusterIP` and `--neat` drop it; verify round-trip tests and the replanned-records test
- [x] 3.2 Plan Services in `skate create node` against the whole cluster and keep only the new node's ops; verify a unit test with a new node and a stale copy
- [x] 3.3 Add a test that divergent copies get one IP on reschedule, with the preference of design decision 1

## 4. Skatelet

- [x] 4.1 Use the applied IP, refuse a taken IP, and keep the counter as a fallback that skips used IPs; verify controller tests
- [x] 4.2 Include the IP and the ports in the sync hash; verify an IPVS test where a changed IP rewrites the configuration and reloads keepalived

## 5. Get and docs

- [x] 5.1 Show the cluster IP in `skate get service`; verify a unit test
- [x] 5.2 Update README and UPGRADING.md with the new behaviour and upgrade steps; the delta spec reaches the main spec when the change is archived

## 6. Integration

- [x] 6.1 Run `cargo fmt`, `cargo clippy` and `cargo test --lib`; verify all pass
- [ ] 6.2 On Lima VMs, verify: one IP on all nodes, update keeps it, re-create gets it back, a new node gets it, an offline node converges on reschedule, and a cluster made with the old binaries converges after upgrade and reschedule
