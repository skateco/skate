# Tasks

## 1. Class resources and storage

- [x] 1.1 Register IngressClass throughout manifest parsing, validation, resource storage and inventory. Test cluster scope, supported controller, missing and malformed CIDRs, canonicalization and dual-stack lists.
- [x] 1.2 Implement admin scheduling, node dispatch and SQLite replication. Test generation and hash changes on range edits, unchanged applies, divergence reporting and convergence on reapply.
- [x] 1.3 Guard deletion in CLI and skatelet under the write lease and local lock. Test both protected names, name, manifest, admission and UI deletes, incomplete state, cross-namespace references, concurrent writes and successful deletion after reassignment. Verify rejected deletes leave no tombstones.
- [x] 1.4 Document the class manifest and custom lifecycle in README.md and parse the example in a test.

## 2. CLI and dependency ordering

- [x] 2.1 Add get and edit support for classes and share effective class selection with Ingress summaries. Update pinned output tests for implicit, explicit and custom classes, default indication and CIDR listings.
- [x] 2.2 Include classes in get all and retain only the policy annotation exception during neat cleanup. Test edit and YAML/JSON export round trips, namespace filtering and omission of internal metadata.
- [x] 2.3 Schedule classes before Ingresses and validate references against successful writes. Test reversed files and List items, invalid or missing classes and failure of a prerequisite on one node.

## 3. Bootstrap and node lifecycle

- [x] 3.1 Seed protected classes on first node provisioning with a complete empty catalogue and support explicit initialization through cluster resource creation. Test exact starting ranges and repeated provisioning and upgrades after editing both classes.
- [x] 3.2 Copy current classes and their generations before dependent Ingresses on join. Test edited defaults, custom classes and divergent or unavailable peers without temporary access from seed values.

- [x] 3.3 Gate policy writes on feature support and preview existing selections before initialization. Test mixed versions, public and unknown stored names.

## 4. Class enforcement and removal of old policy

- [x] 4.1 Replace per-Ingress and setup range resolution with stored class lookup under the ingress lock. Test omitted names, ignored default annotations, unknown or empty references, inert legacy overrides and denial for missing or corrupt stored classes.
- [x] 4.2 Reconcile dependent routes after class writes using verified activation and pending retries. Test staged validation before persistence, identical reapply, failed reload, unreachable peers, node diagnostics, retry and unchanged Ingress generations.
- [x] 4.3 Remove cluster and node default range fields, legacy setup output and migration expectations. Test rejection of the old cluster key, a timer reading stale node settings, setup without range conversion and unchanged metrics validation and activation.
- [x] 4.4 Update README.md, UPGRADING.md and examples for the breaking change. Check that guidance covers narrower legacy overrides, coordinated rollout, verification and rollback without promising conversion.

## 5. Integration checks

- [x] 5.1 Exercise live OpenResty on ports 80 and 443 after narrowing a shared class. Verify peer-based 403 before redirects and proxying, forged headers, omitted families, HTTP-01 and unchanged unrelated routes and metrics.
- [x] 5.2 Run the Rust test suite and a multi-node lifecycle covering bootstrap, apply, edit, join, delete and export/reapply. Verify each node serves the edited policy without reapplying dependent Ingresses.
