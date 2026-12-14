# Spec Delta

## MODIFIED Requirements

### Requirement: Protocol version
The hello SHALL carry protocol version 4. A gateway SHALL reject a hello with another version, and the CLI SHALL report it, as for any version mismatch today.

#### Scenario: Old CLI, new node
- **WHEN** a CLI speaking version 3 connects to an upgraded node
- **THEN** the request fails with a protocol version mismatch naming both versions

## ADDED Requirements

### Requirement: Delete records a tombstone when asked, and tombstones can be forgotten
A delete request with `tombstone` set SHALL record a tombstone for the object at that generation, by the session's deployer, after the delete succeeds. A delete request without it SHALL record none. A forget-tombstones request SHALL remove the tombstones it names. Info responses SHALL include the node's tombstones for the kinds in their scope.

#### Scenario: User delete
- **WHEN** a session sends a delete of ConfigMap `web/cfg` with `tombstone` 4
- **THEN** the node removes `web/cfg` and reports a tombstone for it at generation 4

#### Scenario: Forgetting tombstones
- **WHEN** a session sends a forget-tombstones request naming ConfigMap `web/cfg`
- **THEN** the node no longer reports a tombstone for `web/cfg`

#### Scenario: Scheduler delete
- **WHEN** a session sends a delete of a pod without `tombstone`
- **THEN** the pod is removed and no tombstone is reported
