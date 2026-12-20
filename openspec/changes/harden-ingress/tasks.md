## 1. Implementation
- [x] 1.1 Require modern TLS, reject unknown SNI and check HTTPS host consistency.
- [x] 1.2 Replace client forwarding metadata, hide versions and set explicit timeouts.

## 2. Verification
- [x] 2.1 Test rendered configuration and exercise TLS, routing, headers and timeouts in the bundled image.
- [x] 2.2 Verify access controls, redirects, WebSocket headers, HTTP-01 and reload behavior.
- [x] 2.3 Document compatibility changes and run strict validation and Rust tests.

## 3. Hybrid TLS 1.3
- [x] 3.1 Build the OpenSSL 3.5 ingress image for arm64 and amd64 and configure hybrid preference with conventional fallback.
- [x] 3.2 Verify negotiated groups for hybrid-only, mixed and X25519-only offers and rerun the previous image compatibility tests.
- [x] 3.3 Update the image reference and document the separate image rollout and certificate limitations.

## 4. Safe image upgrades
- [x] 4.1 Check node capabilities before replacing ingress and identify incompatible nodes.
- [x] 4.2 Preserve legacy rendering and test mixed clusters, rollback and repair of 1.1.0 templates.
- [x] 4.3 Publish 1.1.1, verify hybrid negotiation on both architectures and document rollout and rollback.
- [x] 4.4 Pin the image by digest. Test rollback by tag and digest.
- [x] 4.5 Test node creation and cluster setup with old and unreachable peers. Document how to recover.
- [x] 4.6 Build the image in CI. Test it and the published image with local copies of the 1.1.0 templates.
- [x] 4.7 Keep the peer address in access logs and remove the empty forwarded address field.
