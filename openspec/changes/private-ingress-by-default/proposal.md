# Proposal

## Why

Skate renders every Ingress on ports 80 and 443. Forwarding those ports to a node can expose internal applications even when their names resolve only on the LAN. Operators need a predictable default that protects existing routes as well as new ones.

## What Changes

- **BREAKING** Make application routes private by default on new and upgraded nodes. Allow loopback, RFC 1918 IPv4 and IPv6 unique local addresses unless explicitly configured otherwise.
- Add a cluster setting, `ingress.defaultAllowSourceRanges`, and a per-Ingress override, `nginx.ingress.kubernetes.io/whitelist-source-range`. Either can explicitly allow public traffic.
- Apply the same restrictions to HTTP redirects and proxied requests on both ports. Keep HTTP-01 challenge handling separate from application access.
- Warn operators before migration and regenerate existing routes during upgrade without requiring manifest changes.

## Capabilities

### New Capabilities
- `ingress-source-access` defines source range selection, validation and enforcement.

### Modified Capabilities
- `node-upgrades` requires migration and verification of existing ingress routes.

## Impact

Changes cluster configuration, node setup and upgrade, the skatelet ingress controller, and the OpenResty configuration bundled with skatelet. Document public opt-in and rolling upgrades in README.md and UPGRADING.md. Sites that rely on implicit public access will lose it on each upgraded node.

Out of scope are trusted proxy configuration, TLS modernization, rate limiting, firewall rules and access to services outside Skate ingress.
