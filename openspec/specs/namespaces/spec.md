# namespaces Specification

## Purpose

Give each namespace a durable identity on every node, independent of which resources currently use it.

## Requirements

### Requirement: Namespaces persist independently of workloads
Skate SHALL accept cluster-scoped v1 Namespace manifests identified by a DNS-1123 label in `metadata.name`, reject a conflicting scope, and persist each record on every configured node including cordoned nodes. Empty namespaces SHALL survive restarts, refreshes and deletion of their last resource.

#### Scenario: Explicit empty namespace
- **WHEN** an operator applies Namespace `web` twice, restarts the nodes and runs `skate get namespaces`
- **THEN** the cluster lists one `web` record with no grants and the second apply made no changes

#### Scenario: Automatic first use
- **WHEN** a deployer creates a Secret in a previously unused namespace without a Namespace document
- **THEN** Skate persists a grant-free Namespace before creating the Secret without requesting sudo
- **AND** deleting the Secret leaves the Namespace on disk

#### Scenario: Existing namespace
- **WHEN** a deployer creates a workload in an existing namespace
- **THEN** automatic creation leaves all existing metadata and grants untouched

### Requirement: Inspect and edit stored namespaces
Skate SHALL support namespace listing, named get, edit and dry-run apply. The deploy view SHALL omit grant contents. Full manifests and edits of protected records SHALL use the admin path. An edit SHALL refuse to overwrite a record changed since it was read.

#### Scenario: Inspect grants
- **WHEN** a user lists namespaces over the deploy path
- **THEN** names and protection status are visible without revealing grant values
- **AND** an administrator can obtain the complete record with `skate get namespace monitoring --show-grants -o yaml --neat` after authenticating

#### Scenario: Preview
- **WHEN** a user dry-runs an apply that would create a namespace or change its grants
- **THEN** the plan reports the operation and no record or effective policy changes

#### Scenario: Concurrent edit
- **WHEN** an administrator saves a Namespace edit after another administrator changed its grants
- **THEN** Skate reports the conflict and preserves the newer change

### Requirement: Prepare a complete migration inventory
The standalone converter SHALL emit one Namespace per distinct name from the selected legacy cluster policy and repeated `--namespace` arguments. With `--discover` it SHALL also include `default` and namespaces found through resources, standalone pods and implicit PVCs. It SHALL make no cluster or config changes, omit the system namespace and copy only each namespace's own configured grants.

#### Scenario: Existing cluster
- **GIVEN** a policy-only namespace, a pod-only namespace, a PVC-only namespace and a namespace shared by multiple resources
- **WHEN** the administrator runs the converter with `--discover --namespace empty`
- **THEN** each of those names, `empty` and `default` appears once, with no grants annotation for names absent from policy
- **AND** applying the reviewed manifests adopts the existing resources without restarting or deleting them

#### Scenario: Incomplete discovery
- **WHEN** discovery reports an unreachable node, an invalid inventory or an invalid namespace
- **THEN** the converter exits nonzero and emits no partial manifest stream
