# pod-export Specification

## Purpose

Let operators inspect the Pod as it is running and separately retrieve the original manifest that declared it, in machine-readable output from `skate get pods`.

## Requirements

### Requirement: Structured output includes the live Pod specification
When a user requests YAML or JSON for Pods without `--neat`, skate SHALL include the Pod specification observed from the runtime, and SHALL fill any field the runtime does not report from the Pod's original source when that source is available and current. Runtime-observed values SHALL take precedence over source values. Containers SHALL be matched between the two by name.

#### Scenario: Export a running Pod
- **WHEN** a user runs `skate get pods <name> -o yaml`
- **THEN** the output contains the live Pod's container specification, including runtime-observed fields such as image and command

#### Scenario: Fill fields the runtime does not report
- **WHEN** a user runs `skate get pods <name> -o yaml` for a Pod whose original source is available and current
- **THEN** fields not reported by the runtime, such as resource requests or probes, are taken from the original source

#### Scenario: Runtime value differs from the source
- **WHEN** a field is reported by the runtime and also declared in the original source with a different value
- **THEN** the output shows the runtime value

#### Scenario: No source available
- **WHEN** a user runs `skate get pods <name> -o yaml` for a Pod whose original source is unavailable or stale
- **THEN** the output contains only the runtime-observed specification and does not fail

#### Scenario: Node runs an older skatelet
- **WHEN** a Pod runs on a node whose skatelet does not report container configuration
- **THEN** the output contains the Pod's specification from its original source when available, and the command does not fail

#### Scenario: List Pods as YAML
- **WHEN** a user runs `skate get pods -o yaml` and multiple Pods match
- **THEN** the output contains a YAML list of live Pod objects with their available specifications

### Requirement: Neat output returns the original declared Pod manifest
When a user requests YAML or JSON for Pods with `--neat`, skate SHALL return the original declared Pod manifest in the form `skate apply` accepts, without runtime-generated fields, skate-added metadata, or skate-qualified references.

#### Scenario: Export a directly applied Pod
- **WHEN** a user runs `skate get pods <name> -o yaml --neat` for a directly applied Pod
- **THEN** the output is the Pod manifest as the user applied it

#### Scenario: Export a Pod created from a workload
- **WHEN** a user runs `skate get pods <name> -o yaml --neat` for a Pod created from a stored Deployment, DaemonSet, or CronJob
- **THEN** the output is the workload's Pod template represented as a Pod manifest, with `metadata.name` and `metadata.namespace` set to the running Pod's name and namespace, and without runtime-generated fields or skate-added metadata

#### Scenario: Workload template changed since the Pod was created
- **WHEN** a user requests neat output for a workload Pod whose template hash differs from the stored workload's current template hash, or either is missing
- **THEN** skate reports that the original manifest is unavailable

#### Scenario: Workload re-applied without template changes
- **WHEN** a workload is re-applied with an unchanged Pod template, including a change to replicas only
- **THEN** its existing Pods are not restarted and still resolve to the stored template

#### Scenario: Original manifest is unavailable
- **WHEN** a user requests neat output for a Pod whose original declared manifest cannot be found
- **THEN** skate reports that the original manifest is unavailable and does not present the runtime-observed Pod as original
