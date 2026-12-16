# Proposal

## Why

A Service cannot select a `hostNetwork` pod. The DNS hook writes a pod record only from the pod's address on the skate network, and a host-network pod has none. So the Service has no backend, and an Ingress to it answers 502. In Kubernetes, a host-network pod's IP is its node's IP, and a Service selects it like any other pod. Home Assistant needs the host network for device discovery and must stay behind the ingress.

## What Changes

- Setup writes `/var/lib/skate/node_address`. It holds the address that other nodes use to reach the node: `peer_host`, else `host`.
- When the infra container of a pod uses the host network, the DNS hook writes the pod record with the node address.
- The IPVS sync already reads backends from these records, so the Service balances to `<node address>:<targetPort>`.

Out of scope: port conflict checks between host-network pods on one node.

## Capabilities

### Modified Capabilities
- `service-load-balancing`: a Service can select host-network pods.

## Impact

- skatelet: `src/skatelet/services/dns.rs`, `src/skatelet/admin/setup.rs`.
- Node spec: `NodeSpec::node_address`.
- Host-network DaemonSets, such as coredns and node exporter, now get pod records.
- Docs: `README.md`, `UPGRADING.md`.
