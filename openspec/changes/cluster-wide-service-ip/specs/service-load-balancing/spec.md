# Spec Delta

## REMOVED Requirements

### Requirement: Per-node virtual IP stored on the Service
**Reason**: Each node gave its own IP, so a Service could have a different IP on each node.
**Migration**: Upgrade the CLI and every node, then run `skate cluster reschedule`. See "Divergent IPs converge on reschedule".

## ADDED Requirements

### Requirement: Cluster-wide virtual IP
The CLI SHALL give each Service one virtual IP from `10.30.0.0/16` and SHALL send it as `spec.clusterIP` to every node. Each node SHALL store and serve that IP, so `<svc>.<ns>.svc.cluster.skate` resolves to the same address on every node.

#### Scenario: First apply
- **WHEN** a new Service without `spec.clusterIP` is applied to a cluster of several nodes
- **THEN** every node stores the same `spec.clusterIP` and resolves the Service's DNS name to it

#### Scenario: Preferred IP from the name
- **WHEN** a new Service without `spec.clusterIP` is applied and the preferred IP for its namespace and name is free
- **THEN** the Service gets the preferred IP

#### Scenario: Preferred IP is taken
- **WHEN** a new Service without `spec.clusterIP` is applied and another Service holds its preferred IP
- **THEN** the Service gets the lowest free IP

#### Scenario: Re-apply keeps the IP
- **WHEN** a Service is applied again, changed or unchanged
- **THEN** its `spec.clusterIP` and its DNS address stay the same on every node

#### Scenario: Re-create gets the same IP
- **WHEN** a Service that has its preferred IP is deleted and applied again, and no other Service took that IP
- **THEN** it gets the same IP

#### Scenario: A deleted Service's IP is free
- **WHEN** a Service is deleted from every node
- **THEN** the next Service that is applied can get its IP

#### Scenario: A copy left on an offline node keeps its IP in use
- **WHEN** a deleted Service still has a copy on a node, because the node was offline during the delete
- **THEN** no other Service gets the IP of that copy

### Requirement: User-set cluster IP
The CLI SHALL use a valid `spec.clusterIP` that the user sets. The apply of the Service SHALL fail with an error that names the IP when the IP is outside `10.30.0.0/16`, is a reserved address (`10.30.0.0`, `10.30.0.1`, `10.30.255.255`), or is held by another Service on any node.

#### Scenario: Valid user IP
- **WHEN** a Service with `spec.clusterIP: 10.30.4.4` is applied and no other Service holds that IP
- **THEN** every node stores `10.30.4.4`

#### Scenario: IP outside the range
- **WHEN** a Service with `spec.clusterIP: 10.96.0.10` is applied
- **THEN** the apply of that Service fails and no node changes it

#### Scenario: Reserved IP
- **WHEN** a Service with `spec.clusterIP: 10.30.0.1` is applied
- **THEN** the apply of that Service fails

#### Scenario: IP of another Service
- **WHEN** a Service sets the `spec.clusterIP` that another Service holds
- **THEN** the apply of that Service fails with an error that names the other Service

#### Scenario: Re-apply of an exported record
- **WHEN** a record that `skate get service -o yaml` printed is applied again
- **THEN** the apply succeeds and the Service keeps its IP

### Requirement: The node uses the applied IP
A node SHALL store and serve the `spec.clusterIP` it gets. A node SHALL refuse the apply when another Service on that node holds the IP and the Service did not have that IP on the node before. A node SHALL give an IP from its own counter only when the manifest has no `spec.clusterIP` or has one outside `10.30.0.0/16`.

#### Scenario: Taken on the node
- **WHEN** a node gets a Service with an IP that another Service on that node holds
- **THEN** the node refuses the apply with an error that names the other Service

#### Scenario: Manifest from an older CLI
- **WHEN** a node gets a Service manifest without `spec.clusterIP`
- **THEN** the node keeps the IP it stored for the Service, or gives the next free IP from its counter

### Requirement: A changed IP leaves nothing behind
When the IP of a Service on a node changes, the node SHALL remove the DNS entry and the load balancer entry for the old IP.

#### Scenario: IP changes
- **WHEN** a Service that a node serves on `10.30.0.5` is applied with `10.30.0.9`
- **THEN** after the next sync run the node resolves the Service to `10.30.0.9` only and has no virtual server for `10.30.0.5`

### Requirement: Re-planned records keep their IP
`skate cluster reschedule` and `skate create node` SHALL keep the `spec.clusterIP` of each Service. `skate create node` SHALL plan Services against the whole cluster and SHALL send only the operations for the new node.

#### Scenario: Reschedule
- **WHEN** `skate cluster reschedule` runs on a cluster where every copy of a Service has the same IP
- **THEN** the Service is unchanged on every node

#### Scenario: New node
- **WHEN** `skate create node` adds a node to a cluster that has Services
- **THEN** the new node stores each Service with the IP the other nodes have

#### Scenario: Node offline during the apply
- **WHEN** a node was offline while a Service was applied, and `skate cluster reschedule` runs after it is back
- **THEN** the node stores the Service with the IP the other nodes have

### Requirement: Clash after a partition
When two Services hold the same IP, the older Service SHALL keep it, and the next apply or reschedule of the other Service SHALL give that Service a different IP. A copy of a deleted Service SHALL never keep an IP from a live Service.

#### Scenario: Two Services with one IP
- **WHEN** Services A and B both hold `10.30.0.7` and A was created first
- **THEN** after `skate cluster reschedule` A has `10.30.0.7` and B has a different IP on every node

### Requirement: Divergent IPs converge on reschedule
When the copies of one Service on different nodes have different IPs, the next apply or reschedule SHALL give the Service one IP. It SHALL prefer an IP that one copy holds and that no other Service holds. Otherwise it SHALL give a free IP.

#### Scenario: Cluster made by an older version
- **WHEN** a cluster where each node gave a Service its own IP is upgraded and `skate cluster reschedule` runs
- **THEN** every node stores the same IP for the Service, and that IP is one that a copy held when no other Service holds it

### Requirement: The cluster IP is shown
`skate get service` SHALL show the cluster IP of each Service in the CLUSTERIP column.

#### Scenario: List Services
- **WHEN** `skate get service` runs on a cluster with a Service on `10.30.0.7`
- **THEN** its row shows `10.30.0.7` in the CLUSTERIP column

### Requirement: Neat export omits the virtual IP
A `--neat` export of a Service SHALL NOT contain `spec.clusterIP`.

#### Scenario: Neat export
- **WHEN** a Service is exported with `--neat`
- **THEN** the output has no `spec.clusterIP`
