# Proposal

## Why

Skate is only usable through the CLI. Developers who deploy to a skate cluster want to see
what is running, on which node, and how healthy the nodes are, without remembering which
`skate get` flags to combine. A UI is planned in phases (read-only views first, then
everyday actions, then admin tools). Every phase needs two things that don't exist yet: a
place in the code that returns cluster data as typed values instead of printing it, and a
local web server to show it.

## What Changes

- A new `api` module returns typed views of the cluster. It owns the "connect to every node
  and refresh the state" step that `skate get` repeated in two places, and a
  `NodeSummary` per node (status, cordon state, pod count, CPU, memory and disk).
- `skate get node` builds its table from `NodeSummary`. Its output doesn't change.
- A new `skate ui` command serves a web UI from the skate binary on `127.0.0.1`. It prints
  a URL with a token generated for that run, and optionally opens it in the browser. The page is a shell
  built with server-rendered HTML and htmx: a header with the cluster name and a nodes
  table that refreshes itself. It also serves the same data as JSON at `/api/nodes`.
- The server polls the cluster on an interval (`--refresh-interval`, default 15 seconds)
  over the user's existing SSH credentials, and pages read the last snapshot, so opening
  more tabs doesn't add SSH load. A node that fails to report shows as Unhealthy with the
  error while the other nodes still refresh; `skate get` keeps its strict refresh.

## Capabilities

### New Capabilities

- `web-ui`: serving a local web UI for a skate cluster from the `skate` binary, and keeping
  it safe to run on a developer's machine.

### Modified Capabilities

(none)

## Impact

- Client: a new `api.rs`, `ui.rs` and `ui/` templates and static files, `get.rs` and
  `get/node.rs` (use the api module), `skate.rs` (the `ui` subcommand).
- Dependencies: `axum` for the HTTP server (`hyper` and `tower` are already in the tree).
  htmx 2.0.11 (0BSD) comes from npm (`package.json`); `build.rs` copies it into the
  gitignored `src/ui/static/` and it is embedded in the binary. Building skate now needs
  Node.js and npm; running it doesn't.
- No change to the skatelet, the gateway protocol or the nodes.
