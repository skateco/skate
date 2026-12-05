# Tasks

## 1. Shared api module

- [x] 1.1 Add `api.rs` with `refreshed_state` (connect, refresh, return the state and any connection errors) and move `Get::refreshed_state` and `Get::get_resource_objects` onto it. Verify that the existing `get` tests pass
- [x] 1.2 Add `NodeSummary` and `node_summaries(&ClusterState)`, and build `NodeListItem` from it. Verify with unit tests for a healthy, a cordoned and an info-less node, and that the table columns are unchanged

## 2. skate ui

- [x] 2.1 Add the `ui` subcommand (`--port`, `--refresh-interval`, `--open`) and a server bound to 127.0.0.1 with the token, cookie, host, origin and header rules of design D4. Verify with router tests for each rule
- [x] 2.2 Add the page shell, the nodes fragment and `/api/nodes`, with handlebars templates, a stylesheet and vendored htmx. Verify with router tests that the fragment escapes node names and that JSON matches the snapshot
- [x] 2.3 Add the background poller that keeps the last snapshot and the last error. Verify with a test using the mock SSH manager
- [x] 2.4 Document `skate ui` in the README
- [x] 2.5 Refresh per node in the UI: a node whose system info fails shows as Unhealthy with the error while the others refresh, and nodes not refreshed lose their cached figures. Verify with a poller test where one of two nodes fails
- [x] 2.6 Take htmx from npm: `package.json` and its lockfile, `build.rs` copying the embedded files into the gitignored `src/ui/static/` (running `npm ci` when needed), `nodejs` in devenv, and npm installs before the sind `cross` build and Lima builds. Verify that a build with no `node_modules` fetches the files and that a second build compiles nothing

## 3. Checks

- [x] 3.1 Run `cargo fmt --check`, `cargo clippy` and `cargo test`, and verify they pass
