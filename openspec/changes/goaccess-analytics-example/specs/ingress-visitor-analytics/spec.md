# Spec Delta

## Purpose

Help operators understand traffic across their sites with a private report based on the ingress logs already available on each node.

## ADDED Requirements

### Requirement: Check access before installation
The example SHALL provide checks for the running ingress container's logging driver and journal access on every target node. It SHALL explain that every deploy credential holder can use the agent namespace's grants. The documented setup SHALL stop if the operator cannot trust those holders or a node fails the checks.

#### Scenario: An unsupported node
- **WHEN** a node uses a different log driver or the intended agent identity cannot read ingress records
- **THEN** the checks identify the failing node and prerequisite before collection starts
- **AND** the instructions do not require changing permissions on the host journal

### Requirement: Collect only selected ingress traffic
The optional example SHALL collect structured access records from each ingress node using journald. It SHALL accept only configured site hosts and exclude unrelated workloads, internal endpoints, the report host and malformed records.

#### Scenario: Mixed journal entries
- **WHEN** a node logs a selected site request, a certificate challenge, an unknown host, an unsupported HTTP method, a report request, invalid JSON and a matching message from another application
- **THEN** only the selected site request reaches the receiver

#### Scenario: Ingress container replacement
- **WHEN** the ingress container on one node is replaced and resumes logging
- **THEN** collection resumes without editing a container ID or restarting other nodes

#### Scenario: HTTP redirect followed by HTTPS
- **WHEN** an HTTP request on port 80 returns 301 and the browser follows it to a successful HTTPS response
- **THEN** only the HTTPS request contributes to the report

### Requirement: Minimise visitor data before forwarding
The example SHALL mask IPv4 and IPv6 client addresses, remove query strings from requests and retain at most the referring hostname before buffering or forwarding analytics records. It SHALL exclude the original journal message from those records.

#### Scenario: Sensitive URLs
- **WHEN** a request contains a query token and its referrer contains a private path and query
- **THEN** the forwarded record and central files omit the token, referrer path, raw client address and original request line with its query
- **AND** the requested path and valid referring hostname remain available for reporting

### Requirement: Report traffic across nodes
The report SHALL show estimated daily visitors, popular URLs by host and referring sites across all contributing nodes. It SHALL filter recognised crawlers and distinguish static assets from popular content. The example SHALL explain that request counts and visitor estimates do not measure exact page views or people.

#### Scenario: Same visitor on two nodes
- **WHEN** the same masked address and user agent request the same site through two nodes on one UTC day
- **THEN** the report shows two requests and one estimated visitor for that site

#### Scenario: Site attribution and filtering
- **WHEN** two selected sites receive requests for the same path alongside a recognised crawler and a known static asset
- **THEN** the report separates the two sites' URLs, excludes the crawler and keeps the asset out of the popular content list

### Requirement: Preserve and refresh the report
The example SHALL schedule a report update every minute, keep the last complete report on failure and preserve history across central pod replacement. It SHALL bound input file retention separately from configurable report history, which defaults to 90 days.

#### Scenario: Restart during normal collection
- **WHEN** the central pod restarts with a previously processed file on its volume and a new record is appended
- **THEN** the next successful update includes the new record and retains previous counts without recounting the file

#### Scenario: Failed update
- **WHEN** a report update fails after a successful one
- **THEN** the previous report remains available and an operator can identify the failure

#### Scenario: Invalid record
- **WHEN** an input file contains a record that GoAccess rejects
- **THEN** the update skips and logs the record, publishes the report and does not block later updates

#### Scenario: Retention
- **WHEN** an input file expires after processing and its requests still fall within the configured report window
- **THEN** the stored input records are cleared and those requests remain in the report
- **AND** subsequent updates remove history outside the configured window as newer days arrive

### Requirement: Isolate collection failures
A receiver outage SHALL leave application traffic independent of analytics. Agents SHALL buffer sanitised records within a configured limit and resume delivery when the receiver returns.

#### Scenario: Temporary interruption
- **WHEN** the receiver is unavailable while a site serves requests within the buffer limit
- **THEN** the site remains available and the next successful report after the buffer drains includes those requests within the history window

#### Scenario: Delayed records across rotation
- **WHEN** newer requests have already been counted, an old input has expired and the receiver gets two distinct buffered requests from an earlier day with the same timestamp inside the history window
- **THEN** the report counts both on their original UTC day and preserves the newer requests
- **AND** refreshing again without new input does not change those counts

### Requirement: Explain storage recovery
The example SHALL distinguish an unavailable home node from permanent volume loss. It SHALL document how to resume on the original volume or start with a new volume, including which history can be recovered.

#### Scenario: Home node cannot return
- **WHEN** the original node has been isolated and its volume is permanently unavailable
- **THEN** the recovery instructions allow a new receiver to start without deleting the unreachable claim
- **AND** they explain that a fresh volume lacks previous history and only surviving queued records can be replayed automatically

### Requirement: Restrict report access
The example SHALL publish only the generated report through an optional Ingress that uses the private-network `internal` IngressClass. It SHALL keep the receiver, input files and database off the public web endpoint and hide the list of client addresses in the report.

#### Scenario: Private dashboard
- **WHEN** a private-network client requests the report and a public client sends the same request with a forged forwarding header
- **THEN** the private-network client receives the report and the public client receives HTTP 403
- **AND** neither client can retrieve internal data files through the report server
