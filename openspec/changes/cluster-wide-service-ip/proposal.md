# Proposal

## Why

Each node gives a Service its own virtual IP from a node-local counter, so one Service can have a different `clusterIP` on each node. A pod that caches a resolved address, a config file that holds an IP, or a request that moves between nodes can then reach the wrong Service or no Service. Some flows also change the IP without a reason: an updated Service is deleted and created again, so it gets a new IP, and a new node starts its counter at `10.30.0.2`.

## What Changes

- The CLI becomes the only allocator of Service IPs. When it plans a Service, it reads the Service records of every node and writes one IP into `spec.clusterIP`. It uses, in order: a valid IP that the user set, the IP that the Service already has, a preferred IP from a hash of the Service's name, and the lowest free IP.
- An IP that a deleted Service used is free again at once. A copy of a deleted Service that is still on an offline node keeps its IP in use.
- **BREAKING**: A user-set `clusterIP` outside `10.30.0.0/16`, a reserved address, or an address that another Service holds makes the apply fail. Before, the node ignored a user-set `clusterIP`.
- The skatelet uses the `clusterIP` it gets. It refuses an IP that another Service on that node holds. It uses its own counter only when the manifest has no IP (an older CLI).
- An update of a Service keeps its IP. The scheduler replaces the stored copy and does not delete and create it again.
- Records that are planned again (`skate cluster reschedule`, `skate create node`) keep their `clusterIP`. A `--neat` export still drops it.
- `skate create node` plans Services against the whole cluster and sends only the operations for the new node.
- When two Services get the same IP after a network partition, the older Service keeps it. The next apply or reschedule moves the other one.
- When the IP of a Service on a node changes, the node removes the old DNS entry and the old load balancer entry.
- `skate get service` shows the cluster IP.
- After an upgrade, `skate cluster reschedule` gives each Service with different IPs on different nodes one IP.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `service-load-balancing`: the virtual IP of a Service changes from per node to cluster-wide. The CLI allocates it, validates a user-set IP, keeps it on update, re-plan and new nodes, resolves clashes, and migrates divergent IPs. `skate get service` shows it.

## Impact

- `src/scheduler.rs` and a new `src/scheduler/cluster_ips.rs`: IP allocation, validation, clash rule, Clobber instead of Delete then Create, and a plan limited to one node for `create node`.
- `src/controllers/service.rs`: use the applied IP, refuse a taken IP, counter only as a fallback.
- `src/skatelet/ipvs.rs`: rewrite the keepalived configuration when the IP or the ports change.
- `src/supported_resources.rs`: `from_record` keeps `clusterIP`.
- `src/create/node.rs`, `src/cluster.rs`: plan Services against the whole cluster.
- `src/state/state.rs`: a planned copy keeps the creation time of the copy it replaces.
- `src/api/network.rs`, `src/get/service.rs`: the CLUSTER-IP column.
- `UPGRADING.md`, `README.md`: upgrade steps and the new behaviour.
- Release the CLI and the skatelet together. An old CLI with a new skatelet keeps the per-node behaviour. A new CLI with an old skatelet keeps the IP the old node gave.
