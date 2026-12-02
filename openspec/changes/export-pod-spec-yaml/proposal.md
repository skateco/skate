# Proposal

## Why

`skate get pods -o yaml` reconstructs Pods from live Podman data, so its container specs omit fields such as image, command, environment, and mounts. Users need YAML that reflects the running Pod, filled out from the manifest that declared it, and, with `--neat`, the original declared manifest that can be reapplied.

## What Changes

- Make regular YAML and JSON output for Pods include the live Pod specification observed from the runtime, with any field the runtime cannot report filled in from the Pod's original source (a directly applied Pod manifest, or the Deployment, DaemonSet, or CronJob template that created it).
- Make `skate get pods -o yaml|json --neat` return the original declared Pod manifest, including for Pods created from workload templates, in the form `skate apply` accepts.
- Persist directly applied Pod manifests so their original can be found.
- Define behavior when the original manifest cannot be found or no longer matches the running Pod.

## Capabilities

### New Capabilities
- `pod-export`: Export live Pod views and original declared Pod manifests from `skate get pods`.

### Modified Capabilities

## Impact

- Affects the `skate get pods` output path, the skatelet's Pod inspection data sent in `system_info`, standalone Pod manifest persistence in the SQLite resource records, and lookup of stored workload manifests.
- Adds a `skate.io/template-hash` annotation on stored workloads, computed once at apply, and the same value as a label on their Pods, so a Pod can be checked against the stored template that created it. The label is excluded from the Pod hash, so it never restarts Pods.
- Older skatelets keep working: their Pods are shown with fields from the original source only.
- No command syntax changes; the behavior is selected by the existing `--neat` flag.
