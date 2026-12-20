## Why

Skate's shared OpenResty listener accepts legacy TLS settings and has no explicit HTTPS fallback. Client-supplied forwarding headers can reach applications, and slow connections can occupy workers unnecessarily.

## What Changes

- Check every node before replacing ingress and preserve the templates used by older skatelets.

- Prefer hybrid X25519MLKEM768 key exchange on TLS 1.3 with an OpenSSL 3.5 ingress image. Retain classical TLS compatibility and current certificate authentication.

- **BREAKING** Require TLS 1.2 or 1.3 and a configured SNI name matching the requested host.
- **BREAKING** Replace forwarding metadata at the edge using the immediate peer and the connection scheme. Remove other forwarded headers.
- Suppress version disclosure and bound client and upstream inactivity while retaining the existing WebSocket read timeout.
- Preserve source policies, HTTP redirects, WebSocket upgrade handling and HTTP-01 challenges.

## Capabilities

### New Capabilities
- `ingress-transport` specifies TLS dispatch, forwarding metadata, timeouts and version handling.

## Impact

Skatelet embeds the templates and applies them when routes reconcile. Operators using upstream TLS termination must review forwarding behavior. Trusted proxy configuration, rate limiting, monitoring and listener expansion are out of scope.
