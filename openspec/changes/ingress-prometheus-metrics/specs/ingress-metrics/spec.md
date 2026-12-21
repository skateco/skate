# Spec Delta

## Purpose

Let operators monitor HTTP traffic for each configured Ingress across nodes using Prometheus and Grafana.

## ADDED Requirements

### Requirement: Restrict per-node metrics access
Ingress metrics SHALL be disabled by default. When enabled, each node SHALL serve Prometheus text at GET `/metrics` on a dedicated port (default 9145) only to direct peers in an explicit metrics CIDR allowlist. Application access policies and forwarded headers SHALL NOT grant scrape access.

#### Scenario: Existing cluster or disabled metrics
- **WHEN** metrics configuration is absent or disabled
- **THEN** ingress opens no metrics listener and existing application routes remain unchanged

#### Scenario: Scrape from a monitoring peer
- **WHEN** an allowed peer scrapes the enabled listener
- **THEN** it receives HTTP 200 with valid Prometheus exposition for that node
- **AND** application listeners do not expose Skate's metrics handler

#### Scenario: Public application with restricted monitoring
- **WHEN** a peer outside the metrics ranges requests metrics with an allowed address in X-Forwarded-For
- **THEN** the listener returns 403 without metrics even if application traffic is public

#### Scenario: Invalid settings
- **WHEN** enabled settings omit ranges, contain an empty or malformed range list, or specify an invalid or reserved ingress port
- **THEN** Skate rejects the configuration with an actionable error before replacing the active configuration

### Requirement: Attribute completed requests to configured sites
Each enabled node SHALL increment `skate_ingress_requests_total` once per completed main HTTP request handled by a configured application server, labeled by `namespace`, `ingress`, configured `host`, and final numeric `status`. Only the first three labels SHALL identify sites on byte and latency metrics. Client-supplied values SHALL NOT create site identities.

#### Scenario: Redirect followed by a proxied response
- **WHEN** a client follows an HTTP 301 redirect and receives HTTPS 200
- **THEN** the site gains one request in each of the 301 and 200 series

#### Scenario: Local rejection and backend failure
- **WHEN** a configured site denies one request with 403 and returns 502 for another after retries
- **THEN** its counters increase once for 403 and once for 502

#### Scenario: Exclude infrastructure and unconfigured traffic
- **WHEN** scrapes, generation checks, certificate hooks, ACME challenges, default-server requests or failed TLS handshakes occur
- **THEN** none increments application metrics

#### Scenario: Bound label values
- **WHEN** requests vary in path, query, client address, user agent or raw Host header
- **THEN** no series uses those raw values and any matched site retains its configured identity

### Requirement: Measure transfer and latency
For each counted request the node SHALL add HTTP request length and bytes sent including headers to `skate_ingress_request_bytes_total` and `skate_ingress_response_bytes_total`, and observe elapsed seconds in the `skate_ingress_request_duration_seconds` histogram. It SHALL observe one sum of available numeric upstream response times per request in `skate_ingress_upstream_duration_seconds` when at least one exists. Histogram boundaries SHALL agree across nodes.

#### Scenario: Multiple upstream attempts
- **WHEN** attempts take 0.1 and 0.2 seconds for one completed request
- **THEN** the upstream histogram gains one observation of 0.3 seconds and the request histogram gains one observation of total elapsed time

#### Scenario: Local response
- **WHEN** a redirect has no upstream time
- **THEN** both byte counters and request duration include the redirect and the upstream histogram gains no observation

### Requirement: Provide a usable monitoring example
The monitoring example SHALL document per-node scrape targets and supply an importable Grafana dashboard for request rates, status breakdown, bandwidth in both directions and request and upstream latency percentiles with node, namespace, ingress and host filters.

#### Scenario: Aggregate across two nodes
- **WHEN** Prometheus scrapes two nodes serving the same site and an operator selects that site across all nodes
- **THEN** the dashboard combines both nodes' rates and computes percentiles from combined histogram buckets
- **AND** selecting one node limits the panels to that node
