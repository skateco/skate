# configmaps Specification

## Purpose

Lets users deploy Kubernetes ConfigMaps with skate and consume them from pods in the same namespace, through env vars and mounted files, as they would on Kubernetes.

## Requirements

### Requirement: Apply ConfigMaps
`skate apply` SHALL accept `apiVersion: v1, kind: ConfigMap` manifests and store each one on every schedulable node. Re-applying an unchanged ConfigMap SHALL report it unchanged, and applying a changed one SHALL replace it on every node.

#### Scenario: New ConfigMap reaches every node
- **WHEN** a user applies a ConfigMap `app-config` in namespace `web` to a cluster with nodes `n1` and `n2`
- **THEN** both nodes hold `app-config` in `web`, and `skate get configmap -n web` lists it

#### Scenario: Unchanged re-apply
- **WHEN** the same ConfigMap is applied again without changes
- **THEN** the apply reports it unchanged on each node

#### Scenario: ConfigMap missing a namespace or name
- **WHEN** a ConfigMap manifest without `metadata.name` is applied
- **THEN** the apply fails with an error naming the missing field and stores nothing

### Requirement: ConfigMaps apply before workloads
Within a single `skate apply`, ConfigMaps SHALL be applied before Pods, Deployments, DaemonSets and CronJobs, whatever order the manifest lists them in.

#### Scenario: ConfigMap listed after the Deployment that uses it
- **WHEN** a manifest lists a Deployment that mounts ConfigMap `app-config`, followed by `app-config`
- **THEN** the ConfigMap is applied first and the Deployment's pods start with its contents

### Requirement: Pods consume ConfigMaps from their own namespace
A pod SHALL be able to use a ConfigMap of its own namespace through `env[].valueFrom.configMapKeyRef`, `envFrom[].configMapRef` and `volumes[].configMap`, in containers and initContainers. This SHALL hold for directly applied Pods, Deployment and DaemonSet pods, and CronJob runs.

#### Scenario: Env from a ConfigMap
- **WHEN** a Deployment in `web` sets `envFrom: [{configMapRef: {name: app-config}}]` and `app-config` has key `LOG_LEVEL: debug`
- **THEN** its containers have the env var `LOG_LEVEL=debug`

#### Scenario: ConfigMap mounted as files
- **WHEN** a pod mounts a `configMap: {name: app-config}` volume at `/etc/app`
- **THEN** each key of `app-config` is a file under `/etc/app` with that key's value as its content

#### Scenario: CronJob run uses a ConfigMap
- **WHEN** a CronJob's pod template references `app-config` and the job runs
- **THEN** the job's pod gets the ConfigMap's values

### Requirement: ConfigMaps are namespace-isolated
A pod SHALL NOT be able to read a ConfigMap from another namespace. A reference resolves only against ConfigMaps in the pod's namespace.

#### Scenario: Same name in two namespaces
- **WHEN** namespaces `a` and `b` each have a ConfigMap `conf` with different values, and a pod in `a` references `conf`
- **THEN** the pod gets namespace `a`'s values

#### Scenario: Reference to a ConfigMap that exists only in another namespace
- **WHEN** a pod in `a` references `conf`, and only namespace `b` has a `conf`
- **THEN** the pod is treated as referencing a missing ConfigMap

### Requirement: Missing ConfigMaps fail the pod clearly
When a pod references a ConfigMap its node doesn't hold, and the reference isn't `optional: true`, the pod SHALL fail to start with an error naming the ConfigMap and namespace. Optional references to missing ConfigMaps SHALL be ignored.

#### Scenario: Required ConfigMap missing
- **WHEN** a pod in `web` uses `envFrom: [{configMapRef: {name: nope}}]` and no ConfigMap `nope` exists in `web`
- **THEN** applying the pod fails with an error that names ConfigMap `nope` in namespace `web`

#### Scenario: Optional ConfigMap missing
- **WHEN** a pod uses `envFrom: [{configMapRef: {name: nope, optional: true}}]` and `nope` doesn't exist
- **THEN** the pod starts without those env vars

### Requirement: ConfigMap changes don't restart pods
Applying a changed ConfigMap SHALL NOT restart or recreate the pods that use it. Pods created afterwards, including those created by `skate rollout restart`, SHALL get the new values.

#### Scenario: Update then rollout restart
- **WHEN** a user changes `app-config` and then runs `skate rollout restart deployment/app -n web`
- **THEN** the pods running before the restart keep the old values, and the restarted pods get the new values

### Requirement: List, describe and export ConfigMaps
`skate get configmap` (aliases `configmaps`, `cm`) SHALL list ConfigMaps with name, namespace, number of data keys and age, and accept an optional name, `-n` and `-o yaml|json`. With `--neat`, and in `skate get all` exports, ConfigMaps SHALL print in a form that `skate apply` re-applies without changes. `skate describe configmap` SHALL show the data.

#### Scenario: List ConfigMaps
- **WHEN** a user runs `skate get cm -n web`
- **THEN** each ConfigMap in `web` is listed with its number of data keys and age

#### Scenario: Round-trip export
- **WHEN** a user runs `skate get all -o yaml --neat` and applies the output
- **THEN** every ConfigMap reports unchanged

### Requirement: Delete ConfigMaps
`skate delete configmap <name> -n <ns>` SHALL remove the ConfigMap from every node, and `skate delete namespace` SHALL remove the namespace's ConfigMaps. Deleting a ConfigMap SHALL NOT stop the running pods that use it.

#### Scenario: Delete a ConfigMap
- **WHEN** a user deletes `app-config` in `web`
- **THEN** no node holds it, and `skate get cm -n web` doesn't list it

#### Scenario: Delete a namespace
- **WHEN** a user deletes namespace `web`, which has ConfigMaps
- **THEN** its ConfigMaps are gone from every node

### Requirement: ConfigMaps follow cluster membership
`skate create node` SHALL copy the cluster's existing ConfigMaps to the new node before it runs any workload there, and `skate cluster reschedule` SHALL re-apply ConfigMaps to every schedulable node.

#### Scenario: New node joins
- **WHEN** a node is added to a cluster holding ConfigMap `app-config` in `web`
- **THEN** the new node holds `app-config`, and pods scheduled there that use it start
