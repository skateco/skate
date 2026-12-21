# Proposal

## Why

Operators can inspect individual ingress requests in logs, but the monitoring example only scrapes Prometheus and node-exporter. A site can be returning errors or slowing down while node health looks normal. Operators need per-site traffic and latency history in their existing Grafana installation.

## What Changes

- Offer an opt-in Prometheus endpoint on each ingress node with an independent source allowlist.
- Count completed HTTP requests by status, measure request and upstream latency, and count bytes in both directions. Attribute traffic to configured hosts and namespaced Ingresses.
- Include a scrape example and an importable Grafana dashboard. Prometheus owns retention. Visitor tracking and log aggregation are out of scope.

## Capabilities

### New Capabilities

- `ingress-metrics` covers collection, restricted exposition, and use of ingress traffic metrics in Prometheus and Grafana.

### Modified Capabilities

## Impact

Cluster ingress configuration, node configuration delivery, skatelet's embedded templates, the OpenResty image and its pinned manifest, ingress tests, and monitoring examples change. Enabled nodes use shared memory and a dedicated TCP port. Existing clusters keep metrics off by default.
