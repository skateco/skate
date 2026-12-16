# Spec Delta

## MODIFIED Requirements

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
