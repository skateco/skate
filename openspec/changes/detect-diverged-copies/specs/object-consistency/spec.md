# Spec Delta

## ADDED Requirements

### Requirement: Diverged copies are reported
When two nodes hold an object at the same generation with different content hashes, the client SHALL treat it as a conflict and warn, naming the object and the nodes on each side. Copies without a content hash SHALL NOT be reported.

#### Scenario: Two applies at once
- **WHEN** two clients apply different content for the same ConfigMap at the same time and each write reaches a different node at generation 4
- **THEN** the next command that reads the cluster warns that the ConfigMap differs at generation 4 between those nodes

#### Scenario: Same content
- **WHEN** every node holds the ConfigMap at generation 4 with the same hash
- **THEN** no warning is printed

### Requirement: The newest diverged copy is shown
Among diverged copies, the client SHALL take the most recently written one as the object's latest copy, whichever node it reads first.

#### Scenario: Listing a diverged object
- **WHEN** node-1 and node-3 hold an older write and node-2 a newer one, all at generation 4
- **THEN** `skate get` shows node-2's content

### Requirement: Applying again makes the nodes agree
Applying an object that has diverged SHALL leave every schedulable node with the same content and generation. If the applied content matches one of the diverged copies, the generation SHALL stay the same and the nodes holding that copy SHALL be unchanged; otherwise the next generation SHALL be written to every node.

#### Scenario: Re-applying one side
- **WHEN** node-1 holds content A and node-2 content B, both at generation 3, and A is applied
- **THEN** node-1 is unchanged, node-2 is clobbered with A, and both are at generation 3

#### Scenario: Applying new content
- **WHEN** the same nodes are applied content C
- **THEN** both nodes are clobbered with C at generation 4
