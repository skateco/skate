# top-command Specification

## Purpose

How `skate top` shows what the cluster's pods and nodes use.

## Requirements

### Requirement: Top pods
`skate top pods` SHALL list each pod's namespace, name, node, CPU in cores and memory, from one request per node, and SHALL take the same `-n`, `-A` and name arguments as `skate get pods`. A pod whose node doesn't report usage SHALL show it as unknown.

#### Scenario: Busy pod
- **WHEN** pod `api-1` in `web` uses a quarter of a core and 64 MiB on node `n1`
- **THEN** `skate top pods -n web` lists `api-1` on `n1` with `0.25` cores and `64Mi`

#### Scenario: Node without usage
- **WHEN** node `n2` runs a skatelet that doesn't report usage
- **THEN** its pods are listed with their usage as unknown, and the command succeeds

### Requirement: Top nodes
`skate top nodes` SHALL list each node's CPU in cores and memory in use, each with its share of the node's capacity.

#### Scenario: Node usage
- **WHEN** node `n1` has 4 CPUs at 50% and uses 2 of 8 GiB
- **THEN** `skate top nodes` lists `n1` with `2.00` cores (50%) and `2Gi` (25%)

### Requirement: Metrics output, never Pods
With `-o json` or `-o yaml`, `skate top pods` SHALL print one `PodMetrics` object per pod, holding its containers' usage, and `skate top nodes` one `NodeMetrics` object per node, in the shape of Kubernetes' `metrics.k8s.io/v1beta1`. They SHALL NOT print Pod or Node objects, and `skate get` SHALL NOT include usage.

#### Scenario: Pod metrics as YAML
- **WHEN** a user runs `skate top pods api-1 -n web -o yaml`
- **THEN** it prints a `PodMetrics` for `api-1` listing each container with its CPU and memory, and no pod spec

#### Scenario: Manifests unchanged
- **WHEN** a user runs `skate get pods -o yaml`
- **THEN** the output holds Pod objects with no usage fields, as before
