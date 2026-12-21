# Tasks

## 1. Configure monitoring access

- [x] 1.1 Add optional cluster ingress metrics settings and field-specific validation. Test defaults, omitted and empty allowlists, malformed and normalized CIDRs, and reserved or invalid ports.
- [x] 1.2 Carry effective settings through node setup and ingress generation. Test disabled serialization against the older configuration shape and verify changes to port or ranges trigger activation.
- [x] 1.3 Document opt-in settings, direct-peer filtering and NAT implications. Parse the documented example with the cluster configuration loader.

## 2. Expose a restricted endpoint

- [x] 2.1 Pin nginx-lua-prometheus in the OpenResty image and verify the module loads in image tests on supported architectures.
- [x] 2.2 Render conditional shared memory, worker initialization and the dedicated listener. Test enabled and disabled renders, run NGINX configuration checks and verify existing certificate hooks still work.
- [x] 2.3 Exercise the listener from allowed and denied sources, including spoofed forwarding headers. Check exposition with promtool, verify application routes remain separate and confirm disabling closes the listener.

## 3. Record application traffic

- [x] 3.1 Render safe site identities and add log-phase accounting. Assert exact status counter deltas for redirects, denials, fallback responses, proxied requests and error-page redirects after worker synchronization.
- [x] 3.2 Implement byte counters and both histograms. Test known transfers, zero and missing timings, multiple attempts and identical bucket boundaries across nodes.
- [x] 3.3 Test exclusions and label bounds with infrastructure requests, unmatched hosts and varied request data. Verify metrics errors leave responses intact and record shared memory usage at a documented site count.
- [x] 3.4 Document names, labels, units, retry semantics, synchronization and resets. Compare the reference with a scrape after representative traffic.

## 4. Integrate monitoring and verify rollout

- [x] 4.1 Add an opt-in per-node scrape job to the Prometheus example. Validate the enabled configuration with promtool and run the existing example manifest parsing test.
- [x] 4.2 Deliver an importable dashboard and setup instructions. Import into Grafana and verify rates, status, bandwidth, latency percentiles and target health with two nodes and each filter.
- [x] 4.3 Update the ingress manifest to the published multi-platform image digest and document upgrade and rollback. Verify the digest covers both platforms and test disabled upgrades, activation, busy-port and missing-module failures, and rollback with application traffic.
