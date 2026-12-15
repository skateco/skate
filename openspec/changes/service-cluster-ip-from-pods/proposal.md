# Proposal

## Why

A pod on the skate network cannot connect to a Service virtual IP (`10.30.0.0/16`). The connection fails with "No route to host". IPVS handles a request only when the destination is a local address of the node. The node does not own the virtual IPs, so it forwards the pod's packet to the LAN, where nothing answers. The host and host-network pods, such as the ingress, can connect, because IPVS also handles locally sent packets.

## What Changes

- Each node makes the whole virtual IP range `10.30.0.0/16` a local address range. IPVS then handles requests from pods on that node.
- Each node keeps a new nftables table, `ip skate-services`. The table masquerades virtual IP traffic from the node itself, and virtual IP traffic from a pod when the backend is on the same node. Replies then go back through the node that did the load balancing.
- A pod keeps its own source address when the backend is on another node.
- The node-port rules no longer match traffic to a virtual IP. A Service port on a virtual IP that has the same number as a node port goes to that Service.
- The periodic IPVS sync keeps the route and the table in place. It adds them again within about 2 seconds after a reboot or a firewall flush.

Out of scope: one virtual IP for a Service on all nodes, UDP, IPv6, and a configurable virtual IP range.

## Capabilities

### New Capabilities

### Modified Capabilities
- `service-load-balancing`: a new requirement that pods, the node and host-network pods reach a Service's virtual IP on their node, with load balancing over backends on all nodes.

## Impact

- skatelet: `src/skatelet/ipvs.rs` (local route, `skate-services` nftables table, node-port rule change).
- Mark bits: the new table uses the bits `0x8000` and `0x10000`.
- Backends see the node address, not the client address, for connections from the node and from pods on the same node.
- Docs: `README.md`, `UPGRADING.md`.
