# cluster-refresh Specification

## Purpose

What skate fetches from the nodes when a command reads the cluster.

## Requirements

### Requirement: Commands fetch only what they use
A command that reads the cluster SHALL ask each node only for the object kinds, pods, Secrets and host figures it uses. A node SHALL NOT run the podman commands or reads for anything it wasn't asked for.

#### Scenario: Listing pods
- **WHEN** a user runs `skate get pods`
- **THEN** the nodes list their pods, and don't read Secrets, Ingresses or other stored objects

#### Scenario: Deploying a workload
- **WHEN** a user applies a manifest holding only a Deployment
- **THEN** the nodes report Deployments, pods, PVCs, StorageClasses and their capacity, and don't read Secrets or Ingresses

#### Scenario: Applying a Secret
- **WHEN** a user applies a manifest holding only a Secret
- **THEN** the nodes report their Secrets, and don't list pods

### Requirement: Scoped results match a full refresh
For what a command uses, a scoped refresh SHALL give the same result as a full one: the same output, the same plan and the same changes on the nodes.

#### Scenario: Same plan
- **WHEN** the same Deployment is applied once with a scoped refresh and once with a full one, against the same cluster
- **THEN** both produce the same plan

#### Scenario: Same listing
- **WHEN** a user runs `skate get deployments`
- **THEN** the table is the same as with a full refresh, including the ready counts

### Requirement: Full refresh where everything is shown
`skate get all`, `skate ui`'s refresh, the `cluster` commands, node creation and admin reads SHALL still fetch everything.

#### Scenario: UI refresh
- **WHEN** `skate ui` refreshes the cluster
- **THEN** every node reports all its objects, pods, Secrets and host figures, as before

### Requirement: CLI and skatelets upgrade together
The CLI SHALL always send the scoped request, with no fallback for skatelets older than this change. A node whose gateway rejects it SHALL fail the command with the gateway's error, as other node errors do.

#### Scenario: Older skatelet
- **WHEN** a user runs `skate get pods` on a cluster where one node runs a skatelet older than this change
- **THEN** the command fails, naming that node and the gateway's error, and `skate upgrade node` fixes it

### Requirement: No cluster state file
Reading the cluster SHALL NOT read, create or write a per-cluster state file.

#### Scenario: Refresh leaves no file
- **WHEN** a user runs `skate get pods`
- **THEN** no `<cluster>.state` file is created in skate's cache directory
