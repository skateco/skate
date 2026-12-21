## MODIFIED Requirements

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
