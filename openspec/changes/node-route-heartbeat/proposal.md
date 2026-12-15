# Proposal

## Why

Each node reaches the pods on other nodes through one static route per peer. `skate-routes.service` adds these routes once, at boot and after setup. It is a `oneshot` unit with `RemainAfterExit=yes`.

On a 3-node cluster, the cross-node routes disappeared from all nodes, probably after an interface or DHCP event. Nothing added them again. Each ingress could reach only its local pods, so 2 of 3 requests failed. `systemctl status skate-routes` still showed "active (exited)", and skate showed every node as healthy. A manual `systemctl restart skate-routes.service` fixed the cluster.

Two problems caused the outage:

- Nothing repairs the routes after the first run.
- Nothing tells the operator that the routes are missing.

## What Changes

- `skatelet routes` uses `ip route replace` instead of `ip route add`. A second run does not fail and does not log "File exists" errors.
- A new `skate-routes.timer` runs `skate-routes.service` every minute. The service keeps its boot-time start. It loses `RemainAfterExit=yes`, so the timer can start it again.
- Each run writes `/var/lib/skate/routes.status` (JSON, atomic write). The file holds the run time and, for each peer, the expected route (subnet and gateway) and whether `ip route show` finds it after the run.
- `skatelet system info` reports the contents and the age of that file.
- `skate get nodes` and the web UI show a node message when the file is missing, when it is older than 5 minutes, or when a route is missing. The node stays Healthy, so the scheduler keeps using it.
- Old skatelets do not report the file. The CLI shows no message for them and does not fail.

## Capabilities

### New Capabilities
- `node-routes`: how nodes keep their cross-node routes, and how skate reports their health.

### Modified Capabilities
- `web-ui`: the Needs attention list also names healthy nodes that have a warning message.

## Impact

- skatelet: `src/skatelet/routes.rs` (replace, verify, status file), `src/skatelet/system.rs` (report the file).
- Units: `src/resources/skate-routes.service`, new `src/resources/skate-routes.timer`, `src/node_spec.rs`, `src/skatelet/admin/setup.rs` (run an enabled, not-started unit again when its inputs change).
- CLI: `src/node_client.rs` (node warnings), `src/api/overview.rs` (Needs attention).
- Protocol: `SystemInfo` gains an optional field. Old and new CLIs and skatelets ignore or default it, so the protocol version does not change.
- Docs: `UPGRADING.md`.
