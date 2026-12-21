## MODIFIED Requirements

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

## ADDED Requirements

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
