# apply-execution Specification

## Purpose

How `skate apply` carries out its plan across the cluster's nodes: which work runs concurrently and what order is kept.

## Requirements

### Requirement: Objects for every node are applied concurrently
When `skate apply` sends one object to several nodes (Secrets, ConfigMaps, Services), it SHALL send it to those nodes concurrently and SHALL wait for all of them before moving to the next object. Objects SHALL still be applied in the existing order (for example Secrets and ConfigMaps before the workloads that use them).

#### Scenario: Service on three nodes
- **WHEN** a Service is applied to a 3-node cluster
- **THEN** the three nodes are updated at the same time, and the time taken is about that of the slowest node rather than the sum of all three

#### Scenario: Order across objects is kept
- **WHEN** a manifest has a Secret and a Deployment that uses it
- **THEN** the Secret is on every node before any of the Deployment's pods are created

#### Scenario: One node fails
- **WHEN** applying an object succeeds on two nodes and fails on the third
- **THEN** the two successes are kept and reported, the failure is reported with its node, and the apply's exit status shows the failure as it does today

### Requirement: Pod placement stays sequential
Operations whose node is chosen during the apply (pods of Deployments, DaemonSets and CronJobs) SHALL be placed one at a time, so each placement sees the ones before it.

#### Scenario: Replicas spread over nodes
- **WHEN** a Deployment with several replicas is applied
- **THEN** each replica's node is chosen knowing where the earlier replicas went, as today
