# gateway-sessions Specification

## Purpose

How a deploy client's session with a node's gateway carries requests: how many, in what order, how each is checked, audited and answered, and when the session ends.

## Requirements

### Requirement: A session carries requests one after another
After a session's hello, the gateway SHALL handle requests one at a time in the order received. Each request SHALL be validated, audited and answered with its own output and final status frame as if it were the only request of a session. After a request's status frame, the gateway SHALL wait for the next request; the session SHALL end when the client closes its input, or when no request arrives within the gateway's idle limit.

#### Scenario: Two applies on one session
- **WHEN** a client sends a hello, an apply of a Secret, waits for its status, then sends an apply of a Service
- **THEN** both are applied, each gets its own status frame, and the node's audit log has two records

#### Scenario: A rejected request doesn't end the session
- **WHEN** a request on a session is rejected (for example it targets the `skate` namespace)
- **THEN** it gets a failed status and an audit record, and the next request on the session is still handled

#### Scenario: Idle session
- **WHEN** a session has no request in flight and the client sends nothing for longer than the idle limit
- **THEN** the gateway ends the session without an error status

### Requirement: Streaming and body requests end their session
A request that reads further input or streams until stopped (logs, volume import, volume send, transfer probe, lease) SHALL be the last request of its session.

#### Scenario: Logs after an apply
- **WHEN** a session sends an apply and then a logs request
- **THEN** both are handled and the session ends after the logs request

#### Scenario: Lease
- **WHEN** a session sends a lease request
- **THEN** the session holds the lease until it ends, and nothing it sends is read as a request

### Requirement: The CLI reuses one session per node
While one `skate` command runs, its apply and delete requests to a node SHALL go over one gateway session to that node, sent one at a time. If the session has ended before a request is sent, the CLI SHALL open a new one and send the request there. A request whose session fails after the request was sent SHALL be reported as failed, not resent.

#### Scenario: Apply of many objects
- **WHEN** `skate apply` sends 300 objects to a node
- **THEN** the node sees far fewer gateway connections than objects, and every object's result is reported as today

#### Scenario: Gateway closed an idle session
- **WHEN** the gateway ended the CLI's session for being idle, and the CLI then sends a request to that node
- **THEN** the CLI opens a new session and the request succeeds

### Requirement: Protocol version
The hello SHALL carry protocol version 4. A gateway SHALL reject a hello with another version, and the CLI SHALL report it, as for any version mismatch today.

#### Scenario: Old CLI, new node
- **WHEN** a CLI speaking version 3 connects to an upgraded node
- **THEN** the request fails with a protocol version mismatch naming both versions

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
