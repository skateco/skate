# cluster-write-lease Specification

## Purpose

TBD - created by archiving change cluster-write-lease. Update Purpose after archive.

## Requirements

### Requirement: Commands that change the cluster hold a write lease
`apply`, `delete`, `rollout restart`, `drain`, `cluster reschedule`, `create node` and the UI's write actions SHALL take the cluster write lease on every node they connected to, in node-name order, before reading the cluster state, and SHALL hold it until they finish. Read-only commands SHALL NOT take it.

#### Scenario: Two applies at once
- **WHEN** CI runs `skate apply` while a developer's `skate apply` on the same cluster is running
- **THEN** CI's apply waits until the developer's finishes, then reads the cluster state and plans from it

#### Scenario: Reads aren't blocked
- **WHEN** an apply holds the lease
- **THEN** `skate get` and `skate logs` run without waiting

### Requirement: A busy lease names its holder
A command that finds the lease held SHALL print the holder's deploy key id, command and start time, retry for up to 2 minutes, and then fail naming the holder.

#### Scenario: Lease not released in time
- **WHEN** the lease stays held for more than 2 minutes
- **THEN** the command fails with an error naming the holder, without having changed anything

### Requirement: A lease ends with its client
The lease SHALL be released when the client's session ends for any reason, or when the client sends nothing for 30 seconds.

#### Scenario: Client killed
- **WHEN** an apply holding the lease is killed
- **THEN** the next command gets the lease without waiting for any expiry

### Requirement: Applies refuse a copy that changed since planning
When an apply carries the copy it was planned against, the node SHALL refuse it if its copy of the object (generation and content hash, or its absence) differs, and SHALL report that the object changed on that node since it was planned.

#### Scenario: Racing write
- **WHEN** a client planned a ConfigMap update against generation 3 and the node already holds generation 4 from another client
- **THEN** the node refuses the write and the client reports the failure for that node
