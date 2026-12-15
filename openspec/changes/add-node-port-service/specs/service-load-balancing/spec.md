# Spec Delta

## MODIFIED Requirements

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
