# Spec Delta

## ADDED Requirements

### Requirement: A user delete leaves a tombstone
When a user deletes an object and a node in the cluster's config isn't connected, every node the command reaches SHALL record a tombstone for it at one generation above its own copy, or at its existing tombstone's generation if that is higher. A delete that reaches every configured node, and deletes the scheduler makes on its own, SHALL NOT record one.

#### Scenario: Deleting with a node offline
- **WHEN** Deployment `web/api` is at generation 5 on n1, n2 and n3, n3 is offline, and the user deletes it
- **THEN** n1 and n2 each hold a tombstone for `web/api` at generation 6, naming the deployer and the time

#### Scenario: Deleting with every node up
- **WHEN** every configured node is connected and the user deletes `web/api`
- **THEN** it is removed from every node and no tombstone is recorded

#### Scenario: Scheduler removes a pod
- **WHEN** an apply culls a replica of `web/api`
- **THEN** no tombstone is recorded

### Requirement: Deleted copies are not live
A copy at or below the highest tombstone generation of its object on any node SHALL NOT be reported as a live object. The client SHALL warn about it, naming the object, the nodes holding it, and who deleted it and when.

#### Scenario: Node offline during the delete
- **WHEN** n3 was offline while `web/api` was deleted at generation 6, and comes back holding generation 5
- **THEN** `skate get deployment` doesn't list `web/api`, and warns that it was deleted but is still on n3

#### Scenario: Reschedule after the node returns
- **WHEN** `skate cluster reschedule` runs with n3 back
- **THEN** `web/api` is not applied to any node, and its copy on n3 is deleted

#### Scenario: New node
- **WHEN** a Service deleted while n3 was offline is still on n3 and `skate create node` adds n4
- **THEN** the Service is not copied to n4

### Requirement: Apply finishes a pending delete
An `apply` of a kind SHALL delete each copy of that kind that is not live because of a tombstone, on the node holding it, and record the tombstone there.

#### Scenario: Applying other Deployments
- **WHEN** n3 holds a deleted copy of `web/api` and the user applies Deployment `web/worker`
- **THEN** `web/worker` is applied and `web/api` is deleted on n3

### Requirement: Re-creating starts above the tombstone
Applying an object that has a tombstone SHALL write it at a generation above the tombstone's, and SHALL remove the tombstone on each node it is written to.

#### Scenario: Re-created while a node was offline
- **WHEN** `web/api` was deleted at generation 6, is applied again while n3 is offline, and n3 comes back holding generation 5
- **THEN** the new copies are at generation 7, they are the latest, and n3's copy is reported as a lower generation that the next apply overwrites

### Requirement: Tombstones are forgotten once every node has seen the delete
A write command that holds the lease and is connected to every node in the cluster's config SHALL remove, from every node, each tombstone of a kind it refreshed for which no node holds a copy at or below the tombstone's generation. A node SHALL also remove tombstones older than 90 days.

#### Scenario: Offline node comes back
- **WHEN** n3 comes back holding a deleted copy of `web/api` and the user runs `skate cluster reschedule`
- **THEN** n3's copy is deleted and no node reports a tombstone for `web/api` afterwards

#### Scenario: A node is still offline
- **WHEN** n3 is still offline and the user applies a Deployment
- **THEN** the tombstone for `web/api` is kept

#### Scenario: Old tombstone
- **WHEN** a tombstone was recorded 91 days ago
- **THEN** the node no longer reports it
