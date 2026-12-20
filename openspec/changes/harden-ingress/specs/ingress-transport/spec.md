## ADDED Requirements

### Requirement: Select TLS clients and hosts
Ingress SHALL negotiate only TLS 1.2 and 1.3, reject unknown or absent SNI during the handshake and reject mismatched HTTPS request hosts before proxying.

#### Scenario: TLS negotiation
- **WHEN** a client supplies a configured name
- **THEN** TLS 1.2 and 1.3 succeed and TLS 1.0 and 1.1 fail

#### Scenario: No matching TLS site
- **WHEN** SNI is missing or unknown
- **THEN** the handshake fails without presenting another site's certificate

#### Scenario: Host changes after negotiation
- **WHEN** a client negotiates a configured name and sends a different host
- **THEN** the request receives 421 and no backend request is made

### Requirement: Supply authoritative forwarding metadata
Ingress SHALL remove client Forwarded and X-Forwarded-* headers and supply peer IP, scheme, host and listener port from the current request and connection.

#### Scenario: Client supplies forwarding headers
- **WHEN** a client sends its own forwarding chain, scheme or host
- **THEN** the application sees the immediate peer as X-Real-IP and X-Forwarded-For, the actual scheme, validated host and port, and no client forwarding chain

### Requirement: Limit idle connections and version disclosure
Ingress SHALL hide server version numbers and bound header, body, keepalive, connect and send intervals while preserving the 120 second upstream read timeout.

#### Scenario: Incomplete client headers
- **WHEN** a client does not complete headers in 10 seconds
- **THEN** the connection is closed without proxying

#### Scenario: Version disclosure
- **WHEN** ingress returns a success or error response
- **THEN** the Server header and generated error page omit the server version

### Requirement: Prefer hybrid TLS 1.3 key exchange
On the updated ingress image, Skate SHALL prefer X25519MLKEM768 for compatible TLS 1.3 clients and retain conventional ECDHE for other clients. It SHALL preserve the existing certificate workflow.

#### Scenario: Hybrid-capable client
- **WHEN** a TLS 1.3 client offers X25519 and X25519MLKEM768 with X25519 first
- **THEN** the connection negotiates X25519MLKEM768

#### Scenario: Conventional client
- **WHEN** a TLS 1.3 client offers only X25519
- **THEN** the connection negotiates X25519

#### Scenario: Rolling image upgrade
- **WHEN** the updated template runs on image 1.0.6
- **THEN** the configuration loads and continues serving conventional TLS 1.2 and 1.3

### Requirement: Safe ingress image upgrades
Skate SHALL require every configured node to advertise ingress transport support before rolling out the new managed ingress image. The image SHALL preserve legacy rendering on older skatelets.

#### Scenario: Mixed or unreachable nodes
- **WHEN** an operator requests a new ingress rollout and a node lacks support or cannot report its features
- **THEN** Skate blocks replacement and identifies the node and recovery action

#### Scenario: Legacy template repair
- **WHEN** the image starts with missing templates or exact copies installed by 1.1.0
- **THEN** it installs templates compatible with the legacy per-site configuration and preserves locally modified templates

#### Scenario: Image rollback
- **WHEN** the operator explicitly applies the managed ingress DaemonSet with image 1.0.6
- **THEN** the ingress transport feature check permits the rollback

#### Scenario: Check existing nodes before adding a node
- **WHEN** an existing peer is unreachable or lacks ingress support
- **THEN** Skate stops before it saves or provisions the new node
- **AND** it checks all nodes again before it applies ingress or CoreDNS

#### Scenario: Roll back by digest
- **WHEN** the operator selects the published 1.0.6 image index by digest
- **THEN** Skate permits rollback even if a node lacks ingress transport support
- **AND** a different digest with the same tag does not qualify for this exception
