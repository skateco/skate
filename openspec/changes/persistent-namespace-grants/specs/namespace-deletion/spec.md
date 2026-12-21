## ADDED Requirements

### Requirement: Authorize deletion before removing contents
Skate SHALL check every configured node before namespace deletion, refuse deletion of `skate`, and require password-authenticated admin access when any copy has grants. A node SHALL reject deploy-path deletion of a protected namespace before touching its contents, including deletion by manifest and by name.

#### Scenario: Permission denied
- **WHEN** a deploy-only caller tries to delete a granted namespace
- **THEN** all workloads, storage, grants and the Namespace record remain intact

#### Scenario: Unreachable node
- **WHEN** a configured node cannot be checked
- **THEN** the CLI refuses namespace deletion before starting cleanup and names the node

### Requirement: Remove namespace records last
Deletion SHALL block new writes to the deleting namespace, attempt the existing ordered cleanup of all contents and remove its persistent record and grants only after successful cleanup. Failed cleanup SHALL leave a retryable deletion state. A recreated namespace SHALL inherit no previous grants.

#### Scenario: PVC cleanup fails
- **WHEN** a namespace delete fails to remove one PVC
- **THEN** Skate reports the failure and keeps the namespace marked for deletion, refusing new workloads there
- **AND** retrying after the PVC issue is resolved completes deletion

#### Scenario: Name reuse
- **WHEN** an administrator successfully deletes a granted namespace and a deployer later uses its name
- **THEN** the new record has no grant annotation and no custom privileges
