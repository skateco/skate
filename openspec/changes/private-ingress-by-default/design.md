## Context

The ingress controller renders a pair of service files per Ingress. The image supplies templates at startup. Regenerating only the main nginx.conf leaves the old service files in place. The current entrypoint can restore a previous configuration after validation fails.

## Goals / Non-Goals

Protect existing and future routes on every upgraded node. Keep explicit publication possible at cluster and Ingress scope. This change does not add listeners, authenticate users or isolate direct backend ports.

## Decisions

### Resolve policy on the node

Persist the cluster list during node creation and upgrade so reconciliation does not depend on the applying client's local configuration. Distinguish omission from malformed input. Trim annotation entries, validate each CIDR with a typed parser and render only canonical numeric values. Recompute from stored manifests on every policy change.

An operator can deliberately preserve the old public default with this entry under the cluster in the CLI configuration.

```yaml
ingress:
  defaultAllowSourceRanges:
    - "0.0.0.0/0"
    - "::/0"
```

Prefer an annotation on a specific Ingress when only one site needs publication.

```yaml
metadata:
  annotations:
    nginx.ingress.kubernetes.io/whitelist-source-range: "0.0.0.0/0,::/0"
```

An override replaces the entire inherited list. Anyone authorized to write Ingresses can publish one. The cluster setting is a default, not an administrative ceiling.

### Check the peer before redirecting

Generate an HTTP-context NGINX geo variable per distinct canonical list, keyed by the connection address, with denied as the default. Use a generated safe identifier. Check the variable in each application location with an early 403 return before any redirect or proxy. A plain allow/deny block alone runs too late for a rewrite-phase return 301. Keep the dedicated HTTP challenge location isolated. Never use forwarded headers for this decision.

### Migrate complete configurations

Node upgrades install skatelet without replacing the ingress DaemonSet. Embed the templates and activation script in skatelet so upgrades work with the existing 1.0.6 image. Render all service blocks into one staged configuration. Preserve certificate anchors for the image startup hook. Validate the candidate with OpenResty, activate it and verify that the running workers serve the expected generation. Check a digest of the rendered configuration through the existing loopback-only certificate listener. Both HTTP and HTTPS routes belong to the same worker generation. Report any fallback to the old configuration as an upgrade failure.

### Serialize ingress changes separately from database writes

Hold a node-local file lock across rendering and activation. Apply a proposed Ingress in memory and persist it after verification. Persist deletions before activation so an unavailable container cannot undo the deletion. A pending marker lets the routes timer retry from stored state after an interruption. Routine peer reconfiguration warns on deferred activation. Upgrades require verified activation. Delete legacy per-service configuration files only after the new generation is active.

## Risks / Trade-offs

- A proxy or router that translates public traffic to a private peer defeats this default. Document source preservation and recommend filtering at the upstream boundary in that topology.
- Private ranges include other reachable private networks. Operators can narrow the list to their own subnets.
- Existing annotations previously ignored by Skate become effective. Include overrides and affected hosts in migration diagnostics.

## Migration Plan

Warn before upgrading. Set explicit public ranges beforehand if needed. Remove unupgraded nodes from public traffic until each has migrated successfully. Verify private and public routes on each node. A rollback can restore public access, so keep rolled-back or failed nodes out of public rotation until their policy is verified.
