# load-test Specification

## Purpose

How `hack/loadtest` measures skate as the object count of a cluster grows, without disturbing real workloads.

## Requirements

### Requirement: Isolated namespace
The load test SHALL create objects only in the `skate-load-test` namespace. It SHALL refuse to start when that namespace has objects, and SHALL delete the namespace on exit, also when interrupted.

#### Scenario: Earlier run left objects
- **WHEN** `skate-load-test` has pods from an aborted run
- **THEN** `hack/loadtest run home` stops with a message and applies nothing

#### Scenario: Interrupted run
- **WHEN** the user presses Ctrl-C during a step
- **THEN** the script deletes the `skate-load-test` namespace before it exits

### Requirement: Repeatable steps
The load test SHALL grow the namespace to the totals 10, 25, 50, 100 and 200 deployments, or to the totals in `STEPS`. Each deployment `lt-<i>` SHALL be one busybox replica, a Service, a Secret and a ConfigMap. The load test SHALL NOT create Ingresses or CronJobs.

#### Scenario: Custom steps
- **WHEN** the user runs `STEPS="2" hack/loadtest run home`
- **THEN** the script applies `lt-1` and `lt-2` with their Service, Secret and ConfigMap, measures them and cleans up

### Requirement: Measurements
At each step, the load test SHALL time the apply of the new objects, `get pods`, `get deployments`, `get secrets` and `rollout restart` of one deployment, and SHALL record `top nodes`. It SHALL time `delete namespace` once at the end.

#### Scenario: Results written
- **WHEN** a run finishes
- **THEN** `loadtest-results/<date>-<commit>/results.csv` and `summary.md` hold one row per timed command and per node

### Requirement: Safety limits
The load test SHALL stop early when the memory use of a node is more than 75%, when a timed command takes more than 120 s, or when a timed command fails.

#### Scenario: Node memory too high
- **WHEN** `top nodes` shows a node at 80% memory after a step
- **THEN** the script records the step, does not start the next step and deletes the namespace
