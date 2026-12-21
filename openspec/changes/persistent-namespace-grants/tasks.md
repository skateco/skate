# Tasks

## 1. Namespace records

- [x] 1.1 Complete v1 Namespace parsing, validation, fixup and export. Test cluster scope, invalid names, Lists, reserved grants, duplicate keys and round trips through the existing Grants schema.
- [ ] 1.2 Persist cluster-scoped records and expose them in refresh and the catalogue. Test idempotent insert, restart, empty namespaces and separation from contents during deletion.
- [x] 1.3 Add a documented example of a plain and a granted namespace. Parse both in manifest tests and verify the annotation survives neat export.

## 2. Node authorization and admission

- [ ] 2.1 Enforce old and new protection state on the node. Test forged deploy requests, annotation omission, mixed documents, named and manifest deletes, repair, tombstones and audit outcomes.
- [ ] 2.2 Route protected mutations through the existing password sudo session. Add admin reads and expected-copy checks. Test wrong password, stale writes and a single prompt per command.
- [ ] 2.3 Limit deploy refresh and get output to safe metadata and protection status. Test that raw responses, UI, logs and cached state cannot disclose grants.
- [x] 2.4 Compile stored grants into the root-owned file with locked activation and durable recovery. Inject failures around commit and rename, test retry, validate permissions and verify revocation affects subsequent admissions only.
- [ ] 2.5 Update the node access and admission documentation with the privilege boundary. Verify examples for deploy-only first use and sudo revocation against the gateway tests.

## 3. Cluster lifecycle and CLI

- [ ] 3.1 Stage Namespace preparation before dependent resources. Test reversed files and Lists, automatic first use by a Secret, preservation of existing grants, cordoned nodes, dry run and independent work after failure.
- [ ] 3.2 Check membership, versions, revision and activation under the lease. Test offline preflight, interrupted writes, divergent copies, blocked reschedule and explicit admin repair.
- [ ] 3.3 Add get, edit, protected export and get-all ordering. Verify stale edits fail, ordinary exports warn and omit protected documents, and full admin backups restore grants before workloads while retaining IngressClass order.
- [x] 3.4 Guard namespace deletion before cleanup and remove records last. Test partial cleanup, retry, refusal of new writes, system protection and grant-free name reuse. Document deletion versus revocation with working CLI examples.

## 4. Bootstrap and migration

- [ ] 4.1 Seed default and system records, copy the verified inventory before joins accept writes and preserve state on peer updates. Test fresh, joining, inconsistent and reconfigured nodes.
- [ ] 4.2 Version setup and reject legacy policy input. Backfill local records and installed grants once during upgrade. Test invalid legacy state, mixed versions, interruption and upgrade after revocation.
- [x] 4.3 Add automated fixtures for the standalone converter covering context selection, discovery of pods and implicit PVCs, empty and policy-only names, deduplication, malformed input, partial connections and credential exclusion. Verify generated YAML passes the Namespace parser.
- [ ] 4.4 Update the converter help, README and upgrade guide for the released feature. Rehearse inventory review, conflict resolution, removal of local policy, admin apply, verification and rollback on a disposable cluster.

## 5. Integration checks

- [x] 5.1 Run a two-node SSH test from an existing cluster through migration, grant and revocation, subsequent pod admission, node join and namespace deletion. Confirm existing workloads survive adoption and grant changes.
- [x] 5.2 Run `cargo fmt --check`, `cargo test --locked` and `openspec validate persistent-namespace-grants --strict`. Record outcomes and any unavailable integration environment.
