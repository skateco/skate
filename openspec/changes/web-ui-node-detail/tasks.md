# Tasks

## 1. Skatelet and CLI data

- [x] 1.1 Add `GetNodeDetails {}` to the gateway protocol, allowed for the deploy user, and have the skatelet answer with `NodeDetails` (load average, uptime, kernel) (D1). Report SSDs as `ssd` (D3). Verify with protocol tests that the request round-trips and unknown fields are still rejected, and a gateway test that the deploy user may send it
- [x] 1.2 Parse `PRETTY_NAME` (falling back to `NAME`) into `HostInfo.os_name` in `gateway_host_info` (D2). Verify with a unit test of `OsRelease` and the existing `info_uses_get_info_and_host_facts` test
- [x] 1.3 Add `get_node_details()` to the node client, and fetch it in `refreshed_state_per_node` in parallel with the system info, returning `node_details` in `Refreshed`; a rejected or failed request leaves that node without details and doesn't fail the refresh (D1). Verify with tests using the SSH mocks: details arrive for a current node, an old gateway's rejection yields none, and `Refresh::refreshed_state` sends no `GetNodeDetails`

## 2. Node detail

- [x] 2.1 Keep `node_details` in the UI's `Snapshot`. Add `api::NodeDetail` and `node_detail()` with `skatelet_outdated` and the node's pods in every namespace (D4). Verify with unit tests for a current node, an old-skatelet node, a node without system info, an unknown node, and that `NodeSummary` is unchanged
- [x] 2.2 Add the page and fragment routes, the view model with formatted figures, `node.hbs`, and the link from each name in the Nodes table (D5). Verify with router tests:
  - the card shows the facts, the status chip and Cordon or Uncordon
  - the pods on the node are listed and linked
  - the old-skatelet hint appears only when it applies
  - an unknown node says it doesn't exist
  - the sidebar marks Nodes, and node names in links are escaped

## 3. Docs and checks

- [x] 3.1 Update the README's Web UI section for the node page. Verify by reading it against the spec
- [x] 3.2 Run `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test` (inside `devenv shell` with `SQLX_OFFLINE=1`) and `npm run lint`, then check in a browser against `home`, read-only, in light and dark and at 375px. Its nodes run the old skatelet, so check that their pages show the facts already collected and the upgrade hint. Note what the check found. Upgrading `home`'s skatelets to see the new facts needs the user's go-ahead. Checked on 2026-12-06 against `home`, read-only. fmt, tests (666) and `npm run lint` pass; clippy's warnings are all in older code. In the browser:
  - node `slim`'s page showed Ubuntu 24.04.5 LTS, x86_64, internal IP, the i5-6500T with 4 CPUs at 2.7 GHz, memory, swap, the root disk as SSD, skatelet 1.1.0 and podman 4.9.3, then its 6 pods including skate's own
  - its skatelet 1.1.0 rejects `GetNodeDetails`, so load, uptime and kernel showed as unknown with the upgrade hint, and refreshes kept arriving every 5s
  - OVS showed as unknown: `ovs-vsctl --version` gave nothing on that node
  - light, dark and 375px render as intended
  - not checked: a node with the new skatelet, which needs `home` upgraded; tests cover that path

## Workflow follow-up

- Open the PR from `feat/web-ui-node-detail` against `main`.
- Archive the change once it has merged.
