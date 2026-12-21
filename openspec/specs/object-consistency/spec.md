# object-consistency Specification

## Purpose


TBD - created by archiving change delete-tombstones. Update Purpose after archive.

## Requirements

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

### Requirement: Diverged copies are reported
When two nodes hold an object at the same generation with different content hashes, the client SHALL treat it as a conflict and warn, naming the object and the nodes on each side. Copies without a content hash SHALL NOT be reported.

#### Scenario: Two applies at once
- **WHEN** two clients apply different content for the same ConfigMap at the same time and each write reaches a different node at generation 4
- **THEN** the next command that reads the cluster warns that the ConfigMap differs at generation 4 between those nodes

#### Scenario: Same content
- **WHEN** every node holds the ConfigMap at generation 4 with the same hash
- **THEN** no warning is printed

### Requirement: The newest diverged copy is shown
Among diverged copies of resources other than Namespaces, the client SHALL take the most recently written one as the object's latest copy, whichever node it reads first.

#### Scenario: Listing a diverged object
- **WHEN** node-1 and node-3 hold an older write and node-2 a newer one, all at generation 4
- **THEN** `skate get` shows node-2's content

#### Scenario: Divergent grants
- **WHEN** nodes disagree about Namespace grants, even at different generations
- **THEN** Skate reports the affected namespace and nodes, refuses to select an authoritative policy by timestamp or generation and withholds grant contents from deployers

### Requirement: Applying again makes the nodes agree
Applying a resource other than a Namespace that has diverged SHALL leave every schedulable node with the same content and generation. If the applied content matches one of the diverged copies, the generation SHALL stay the same and the nodes holding that copy SHALL be unchanged; otherwise the next generation SHALL be written to every node.

#### Scenario: Re-applying one side
- **WHEN** node-1 holds content A and node-2 content B, both at generation 3, and A is applied
- **THEN** node-1 is unchanged, node-2 is clobbered with A, and both are at generation 3

#### Scenario: Applying new content
- **WHEN** the same nodes are applied content C
- **THEN** both nodes are clobbered with C at generation 4

### Requirement: Reconcile namespace grants explicitly
The CLI SHALL require a write lease and compatible responses from every configured node before changing grants. Only explicit authenticated admin reconciliation SHALL resolve divergent grants. Writes SHALL check the observed copy on each node. A partial failure SHALL identify affected nodes and block dependent placement until copies agree. Repair SHALL accept a complete reviewed manifest and converge all nodes, including cordoned nodes.

#### Scenario: Offline during revocation
- **WHEN** a node is unreachable before a grant removal
- **THEN** the CLI refuses the change before writing to any node

#### Scenario: Interrupted update
- **WHEN** a node loses its connection after another node has activated new grants
- **THEN** the command reports incomplete activation and exits nonzero
- **AND** ordinary apply, reschedule and node joins cannot silently choose either grant set

#### Scenario: Administrator repairs divergence
- **WHEN** an administrator explicitly reapplies the reviewed Namespace with all nodes available
- **THEN** all copies agree on the grants and generation, and a subsequent identical apply is a no-op

#### Scenario: Unexpected concurrent change
- **WHEN** a node's record changes after the administrator planned a replacement
- **THEN** the node rejects the stale write and the client reports the affected node
