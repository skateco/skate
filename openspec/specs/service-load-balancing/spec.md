# service-load-balancing Specification

## Purpose

How a Service gets a virtual IP on each node and how each node keeps its load balancer (keepalived/IPVS) in step with the pods the Service selects.

## Requirements

### Requirement: Per-node virtual IP stored on the Service
Each node SHALL give a Service a virtual IP from the node's service range and SHALL record it in the `spec.clusterIP` of the Service manifest that node stores. Re-applying a Service SHALL keep the virtual IP the node already gave it. A `clusterIP` in the applied manifest SHALL be ignored.

#### Scenario: First apply allocates an IP
- **WHEN** a Service that a node does not have yet is applied
- **THEN** the node allocates the next free virtual IP, stores it as the Service's `spec.clusterIP`, and `<svc>.<ns>.svc.cluster.skate` resolves to it on that node

#### Scenario: Re-apply keeps the IP
- **WHEN** a Service the node already has is applied again, changed or unchanged
- **THEN** its `spec.clusterIP` and DNS address on that node stay the same

#### Scenario: User-supplied clusterIP is ignored
- **WHEN** an applied Service manifest sets `spec.clusterIP`
- **THEN** the apply succeeds and the stored `spec.clusterIP` is the node's own virtual IP

#### Scenario: Neat export omits the virtual IP
- **WHEN** a Service is exported with `--neat`
- **THEN** the output has no `spec.clusterIP`

### Requirement: One periodic sync per node
Each node SHALL keep the load balancer for all of its Services up to date with a single periodic job that runs about every 2 seconds, rather than one job per Service. Within one run, keepalived SHALL be reloaded at most once, and only when some Service's backends or node ports changed. Adding or removing a Service SHALL NOT install, remove or reload systemd units.

#### Scenario: Pod IPs change
- **WHEN** a pod selected by a Service starts or stops
- **THEN** within about 2 seconds the node's load balancer for that Service lists exactly the running pods' IPs

#### Scenario: Nothing changed
- **WHEN** a sync run finds every Service's backends and node ports unchanged
- **THEN** keepalived is not reloaded

#### Scenario: Node port changed
- **WHEN** a sync run finds that a Service's node port changed and its backends did not
- **THEN** the run rewrites that Service's load balancer configuration and reloads keepalived once

#### Scenario: Applying a Service does not reload systemd
- **WHEN** a Service is applied or deleted
- **THEN** no systemd unit files are written or removed for it and `systemctl daemon-reload` is not run

### Requirement: Deleted Services leave nothing behind
When a Service is deleted, the node SHALL remove its load balancer configuration, its node-port rules and its DNS address. A sync run SHALL also remove load balancer configuration and node-port rules for any Service the node no longer has.

#### Scenario: Delete a Service
- **WHEN** a Service is deleted, alone or as part of `skate delete namespace`
- **THEN** after the next sync run the node has no keepalived configuration, no node-port rule and no DNS address for it

#### Scenario: Stray configuration
- **WHEN** a node has a keepalived configuration for a Service that is not in its database
- **THEN** the next sync run removes it and reloads keepalived

#### Scenario: Stray node-port rule
- **WHEN** a node has a node-port rule for a port that no Service in its database uses
- **THEN** the next sync run removes the rule

### Requirement: Upgrade keeps existing Services working
Upgrading a node to this version SHALL move every existing Service to the shared sync, keeping each Service's current virtual IP, and SHALL remove the old per-Service units.

#### Scenario: Node with per-Service units is upgraded
- **WHEN** `skate upgrade node` runs on a node with `skate-ipvsmon-<svc>` units
- **THEN** afterwards each Service's `spec.clusterIP` equals the IP its old unit used, no `skate-ipvsmon-<svc>.service` or `.timer` exists, and traffic to the Service's address still reaches its pods
