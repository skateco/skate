## Context

The TLS default server selects protocols before OpenResty can choose a named virtual host. Request routing can then select a different host. The TCP peer remains the source of truth for access decisions.

## Goals / Non-Goals

Provide one consistent direct-edge configuration. Preserve certificate automation and source restrictions. Do not infer trust from private addresses or add new listeners for other address families.

## Decisions

Set protocols and TLS 1.2 AEAD ciphers at HTTP scope. Reject unrecognized or missing SNI during the handshake. Check authority again before routing application traffic and return 421 for a mismatched host. Keep HTTP-01 on port 80.

Use OpenResty's headers-more module to clear inbound forwarding metadata in proxied locations. Build upstream headers from connection variables. Keep the 120 second upstream read interval for WebSockets and streaming responses. Use shorter client and connect timeouts.

### Hybrid TLS 1.3

Use OpenResty 1.31.9.1 with the bundled OpenSSL 3.5 library. Configure the hybrid group in a higher-priority OpenSSL group tuple, with X25519, P-256 and P-384 for conventional clients. A client offering hybrid support without the first key share may need a HelloRetryRequest. Certificate issuance and authentication remain unchanged.

Skatelet and the ingress image upgrade separately. The shared template includes a glob for the image-owned group settings. Image 1.0.6 has no matching file and retains conventional TLS. Verify the negotiated group using the new image's bundled OpenSSL client, independently of Debian's system CLI.

## Risks / Trade-offs

Legacy TLS clients and IP-only HTTPS requests stop working. An upstream reverse proxy becomes the visible client, and TLS offload changes the scheme that applications see. Slow clients must send headers promptly and make progress during uploads.

## Migration Plan

Use matching DNS names for SNI and Host. Check proxies and long-running uploads before upgrading. Upgrade one node at a time and verify application access and certificates. Rolling back also restores the previous forwarding behavior.


Publish the 1.1.1 multi-architecture image before distributing the updated cluster manifest. Upgrade skatelet on every node, then refresh cluster resources and verify the negotiated group per node.

## Mixed-version clusters

The CLI checks the advertised `ingress-transport-v1` feature before adding a node to an existing cluster, before installing cluster resources and when planning the managed ingress DaemonSet. This covers locally built binaries and cordoned nodes. Missing information blocks the rollout. An explicit rollback to 1.0.6 remains available.

The image carries the legacy templates from a pinned 1.0.6 image. At startup it atomically installs missing templates or repairs files matching the exact 1.1.0 checksums. Current skatelets embed their templates. Repairing template files does not regenerate an already empty running configuration.

The manifest pins the 1.1.1 image index by digest. The CLI accepts the 1.0.6 tag or its known index digest for rollback. CI builds the image from the checkout and tests it alongside the pinned images. Local fixtures preserve the exact bytes that 1.1.0 wrote.

Access logs record the direct peer in `remote_addr`. The proxy clears incoming forwarding headers before the log phase, so the log omits the empty forwarded address field.
