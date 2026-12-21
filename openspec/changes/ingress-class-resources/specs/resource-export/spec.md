# Spec Delta

## MODIFIED Requirements

### Requirement: Get all lists every user resource kind
`skate get all` SHALL list the stored Deployments, StatefulSets, DaemonSets, CronJobs, Services, IngressClasses, Ingresses, Secrets, PersistentVolumeClaims, StorageClasses and ClusterIssuers. It SHALL NOT list Pods or Nodes. Without `-o`, it SHALL print one table per kind that has resources, and skip kinds with none.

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

### Requirement: All-namespaces scope
`skate get` SHALL accept `-A` / `--all-namespaces`, which lists resources in every namespace except skate's internal `skate` namespace. StorageClasses, IngressClasses and ClusterIssuers SHALL be listed with `-A` or with no namespace, even though skate stores them under `skate`. Giving both `-A` and `-n` SHALL be an error.

#### Scenario: Internal resources stay hidden
- **WHEN** a user runs `skate get all -A`
- **THEN** resources from namespaces `web` and `default` are listed, skate's own resources in `skate` are not, and user StorageClasses, IngressClasses and ClusterIssuers are listed

#### Scenario: Conflicting flags
- **WHEN** a user runs `skate get all -A -n web`
- **THEN** the command fails with an error and does not connect to the cluster

#### Scenario: Class scope
- **WHEN** an operator lists all resources with no namespace or with `-A`
- **THEN** the output includes protected and custom IngressClasses once each and a namespace-specific listing excludes them

### Requirement: Exported manifests drop skate's metadata
With `--neat`, exported manifests SHALL NOT contain labels or annotations under the `skate.io/` prefix, except for `skate.io/allow-source-ranges` on IngressClass, nor the `io.skate` annotation, `metadata.generation`, or the pod-template namespace and name that skate filled in. Labels and annotations the user set SHALL be kept.

#### Scenario: Skate metadata is removed
- **WHEN** a user exports with `--neat` a Deployment they applied with label `app: api`
- **THEN** the manifest keeps `app: api`, and has no `skate.io/*` labels, no `io.skate` annotation and no `metadata.generation`

#### Scenario: Preserve class policy
- **WHEN** an operator exports an IngressClass with `--neat` as YAML or JSON
- **THEN** the class retains its source ranges and controller, omits the internal storage namespace and can be reapplied unchanged

### Requirement: Apply orders resources by dependency
`skate apply` SHALL schedule the resources it reads in this kind order, whatever order they appear in across files, documents and List items: StorageClasses, PersistentVolumeClaims, Secrets, ClusterIssuers, IngressClasses, Services, workloads (Pods, Deployments, StatefulSets, DaemonSets and CronJobs, as one group), Ingresses. Within a kind, and within the workload group, it SHALL keep the input order.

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

#### Scenario: Class follows its Ingress in the input
- **WHEN** a manifest contains an Ingress selecting `vpn` followed by the new IngressClass `vpn`
- **THEN** Skate applies the class before resolving the Ingress
