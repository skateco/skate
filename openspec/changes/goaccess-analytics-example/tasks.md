# Tasks

## 1. Verify prerequisites and recovery first

- [x] 1.1 Start `examples/goaccess/README.md` with the trust boundary and a per-node check of the actual ingress log driver and a test request in journald. Verify that a non-journald container and an unreadable journal each stop setup with the node and cause identified.
- [x] 1.2 Document the two host path grants for `goaccess-agents`, the state directory owner and the risk to all deployers. Pin a Vector image with `journalctl` for Linux amd64 and arm64. Run a probe on each test node with the intended non-root identity. Check denial without grants, effective journal group, reads after rotation and state writes. Stop if the probe fails.
- [x] 1.3 Pin GoAccess 1.13.1 and verify the image and loop tools on amd64 and arm64. On a test PVC reproduce the reused-inode failure with JSON fixtures. Keep the expired inode empty, use a fresh daily file and verify two earlier requests plus two delayed records with equal timestamps total four on both the first complete run and a repeat. Check the original UTC days.
- [x] 1.4 Rehearse temporary and permanent loss of a test volume's home node on an isolated cluster. Verify reuse of the original claim after a temporary outage. With the old node isolated, check that a replacement using a new claim and selector can serve through the existing Services without deleting the old claim. Document the steps and loss of history on a fresh claim.

## 2. Collect and sanitise ingress records

- [x] 2.1 Add the agent ConfigMap and DaemonSet to `examples/goaccess/vector-agent.yaml`. Run `vector validate`. Check cursor and queued record persistence across pod replacement. Confirm the 512 MiB disk buffer blocks collection when full and document journal expiry, reboot gaps and disk space needs.
- [x] 2.2 Select records by container metadata, access marker, application port and configured host. Use Vector fixtures to accept records after container replacement and reject unrelated workloads, malformed input, unknown hosts, report requests, port 80 redirects with status 301 and certificate traffic. Verify a redirect followed by HTTPS counts once.
- [x] 2.3 Build an allowlisted record before buffering. Test IPv4 and IPv6 masks, UTC conversion, absent or invalid referrers and tokens in both URLs. Inspect buffered and forwarded data for retained paths and referring hosts and the absence of raw addresses, tokens and journal envelopes. Document what the source journal still contains.

## 3. Receive and retain events

- [x] 3.1 Add `examples/goaccess/goaccess.yaml` in `goaccess` with internal Services, ConfigMaps, a single-replica Deployment and an explicit `skate-local` PVC. Validate the receiver and send delayed synthetic events through its Vector Service. Confirm one JSON object per line, file selection by receiver UTC date and analytics time from the original event.
- [x] 3.2 Verify the receiver writes to the same volume after pod replacement. Confirm it has no public route, host grants or node port. Document the trusted network assumption and check the README's installation order.

## 4. Generate and serve reports

- [x] 4.1 Configure GoAccess in the central pod. Parse two sites with identical paths, a crawler and a static file. Check URL grouping, estimated visitors, the referring-sites panel and the absence of the Hosts panel. Document what visitor counts, masks and redirect filters mean.
- [x] 4.2 Implement one non-overlapping report loop at one-minute intervals with first-run initialisation, restore, persistence and atomic HTML publication. Verify no input, a repeated run, equal timestamps, a partial line completed later, file rotation and a forced failure. Confirm counts remain correct and a failed run logs an error without replacing the last good report.
- [x] 4.3 Set configurable defaults of 90 days of history and two days of processed input. Test shortened windows across UTC midnight. Verify only closed, fully processed files become empty placeholders, cleanup resumes after interruption, the next day uses a different inode and expired history drops out. Document the space and inode costs.
- [x] 4.4 Pin NGINX for amd64 and arm64. Serve only the completed report and add an optional `examples/goaccess/ingress.yaml` that uses the private-network `internal` IngressClass. Check an allowed request, a denied request with forged forwarded headers and attempts to fetch temporary files, logs and database files. Document hostname, IngressClass, NAT and internal Service access.

## 5. Verify the complete example

- [x] 5.1 Follow the README on a clean two-node Skate test cluster, including the logging and access checks. Send matching visitor requests through both nodes. Verify two requests and one daily visitor for the site, inspect sanitised receiver files and verify fresh data after replacing an ingress container.
- [x] 5.2 Interrupt the receiver with traffic inside the buffer limit. Deliver newer traffic before the backlog drains across rotation. Verify sites remain available and compare final report counts by day before and after another refresh. Document how to diagnose stale reports, journal permission errors, full buffers and missing sites.
- [x] 5.3 Follow the documented removal steps on the test cluster. Verify existing sites still respond, the dashboard is gone, agent grants are revoked and retained data survives until the separate explicit cleanup step.
