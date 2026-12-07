# Design

## Context

See proposal.md. Today `GatewaySession::run` (`src/gateway_session.rs`) opens an exec channel running `skatelet gateway-client --id <user>` per request, writes the hello and the request, closes stdin, and reads frames until the channel exits. `gateway-client` reads and rewrites the hello, connects to the socket-activated `skate-gateway@` instance and copies bytes both ways. `serve` (`src/skatelet/gateway.rs:706`) reads the hello, one request (with a `MAX_TOTAL` size limit and a `SESSION_READ_TIMEOUT` of 30 s per read), runs it, sends a `Status` frame and writes one audit record.

## Goals / Non-Goals

**Goals:** one connection per node per command for apply/delete; no change to per-request validation, admission, audit or output.

**Non-Goals:** batching several objects into one request; reusing sessions for the admin (sudo) path, `GetInfo` refreshes, logs or volume transfers; reusing a session across `skate` commands.

## Decisions

**D1. `serve` loops.** After a request's `Status` frame, `serve` reads the next request frame with the same idle limit. A clean EOF or the idle limit before the first byte of a frame ends the session silently (no status, no audit record); a malformed or oversized frame is rejected as today and ends the session. `MAX_TOTAL` applies per request. The hello is read once and its deployer id applies to every request. Requests of the streaming/body kinds (`Logs`, `VolumeImport`, `VolumeSend`, `TransferProbe`) return from the loop after running. Alternative: a new `Batch` request with many manifests. Rejected: the scheduler would have to group objects per node and lose its per-object ordering and results.

**D2. Client: `GatewayConnection`.** A new type wrapping one open `ExecChannel` plus a frame buffer, created on first use and held by the `NodeClient` behind an async mutex. `request(request) -> Result<Collected, GatewayError>` writes the request frame and reads frames until a `Status` (stdin stays open). If writing fails or the channel has already closed before the request is written, it reopens once (new channel + hello) and sends there. If the channel ends after the request was written and before its status, the error is returned and the connection dropped; the next request reopens. Only `gateway_apply` and the two `gateway_remove*` paths use it; everything else keeps `GatewaySession::run`.

**D3. Ending sessions.** `NodeClients` drops the connections when the command ends (closing stdin), so gateways exit promptly rather than at the idle limit.

**D4. Version 2.** `protocol::VERSION` becomes 2; `check_hello` already rejects other versions.

## Risks / Trade-offs

- [One slow request blocks the next on that node] → requests to a node were already sent one at a time; concurrency across nodes (shared-ipvsmon D6) is unaffected since each node has its own connection.
- [A long-lived root gateway process per node during a command] → it lives only while the command runs and holds no state between requests beyond the hello.
- [Gateway idle limit (30 s) shorter than a slow scheduling step] → D2 reopens transparently before sending.

## Migration Plan

Upgrade CLI and all nodes together (`skate upgrade node`), as for any protocol change.
