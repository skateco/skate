# Proposal

## Why

A Service in skate is reachable only on its virtual IP (`10.30.0.0/16`) inside the cluster. The only way into the cluster from outside is the ingress on ports 80 and 443, which carries HTTP only. Users cannot expose TCP services such as databases, MQTT brokers or game servers to the LAN.

Skate accepts `spec.type: NodePort` today, but it ignores the field. The apply succeeds, and nothing listens on the node. This silent failure is worse than a rejection.

## What Changes

- A Service with `spec.type: NodePort` gets a node port for each of its ports. Every schedulable node accepts TCP traffic on that port, on each of its own IPv4 addresses, and balances it to the Service's pods on any node.
- The CLI scheduler gives the node port, so the port is the same on every node. A user can set `ports[].nodePort`. When the user omits it, the scheduler picks the lowest free port in `30000-32767`. Re-applying a Service keeps its node port.
- The scheduler rejects a node port outside `30000-32767`, and a node port that another Service already uses.
- The scheduler rejects `spec.type: LoadBalancer` and `spec.type: ExternalName`, so that they do not fail silently. `ClusterIP` and an omitted type keep their current behavior.
- The scheduler rejects a non-TCP port on a NodePort Service. Skate's load balancer supports only TCP.
- The skatelet IPVS sync adds a keepalived virtual server for each node port. It also keeps an nftables table that marks node-port traffic and masquerades it, so that a pod on another node sends its replies back through the node that received the request.
- Changing a Service from `NodePort` to `ClusterIP`, or deleting it, removes its node-port listeners and nftables rules at the next sync.
- `skate get services` shows a `TYPE` column, and shows node ports in the `PORTS` column (for example `5432:30432/TCP`).

Out of scope: `externalTrafficPolicy: Local`, preserving the client source IP, UDP, a configurable port range, and `LoadBalancer` Services.

## Capabilities

### New Capabilities
- `service-node-ports`: how skate gives a Service a cluster-wide node port, and how each node accepts and forwards traffic on that port.

### Modified Capabilities
- `service-load-balancing`: deleting a Service also removes its node-port listeners and rules. The sync reloads keepalived when a node port changes, not only when backends change.

## Impact

- Scheduler: `src/scheduler.rs` (`plan_service`: validate type and protocol, allocate and keep node ports from cluster state).
- Hashing and export: `src/supported_resources.rs` (the `--neat` export keeps `type` and `nodePort`).
- skatelet: `src/skatelet/ipvs.rs` (node-port virtual servers, nftables table), `src/resources/keepalived-service.conf`.
- Node setup: the `nftables` package and the `nft` binary on every node (`src/node_spec.rs`).
- CLI output: `src/get/service.rs`, `src/api` service summary.
- Compatibility: an old skatelet ignores `type: NodePort`. The new CLI warns when it applies a NodePort Service to a node whose skatelet is too old.
- Docs: `README.md`, `UPGRADING.md`.
