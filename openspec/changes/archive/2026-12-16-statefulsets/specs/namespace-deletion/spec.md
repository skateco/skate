# Spec Delta

## MODIFIED Requirements

### Requirement: Everything in the namespace is removed
Deleting a namespace SHALL remove, on every node, the namespace's tracked resources (Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, ConfigMaps, PVCs, standalone pods), its pods that skate has no record of, and its secrets.

#### Scenario: Mixed namespace
- **WHEN** a namespace with Deployments, Services, ConfigMaps, Secrets and a bare pod is deleted
- **THEN** afterwards no node has any of them, nor any pod labelled with the namespace

#### Scenario: StatefulSet with volume claim templates
- **WHEN** a namespace with a StatefulSet `db` and its PVCs `data-db-0` and `data-db-1` is deleted
- **THEN** afterwards no node has a pod of `db`, a record of `db`, or the PVCs and their volumes
