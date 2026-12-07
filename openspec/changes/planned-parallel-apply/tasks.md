# Tasks

## 1. Plan first (D1)

- [x] 1.1 Split `schedule` into a planning pass (the dry-run path, recording each operation with its stage and node, no printing) and an execution pass; `--dry-run` runs only planning and prints the plan as today. Verify: existing scheduler tests pass; a test that planning makes no node calls and records Secret, then pod operations with their stages.

## 2. Per-node execution (D2, D3, D4, D5)

- [x] 2.1 Node clients hold a lazily opened pool of up to 4 gateway sessions. Verify: node_client test that 4 concurrent applies use 4 sessions and a 5th waits.
- [x] 2.2 Execute stages in order; within a stage, one queue per node run with up to 4 workers, never two operations of one object at once and in plan order per object; print and record each result as it completes; failures don't stop the plan. Verify: scheduler tests with overlap-tracking mocks: "nodes run concurrently", "max 4 in flight per node", "delete then create of one pod stay ordered", "stage barrier: no pod before the Secret is on every node", "one failure reported, rest applied".

## 3. Pod DNS under concurrency (D6)

- [x] 3.1 Reproduce missing pod DNS entries with several pods starting at once on a node; if reproduced, fix the cause and add a test. Verify: the reproduction no longer loses entries; e2e passes.

## 4. End-to-end

- [x] 4.1 Apply the 200 single-pod Deployments and run `hack/loadtest run home` against an upgraded home; compare with the rc2 run (99 s at 200).
