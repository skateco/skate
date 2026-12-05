# Design

## Context

`skate get` connects to every node (`SshManager::cluster_connect`), runs
`skatelet system info` on each, and reconciles the results into a `ClusterState`
(`Refresh::refreshed_state`). Listers turn that state into `Tabled` rows that are printed.
None of this returns data a UI can use without going through stdout.

The UI plan (developers with deploy keys first, a local web UI, htmx, shipped in the main
binary) needs a shared, typed layer and a server. This change is phase 0: both of those,
with one real view (nodes) to prove the path end to end.

## Goals / Non-Goals

**Goals:**
- One function that produces a refreshed `ClusterState`, used by `skate get` and the UI.
- A typed node summary that the CLI table and the UI both render.
- A local server that is safe by default on a shared machine.

**Non-Goals:**
- Views other than nodes, logs, and any action that changes the cluster (later phases).
- Admin credentials or the sudo prompt in the browser.
- Remote access to the UI, or a login system.

## Decisions

### D1: `api` is a crate-internal module, not a published library API

`api` is `pub(crate)`. Its functions take the same dependency traits as the commands
(`RefreshDeps`), so tests reuse the existing mocks. Making it public would expose
`ClusterState`, `Config` and the deps traits as a stable interface before the UI has shown
what it needs. It can be widened later.

### D2: Poll in the background, serve the last snapshot

`skate ui` refreshes the cluster on an interval in the command's own task and stores the
result (a snapshot or the last error) behind a lock. Requests only read the snapshot.
This keeps SSH load at one refresh per interval however many tabs are open, and keeps
request latency independent of node latency. The page re-fetches its fragment every
5 seconds, which only reads memory.

The poller runs beside the server in the same task (`tokio::select!`), so the generic
deps type doesn't need to be `Send + 'static`.

### D3: Server-rendered HTML with handlebars and htmx

Fragments are rendered with `handlebars`, which skate already depends on and which
escapes HTML by default. htmx swaps fragments into the page. The templates, a small
stylesheet and `htmx.min.js` are compiled into the binary with `include_str!`, so the
binary still needs nothing at runtime.

Frontend dependencies come from npm. `package.json` pins `htmx.org`, and `build.rs`
copies the files the UI embeds from `node_modules` into `src/ui/static/`, which is
gitignored. It runs `npm ci` first when `node_modules` is missing, and writes only files
whose contents changed so a build doesn't mark itself dirty. Building skate therefore
needs Node.js and npm; CI runners have them, and `devenv` adds `nodejs`. Cross builds run
`build.rs` in a container without npm, so `hack/sind-skatelet-install.sh` (which uses
`cross` off x86) and `hack/lima-build` (whose VM has no npm) install `node_modules` on the
host first. `hack/clusterplz` doesn't yet: its `cross` path needs `npm ci` run by hand.
Client-side code the UI adds later is written in TypeScript and built by the same step.

Alternative: a single-page app built with Vite. Rejected: pages stay server-rendered, so
the frontend build stays a copy step plus, later, a TypeScript compile.

### D4: Local-only, token-gated access

- The server binds to `127.0.0.1` only, on `--port` (default 0, an OS-assigned port).
- Each run generates a random token (two UUIDv4s, 244 random bits) and prints
  `http://127.0.0.1:<port>/?token=<token>`. The first request with a valid token sets an
  `HttpOnly`, `SameSite=Strict` cookie and redirects to `/` so the token leaves the address
  bar. Every other request needs the cookie, or gets 401.
- Requests whose `Host` isn't `127.0.0.1:<port>` or `localhost:<port>` get 403, which
  blocks DNS-rebinding pages from reading the UI through the user's browser.
- Requests other than GET and HEAD must carry an `Origin` matching the server, ready for
  the action endpoints of phase 2.
- Responses set `Content-Security-Policy: default-src 'self'`, `X-Frame-Options: DENY`,
  `Referrer-Policy: no-referrer` and `Cache-Control: no-store`.

### D5: Deploy credentials only

The UI refreshes with `cluster_connect`, the deploy path `skate get` uses. Secret values
stay redacted. Nothing in this change asks for the sudo password.

## Risks / Trade-offs

- A slow or unreachable node delays every refresh. The page shows the time of the last
  good snapshot and the last error, so a stale view is visible.
- One failing node must not blank the view. The UI's refresh (`api::refreshed_state_per_node`)
  marks a node whose system info fails as Unhealthy with the error, and drops cached host
  info for any node not refreshed this time so old figures never pass as current. The CLI
  keeps its strict refresh, where any node failure fails the command.
- `axum` adds compile time. It reuses `hyper` and `tower`, which are already built for
  `reqwest`.
