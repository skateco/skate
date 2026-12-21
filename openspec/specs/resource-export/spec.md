# resource-export Specification

## Purpose


Lets users export a cluster's resources as YAML that `skate apply` accepts again unchanged, for backups, migrations to another cluster, and keeping a cluster's state in git.

## Requirements

### Requirement: Get all lists every user resource kind
`skate get all` SHALL list the stored user Namespaces, Deployments, StatefulSets, DaemonSets, CronJobs, Services, IngressClasses, Ingresses, Secrets, PersistentVolumeClaims, StorageClasses and ClusterIssuers. It SHALL NOT list Pods, Nodes or the system Namespace. A namespace filter SHALL select contents only. Structured exports SHALL warn and omit protected Namespaces without sudo. Without `-o`, print one table per nonempty kind.

#### Scenario: Table output
- **GIVEN** namespace `web` holds a Deployment `api`, a Service `api` and a Secret `db`
- **WHEN** a user runs `skate get all -n web`
- **THEN** the output has a deployments table, a services table and a secrets table, and no pods table

#### Scenario: StatefulSet table
- **GIVEN** namespace `web` holds a StatefulSet `db`
- **WHEN** a user runs `skate get all -n web`
- **THEN** the output has a statefulsets table that lists `db`

#### Scenario: Nothing found
- **WHEN** a user runs `skate get all -n empty` and namespace `empty` holds no resources
- **THEN** the output is `No resources found for namespace empty`

#### Scenario: Safe deploy export
- **WHEN** a deployer runs `skate get all -A -o yaml --neat` with an empty grant-free namespace and a protected one
- **THEN** the empty namespace appears once and the protected Namespace document is omitted with a warning on stderr

#### Scenario: Full backup
- **WHEN** an administrator runs `skate get all -A -o yaml --neat --show-values` with sudo
- **THEN** every user Namespace is included with its user metadata and complete grants, before its contents

### Requirement: All-namespaces scope
`skate get` SHALL accept `-A` / `--all-namespaces`, which lists resources in every namespace except skate's internal `skate` namespace. StorageClasses and ClusterIssuers SHALL be listed with `-A` or with no namespace, even though skate stores them under `skate`. Giving both `-A` and `-n` SHALL be an error.

#### Scenario: Internal resources stay hidden
- **WHEN** a user runs `skate get all -A`
- **THEN** resources from namespaces `web` and `default` are listed, skate's own resources in `skate` are not, and user StorageClasses and ClusterIssuers are listed

#### Scenario: Conflicting flags
- **WHEN** a user runs `skate get all -A -n web`
- **THEN** the command fails with an error and does not connect to the cluster

### Requirement: YAML output is a multi-document stream
`skate get all -o yaml` SHALL print one YAML document per resource, separated by `---`, in the same kind order apply uses (see "Apply orders resources by dependency"). Within a kind, documents SHALL be sorted by namespace, then name. `-o json` SHALL print a `kind: List` object holding the same items.

#### Scenario: Stream ordering
- **WHEN** a user runs `skate get all -A -o yaml`
- **THEN** every Secret document appears before every Deployment document, and the output contains no `kind: List` wrapper

### Requirement: Cleanup is opt-in with --neat
`skate get` SHALL accept `--neat`. Without it, `-o yaml` and `-o json` SHALL print each manifest as skate stored it, as before this change. When `get all` prints yaml or json without `--neat`, it SHALL print a hint on stderr: `hint: this output is the stored record and can't be re-applied as is; add --neat for manifests skate apply accepts`. Table output SHALL be the same with or without `--neat`.

#### Scenario: Raw output by default
- **GIVEN** a user applied a Deployment in `web` with a container env `secretKeyRef: {name: db, key: password}`
- **WHEN** they run `skate get deployment -n web -o yaml`
- **THEN** the output shows the stored record, with `secretKeyRef.name: db.web` and skate's `skate.io/*` labels

#### Scenario: Hint without --neat
- **WHEN** a user runs `skate get all -n web -o yaml`
- **THEN** stderr carries the `--neat` hint and stdout carries only YAML

### Requirement: Exported manifests are as the user applied them
With `--neat`, every manifest `skate get` prints with `-o yaml` or `-o json`, for `get all` and for each single kind except Pods and Nodes, SHALL undo the changes `skate apply` made when storing it. Secret names, and Secret references in container `env` `secretKeyRef`, `envFrom` `secretRef` and `secret` volumes, SHALL lose their `.<namespace>` suffix.

#### Scenario: Secret references are unqualified
- **GIVEN** a user applied a Deployment in `web` with `envFrom: [{secretRef: {name: app-env}}]` and a container env `secretKeyRef: {name: db, key: password}`
- **WHEN** they run `skate get all -n web -o yaml --neat`
- **THEN** the Deployment shows `secretRef.name: app-env` and `secretKeyRef.name: db`, not `app-env.web` or `db.web`

#### Scenario: Secret name is unqualified
- **GIVEN** a user applied Secret `db` in namespace `web`
- **WHEN** they export it with `--neat`
- **THEN** the exported Secret has `metadata.name: db` and `metadata.namespace: web`

#### Scenario: Single-kind output is cleaned too
- **WHEN** a user runs `skate get deployment api -n web -o yaml --neat`
- **THEN** the Secret references in the output are unqualified, as in `get all`

### Requirement: Exported manifests drop skate's metadata
With `--neat`, exported manifests SHALL NOT contain labels or annotations under the `skate.io/` prefix, which is reserved for skate, nor the `io.skate` annotation, `metadata.generation`, or the pod-template namespace and name that skate filled in. Labels and annotations the user set SHALL be kept.

#### Scenario: Skate metadata is removed
- **WHEN** a user exports with `--neat` a Deployment they applied with label `app: api`
- **THEN** the manifest keeps `app: api`, and has no `skate.io/*` labels, no `io.skate` annotation and no `metadata.generation`

### Requirement: Export round-trips through apply
Applying an export taken with `--neat` with `skate apply -f` SHALL recreate the same resources, with Secret references that pass admission. Exporting again afterwards SHALL print the same YAML, apart from redacted Secret values.

#### Scenario: Re-apply an export
- **GIVEN** `skate get all -A -o yaml --neat --show-values > all.yaml`
- **WHEN** a user runs `skate apply -f all.yaml` on the same cluster
- **THEN** every resource applies without admission errors, no workload is changed, and a second export prints the same YAML as `all.yaml`

#### Scenario: Restore to another cluster
- **GIVEN** an export taken with `--neat --show-values` from cluster A
- **WHEN** a user applies it to an empty cluster B
- **THEN** the pods on cluster B start with the Secrets mounted and in their environment, as on cluster A

### Requirement: Secret values are redacted unless requested
By default, `skate get all` SHALL print Secrets with their values redacted, and with `-o yaml` or `-o json` SHALL warn on stderr that the Secrets hold placeholders and are not usable as is. With `--show-values`, it SHALL read the Secret values over the admin credential, asking for the sudo password as `skate get secret --show-values` does, and print them.

#### Scenario: Default export warns
- **WHEN** a user runs `skate get all -A -o yaml --neat` and the cluster holds Secrets
- **THEN** each Secret's values print as `<redacted>`, and stderr says to re-run with `--show-values` for a full export

#### Scenario: Export with values
- **WHEN** a user runs `skate get all -A -o yaml --neat --show-values` and enters the sudo password
- **THEN** each Secret's real values are printed

### Requirement: Apply orders resources by dependency
`skate apply` SHALL schedule the resources it reads in this kind order, whatever order they appear in across files, documents and List items: Namespaces, StorageClasses, PersistentVolumeClaims, Secrets, ClusterIssuers, IngressClasses, Services, workloads (Pods, Deployments, StatefulSets, DaemonSets and CronJobs, as one group), Ingresses. Within a kind, and within the workload group, it SHALL keep the input order.

#### Scenario: Secret after the workload that uses it
- **GIVEN** a file whose first document is a Deployment using `envFrom: [{secretRef: {name: app-env}}]` and whose second document is Secret `app-env`
- **WHEN** a user applies it to a cluster without that Secret
- **THEN** the Secret is applied before the Deployment, and the Deployment's pods start

#### Scenario: Order across files
- **WHEN** a user runs `skate apply -f deploy.yaml -f secret.yaml`
- **THEN** the Secrets in `secret.yaml` are applied before the Deployments in `deploy.yaml`

#### Scenario: PVC after the StatefulSet that mounts it
- **GIVEN** a file whose first document is a StatefulSet that mounts `claimName: shared` and whose second document is PVC `shared` with class `fast`
- **WHEN** a user applies it
- **THEN** PVC `shared` is applied before the StatefulSet, and the StatefulSet's pods mount it with class `fast`

#### Scenario: Namespace follows workload in input
- **WHEN** an administrator applies a workload and a Namespace granting its required host access in that order
- **THEN** the Namespace and its policy are active before the workload is admitted

#### Scenario: Class follows its Ingress in the input
- **WHEN** a manifest contains an Ingress selecting `vpn` followed by the new IngressClass `vpn`
- **THEN** Skate applies the class before resolving the Ingress

### Requirement: Apply accepts List documents
`skate apply -f` SHALL accept a document of `kind: List` and apply each entry of its `items` as a separate resource, so the output of `skate get <kind> -o yaml --neat` can be applied.

#### Scenario: Apply a List
- **WHEN** a user runs `skate get deployment -n web -o yaml --neat > d.yaml` and then `skate apply -f d.yaml`
- **THEN** each Deployment in the List is applied, unchanged
