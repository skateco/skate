# node-routes Specification

## Purpose

Defines how each node keeps a route to every peer's pod subnet, and how skate reports nodes whose routes are missing or not maintained.

## Requirements

### Requirement: Routes are applied again periodically
Each node SHALL apply its peer routes at boot, after setup changes its peers, and again about every minute. A run SHALL replace an existing route and SHALL NOT fail because the route exists.

#### Scenario: Route removed by the system
- **WHEN** an interface event removes the route to peer `n2` on node `n1`
- **THEN** within about one minute, `n1` has the route to `n2`'s subnet again, with no manual action

#### Scenario: Run with routes in place
- **WHEN** the routes run on a node where every route exists
- **THEN** the run succeeds and logs no error for the existing routes

### Requirement: Each run writes a route status file
Each run SHALL write `/var/lib/skate/routes.status` as JSON, atomically. The file SHALL hold the run time and, for each peer, the peer name, the subnet, the gateway address and whether the route was present after the run.

#### Scenario: Status after a run
- **WHEN** the routes run on `n1` with peers `n2` and `n3`, and the route to `n3` cannot be added
- **THEN** the file lists `n2` as present and `n3` as missing, with the time of the run

### Requirement: Nodes report their route status
`skatelet system info` SHALL report the route status file's contents and its age in seconds, measured on the node. It SHALL report a missing or unreadable file as such.

#### Scenario: File missing
- **WHEN** `/var/lib/skate/routes.status` does not exist on a node
- **THEN** the node's system info reports that the route status is missing

### Requirement: Route problems show as a node message
`skate get nodes` and the web UI SHALL show a node message when its route status is missing, older than 5 minutes, or lists a missing route. The node's status SHALL stay as it is otherwise.

#### Scenario: Missing route
- **WHEN** node `n1` reports that its route to `n3` is missing
- **THEN** `skate get nodes` shows `n1` as Healthy with a message that names `n3` and its subnet

#### Scenario: Stale status
- **WHEN** node `n1` reports a route status that is 10 minutes old
- **THEN** `skate get nodes` shows a message that says the routes were last checked 10 minutes ago

#### Scenario: Healthy routes
- **WHEN** node `n1` reports a fresh status with every route present
- **THEN** `skate get nodes` shows no route message for `n1`

### Requirement: Older skatelets do not break the node list
A node whose skatelet does not report route status SHALL show no route message, and the CLI SHALL read its system info as before.

#### Scenario: Old skatelet
- **WHEN** node `n1` runs a skatelet older than this change
- **THEN** `skate get nodes` lists `n1` with no route message and no error
