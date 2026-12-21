# namespace-deletion Specification

## Purpose


What `skate delete namespace` removes from each node, in what order, how many resources it removes at once, and how it reports failures.

## Requirements

### Requirement: Everything in the namespace is removed
Deleting a namespace SHALL remove, on every node, the namespace's tracked resources (Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps, PVCs, standalone pods), its pods that skate has no record of, and its secrets.

#### Scenario: Mixed namespace
- **WHEN** a namespace with Deployments, Services, ConfigMaps, Secrets and a bare pod is deleted
- **THEN** afterwards no node has any of them, nor any pod labelled with the namespace

#### Scenario: StatefulSet with volume claim templates
- **WHEN** a namespace with a StatefulSet `db` and its PVCs `data-db-0` and `data-db-1` is deleted
- **THEN** afterwards no node has a pod of `db`, a record of `db`, or the PVCs and their volumes

### Requirement: Order between groups
A node SHALL finish removing the tracked resources other than PVCs before it removes the untracked pods, those before the secrets, and the secrets before the PVCs.

#### Scenario: PVC still mounted
- **WHEN** a namespace with a Deployment mounting a PVC is deleted
- **THEN** the PVC's volumes are removed only after the Deployment's pods are gone

### Requirement: Several at a time
Within each group, a node SHALL remove up to 8 resources at once, and SHALL remove up to 8 of one workload's pods at once.

#### Scenario: Many deployments
- **WHEN** a namespace with 60 single-pod Deployments is deleted on a node
- **THEN** the node takes about an eighth of the time it takes to remove them one by one

### Requirement: Failures don't stop the rest
A resource that fails to be removed SHALL NOT stop the others. Once every resource has been attempted, the command SHALL fail if any failed, naming each failed resource and its error.

#### Scenario: One stuck pod
- **WHEN** one Deployment's pod can't be removed during a namespace delete
- **THEN** every other resource is still removed, and the command fails naming that Deployment and the error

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
