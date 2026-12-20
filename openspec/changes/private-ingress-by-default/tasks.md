## 1. Configuration and validation

- [x] 1.1 Add cluster and annotation parsing, built-in ranges and precedence tests for IPv4 and IPv6, including missing, empty, null and malformed inputs.
- [x] 1.2 Persist the validated cluster setting on node creation and upgrade. Test replacement and removal of a previous override.

## 2. Ingress enforcement

- [x] 2.1 Render source checks for every host and path on both ports, preserving the HTTP-01 handler and existing redirect behavior for allowed peers.
- [x] 2.2 Exercise the generated configuration in OpenResty with allowed and denied peers, forged forwarding headers, redirects on and off, challenge requests and multiple hosts. Assert denied requests never reach a backend.
- [x] 2.3 Embed templates and activation logic in skatelet and verify compatibility with the installed ingress image.

## 3. Upgrade and documentation

- [x] 3.1 Add pre-upgrade diagnostics and reconcile all stored routes with the new templates. Verify activation and report stale or failed reloads.
- [x] 3.2 Test migration from an existing public installation with absent, public and restricted settings, repeated upgrades and failed activation.
- [x] 3.3 Document defaults, explicit publication, source NAT limitations, mixed-version operation and rollback in README.md and UPGRADING.md.
