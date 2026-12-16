# service-node-ports Specification

## Purpose

How skate gives a Service of type NodePort one node port per Service port that is the same on every node, and how each node accepts TCP traffic on that port and forwards it to the Service's pods.

## Requirements

### Requirement: Supported Service types
Skate SHALL accept a Service with no `spec.type`, with `spec.type: ClusterIP`, or with `spec.type: NodePort`. Skate SHALL reject `LoadBalancer`, `ExternalName` and any other type before it changes any node, and the error SHALL name the Service and the type.

#### Scenario: ClusterIP Service is unchanged
- **WHEN** a Service with no `spec.type` or with `spec.type: ClusterIP` is applied
- **THEN** the apply succeeds, the Service gets no node port, and its behavior is the same as before this change

#### Scenario: LoadBalancer Service is rejected
- **WHEN** a Service with `spec.type: LoadBalancer` is applied
- **THEN** the apply fails with an error that names the Service and `LoadBalancer`, and no node gets the Service

### Requirement: NodePort Services use TCP only
Skate SHALL reject a NodePort Service that has a port with a `protocol` other than `TCP`. A port with no `protocol` SHALL be TCP.

#### Scenario: UDP port on a NodePort Service
- **WHEN** a NodePort Service with a port `{port: 53, protocol: UDP}` is applied
- **THEN** the apply fails with an error that names the port and says that only TCP is supported

### Requirement: Node port is the same on every node
For a NodePort Service, the scheduler SHALL give each port one node port and SHALL apply the same node port to every node. Each node SHALL store the node port in `spec.ports[].nodePort` of its Service manifest.

#### Scenario: Two nodes get the same port
- **WHEN** a NodePort Service is applied to a cluster with nodes A and B
- **THEN** the stored Service on A and on B has the same `nodePort` for each port

### Requirement: Node port allocation
When a port of a NodePort Service has no `nodePort`, the scheduler SHALL give it the lowest port in `30000-32767` that no other Service port on any node uses. A `nodePort` that the user sets SHALL be used as given.

#### Scenario: Port is allocated
- **WHEN** a NodePort Service without a `nodePort` is applied and Services on the cluster already use 30000 and 30001
- **THEN** the Service's port gets node port 30002

#### Scenario: User sets the port
- **WHEN** a NodePort Service with `nodePort: 30432` is applied and no other Service uses 30432
- **THEN** the Service's port gets node port 30432

#### Scenario: No free port
- **WHEN** a NodePort Service without a `nodePort` is applied and every port in `30000-32767` is in use
- **THEN** the apply fails with an error that says that no node port is free

### Requirement: Re-apply keeps the node port
When a NodePort Service that the cluster already has is applied again without a `nodePort`, the scheduler SHALL keep the node port that the Service port already has. Ports SHALL be matched by `name`, or by `port` when they have no name.

#### Scenario: Re-apply without nodePort
- **WHEN** a NodePort Service that has node port 30002 is applied again with no `nodePort`, changed or unchanged
- **THEN** its node port stays 30002 on every node

#### Scenario: Unchanged re-apply
- **WHEN** the same NodePort Service manifest is applied twice
- **THEN** the second apply reports the Service as unchanged on every node

### Requirement: Node port validation
The scheduler SHALL reject a `nodePort` outside `30000-32767`, a `nodePort` that another Service already uses, and a manifest that gives one `nodePort` to two of its own ports. The error SHALL name the port and, for a conflict, the other Service.

#### Scenario: Port outside the range
- **WHEN** a NodePort Service with `nodePort: 8080` is applied
- **THEN** the apply fails with an error that gives the range `30000-32767`

#### Scenario: Port used by another Service
- **WHEN** a NodePort Service with `nodePort: 30002` is applied and Service `db.data` already uses 30002
- **THEN** the apply fails with an error that names `db.data`, and no node changes

### Requirement: Node accepts traffic on the node port
Each node SHALL accept TCP connections on each node port of each NodePort Service it has, on each of its own IPv4 addresses except loopback. The node SHALL balance the connections to the running pods that the Service selects, on any node.

#### Scenario: Request to a node without a local pod
- **WHEN** a client outside the cluster connects to node A's address on the node port, and the only selected pod runs on node B
- **THEN** the connection reaches the pod on node B and the client receives the pod's replies

#### Scenario: Node address changes
- **WHEN** a node's IPv4 address changes, for example after a DHCP renewal
- **THEN** within about 2 seconds the node accepts node-port traffic on the new address and no longer listens on the old address

### Requirement: Replies return through the receiving node
A node SHALL change the source address of node-port traffic that it forwards to a pod to its own address. Pods SHALL see the node address, not the client address, as the source of node-port connections.

#### Scenario: Pod sees the node address
- **WHEN** a client connects through node A's node port to a pod on node B
- **THEN** the pod sees a source address that belongs to node A

#### Scenario: Cluster IP traffic keeps its source
- **WHEN** a pod connects to a Service's cluster IP
- **THEN** the destination pod sees the source pod's IP

### Requirement: Node-port rules follow the Service
The node SHALL add and remove node-port listeners and rules in the same periodic sync that keeps the Service's backends. Changing a Service to `ClusterIP`, changing a node port, or deleting the Service SHALL remove the old listener and rule at the next sync.

#### Scenario: Service changes to ClusterIP
- **WHEN** a NodePort Service with node port 30002 is applied again as `ClusterIP`
- **THEN** after the next sync no node accepts connections on 30002, and the Service's cluster IP still works

#### Scenario: Node port changes
- **WHEN** a NodePort Service is applied again with `nodePort` changed from 30002 to 30010
- **THEN** after the next sync nodes accept connections on 30010 and not on 30002

### Requirement: Old skatelets are reported
When the scheduler applies a NodePort Service to a node whose skatelet does not support node ports, the apply SHALL warn and name that node. The apply SHALL NOT fail for that reason.

#### Scenario: Mixed-version cluster
- **WHEN** a NodePort Service is applied to a cluster where node C runs an old skatelet
- **THEN** the apply succeeds and prints a warning that node C does not serve node ports until it is upgraded

### Requirement: Node ports are shown and exported
`skate get services` SHALL show the type of each Service and, for each port of a NodePort Service, the port, the node port and the protocol (for example `5432:30432/TCP`). An export with `--neat` SHALL keep each `nodePort`, so that a re-apply of the export keeps the same ports.

#### Scenario: List services
- **WHEN** the user runs `skate get services` and Service `pg.data` is a NodePort Service with port 5432 and node port 30432
- **THEN** the row for `pg.data` shows type `NodePort` and ports `5432:30432/TCP`

#### Scenario: Neat export keeps the node port
- **WHEN** a NodePort Service whose node port the scheduler allocated is exported with `--neat`
- **THEN** the output has `type: NodePort` and the allocated `nodePort`, and no `clusterIP`
