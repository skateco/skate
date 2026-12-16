# node-drain Specification

## Purpose

Lets operators empty a node of workloads before maintenance: it is cordoned and everything running on it is rescheduled elsewhere.

## Requirements

### Requirement: Drain cordons the node and reschedules its workloads
`skate drain <node>` SHALL cordon the node and reschedule every Deployment, StatefulSet, CronJob and bare pod that has a pod on it, so that no rescheduled pod remains on the node. Drain SHALL reschedule StatefulSet pods without the StatefulSet's ordering. DaemonSet pods SHALL keep running on the node. Pods on other nodes that are already up to date SHALL be left alone.

#### Scenario: Deployment replica moves off the node
- **GIVEN** Deployment `web` has replica 0 on `n1` and replica 1 on `n2`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `n1` is cordoned, replica 0 runs on a node other than `n1`, and replica 1 on `n2` is unchanged

#### Scenario: StatefulSet pod moves off the node
- **GIVEN** StatefulSet `db` without volume claim templates has pod `db-0` on `n1` and pod `db-1` on `n2`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `n1` is cordoned, `sts-db-0` runs on a node other than `n1` with hostname `db-0`, and `sts-db-1` on `n2` is unchanged

#### Scenario: StatefulSet pod with a local PVC
- **GIVEN** StatefulSet `db` has pod `db-0` on `n1`, and its PVC `data-db-0` has class `skate-local` and is homed on `n1`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `sts-db-0` keeps running on `n1`, and the command exits non-zero naming `sts-db-0` and PVC `data-db-0`

#### Scenario: Pinned StatefulSet pod does not hold back the others
- **GIVEN** StatefulSet `db` has pods `db-0` and `db-1` on `n1`, `db-0` mounts a `skate-local` PVC homed on `n1`, and `db-1` mounts none
- **WHEN** an operator drains `n1` and confirms
- **THEN** `sts-db-1` runs on a node other than `n1`, `sts-db-0` keeps running on `n1`, and the command exits non-zero naming `sts-db-0`

#### Scenario: Bare pod moves
- **GIVEN** bare pod `tool` runs on `n1`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `tool` runs on another node and not on `n1`

#### Scenario: DaemonSet pod keeps running
- **GIVEN** DaemonSet `agent` has a pod on every node
- **WHEN** an operator drains `n1` and confirms
- **THEN** `agent`'s pod on `n1` keeps running, the plan says so, and its pods on other nodes are unchanged

#### Scenario: CronJob moves
- **GIVEN** CronJob `backup` is placed on `n1`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `backup` is placed on another node and no run of it remains on `n1`

### Requirement: Drain follows each Deployment's strategy
Drain SHALL reschedule a Deployment as applying it would, using its declared strategy.

#### Scenario: Recreate Deployment
- **GIVEN** Deployment `db` with strategy Recreate has pods on `n1`
- **WHEN** an operator drains `n1` and confirms
- **THEN** the pods of `db` being replaced are all stopped before any replacement is created

### Requirement: Volumes move with their pods
A pod whose movable PVCs live on the drained node SHALL be rescheduled with its volumes moved to its new node.

#### Scenario: Pod with a movable PVC
- **GIVEN** pod `app` mounts movable PVC `data`, homed on `n1`, and no other pod mounts `data`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `data` is copied to another node, its home node becomes that node, and `app` runs there

### Requirement: Pinned pods are reported, and don't block the rest
A pod on the node that can't be rescheduled elsewhere SHALL be left running. Every other workload SHALL still be drained, and the command SHALL exit with an error naming each pod left behind and why.

#### Scenario: Pod with a local PVC
- **GIVEN** pod `pg` mounts `skate-local` PVC `pgdata` homed on `n1`, and Deployment `web` has a pod on `n1`
- **WHEN** an operator drains `n1` and confirms
- **THEN** `web` moves off `n1`, `pg` keeps running on `n1`, and the command exits non-zero naming `pg` and PVC `pgdata`

### Requirement: Force stops pinned pods
With `--force`, drain SHALL stop the pods it can't reschedule instead of leaving them running, keep their PVCs and volumes on the node, and succeed if nothing else failed.

#### Scenario: Forced drain with a local PVC
- **GIVEN** pod `pg` mounts `skate-local` PVC `pgdata` homed on `n1`
- **WHEN** an operator drains `n1` with `--force` and confirms
- **THEN** `pg` no longer runs on any node, `pgdata` is still homed on `n1`, and the command exits zero

### Requirement: Drain shows its plan and asks before changing anything
Before changing anything, drain SHALL list what it will reschedule, every volume move with its size and estimated duration, and the pods it will leave or stop, then ask for confirmation. `-y` SHALL skip the question, and `--dry-run` SHALL print the plan and change nothing.

#### Scenario: Declined confirmation
- **WHEN** an operator drains `n1` and declines the confirmation
- **THEN** `n1` is not cordoned and no pod or volume changes

#### Scenario: Dry run
- **WHEN** an operator drains `n1` with `--dry-run`
- **THEN** the plan, including volume moves with their estimated durations, is printed, and `n1` is not cordoned and nothing changes

#### Scenario: Volume move shown
- **GIVEN** a pod on `n1` mounts a movable PVC homed on `n1`
- **WHEN** an operator drains `n1`
- **THEN** the plan names the PVC, its size, the source and target nodes and an estimated duration before asking to confirm
