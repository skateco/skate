# Proposal

## Why

Every object `skate apply` or `skate delete` sends to a node opens a new SSH channel, which starts `skatelet gateway-client`, which connects to the gateway socket, which starts a new `skatelet gateway` process. The gateway's own work for an object is 30-50 ms (measured on the home cluster), but objects arrived about every 0.3-0.5 s per node: the per-request connection and process start-up is now the main per-object cost of an apply.

## What Changes

- A gateway session can carry several requests one after another: after a request's final status frame the gateway reads the next request, until the client closes its input. Each request is still validated, audited and answered with its own status frame exactly as today.
- Requests that keep reading input or stream until stopped (`Logs`, `VolumeImport`, `VolumeSend`, `TransferProbe`) still end their session.
- The CLI keeps one session per node open and reuses it for the apply and delete requests of a command, reopening it when the gateway has closed it.
- **BREAKING**: gateway protocol version 2. The CLI and skatelets must be upgraded together (no fallback).

## Capabilities

### New Capabilities
- `gateway-sessions`: how a deploy client's session with a node's gateway carries requests: how many, in what order, how each is audited and answered, and when the session ends.

### Modified Capabilities
<!-- none -->

## Impact

- skatelet: `src/skatelet/gateway.rs` (`serve` loops over requests), `src/skatelet/protocol.rs` (`VERSION = 2`).
- CLI: `src/gateway_session.rs` (a reusable session), `src/node_client.rs` (apply/delete use it).
- `gateway-client` relay is unchanged: it already copies bytes after the hello.
