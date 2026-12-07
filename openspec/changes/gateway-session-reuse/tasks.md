# Tasks

## 1. Gateway serves several requests per session (D1, D4)

- [x] 1.1 `serve` handles requests in a loop after the hello: per-request validation, audit and `Status` as today; clean EOF or idle before a frame ends the session without status/audit; streaming/body requests end it. Verify: gateway tests "two applies, two statuses, two audit records", "rejected request then a good one", "EOF between requests ends quietly", "logs ends the session".
- [x] 1.2 `protocol::VERSION = 2`. Verify: hello test rejects version 1 with both versions named.

## 2. CLI reuses a session per node (D2, D3)

- [x] 2.1 `GatewayConnection` in `src/gateway_session.rs`: lazily opened, sends a request and reads to its `Status` with stdin left open; reopens once if the channel is gone before the request is written; reports (doesn't resend) a failure after writing. Verify: unit tests with `MockTransport` for "two requests, one channel", "closed before send → reopened", "closed mid-request → error, next request reopens".
- [x] 2.2 `NodeClient` holds one `GatewayConnection` (async mutex) and uses it for apply and deploy-path deletes; connections are closed when `NodeClients` is dropped. Verify: node_client test that two applies open one channel.

## 3. End-to-end

- [ ] 3.1 Upgrade home with CLI + skatelet from the same commit; re-run `hack/loadtest run home`; compare apply-per-deployment and gateway connections per node with the previous run.
