# Design

## Context

Skatelet embeds the NGINX templates and renders per-host servers on a host-networked OpenResty DaemonSet. Existing Lua initialization handles automatic certificates. The cluster ingress settings reach nodes through `/etc/skate/ingress.json`, whose reader rejects unknown fields. The monitoring example uses static node targets.

## Goals / Non-Goals

Keep request processing independent of monitoring availability and metric series bounded by configured sites and status codes. Leave application routes, certificate handling and access logs intact. Prometheus stores history. No log shipping, visitor identification, discovery service or Skate UI changes.

## Decisions

### Separate monitoring access

Add optional `ingress.metrics` with `enabled` (default false), `port` (default 9145) and `allowSourceRanges`. Omit disabled settings from serialized node configuration for older readers. Validate enabled ports in 1–65535 excluding 80, 443 and 8999. Reuse CIDR normalization with field-specific errors and no inherited application defaults. Include effective settings in generation detection.

Render a dedicated HTTP server only when enabled. Apply direct-peer allow rules followed by deny-all, serve only the exact metrics path and return 404 elsewhere. Cover both address families supported by the node. Sharing a public virtual host would conflict with application paths and access policies. Keep the loopback certificate listener isolated.

### Instrument completion inside OpenResty

Pin nginx-lua-prometheus in the image. Initialize a dedicated shared dictionary and worker-local metric handles alongside the existing auto-SSL hooks only when enabled. A log-phase hook on configured servers sees early returns and final response codes that an upstream-only exporter would miss. A log tailer would also require reliable log retention and extra fields. Skip subrequests and the actual challenge handler. Preserve attribution across internal error redirects using a rendered lookup keyed by the selected server name. Encode configured metadata safely as data. Never interpolate request text into Lua source.

Use NGINX request length, bytes sent, request time and final status. Split upstream response times on commas and colons, skip unavailable tokens, and sum numeric attempts including zero. Use common seconds buckets from 5 ms to 60 s plus infinity for both histograms. Keep status only on request counts. The library synchronizes worker counters periodically, so tests should poll for convergence. Scraping reads shared state without contacting backends.

### Integrate with existing monitoring

Mirror the node-exporter static target pattern with a separate ingress job and the same node labels. Scrape every node directly because a load-balanced Service would mix independent counters. Provide a dashboard with a selectable Prometheus data source. Apply rate before summing counters, retain the bucket boundary label when aggregating histogram rates, then calculate p50, p95 and p99. Show scrape health separately so missing nodes are visible.

## Risks / Trade-offs

- NAT can broaden access. Document how to verify the peer seen from Prometheus and restrict the plaintext listener to trusted networks.
- Host port conflicts can prevent reload. Use existing candidate validation and generation verification with rollback, and test a busy port.
- Site churn can leave stale series in shared memory. Size the dictionary against a representative site count, monitor library errors and document restart resets. Collection errors must leave application responses intact.
- Mixed image and template versions can lack the Lua dependency. Keep disabled templates free of module references and test activation failure with an older image.

## Migration Plan

Ship the multi-platform image and update its manifest digest. Upgrade nodes with metrics disabled first. Enable the settings through the existing node configuration rollout, verify permitted and denied scrapes on each node, then add targets and import the dashboard. To roll back, disable metrics and verify the listener closes on each node before restoring older readers or images. Remove the scrape job if monitoring stays disabled.
