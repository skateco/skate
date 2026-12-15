# Design

## Context

`skate-routes.service` runs `skatelet routes` once at boot and when setup changes the peers or the peer address (`src/skatelet/admin/setup.rs`). The command reads the peers from the skatelet database and runs `ip route add <subnet> via <peer ip>` for each peer. Then it loads the IPVS modules and sets sysctls. The unit has `Type=oneshot` and `RemainAfterExit=yes`, so systemd shows it as active after one good run, and nothing runs it again.

Setup installs units from `NodeSpec.units` (`src/node_spec.rs`). Each unit has `enable` and `start` flags. Setup restarts a started unit when its file or its inputs change.

`skate get nodes` and the web UI show `NodeState.message`. `HostInfo::healthy()` (`src/node_client.rs`) builds this message from the node's `SystemInfo`. An Unhealthy node gets no new pods (`src/scheduler/unschedulable.rs`).

## Goals / Non-Goals

**Goals:**

- Repair a removed route without manual action, in about one minute.
- Show missing or unmaintained routes in `skate get nodes` and in the web UI.
- Keep boot-time behaviour, and keep old skatelets working with the new CLI.

**Non-Goals:**

- Watch netlink events for immediate repair. A one-minute repair is sufficient.
- Check that peers are reachable (for example with ping). The status file records only the local routing table.
- Mark a node Unhealthy for route problems.

## Decisions

### D1: A separate `skate-routes.timer`, every minute

A new `skate-routes.timer` starts `skate-routes.service` with `OnCalendar=minutely`.

The alternative was to run the routes from `skate-ipvsmon.timer`. That timer runs every 2 seconds, and the routes run also loads modules and runs `sysctl -p`. That is too much work and too much log output every 2 seconds. A separate timer also keeps a failed IPVS sync from stopping the route repair.

### D2: The service is a plain oneshot, run again by setup when its inputs change

`skate-routes.service` loses `RemainAfterExit=yes`. Without that change, the timer cannot start the service again, because systemd sees it as already active. The service keeps `WantedBy=multi-user.target`, so it still runs at boot after `network-online.target`.

A oneshot without `RemainAfterExit` is inactive after it runs. If the spec kept `start: true`, setup would start it on every run and never report "unchanged". So the spec sets `enable: true` and `start: false` for the service, and `enable: true` and `start: true` for the timer.

Setup gets one new rule: when a restart is requested for an enabled unit that setup does not keep started, setup runs `systemctl restart <unit>`. Peer changes and `peer_host` changes already request a restart of `skate-routes.service`, so they still apply the routes immediately. On an upgrade, the unit file changes, so setup restarts the service. The restart also clears the old "active (exited)" state.

`skate-ipvsmon.service` and `skate-gateway@.service` are not enabled, so this rule does not change them.

### D3: `ip route replace`, and quiet re-runs

`ip route replace` adds the route or changes it to the expected gateway. A second run gives no "File exists" error. `modprobe` and `sysctl -w` are already idempotent. The routine commands now log at debug level, so one run each minute does not fill the log. Errors still log at error level.

A peer host that does not resolve no longer panics. The run records that route as missing, with the error.

### D4: Status file format

After the route commands, the run reads `ip -4 route show` once. A route is present when a line has the peer subnet as its first field and `via <peer ip>`. The run then writes `/var/lib/skate/routes.status` through a temporary file and a rename:

```json
{
  "updated_at": "2026-12-15T10:00:00Z",
  "routes": [
    { "node_name": "n2", "subnet_cidr": "20.2.0.0/16", "via": "192.168.1.12", "present": true, "error": null }
  ]
}
```

The file is written before the module and sysctl commands. A later failure in those commands does not hide the route result. The file mode is 0644.

### D5: The node measures the age

`SystemInfo` gains `routes: Option<RoutesReport>` with `#[serde(default)]`. `RoutesReport` is `Missing`, `Unreadable { error }` or `Present { status, age_secs }`. The skatelet computes `age_secs` from its own clock. The CLI and the node clocks can differ, so the CLI does not compare `updated_at` with its own time.

An old skatelet sends no `routes` field, so the CLI gets `None` and shows nothing. An old CLI ignores the new field, because `SystemInfo` accepts unknown fields. The protocol version does not change.

The skatelet reads the file for every `system info` call. The file is small, so the scope of the request does not matter.

### D6: A warning, not Unhealthy

`HostInfo` gets `warnings()`. It returns a message when the report is `Missing`, `Unreadable`, older than 300 seconds, or has a missing route. `NodeState::from(HostInfo)` puts warnings in `message` and keeps the status. An Unhealthy node gets no new pods. If all nodes lose their routes, as in the incident, marking them Unhealthy would stop every apply. The warning tells the operator without that effect.

The web UI already shows `message` for each node. The overview's Needs attention list also names healthy nodes that have a message.

## Risks / Trade-offs

- [Risk] A node where the timer is not installed yet shows "routes status missing" until setup runs. → The message says to run `skate upgrade node` or `skatelet admin setup`, and `UPGRADING.md` describes it.
- [Risk] A single-node cluster has no peers. → The file has an empty `routes` list. The age check still shows if the timer stops.
- [Trade-off] A removed route stays removed for up to one minute.

## Migration Plan

1. Upgrade the CLI and run `skate upgrade node` on each node. Setup writes the new unit files, enables the timer and restarts the service.
2. Until a node is upgraded, its old skatelet sends no route report, and the CLI shows no message.
