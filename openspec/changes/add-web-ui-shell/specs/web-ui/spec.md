# Spec Delta

## Purpose

Lets a developer see their skate cluster in a browser, served locally by the `skate` binary
with the credentials they already use for the CLI.

## ADDED Requirements

### Requirement: Start the UI from the CLI
`skate ui` SHALL serve a web UI on `127.0.0.1` and print a URL that includes an access
token. With `--open` it SHALL also open that URL in the default browser. It SHALL use the
cluster selected by `--skateconfig` and `--context`, as other commands do.

#### Scenario: Start with defaults
- **WHEN** a user runs `skate ui`
- **THEN** it prints `http://127.0.0.1:<port>/?token=<token>` and serves the UI there until interrupted

#### Scenario: Choose a port
- **WHEN** a user runs `skate ui --port 7375`
- **THEN** the UI is served on port 7375

### Requirement: Only the token holder can use the UI
The UI SHALL reject requests without a valid token or session cookie, requests addressed to
another host name, and state-changing requests from another origin.

#### Scenario: Token exchanged for a cookie
- **WHEN** the browser opens the printed URL
- **THEN** the response sets an HttpOnly, SameSite=Strict session cookie and redirects to `/`

#### Scenario: No token
- **WHEN** a request arrives without the token or cookie
- **THEN** it gets 401 and no cluster data

#### Scenario: Foreign host name
- **WHEN** a request carries `Host: evil.example:<port>`, even with a valid cookie
- **THEN** it gets 403

### Requirement: Show the cluster's nodes
The UI SHALL show each node's name, status, cordon state, pod count, CPU usage, memory and
disk, from a snapshot refreshed every `--refresh-interval` seconds, and the time of that
snapshot. The same data SHALL be available as JSON at `/api/nodes`.

#### Scenario: Nodes table
- **WHEN** the user opens the UI for a cluster with nodes `n1` and `n2`
- **THEN** the page lists both nodes with their status and resource use, and updates without a reload

#### Scenario: Refresh fails
- **WHEN** a refresh fails after an earlier one succeeded
- **THEN** the page keeps showing the earlier snapshot with its time, and shows the error

#### Scenario: One node fails
- **WHEN** node `n2` connects but fails to report its system info, and `n1` reports normally
- **THEN** the refresh succeeds, `n1` shows its current figures, and `n2` shows as Unhealthy with the error and no resource figures

#### Scenario: Node not reached
- **WHEN** a configured node isn't reached on a refresh
- **THEN** it is listed without resource figures, rather than with figures from an earlier refresh

### Requirement: The CLI node list is unchanged
`skate get node` SHALL print the same table and the same YAML or JSON as before this change.

#### Scenario: Table output
- **WHEN** a user runs `skate get node`
- **THEN** the NAME, PODS, STATUS and MESSAGE columns print as before
