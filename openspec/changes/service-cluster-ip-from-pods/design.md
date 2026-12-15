# Design

## Context

See proposal.md for the motivation. The requirement is in `specs/service-load-balancing/spec.md`.

The current state:

- `ServiceController::apply` gives a Service a per-node virtual IP from `10.30.0.0/16`. `skatelet ipvs sync-all` (every 2 seconds, `skate-ipvsmon.timer`) writes a keepalived `virtual_server <vip> <port>` with `lb_kind NAT` for it. Keepalived creates the IPVS service. It does not add the virtual IP to an interface.
- IPVS takes a new connection in two netfilter hooks: `LOCAL_OUT` for packets that the node sends, and `LOCAL_IN` for packets to a local address. A pod's packet to a virtual IP is not local, so the kernel forwards it and IPVS never sees it.
- `skatelet routes` adds `10.30.0.0/16 dev <peer interface> src <peer address>` on nodes with more than one interface. The kernel sends the pod's packet with this route or the default route, and gets no ARP reply. The pod gets "No route to host".
- Pods use the bridge `podman1`, with one `/16` per node. `skatelet routes` adds the routes to the other nodes' pod subnets.
- The node-port change keeps the nftables table `ip skate-nodeports`. It marks traffic to a local address on a node port, and masquerades marked traffic. Netavark uses the mark bit `0x2000`.

## Goals / Non-Goals

**Goals:**
- Pods reach virtual IPs with backends on any node, with the reply path correct.
- The node, host-network pods and node ports keep working.
- No per-Service network state to add or remove.
- Stay compatible with a later change that gives a Service one virtual IP on all nodes.

**Non-Goals:**
- One virtual IP on all nodes.
- Keeping the client address for connections that need masquerade.

## Decisions

### 1. One local route for the whole range, on `lo`

The sync makes the range local with one route: `ip route replace local 10.30.0.0/16 dev lo table local`. A packet to any address in the range is then for the node, so IPVS takes it in `LOCAL_IN`.

Alternative: add each virtual IP as a `/32` to a dummy interface, as kube-proxy does with `kube-ipvs0`. Rejected. The sync must then list, add and remove addresses as Services change, and repair them after a reboot. The range route is one static entry. It needs no change when a later change gives a Service the same virtual IP on all nodes.

Alternative: add each virtual IP as a `/32` to `lo`. Rejected for the same reason. It also mixes skate addresses with the loopback addresses.

`lo` exists from boot, so the route has no device to wait for. The local table comes before the main table, so the route from `skatelet routes` no longer has an effect for the range. It stays, because it is harmless and an old skatelet still needs it after a rollback.

A connection to an address in the range that has no IPVS service goes to the node itself. It gets a TCP reset, or it reaches a host process that listens on all addresses, such as the ingress on port 80. A pod can already reach these processes through the bridge address of the node, so this gives no new access. Before this change, the connection got "No route to host".

### 2. Masquerade traffic from the node, and pod traffic to a backend on the same node

With IPVS NAT, the reply must go back through the node that changed the destination.

- From the node: the local route gives the virtual IP as the source address. A backend on another node cannot send a reply to it, because that node also owns the range. Masquerade changes the source to the address of the output interface.
- From a pod to a backend on another node: the reply goes back through the client's node, because the route to the pod subnet goes through it. This table adds no masquerade. Netavark masquerades pod traffic that leaves the bridge, so the backend sees the peer address of the client's node. The reply then also goes through the client's node.
- From a pod to a backend on the same bridge: the backend sends its reply to the client pod directly on the bridge, without the node. The client drops it. Masquerade changes the source to the bridge address of the node, so the reply goes through the node. This includes a pod that connects to itself.

The new table `ip skate-services` does this with marks:

- `prerouting` (priority mangle): a packet to the range from `podman1` gets the bit `0x10000`. A packet to the range from another interface gets `0x8000`.
- `output` (type route, priority mangle): a packet to the range gets `0x8000`.
- `postrouting` (nat, priority srcnat): masquerade `0x8000`, and masquerade `0x10000` when the output interface is `podman1`.

The rules set the bits with `meta mark | <bit>`, so other marks stay. IPVS keeps the mark when it changes the destination, so the `postrouting` rules see the mark. The node-port table works the same way. IPVS uses a mark to find a `fwmark` virtual server. Node-port marks are `0x4000` to `0x4acf`, so these bits never select one.

Alternative: masquerade all traffic to virtual IPs. Rejected, because netavark already decides the source address of traffic that leaves the bridge. The table only adds the cases that netavark does not cover.

Alternative: load `br_netfilter` and set `bridge-nf-call-iptables`, so that bridge replies pass through IPVS. Rejected. It changes all bridged traffic on the node, and a pod that connects to itself still needs masquerade.

### 3. Drop ARP requests for the range

The kernel answers an ARP request for any local address, on any interface. With the range local, each node answers ARP requests for `10.30.0.0/16` on the peer network. A node that does not have the route yet sends virtual IP traffic out of its peer interface, because `skatelet routes` adds `10.30.0.0/16 dev <peer interface>` on nodes with more than one interface. This occurs at boot before the first sync, and on a node with an old skatelet. Another node answers and balances the traffic. The same address can belong to a different Service on that node, because each node gives its own virtual IPs. The Lima test showed this.

The table `arp skate-services` drops ARP requests for the range in the `input` hook. The sync writes it in the same `nft -f` file as `ip skate-services`. The client then gets "No route to host", as before this change.

Alternative: set `net.ipv4.conf.all.arp_ignore=1`. Rejected, because it changes ARP for all addresses of the node.

### 4. Node-port rules exclude the range

The node-port rules match `fib daddr type local`. The range is now local, so a connection to a virtual IP on a port with a node-port number would get the node-port mark. IPVS looks up `fwmark` services first, so the connection would go to the node-port Service. The node-port rules now match `ip daddr != { 127.0.0.0/8, 10.30.0.0/16 }`.

### 5. The IPVS sync keeps the route and the tables

`sync_all` checks the route and the table in each run, after the keepalived work:

1. `ip -4 route show table local type local 10.30.0.0/16`. If the output is empty, run `ip route replace local 10.30.0.0/16 dev lo table local`.
2. Render the `skate-services` tables. Apply them with `nft -f` when the text differs from the last applied text, or when `nft list table ip skate-services` fails. This is the same code as the node-port table.

A failure is logged and does not stop the keepalived sync or the node-port table.

Alternative: do this in `skatelet routes`. Rejected. It runs each minute, and the IPVS sync already owns the nftables rules and repairs them within 2 seconds.

Boot order: `skate-ipvsmon.timer` starts the sync within about 2 seconds of `timers.target`. Keepalived starts by itself and does not need the route. Pods that start before the first sync cannot reach virtual IPs for those seconds.

## Risks / Trade-offs

- [A flush of only the ARP table is not detected] → The sync checks only `ip skate-services`. A flush usually removes all tables. A reboot or the next change of the rendered text applies both again.
- [Backends see a node address, not the client address] → Netavark already masquerades pod traffic that leaves the bridge. Document it.
- [Another tool uses the mark bits `0x8000` or `0x10000`] → Document the bits next to the node-port bits.
- [A firewall flush removes the table] → The sync applies it again within about 2 seconds.

## Migration Plan

1. Release the skatelet. `skate upgrade node` installs it. The first sync adds the route and the table. No data or Service changes are necessary.
2. The node-port table changes, so the first sync applies it again.

Rollback: install the old skatelet, then run `sudo ip route del local 10.30.0.0/16 dev lo table local` and `sudo nft delete table ip skate-services` and `sudo nft delete table arp skate-services`. Document this in `UPGRADING.md`.
