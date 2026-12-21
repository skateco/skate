# apply-execution Specification

## Purpose


How `skate apply` carries out its plan across the cluster's nodes: which work runs concurrently and what order is kept.

## Requirements

### Requirement: Objects for every node are applied concurrently
`skate apply` SHALL plan every placement of the applied objects before calling any node, then carry the plan out in stages by apply order (for example Secrets and ConfigMaps before the workloads that use them; volume moves last). Within a stage, every node SHALL work through its own operations at the same time as the other nodes, and each node SHALL run up to 4 operations at once. A stage SHALL finish on every node before the next stage starts.

#### Scenario: Service on three nodes
- **WHEN** a Service is applied to a 3-node cluster
- **THEN** the three nodes are updated at the same time, and the time taken is about that of the slowest node rather than the sum of all three

#### Scenario: Many single-pod Deployments
- **WHEN** 200 single-pod Deployments are applied to a 3-node cluster
- **THEN** the pods are created on all three nodes at once, several at a time on each node, and the apply takes a fraction of the time it takes one pod at a time

#### Scenario: Order across objects is kept
- **WHEN** a manifest has a Secret and a Deployment that uses it
- **THEN** the Secret is on every node before any of the Deployment's pods are created

#### Scenario: One node fails
- **WHEN** applying an object succeeds on two nodes and fails on the third
- **THEN** the two successes are kept and reported, the failure is reported with its node, and the apply's exit status shows the failure as it does today

### Requirement: Pod placement stays sequential
Pods whose node is chosen during the apply (pods of Deployments, DaemonSets and CronJobs) SHALL be placed one at a time while planning, so each placement sees the ones before it. Operations on the same object SHALL run in the order they were planned.

#### Scenario: Replicas spread over nodes
- **WHEN** a Deployment with several replicas is applied
- **THEN** each replica's node is chosen knowing where the earlier replicas went, as today

#### Scenario: Rolling update of one pod
- **WHEN** an update replaces a pod by deleting it and creating its successor on the same node
- **THEN** the delete finishes before the create starts

### Requirement: A failure doesn't stop the plan
When an operation of the plan fails, `skate apply` SHALL report it against its object and node and carry on with independent operations. If Namespace preparation fails on any node, Skate SHALL skip and report dependent writes in that namespace on all nodes. Placements planned after the failed operation SHALL NOT be re-planned. The apply's exit status SHALL show that something failed.

#### Scenario: One pod fails admission
- **WHEN** one of 50 Deployments' pods is rejected by a node's admission check
- **THEN** the other 49 are created, the rejected one is reported with its node and reason, and the apply exits non-zero

#### Scenario: Partial grant activation
- **WHEN** applying Namespace `monitoring` fails on one node and the plan includes workloads in `monitoring` and `web`
- **THEN** no dependent workload in `monitoring` starts, the independent `web` work proceeds and the command exits nonzero naming the failure

### Requirement: Every concurrently started pod gets its DNS entry
When several pods of a Deployment or DaemonSet start at the same time on a node, each of them SHALL get its pod DNS entry (`<app>.<namespace>.pod.cluster.skate`).

#### Scenario: Two replicas on one node
- **WHEN** two replicas of a Deployment are started on the same node at the same time
- **THEN** that node's resolver returns both pods' IPs for the Deployment's pod name
