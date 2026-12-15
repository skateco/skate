# Tasks

## 1. Idempotent routes run and status file

- [x] 1.1 Change `skatelet routes` to `ip route replace`, and log routine commands at debug level. Verify with a unit test of the recorded commands.
- [x] 1.2 Parse `ip -4 route show` into a present/missing result for each peer. Verify with unit tests for present, missing and wrong-gateway routes.
- [x] 1.3 Write `/var/lib/skate/routes.status` atomically after the route commands. Verify with a unit test that reads the file back.

## 2. Units and setup

- [x] 2.1 Remove `RemainAfterExit=yes` from `skate-routes.service`, add `skate-routes.timer` (`OnCalendar=minutely`), and add the timer to `NodeSpec.units`. Set the service to `start: false`.
- [x] 2.2 In setup, restart an enabled, not-started unit when a restart is requested. Verify with `src/skatelet/admin/tests.rs`: a fresh setup installs and starts the timer, a second run is unchanged, and a peer change restarts the service.

## 3. Report and show the status

- [x] 3.1 Add `SystemInfo.routes` (`RoutesReport`) and read the file in `system info`. Verify with unit tests for missing, unreadable and present files, and for an old JSON without the field.
- [x] 3.2 Add `HostInfo::warnings()` and put warnings in the node message while the status stays Healthy. Verify with unit tests for stale, missing-route, missing-file, fresh and old-skatelet cases.
- [x] 3.3 List healthy nodes with a message in the overview's Needs attention. Verify with a unit test in `src/api/overview.rs`.

## 4. Docs and checks

- [x] 4.1 Describe the timer and the node message in `UPGRADING.md`.
- [x] 4.2 Run `cargo fmt`, `cargo clippy` and `cargo test --lib`, and fix any failures.
