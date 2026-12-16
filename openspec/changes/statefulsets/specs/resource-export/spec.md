# Spec Delta

## MODIFIED Requirements

### Requirement: Get all lists every user resource kind
`skate get all` SHALL list the stored Deployments, StatefulSets, DaemonSets, CronJobs, Services, Ingresses, Secrets, PersistentVolumeClaims, StorageClasses and ClusterIssuers. It SHALL NOT list Pods or Nodes. Without `-o`, it SHALL print one table per kind that has resources, and skip kinds with none.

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

### Requirement: Apply orders resources by dependency
`skate apply` SHALL schedule the resources it reads in this kind order, whatever order they appear in across files, documents and List items: StorageClasses, PersistentVolumeClaims, Secrets, ClusterIssuers, Services, workloads (Pods, Deployments, StatefulSets, DaemonSets and CronJobs, as one group), Ingresses. Within a kind, and within the workload group, it SHALL keep the input order.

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
