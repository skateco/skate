# Spec Delta

## ADDED Requirements

### Requirement: Services select host-network pods
A Service SHALL select a `hostNetwork` pod by its labels, like any other pod. The backend SHALL be the address that other nodes use to reach the pod's node, with the Service's `targetPort`.

#### Scenario: Host-network backend
- **WHEN** a Service selects a host-network pod on node A
- **THEN** the node, the other nodes, and pods on all nodes reach the pod through the Service's virtual IP

#### Scenario: Node with two network cards
- **WHEN** node A has a `peer_host` that is different from its `host`
- **THEN** the backend address is the `peer_host`

#### Scenario: Pod on the skate network
- **WHEN** a Service selects a pod on the skate network
- **THEN** the backend address is the pod's own address, as before
