# Design

## Context

See proposal.md for the motivation. The requirements are in `specs/service-node-ports/spec.md` and `specs/service-load-balancing/spec.md`.

The current state:

- `Scheduler::plan_service` (`src/scheduler.rs`) sends the same Service manifest to every schedulable node. It can read the Services of every node through `ClusterState::catalogue`.
- `ServiceController::apply` (`src/controllers/service.rs`) gives the Service a per-node virtual IP and stores it as `spec.clusterIP`. Each node gives its own IP, so the IP is not the same on two nodes.
- `skatelet ipvs sync-all` (`src/skatelet/ipvs.rs`) runs every 2 seconds from `skate-ipvsmon.timer`. For each Service, it renders `keepalived-service.conf` into `/var/lib/skate/keepalived/<svc>.<ns>.conf` with `lb_kind NAT`. It reloads keepalived once when a hash of the backends changes.
- `skatelet routes` already sets `net.ipv4.vs.conntrack=1` and `ip_forward=1`.
- With IPVS NAT, the reply must pass back through the node that did the DNAT. For a cluster IP, the client is a pod, so the reply goes back through the client's node. For a node port, the client is outside the cluster. A pod on another node sends its reply through its own default route, and the client drops it.
- The skatelet does not use iptables or nftables today. Netavark, the podman network backend, keeps its own nftables or iptables tables.

## Goals / Non-Goals

**Goals:**
- Give a node port that is the same on every node, without a new store or a cluster-wide lock.
- Keep the 2-second sync as the only job that changes the load balancer.
- Follow node address changes without a restart.

**Non-Goals:**
- Changes to how a cluster IP is given or routed.
- Health checks or traffic policy beyond the TCP check that keepalived already does.
- IPv6.

## Decisions

### 1. The scheduler gives the node port, not the node

The node port must be the same on every node, but each node gives its own cluster IP. The scheduler already sees every node's Services, so `plan_service` gives the node port before it computes the manifest hash:

1. Collect the node ports of all other Services on all nodes.
2. For each port without a `nodePort`, copy the node port of the same port (matched by `name`, else by `port`) from this Service's stored copy on any node.
3. Give each port that still has no `nodePort` the lowest free port in `30000-32767`.
4. Validate the range, conflicts and duplicates. Then hash and plan as today.

Step 2 happens before hashing, so an unchanged re-apply keeps the same hash and reports Unchanged.

Alternative: each node gives the port, as for the cluster IP. Rejected, because two nodes can give two different ports to one Service.

Alternative: require the user to set `nodePort`. Rejected, because Kubernetes manifests often omit it.

Two concurrent applies can give the same free port to two Services. The cluster write lease (`cluster-write-lease`) serializes applies, so this needs no extra lock.

### 2. A firewall mark selects node-port traffic

The skatelet keeps one nftables table, `ip skate-nodeports`, which it owns. The table has these chains:

- `prerouting` (hook prerouting, priority mangle) and `output` (hook output, priority mangle): for a TCP packet whose destination is a local address (`fib daddr type local`), whose input interface is not `lo`, and whose destination port is a node port, set the mark `0x4000 | <index>`. The index is a stable number for each node port.
- `postrouting` (hook postrouting, priority srcnat): `meta mark & 0x4000 == 0x4000 masquerade`.

For each node port, keepalived gets a `virtual_server fwmark <mark>` with the same real servers as the cluster IP.

The mark serves two purposes. It selects the IPVS virtual server, and it selects the traffic to masquerade. This is the same model that kube-proxy uses in IPVS mode. With `fib daddr type local`, the rules follow address changes, so the sync does not need to list the node addresses.

Alternative: one `virtual_server <addr> <nodePort>` for each node address, and a masquerade rule that matches `ct original proto-dst`. Rejected, because the sync must then detect address changes, and the template grows with the number of addresses.

Alternative: masquerade all forwarded traffic to pods that does not come from the pod network. Rejected, because it also changes the source of ingress traffic.

The index is the node port minus 30000, so the mark is `0x4000 | (port - 30000)`. The range has 2768 ports, which fits in the bits below `0x4000`. The mark is then stable and needs no stored state.

### 3. The sync writes the table with one `nft -f`

The sync renders the full table: `table ip skate-nodeports` followed by `delete table ip skate-nodeports`, then the new table definition. `nft -f` applies the file atomically. The sync hashes the rendered text and applies it only when the hash changes, or when `nft list table ip skate-nodeports` fails (for example after a reboot or a firewall flush). An empty port list deletes the table.

The node-port virtual servers go into the Service's existing keepalived file. The hash that decides whether to rewrite the file includes the node ports, so a port change causes a rewrite and one reload.

### 4. `nftables` is a required node package

`node_spec.rs` adds `nftables` to the apt and dnf install lists. Fedora CoreOS ships `nft`. When `nft` is missing, the sync logs an error and keeps the keepalived configuration, so cluster IPs keep working.

### 5. Old skatelets get a warning, not a failure

Each skatelet reports `features: ["node-ports"]` in `SystemInfo`. The field is new and has a serde default, so an old skatelet reports no features. When the scheduler plans a NodePort Service on a schedulable node without the feature, it prints a warning that names the node. An old skatelet stores the Service and serves its cluster IP, so the apply must not fail.

Alternative: compare `skatelet_version` with the first version that has node ports. Rejected, because a dev build reports a commit hash, and semver orders `rc9` after `rc11`.

### 6. Output

`ServiceSummary` gains the Service type and, for each port, its node port and protocol. `skate get services` gets a `TYPE` column and shows `port:nodePort/TCP` for node ports. The `--neat` export keeps `type` and `nodePort`, and still drops `clusterIP`.

## Risks / Trade-offs

- [The mark collides with a mark that another tool sets] → Use only bit `0x4000` and the bits below it. Netavark uses `0x2000`. Document the bits in `UPGRADING.md`.
- [A host firewall such as ufw drops node-port traffic in the filter table] → The skate table only marks and masquerades. Document that the operator must open `30000-32767/tcp`. Fedora already disables firewalld.
- [Masquerade hides the client address from pods] → This is the stated behavior. A later change can add `externalTrafficPolicy: Local`.
- [A firewall flush or reboot removes the table] → The sync checks that the table exists and applies it again within 2 seconds.
- [The node port matches a port that a host process listens on] → IPVS takes the packet before the local socket. The range `30000-32767` makes this rare. Document it.

## Migration Plan

1. Release the skatelet with the sync changes, and add `nftables` to the node packages.
2. `skate upgrade node` installs `nftables` and the new skatelet. No data migration is necessary, because the stored Service manifests already hold any `type` and `nodePort`.
3. A Service that a user applied before this change with `type: NodePort` and no `nodePort` has no node port. The next apply gives it one.

Rollback: an old skatelet ignores node ports. The `skate-nodeports` table stays until the node reboots or the operator deletes it with `nft delete table ip skate-nodeports`. Document this in `UPGRADING.md`.
