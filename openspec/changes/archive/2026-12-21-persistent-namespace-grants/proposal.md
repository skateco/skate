# Persist namespaces and manage admission grants with sudo

## Why

Skate infers namespaces from their contents, so an empty namespace has no durable identity. Today, adding a peer or upgrading a node can replace its admission grants with a stale copy from an administrator's laptop.

## What Changes

- Store a cluster-scoped `v1/Namespace` on every node, including empty namespaces. Create a grant-free record automatically on first use and keep it until explicit deletion. Bootstrap `default` and the protected `skate` namespace.
- Support Namespace apply, get, edit and export. Store the existing grant map for each namespace in its `admission.skate.io/grants` annotation. Keep full grants off the deploy path.
- Require the existing password-authenticated admin path for grant creation, replacement, revocation and deletion of a granted namespace. Revoking grants leaves workloads in place. Namespace deletion still removes contents.
- Check every configured node before changing grants. Report partial updates, allow explicit repair and copy verified namespaces to joining nodes before admitting workloads.
- **BREAKING** Replace local `clusters[].policy` as a source of policy. Preserve installed grants on upgrade. Use the standalone migration script with `--discover` to prepare a reviewed inventory including namespaces without grants, then apply it with the upgraded CLI. No migration subcommand is needed.
- Leave ingress source ranges, deploy key management and workload isolation rules unchanged.

## Capabilities

### New Capabilities

- `namespaces` — Durable records, first use, CLI lifecycle, replication and migration from resource-derived namespaces.

### Modified Capabilities

- `workload-admission` — Derive node-local privileges from validated Namespace grants and protect admin-only changes.
- `node-provisioning` — Bootstrap and preserve stored grants through setup, upgrades, joins and peer changes.
- `namespace-deletion` — Protect grants during deletion and remove the record after successful cleanup.
- `resource-export` — Export namespaces safely and apply them before their contents.
- `apply-execution` — Skip dependent writes when namespace preparation fails while continuing unrelated work.
- `object-consistency` — Require administrator resolution of inconsistent grants instead of selecting the newest divergent copy.

## Impact

Changes touch manifest parsing, scheduling, node storage, the gateway and admin SSH paths, admission, setup, CLI output and upgrade documentation. The standalone Python converter uses ruamel.yaml and the pre-upgrade Skate CLI for discovery. The cluster gains no new service. Existing deploy-only workflows can still create workloads in new namespaces without sudo.
