# Proposal

## Why

Every Ingress currently displays `external`, even when it only accepts LAN traffic. Operators need to see which policy a site uses and change shared source ranges without updating each node's configuration.

## What Changes

- Store cluster-scoped `networking.k8s.io/v1` IngressClasses on every node. Allow operators to apply, get, edit and delete custom classes when unused.
- Seed editable `internal` and `external` classes. Protect both from deletion and preserve edits across provisioning. Use `internal` whenever an Ingress omits `spec.ingressClassName`.
- Show the effective class in Ingress listings and the allowed CIDRs in class listings. Reconcile dependent routes when a class changes.
- **BREAKING** Remove `ingress.defaultAllowSourceRanges` and the per-Ingress `nginx.ingress.kubernetes.io/whitelist-source-range` override without migration or fallback. Only the selected class controls application source access. Leave metrics configuration separate.

## Capabilities

### New Capabilities

- `ingress-classes` covers class lifecycle, replication, selection, enforcement and visibility.

### Modified Capabilities

- `resource-export` includes classes in cluster exports, preserves their policy annotation and applies classes before Ingresses.

## Impact

Changes the CLI, resource catalogue, scheduler, node provisioning, skatelet storage and ingress rendering, documentation and tests. The class policy supersedes the source selection and migration rules in the unarchived `private-ingress-by-default` change. Operators must review existing routes because removing a narrower override can broaden access.

**BREAKING** Stored class names now control access. A previously ignored `external` can publish a route. Preview stored selections before initialization, block unsupported peers and prevent reseeding edited policies. Initialize on first node provisioning or explicit cluster resource creation.
