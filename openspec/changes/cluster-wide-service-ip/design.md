# Design

## Context

See proposal.md for the motivation. The requirements are in `specs/service-load-balancing/spec.md`.

The current state:

- `ServiceController::apply` (`src/controllers/service.rs`) keeps the IP of the stored copy, else takes the next IP from the counter file `/var/lib/skate/keepalived/service-ips`. It ignores the applied `spec.clusterIP`. The counter never reuses an IP and never checks which IPs are in use.
- `plan_service` (`src/scheduler.rs`) sends one manifest without an IP to every node. A changed Service is planned as Delete then Create. Delete removes the stored copy, so Create takes a new IP from the counter.
- `unfixup` (`src/supported_resources.rs`) removes `clusterIP`, and `from_record` calls it. So `reschedule` and `create node` plan Services without their IP.
- `propagate_static_resources` (`src/create/node.rs`) plans Services against a state that holds only the new node.
- The node-port allocator (`src/scheduler/node_ports.rs`) and the PVC UID base allocator already allocate in the CLI from the records of every node.
- `sync_service` (`src/skatelet/ipvs.rs`) rewrites a keepalived configuration only when a hash of the backends and node ports changes. The hash does not include the IP or the ports.
- `10.30.0.1` is the virtual server in the root `keepalived.conf`.

## Goals / Non-Goals

**Goals:**
- One IP per Service on every node, without a new store or a new lock. Applies already hold the cluster write lease.
- No traffic break for a Service whose copies already agree.
- Convergence of old clusters with one `skate cluster reschedule`.

**Non-Goals:**
- Headless Services and `clusterIPs` with more than one address. `clusterIP: None` gets a cluster IP and a warning.
- A hold-off time before a freed IP is reused.
- Changes to the routes or nftables tables for Service IPs (see open PR #407).

## Decisions

### 1. The CLI allocates from the raw records of every node

`cluster_ips::assign` runs in `plan_service` before the hash. It reads every Service record of every node directly from `SystemInfo.resources`, not from `catalogue(None)`, because the catalogue keeps one copy per Service and hides other IPs. For each record it notes the name, the IP, the creation time, and whether a tombstone covers the record.

The order is:

1. A user-set IP. Validate it. If no other Service holds it, use it. If another Service holds it and no copy of this Service holds it, fail.
2. The IPs that copies of this Service hold, most copies first, then the lowest IP. A carried or user-set IP that a copy holds goes first. Use the first IP that no other Service holds.
3. Of the same IPs, the first that this Service wins by the clash rule (decision 4) and that it can take without a write to a node where another Service holds the IP.
4. The preferred IP: `10.30.0.2 + fnv1a64("<namespace>/<name>") mod 65533`, if free.
5. The lowest free IP from `10.30.0.2`.

An IP is used when any record of another Service holds it, live or tombstoned. A freed IP is free again when the last record that holds it is gone.

Alternatives: keep allocation in the node and sync the counter (needs a cluster-wide lock); allocate in order only (a re-created Service gets a new IP). FNV-1a is used because the standard hasher is not stable across Rust releases.

### 2. A carried IP is not a user request

`from_record` keeps `clusterIP`, so `reschedule` and `skate get -o yaml` re-applies send the stored IP. Step 1 fails only when no copy of the Service holds the IP. So a carried IP that clashes goes to the clash rule and does not fail the reschedule.

### 3. Update is Clobber

`plan_service` uses `plan_on_every_node`: Create, Unchanged, Clobber, or Delete on an unschedulable node. The skatelet keeps the stored copy and its IP. Before, Delete removed the keepalived configuration and the sync wrote it again. Now the sync hash includes the IP and the ports, so a Clobber that changes them rewrites the configuration.

### 4. Clash rule

When another live Service holds an IP of this Service, the Service with the oldest copy (lowest `created_at` of its live copies, then the lower name) keeps it. A tombstoned holder never wins. The planned state keeps the `created_at` of the copy it replaces, so the age does not change during one plan.

A winner keeps the IP only when no write would put it on a node where another Service holds it. The skatelet refuses such a write (decision 5), and the ops of two Services run in parallel. In that case the winner takes a fresh IP and the other Service keeps the IP. This is a small deviation from "the older keeps it", and it avoids a failed apply.

### 5. The skatelet trusts the applied IP

`ServiceController::apply` uses the applied `clusterIP` when it is in `10.30.0.0/16` and not reserved. It refuses the IP when another local Service holds it and the stored copy of this Service has a different IP. A manifest without an IP, or with an IP outside the range (an older CLI with a user-set IP), keeps the stored IP or takes the next counter IP that no local Service holds.

The DNS entry is replaced on every apply, so the old name entry goes. The sync rewrites the keepalived configuration and reloads keepalived, which removes the old virtual server.

### 6. `create node` plans against the whole cluster

`propagate_static_resources` plans Services with the full state and a scheduler that keeps only the ops for the new node (`DefaultScheduler::only_on`). Ingresses, Secrets and ConfigMaps keep the current flow.

### 7. Show the IP

`ServiceSummary` gets `cluster_ip`. The CLUSTERIP column shows it, or `-`.

## Risks / Trade-offs

- [The hash of a stored record now includes the IP] → The first reschedule after the upgrade clobbers every Service once. The IP stays the same where the copies agree, so traffic does not break.
- [Two Services swap IPs during a migration] → Decision 4 avoids the writes that the skatelet would refuse. If a refusal still happens, the error names the other Service, and a second reschedule completes the move.
- [A node is offline during an apply and another node gives the IP again] → The clash rule moves the younger Service on the next apply or reschedule.
- [Mixed versions] → An old skatelet keeps its own IP. An old CLI sends no IP and the new skatelet falls back to its counter. Release both together.

## Migration Plan

1. Release the CLI and the skatelet together.
2. Run `skate upgrade node` on every node.
3. Run `skate cluster reschedule --dry-run` and read the Service changes.
4. Run `skate cluster reschedule`. Each Service with different IPs gets one IP. Its traffic can break for a short time on the nodes where the IP changes.

Rollback: install the old CLI and skatelet. The stored IPs stay as they are, and the old skatelet keeps them. A Service created after a rollback can get an IP that another Service holds, because the old counter does not check used IPs.
