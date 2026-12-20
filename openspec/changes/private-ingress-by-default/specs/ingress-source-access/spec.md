## ADDED Requirements

### Requirement: Select allowed sources for each Ingress
Skate SHALL use the first present value in this order, without merging lists. The Ingress annotation `nginx.ingress.kubernetes.io/whitelist-source-range` takes precedence over the cluster list `ingress.defaultAllowSourceRanges`. When both are absent, Skate SHALL allow only `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `::1/128` and `fc00::/7`.

#### Scenario: No configuration
- **WHEN** an Ingress has neither setting
- **THEN** a client from 192.168.1.20 is permitted and a client from 203.0.113.20 is denied

#### Scenario: A cluster restricts access to one subnet
- **WHEN** the cluster list contains only `10.13.13.0/24` and the annotation is absent
- **THEN** 10.13.13.2 is permitted and 192.168.1.20 is denied

#### Scenario: Publish a single Ingress
- **WHEN** one Ingress specifies `0.0.0.0/0,::/0` on a private cluster
- **THEN** all its hosts and paths allow both address families and other Ingresses remain private

#### Scenario: Restrict a route in a public cluster
- **WHEN** the cluster permits all sources and an Ingress specifies only `192.168.1.0/24`
- **THEN** only that subnet is permitted, including no IPv6 sources

### Requirement: Validate source lists
Skate SHALL accept nonempty lists of IPv4 or IPv6 CIDRs, comma-separated in the annotation and a sequence in cluster configuration. Skate SHALL reject explicitly empty, null or malformed settings before activation and identify the offending field. Invalid input SHALL NOT cause fallback to a broader policy.

#### Scenario: One invalid entry
- **WHEN** a list contains a valid CIDR and an invalid prefix length
- **THEN** the entire update fails and the last valid configuration remains unchanged

#### Scenario: Empty override
- **WHEN** an annotation contains only whitespace or the cluster list is empty
- **THEN** validation fails even if the inherited policy allows all sources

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
