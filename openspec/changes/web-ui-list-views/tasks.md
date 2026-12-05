# Tasks

## 1. Snapshot and events

- [x] 1.1 Keep the refreshed `ClusterState` in the snapshot (design D1) and render the nodes tab and `/api/nodes` from it. Verify with the existing poller and router tests
- [x] 1.2 Add the refresh `watch` channel, `GET /events` sending `event: snapshot` after each refresh, and the shutdown signal that ends event streams (D3, D4). Verify with a test that an event arrives after `poll_once`, that the stream ends on shutdown, and that `/events` without a cookie gets 401

## 2. Page and tabs

- [x] 2.1 Add `htmx-ext-sse` to `package.json` and `build.rs`, and serve it at `/static/sse.min.js` (D6). Verify with a router test of its content type and a clean build
- [x] 2.2 Rework the page: `/?tab=&namespace=`, tab links and a namespace form with `hx-boost`, `sse-connect` on the body and the tab container re-fetching on `sse:snapshot`; drop the 5-second polling (D2, D3). Verify with router tests of the page's links, form options and attributes for a given tab and namespace
- [x] 2.3 Add the Workloads, Networking, Storage and Config fragments at `/fragments/<tab>`, with columns matching `skate get` and an empty-state message (D5). Verify with router tests per tab: the rows for a fixture state, the namespace filter, `skate` hidden by default, and no secret values

## 3. JSON

- [x] 3.1 Add `/api/<kind>?namespace=` for every kind (D5). Verify with router tests for one kind's items and filter, secrets without values, and 401 without a cookie

## 4. Docs and checks

- [x] 4.1 Update the README's Web UI section for the tabs, the namespace filter and the JSON routes. Verify by reading it against the spec
- [x] 4.2 Run `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`), and open the UI against a test cluster to check tab changes, the filter and pushed updates. Verify they pass and note anything the manual check found. Checked read-only against the `home` cluster in a browser: the first refresh and every later one arrived by SSE with no polling; tab links and the namespace form swapped the page and updated the URL without a reload, and the SSE stream kept working after both, with updates keeping the filter; Secrets showed key names only; Ctrl-C with a page open exited in about 100 ms. Nothing else found
