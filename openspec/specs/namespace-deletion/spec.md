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
