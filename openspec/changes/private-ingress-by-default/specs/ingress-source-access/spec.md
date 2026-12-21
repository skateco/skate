## Purpose

Protect application routes by checking the connection peer before redirecting or proxying requests.

## ADDED Requirements

### Requirement: Enforce access before application handling
Skate SHALL evaluate the connection peer address independently of client-supplied forwarding headers on every application route. Disallowed requests SHALL receive HTTP 403 before redirection or proxying. The HTTP-01 handler MAY serve challenge responses on port 80 without granting access to application backends.

#### Scenario: Disallowed client on either port
- **WHEN** a disallowed peer supplies a private forwarded address and requests a private host over HTTP or HTTPS
- **THEN** the response is 403 with no redirect and no request reaches the backend

#### Scenario: Allowed client
- **WHEN** an allowed peer requests an application path
- **THEN** the configured redirect or proxy behavior is preserved

#### Scenario: Certificate validation
- **WHEN** a public validator requests an active HTTP-01 token for a private host
- **THEN** the challenge handler can answer and an unknown token cannot fall through to the application

#### Scenario: Unmatched application path
- **WHEN** a disallowed peer requests a path outside the configured application prefixes on a private host
- **THEN** the response is 403 and no static content is served

### Requirement: Retain pending ingress deletions
Skate SHALL retain a deletion in stored state when the ingress container is unavailable, report pending activation and retry from stored state.

#### Scenario: Ingress container replacement
- **WHEN** a deletion occurs while the ingress container is being replaced
- **THEN** the next successful reconciliation excludes the deleted route
