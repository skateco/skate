<div align="center">
  <h1 align="center">Skate</h1>

  <p align="center">Mini-paas for deploying kubernetes manifests.</p>
  <p align="center">Simpler, daemonless & small resource footprint.</p>

Docs -> [skateco.github.io](https://skateco.github.io)
</div>

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![](https://img.shields.io/github/v/release/skateco/skate)](https://github.com/skateco/skate/releases)
[![Discord](https://img.shields.io/discord/1388748939884236902)](https://discord.gg/Tg3hZeZVFb)


- Service discovery - DNS based service discovery.
- Multi-host network - Designed to run on several nodes.
- Kubernetes manifests - Deploy using the same syntax you use in your day job, without the burden of running k8s yourself.
- Small resource footprint - Skate is written in rust, runs no daemon of it’s own and uses minimal resources.
- Https by default - Ingress resources get LetsEncrypt TLS by default.

Born out of the frustration of having to learn yet another deployment configuration file syntax.

Skate runs as a CLI on your machine and talks to a small binary on each host over ssh.

Leverages [podman kube play](https://docs.podman.io/en/latest/markdown/podman-kube-play.1.html) to run pod manifests.

Supported server linux distros: 

- Ubuntu 24.04 (x86_64, aarch64)
- Fedora 42,43 (x86_64, aarch64)
- Fedora CoreOS stable (x86_64, aarch64)

  You need to first rebase using the ostree image ghcr.io/skateco/fcos-skate:

  ```
  sudo rpm-ostree rebase --reboot ostree-unverified-registry:ghcr.io/skateco/fcos-skate
  ```

Supported client os: macOs (aarch64), Linux (x86_64, aarch64)

You can deploy:

- Pods
- Deployments
- StatefulSets
- DaemonSets
- CronJobs
- Ingress
- Secrets
- ConfigMaps
- Services (ClusterIP and NodePort)

An nginx ingress runs on port 80 and 443 on all nodes.
Lets-encrypt provides the certificates.

### Ingress source ranges

Application routes on ports 80 and 443 accept loopback, RFC 1918 IPv4 and IPv6 unique
local sources by default. The ranges are `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`,
`192.168.0.0/16`, `::1/128` and `fc00::/7`. Other clients receive HTTP 403 before
a redirect or proxy request. HTTP-01 challenges on port 80 remain available for
certificate validation.

Each Ingress selects one cluster-wide IngressClass. Omitting
`spec.ingressClassName` always selects `internal`. The two built-in classes start
with the private ranges above for `internal` and all IPv4 and IPv6 addresses
for `external`. Both are editable and neither can be deleted. A class name
alone does not guarantee its current ranges.

To publish a site with the initial public policy, set this in the Ingress.

```yaml
spec:
  ingressClassName: external
  # rules ...
```

For VPN-only sites, apply [this example](examples/ingress-class.yaml) and
set `spec.ingressClassName: vpn` on each Ingress that uses it.

```sh
skate apply -f examples/ingress-class.yaml
skate get ingressclass
skate get ingress
skate edit ingressclass vpn
```

Classes live on every node. Admin credentials are required to write them.
The `skate.io/allow-source-ranges` annotation on a class must contain one
or more comma-separated CIDRs. Omitted address families are denied.
Only `spec.controller: skate.io/ingress` is supported. A class edit updates
every dependent site without a node upgrade. Editing `internal` also affects
every Ingress that omits its class. The Kubernetes default-class annotation
has no effect. Anyone who can apply an Ingress can select a public class.

Run `skate delete ingressclass vpn` after removing or reassigning all its
references across namespaces. All nodes must be reachable and support
classes for policy changes. If copies of a class disagree, new Ingresses
selecting it are blocked until you reapply the intended class. When the proxy
is stopped, the node saves a valid class edit and reports pending activation.
The routes timer retries after the proxy starts. Previous access can persist
until verification succeeds. After an incomplete write or delete, keep affected
nodes out of traffic, repair them and repeat the command. Verify each node
before restoring traffic. See the [upgrade notes](UPGRADING.md#ingress-classes)
for existing installations.

Skate checks the TCP peer address and ignores forwarding headers for this decision.
A router or proxy that translates public traffic to a private source can make all
its clients appear private. Preserve source addresses or enforce restrictions at
that upstream boundary. Direct connections to NodePorts or host ports are outside
this policy.

### Ingress metrics

Track request rates, HTTP errors, bandwidth and latency for each site in
Grafana. Metrics are off by default.

#### Enable metrics

1. Leave metrics off while you [upgrade every skatelet](UPGRADING.md#ingress-image-120-and-optional-prometheus-metrics).
   Then run `skate create cluster-resources` to install ingress image 1.2.0.
2. Copy the `ingress.metrics` block from the [example](examples/prometheus/ingress-metrics.yaml)
   into your cluster configuration. Replace the example address with the source
   address each node sees when Prometheus connects. Use `/32` for one IPv4
   address or `/128` for one IPv6 address.
3. Run `skate upgrade node <name>` on each node.
4. From the Prometheus host or pod, run `curl -fsS http://NODE:9145/metrics`.
   Replace `NODE` with each node's address. Check that a client outside
   `allowSourceRanges` gets HTTP 403 on the same address.

The endpoint uses plain HTTP. Keep it on a trusted network. If NAT gives
several clients the same source address, use a firewall to restrict access
before NAT. Skate checks the direct source IP against the metrics access list.
It ignores forwarded headers. The list determines whether Skate listens
on IPv4, IPv6 or both. To change port 9145, set `ingress.metrics.port`
to a free port other than 80, 443 or 8999.

#### Connect Prometheus and Grafana

1. Uncomment the `skate-ingress` job in the [Prometheus example](examples/prometheus/prometheus.yaml).
   Set the address, port and node label for each node. Scrape each node
   directly because each node keeps its own counters.
2. Reload Prometheus. Run `up{job="skate-ingress"}` in Prometheus.
   Each node should return `1`. If a node returns `0`, check its target
   address and repeat the curl test from Prometheus.
3. In Grafana, set the Prometheus data source's scrape interval to match
   Prometheus. The example uses `30s`.
4. Go to **Dashboards → New → Import** and upload the
   [dashboard JSON](examples/prometheus/ingress-dashboard.json).
   Open the dashboard and select your data source in the **Prometheus** menu.
   Filter by node, namespace, Ingress or host. Only the node filter affects
   scrape health.

#### Read the metrics

| Metric | What it measures |
| --- | --- |
| `skate_ingress_requests_total` | Completed requests by final HTTP status, including redirects and denials |
| `skate_ingress_request_bytes_total` | Bytes received, including HTTP headers |
| `skate_ingress_response_bytes_total` | Bytes sent, including HTTP headers |
| `skate_ingress_request_duration_seconds` | Total time per request, in seconds |
| `skate_ingress_upstream_duration_seconds` | Time spent waiting for upstream responses, summed across attempts per request, in seconds |

Each metric includes the namespace, Ingress name and configured host.
Both duration metrics are histograms. Requests without an upstream time
have no upstream sample. Skate excludes scrapes, certificate challenges,
internal probes and requests to unknown hosts.

Counters update about once a second. Restarting ingress resets the counters
and clears entries for deleted sites. Prometheus keeps the history.
Each node reserves 16 MiB for metrics. In a test, 100 sites with one local
response status each used 336 KiB. Proxied requests use more memory.
Check `nginx_metric_errors_total` for collection errors.

#### Disable metrics

Remove the scrape job and set `ingress.metrics.enabled` to `false`.
Run `skate upgrade node <name>` on each node. Before you install an older
skatelet or ingress image, check that the metrics port is closed on every node.

### Website traffic

Use the [GoAccess example](examples/goaccess/README.md) to see popular URLs,
referring sites and estimated daily visitors across nodes. It reads ingress
logs from journald. Check the example's access requirements before installing it.

### Ingress transport

HTTPS requires TLS 1.2 or 1.3 and a configured DNS name sent using Server Name
Indication (SNI). OpenResty rejects missing or unknown names during the handshake.
TLS 1.2 requires ECDHE with AES-GCM or ChaCha20-Poly1305.
A request for a different host on that connection receives HTTP 421. Clients
connecting to a specific node should still use the site's DNS name in the URL.

Follow the [upgrade order](UPGRADING.md#upgrade-ingress-and-verify-hybrid-tls-13) before replacing the ingress image. Upgrade every skatelet first.

With ingress image 1.1.1 or later, TLS 1.3 prefers `X25519MLKEM768`. It combines
X25519 and ML-KEM-768 for key exchange when the client supports both. Clients
without hybrid support can still negotiate conventional ECDHE. TLS 1.2 and
conventional TLS 1.3 sessions do not gain post-quantum protection. Certificate
signatures and the backend connection are unchanged. Where a load balancer
terminates TLS, its configuration determines the public connection's protection.

Skate treats ingress as the public edge. It discards incoming `Forwarded`,
`X-Forwarded-*` and `X-Real-IP` headers before proxying. It sets `X-Real-IP` and
`X-Forwarded-For` to the immediate peer and supplies `X-Forwarded-Proto`,
`X-Forwarded-Host` and `X-Forwarded-Port` from the connection scheme, normalized
host and listener port. A proxy in front of Skate becomes the visible client.

Clients have 10 seconds to send request headers. Body reads, client writes,
idle keepalive and writes to the backend have 30-second timeouts. Upstream
connections have 5 seconds to connect and 120 seconds between reads, including
WebSocket traffic. The read and write limits apply between operations, so an
active transfer can run longer. OpenResty omits its version from responses.

## Getting Started

See the [quickstart](https://skateco.github.io/docs/getting-started/) for a guide on how to get started.

Upgrading from v0.5.x? v1.0.0 needs the cluster recreated; see [UPGRADING.md](./UPGRADING.md).

Or leeroy jenkins it:

```shell
curl -sL https://raw.githubusercontent.com/skateco/skate/refs/heads/main/hack/install-skate.sh | bash
```

To install a specific release, including a prerelease, set `VERSION` to its GitHub tag:

```shell
curl -sL https://raw.githubusercontent.com/skateco/skate/refs/heads/main/hack/install-skate.sh \
  | VERSION=v1.2.0-rc.1 bash
```

Without `VERSION`, the installer uses the latest stable release. The skatelet installer
(`hack/install-skatelet.sh`) accepts the same `VERSION` selection.

### Upgrading nodes

`skate create node` and `skate upgrade node <name>` install the skatelet from the GitHub release whose tag matches
the running `skate` (shown by `skate --version`), prereleases included. A `v1.2.0-rc.1`
skate installs the `v1.2.0-rc.1` skatelet. If that release, or its skatelet asset for the
node's platform, isn't published, the command fails and installs nothing; it never falls
back to another release. A skate built from an untagged commit has no matching release.

To install a skatelet you built yourself instead, for any skate version, pass it with
`--skatelet-binary`. It must be built for the node's platform:

```shell
skate upgrade node node-1 --skatelet-binary ./target/x86_64-unknown-linux-gnu/release/skatelet
```

Upgrade the nodes whenever you upgrade `skate`: a `skate` and a skatelet from different
versions may not understand each other, and then commands that read the cluster fail on
that node until it's upgraded. Commands ask each node only for what they use: `skate get
pods` reads pods and not Secrets, and applying a Deployment skips Ingresses and Secrets.
`skate get all` and `skate ui` read everything.

### Draining a node

`skate cordon <node>` stops new pods (other than DaemonSets') landing on a node; `skate drain <node>` also empties
it. It cordons the node, then reschedules every Deployment, CronJob and bare pod with a pod
on it, as reapplying each would: Deployments follow their strategy, and pods with
`skate-movable` volumes move with them. DaemonSet pods stay, as in Kubernetes: DaemonSets
run on cordoned nodes, so a drained node keeps its DNS and ingress.

Before changing anything it shows the plan, volume moves with their estimated time
included, and asks to confirm (`-y` doesn't ask; `--dry-run` only prints the plan):

```
Draining node-1 will:
  - pod web/dpl-api-0 removed from node-1
  + pod web/dpl-api-0 on node-2
  ⇄ pod web/app moves: PersistentVolumeClaim web/data (120.0 MiB used) from node-1 to node-2, about 3s
  ✖ pod web/pg stays on node-1: can't place pod pg.web: its PersistentVolumeClaim web/pgdata lives on node node-1, which is cordoned
  = daemonset skate/coredns keeps its pod on node-1
Pods marked ✖ keep running on the node; --force stops them.
```

A pod that can't leave the node, such as one mounting a `skate-local` PVC that lives there,
keeps running: everything else is drained, and the command fails naming it. `--force`
stops such pods instead, leaving their volumes on the node. They don't come back when the
node is uncordoned: reapply them, or `skate rollout restart` their workload.

Uncordoning doesn't move anything back: replicas stay where the drain put them. `skate
cluster reschedule --rebalance` spreads each Deployment's replicas evenly again. A node runs
at most `ceil(replicas / nodes)` of them, and replicas over that move to nodes under it,
following the Deployment's strategy. Replicas that mount PVCs stay with their volumes.

### Built on
- Podman
- Openresty
- Coredns
- LVS
- Keepalived
- Systemd

### StatefulSets

A StatefulSet gives each pod a stable identity. Pod `n` of StatefulSet `db` in namespace
`web` has:

- the skate pod name `sts-db-<n>` (`skate get pods`, `skate logs pod/sts-db-<n>`)
- the hostname `db-<n>`, except with `hostNetwork: true`, where the pod has the node's hostname
- the DNS name `db-<n>.db.web.pod.cluster.skate`
- its own PVC for each entry in `volumeClaimTemplates`, named `<template>-db-<n>`

`db.web.pod.cluster.skate` returns the addresses of all pods of `db`. A pod's names resolve
only when its containers are healthy. When skate creates a pod again, the pod keeps its
name, hostname and PVCs. Each PVC has its own home node, so pod `db-1` follows its own
volume. A claim that the pod template mounts directly is shared as in a Deployment: one
PVC, one volume for each pod, one home node.

Skate keeps the PVCs of a StatefulSet when it scales down and when you delete it. A pod
that comes back mounts its old PVC. To remove the data, run `skate delete pvc`.

With the default `podManagementPolicy: OrderedReady`, skate keeps the pods in order:

- It creates pod `n` only when pod `n-1` is ready. A pod is ready when it runs and each
  container runs and is healthy. A container without a health check is ready when it runs.
  Podman runs `livenessProbe` and `startupProbe` as health checks. It ignores
  `readinessProbe`.
- If a pod is not ready after 5 minutes, the apply fails and skate does not create the
  pods above it. The next apply waits for that pod again.
- Scale-down removes pods from the highest ordinal down, one at a time.
- `updateStrategy: RollingUpdate` (the default) replaces changed pods from the highest
  ordinal down. Each replacement must be ready before skate replaces the next pod.
  `rollingUpdate.partition: <p>` keeps the pods below `p` as they are.
- `updateStrategy: OnDelete` does not replace a changed pod that runs. It creates missing
  pods, and replaces pods that stopped or whose node is cordoned.

`podManagementPolicy: Parallel` turns the ordering and the readiness wait off.

`skate rollout restart statefulset/<name>` replaces the pods as a rolling update does.
`skate drain` moves the pods without the ordering, so a pod that cannot leave the node
does not hold back the others. A pod that moves with a `skate-movable` volume also moves
without the ordering.

While skate waits for a pod, it holds the cluster's write lease. Another `skate apply`
or the web UI waits up to 2 minutes for the lease, then fails.

Skate rejects `ordinals.start` other than `0`. It uses the StatefulSet's name in the
hostname and DNS name, not `serviceName`, and it has no headless Services. It ignores
`minReadySeconds`. It prints a warning for
`persistentVolumeClaimRetentionPolicy: Delete` and keeps the PVCs.

```shell
skate get sts -n web
skate describe statefulset db -n web
skate delete statefulset db -n web
```

### ConfigMaps

ConfigMaps are copied to every node. A pod can use the ConfigMaps of its own namespace
through `envFrom.configMapRef`, `env.valueFrom.configMapKeyRef` and `configMap` volumes.
A pod that references a ConfigMap that doesn't exist fails to start, unless the reference
is `optional: true`.

As in Kubernetes, changing a ConfigMap doesn't restart the pods that use it, and they keep
the values they started with. Re-applying the Deployment doesn't pick up the change
either, since the Deployment itself hasn't changed. To roll out new values, run:

```shell
skate rollout restart deployment/<name> -n <namespace>
```

`binaryData` isn't supported, and a ConfigMap's data is limited to 1 MiB. See
[hack/test-configmap.yaml](./hack/test-configmap.yaml) for an example.

### Cluster DNS

Pods find Services and other pods by name:

- `<service>.<namespace>.svc.cluster.skate`
- `<app>.<namespace>.pod.cluster.skate`, for the pods of a Deployment, StatefulSet or DaemonSet
- `<app>-<n>.<app>.<namespace>.pod.cluster.skate`, for pod `n` of a StatefulSet

Each node runs coredns on the address `169.254.53.53`, on the dummy interface `skate-dns`.
`skate-dns.timer` adds the interface and the address again every 10 seconds if they are
missing. The kernel must have the `dummy` module.
Podman gives each new container this address as its nameserver. coredns answers the
cluster names for all nodes. It sends other names to the resolvers in the node's
`/etc/resolv.conf`. Short names such as `<service>.<namespace>` do not resolve.

Podman adds the nameservers in a pod's `dnsConfig.nameservers` after `169.254.53.53`. If
the node has a host firewall, allow UDP and TCP port 53 from the pod subnet to
`169.254.53.53`.

Know these limits:

- The pods on a node have no other resolver. If coredns stops on the node, its pods
  cannot resolve names.
- The setting is in `/etc/containers/containers.conf`, so it applies to all podman
  containers on the node, also to containers that skate does not manage.
- coredns cannot start if another process listens on port 53 of all addresses. Then the
  node also loses `cluster.skate` names on the host.
- coredns reads the upstream resolvers when it starts. If the host's `/etc/resolv.conf`
  changes, restart coredns. A host with systemd-resolved always names `127.0.0.53`, so
  there this does not apply.

### Service virtual IPs

Each Service gets one virtual IP from `10.30.0.0/16`. The IP is the same on every node, and
`<name>.<namespace>.svc.cluster.skate` resolves to it. Pods, the node and host-network pods,
such as the ingress, can connect to it. The node balances the connections over the Service's
pods on all nodes.

- If you omit `spec.clusterIP`, skate gives the Service an IP from a hash of its namespace
  and name. If another Service has that IP, skate gives the lowest free IP.
- A re-apply keeps the IP. A Service that has its preferred IP gets the same IP when you
  delete it and apply it again, unless another Service took the IP.
- You can set `spec.clusterIP`. Skate refuses an IP outside `10.30.0.0/16`, the reserved
  addresses `10.30.0.0`, `10.30.0.1` and `10.30.255.255`, and an IP that another Service has.
- An IP is free again when its Service is deleted from every node.
- `skate get services` shows the IP in the `CLUSTERIP` column.
- A Service can select a `hostNetwork` pod. The pod's backend address is the address that other
  nodes use to reach its node (`peer_host`, else `host`), and the port is the `targetPort` on
  that node. Two such pods on one node cannot use the same port.
- Each node makes all of `10.30.0.0/16` local, with a route in the `local` table on `lo`. A
  connection to an address in the range that is not a Service virtual IP goes to the node
  itself, for example to the ingress on port 80.
- Each node keeps the nftables table `ip skate-services`. The table masquerades connections from
  the node, and connections from a pod to a pod on the same node. The Service's pods see an
  address of a node, not the address of the client pod.
- The table `arp skate-services` drops ARP requests for `10.30.0.0/16`, so that no node answers
  for another node's virtual IPs.
- The tables use the mark bits `0x8000` and `0x10000`. Do not use these bits in other firewall
  rules.

### NodePort Services

A Service with `type: NodePort` is reachable from outside the cluster. Each node accepts TCP
connections on the node port, on each of its IPv4 addresses, and sends them to the
Service's pods on any node.

```yaml
apiVersion: v1
kind: Service
metadata:
  name: postgres
  namespace: data
spec:
  type: NodePort
  selector:
    app.kubernetes.io/name: postgres
  ports:
  - port: 5432
    nodePort: 30432 # optional
```

- The node port is in the range `30000-32767`, and is the same on every node.
- If you omit `nodePort`, skate gives the lowest free port. A re-apply keeps that port.
- Skate refuses a node port that another Service uses.
- Node ports support only TCP. Skate refuses `type: LoadBalancer` and `type: ExternalName`.
- The pods see the address of the node that got the connection, not the client address.
- `skate get services` shows node ports as `5432:30432/TCP`.

Each node keeps the nftables table `ip skate-nodeports`. The table marks node-port traffic
with the bit `0x4000` and the bits below it, and masquerades it. Do not use these mark bits
in other firewall rules. If the node has a host firewall, such as ufw, open `30000-32767/tcp`.
A host process that listens on a node port does not get the traffic for that port.

See [hack/test-service.yaml](./hack/test-service.yaml) for an example.

### Supported manifest attributes

For pods (which affects deployments, daemonsets and cronjobs), see [podman kube play's documentation](https://docs.podman.io/en/latest/markdown/podman-kube-play.1.html#podman-kube-play-support)

For other resources, I'll add some documentation soon.
Check [./hack/](./hack/) for examples of what's been tested.

## Workload isolation

Skate runs pods with rootful podman, but each pod gets its own user namespace by
default (`podman kube play --userns=auto`). Root inside a container maps to an
unprivileged host UID taken from the `containers` user's range in `/etc/subuid` and
`/etc/subgid`, and no two pods share a range. `skate create node` creates the
`containers` user and allocates that range (1,000,000 IDs, above every existing entry).

### Host privileges need a grant

Each node checks every pod against an admission policy before it starts it. A pod that
asks for a host privilege its namespace isn't granted is rejected, and the error names
the missing grant and the policy file.

A pod runs in the host user namespace (`--userns=host`, container root is host root)
only when it is admitted and asks for at least one of:

- `securityContext.privileged: true` on any container
- `hostNetwork`, `hostPID` or `hostIPC`
- `hostUsers: true`
- a `hostPath` mounted read-write (including `DirectoryOrCreate`/`FileOrCreate`)

Everything else, including a pod whose only host privilege is a read-only `hostPath`,
runs with `--userns=auto`. Capabilities, sysctls and seccomp/AppArmor/SELinux overrides
need grants too, but don't by themselves give host identity. Skate never uses `:U` or
idmapped mounts, so mounting a host path never changes the ownership of host files.

### The policy

Each node compiles its stored Namespace grants into the root-owned
`/etc/skate/policy.yaml`. The shipped policy gives `skate` the host access its
infrastructure needs. Other namespaces start without host privileges. The
`skate` and `defaults` names do not accept custom grants. To move grants from
the old `clusters[].policy` config key, follow the
[upgrade guide](./UPGRADING.md#persistent-namespace-grants). It uses the
converter `hack/migrate-access-policy.py`.

A deploy credential can create an empty namespace with a plain Namespace manifest,
or create it on first use by applying a resource in that namespace. Skate stores
the Namespace on every configured node, including cordoned nodes. For example, on
a cluster where `web` has yet to be created, a deployer can run:

```shell
skate apply -f - <<'YAML'
apiVersion: v1
kind: Secret
metadata:
  name: app-settings
  namespace: web
stringData:
  mode: demo
YAML
skate get namespace web
```

To grant host access, apply a Namespace with an `admission.skate.io/grants`
annotation. Skate uses your admin SSH credential and prompts for your sudo password.
The [Namespace examples](./examples/namespaces.yaml) include a plain namespace
and a granted namespace. All configured nodes must be reachable and confirm the
policy before dependent workloads can be placed.

To revoke all of a namespace's grants, apply its full Namespace manifest with the
annotation removed. Preserve any labels and annotations you still want. For a
`monitoring` namespace with no other metadata, run:

```shell
skate apply -f - <<'YAML'
apiVersion: v1
kind: Namespace
metadata:
  name: monitoring
YAML
```

Revocation requires sudo and affects subsequent pod admissions. Running pods retain
their access until they stop. To delete the contents and the Namespace record, run
`skate delete namespace monitoring`. Deleting a protected Namespace requires sudo,
and deleting any Namespace requires every configured node to be reachable. If cleanup
fails, retry deletion to finish it. A recreated Namespace starts without grants.

The compiled policy uses the format below.

<!-- policy-example: tested by src/admission/tests.rs -->
```yaml
version: 1
defaults: {}
namespaces:
  skate:
    hostNetwork: true
    hostPath:
      - prefix: /var/lib/skate/dns
      - prefix: /etc/resolv.conf
        readOnly: true
      - prefix: /var/lib/skate/ingress
  # node-exporter style monitoring: reads /proc, keeps its own user namespace
  monitoring:
    hostPath:
      - prefix: /proc
        readOnly: true
  # writes backups to the host, so runs as host root
  backup:
    hostPath:
      - prefix: /srv/backups
```

Other grants: `privileged`, `hostPID`, `hostIPC`, `hostUsers`, `capabilities` (eg
`[NET_ADMIN]`), `sysctls` (eg `[net.core.somaxconn]`), `seccompUnconfined`,
`appArmorUnconfined`, `seLinuxOptions` and `unmaskedProcMount`. A `hostPath` grant
covers every path under its `prefix`. Use `readOnly: true` to allow only read-only
mounts. Podman annotations (`io.podman.annotations.*` and similar) are always rejected.

### Breaking change: existing data

Under `--userns=auto`, container root can't write files owned by host root. Named
volumes podman creates for a pod are owned by that pod's mapped UID and work, but data
written by older skate versions, and root-owned host paths, isn't writable by isolated
pods. Existing clusters must be recreated; there is no in-place migration.

### Minimum versions

Nodes need podman 4.9.3 or newer and Linux kernel 6.8 or newer (the tested Ubuntu 24.04
baseline). `skate create node` checks the kernel and any installed podman before it
changes anything on the node; a podman it installs itself is checked right after. Either
check fails with the installed and minimum versions.


## Persistent volumes

Skate tracks volumes as `PersistentVolumeClaim` (PVC) resources. Apply one like any
other manifest:

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: db-data
  namespace: web
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 1Gi   # informational, not enforced
```

A pod mounts it with `persistentVolumeClaim: {claimName: db-data}`. A `claimName` with
no PVC in the applied files or the cluster gets an *implicit* PVC of the same name in
the pod's namespace, so manifests from before PVCs keep working.

### Storage classes

The built-in class `skate-local` is the default. A PVC without `storageClassName` uses
the StorageClass annotated `storageclass.kubernetes.io/is-default-class: "true"` if
there is one, and `skate-local` otherwise. StorageClasses are cluster-wide, so applying
one takes the admin path (it asks for the sudo password). A PVC's class can't change
after it's created.

The built-in class `skate-movable` lets a pod's volumes follow it to another node (see
[Moving volumes](#moving-volumes)). A StorageClass with `provisioner: skate-movable`
tunes it:

```yaml
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: rebalancing
provisioner: skate-movable
parameters:
  moveMargin: "120"     # points another node must win by; default 200
  compression: zstd     # zstd (default) or none
  allowMove: "true"     # "false" places volumes exactly like skate-local
```

Every other class places volumes like `skate-local`.

### Placement

A `skate-local` volume lives on one node, its *home node*. The first pod that mounts
the PVC is scheduled normally, and the node it lands on becomes the home node. Every
later pod that mounts the PVC, including a pod recreated after an edit and every
replica of a Deployment, is created on the home node only. If the home node is
cordoned, unreachable or gone, the pod isn't created anywhere, the pod that's already
running is left alone, and `skate apply` fails naming the PVC and the node.

### Moving volumes

A pod whose PVCs are all `skate-movable` is placed by score whenever it's created or
recreated (an edit, a crash, `skate cluster reschedule`, a cordon, a `nodeSelector`
change, or a node added with `skate create node`). Every node that can take the pod is
scored as usual, plus a `VolumeLocality` score: 100 for the home node, and for any other
node 100 minus one point per 6 seconds the volumes would take to move there (the PVCs'
requested sizes over the rate of the last move between the two nodes; before a move
was measured, the slower of the two nodes' probed rates, or a cautious 2 MiB/s). The pod moves only if the best node beats the home
node by more than the class's `moveMargin`. The other scores rank nodes by pod count and
free resources, so one extra pod can swing them by up to 200 points; the default margin
of 200 means a pod moves only when its home node can't take it (cordoned, unhealthy, or
excluded by the pod's `nodeSelector`). Lower the margin to let pods rebalance.

A move:

1. stops the pod on the home node, so nothing writes to the volume,
2. streams each volume, compressed, directly from the home node to the target over SSH
   (the data never passes through the machine running `skate`),
3. imports it into a new volume on the target, owned by the same UID block,
4. starts the pod on the target, and
5. makes the target the PVC's home node, and marks the old node's copy *stale*.

A CronJob mounting `skate-movable` PVCs is placed the same way. Its move suspends it on
the home node (stopping an active run), copies the volumes, removes it from the old node
and creates it on the target; a failed copy resumes it on the home node. A PVC that both
a pod and a CronJob mount, or two of either, doesn't move.

The pod is down for the whole transfer, so a move of a large volume over a slow link
takes a while. `skate apply --dry-run` and `skate cluster reschedule --dry-run` list each
planned move with the volume size and the estimated time, and change nothing. Moves run
one at a time, after everything else in the apply. A failed move doesn't stop the
others: the pod starts on its home node again and the PVC keeps its home node. A
transfer that breaks off leaves no volume on the target; a copy that arrived but whose pod
then failed to start stays there unused, and the next move to that node replaces it.
Running the command again retries only the moves that didn't complete.

`skate create node` probes how fast the new node sends to another node (32 MiB of
random data, over the same path a move takes), and `skate upgrade node` probes the
node again if its rate is over a week old. `skate cluster probe-transfer [--node NAME]`
probes on demand, eg after rewiring the network. Each node gets one rate, measured
against the fastest other node so far, saved in the cluster config; a move between two
nodes is estimated at the slower of their rates, since a node's own link (Wi-Fi, a USB
dongle) is usually the bottleneck. A failed probe only prints a warning. The probe also
checks early that the nodes can reach each other.

Before each probe, skate prints which node it's probing and against which node. During
`skate create node` and `skate upgrade node` the transfer is given 10 seconds: if it
hasn't finished by then it's abandoned with a warning suggesting
`skate cluster probe-transfer --node NAME` at another time, the node keeps its previous
rate (or none), and the command still succeeds. `skate cluster probe-transfer` has no time
limit. Pass `--skip-transfer-probe` to `skate create node` or `skate upgrade node` to skip
the probe entirely.

Nodes must reach each other over SSH on their `peer_host` and `peer_port`; if the home
node can't reach the target, the move fails up front and the pod stays where it is.
`peer_port` defaults to the node's `port` (or 22). Set it with
`skate create node --peer-port` when `skate` reaches a node on a different port than
other nodes do, eg through NAT, port forwarding or a bastion. The home node signs in
to the target as the deploy user with the cluster's deploy key, through the `skate` you're
running: the home node relays the login's challenge back over its connection to `skate`,
which signs it once, so the key never leaves your machine (it can be in a key file or
your ssh-agent) and no node's `authorized_keys` changes. `skate` can't tell which node
that one login is really for: it trusts the home node to use it for the target it named.
A pod's volumes can't move while another pod
mounts the same PVC (eg the other replicas of a Deployment); then it stays on its home
node, or fails if the home node can't take it.

If the home node is unreachable or gone, the pod isn't created anywhere, as with
`skate-local`: a move needs the home node to send the data.

### Ownership

Each PVC gets its own 1024-ID UID/GID block, chosen once, from a region of
`/etc/subuid` and `/etc/subgid` that skate reserves on every node as
`skate-pinned:<base>:<size>`. The region is the same on every node; `skate create node`
or `skate upgrade node` picks it, above every node's existing entries, the first time
and records it as `pinned_id_region` in the cluster config. Node setup fails, naming the
entry, if an existing entry overlaps it.

A pod that mounts a PVC runs with
`--userns=auto:uidmapping=0:<base>:1024,gidmapping=0:<base>:1024`, so it always gets the
same host IDs and can keep writing the files earlier pods wrote, however many other pods
start and stop in between. Pods granted host identity keep `--userns=host`, and pods
without PVCs keep plain `--userns=auto`. A pod runs in one UID block, so the PVCs one
pod mounts share it: a new PVC mounted with PVCs that already have a block takes their
block. A pod that mounts existing PVCs with different blocks is refused, naming them.

Each node checks that a pod's `skate.io/uid-base` label is a block inside its
`skate-pinned` region before playing it, so a manifest sent to a node directly can't map
container root onto another host account.

### Volumes

Each PVC is backed by its own podman volume, `skate-<namespace>_<claim>`, so the same
claim name in two namespaces never shares data. Each Deployment replica gets its own,
`skate-<namespace>_<claim>_<replica>`. A StatefulSet's claim templates make one PVC for
each pod (see StatefulSets). Volumes carry the labels `skate.io/namespace`,
`skate.io/claim` and `skate.io/uid-base`. A pod can only mount volumes of its own
namespace.

A CronJob's claims are PVCs too: every run mounts `skate-<namespace>_<claim>` in the
PVC's UID block, and the CronJob runs on the PVC's home node (or moves with
`skate-movable` volumes, like a pod). A PVC a CronJob mounts can't be deleted, even
between runs.

Claims in DaemonSets aren't PVCs, since a DaemonSet runs on every node and a PVC lives on
one: they mount a plain podman volume named after the `claimName`, with plain
`--userns=auto`, and `skate apply` prints a warning for each.

### Suspending a CronJob

`spec.suspend: true` stops a CronJob's timer and keeps its record; applying it again
without it resumes the schedule. Unlike Kubernetes, which lets a running job finish,
suspending also stops an active run, so its volumes are left still.

### Commands

```shell
skate get pvc [-n <namespace>] [<name>]       # class, home node, UID base, size, implicit
skate describe pvc -n <namespace> <name>      # the same, and the pods that mount it
skate delete pvc -n <namespace> <name>
skate delete stale-copy -n <namespace> <name> --node <node>
```

`skate get pvc` and `skate describe pvc` list a PVC's stale copies, the volumes a move
left on its old node, with their node and age. They're kept until you remove them with
`skate delete stale-copy`, which deletes the volumes from that node only.

Deleting a pod or a Deployment, or scaling a Deployment down, never deletes volumes;
scaling back up reuses the replicas' volumes. `skate delete pvc` removes the PVC's
record on every node and its volumes on its home node and every node with a stale copy.
It's refused while a pod mounts the PVC, naming the pod, and while the home node or a
node with a stale copy is unreachable. Deleting a namespace
deletes its PVCs and their volumes.

## Web UI

`skate ui` serves a web UI for the current cluster from the skate binary itself. It uses
the same config and deploy credentials as the other commands, and runs nothing new on the
nodes.

```shell
skate ui            # prints a link to open
skate ui --open     # also opens it in your browser
```

The UI is served on `127.0.0.1` only, on a free port unless you pass `--port`. The printed
link carries a token that changes on every run; anyone with the link can see the cluster,
so don't share it. The UI refreshes the cluster every 5 seconds (`--refresh-interval`),
and each refresh connects to every node over SSH, as `skate get` does.

The UI opens on an overview of the cluster: CPU, memory and disk use summed across the
nodes, counts of nodes, pods by status and workloads, and a list of what needs attention:
unhealthy nodes, a failed refresh, and pods that have failed or stopped (other than a
CronJob's finished runs), each linking to its page.

Each kind has its own page, reached from the sidebar's groups: Cluster (Overview, Nodes), Workloads
(Deployments, StatefulSets, DaemonSets, CronJobs, Pods), Network (Services, Ingresses), Storage (PVCs)
and Config (ConfigMaps, and Secrets by name and key, never their values). Each shows the
same columns as `skate get`, with statuses as coloured chips. A namespace filter in the
header applies to every page (on the overview, to the pod and workload counts); like `skate get`, it hides skate's own `skate` namespace
unless you choose it. The page and namespace are in the address (`/workloads/pods?namespace=web`),
so a view can be reloaded or bookmarked; links to the old `/?tab=` addresses redirect.
Open pages update after each refresh without reloading. On a narrow screen the sidebar
opens from the menu button.

Pods show the CPU (in cores) and memory they use, from the latest refresh: as columns on
the Pods page and in the pods of a workload or node, with a workload's total, and in a
pod's card. A node whose skatelet is older than this shows them as unknown.

Each list has a search box that filters it by name, and its column headers sort it; both
are kept in the address, so they survive updates and reloads.

Each node on the Nodes page opens its own page: its status, Cordon or Uncordon, its OS,
kernel, CPU, memory, swap, disk, load average, uptime and versions, and the pods running on
it. Load average, uptime and kernel are asked for only by the UI's refresh, never by CLI
commands or actions; a node whose skatelet is older than this shows them as unknown until
it's upgraded.

Each name in a list opens its detail page: a card with its fields, labels and actions, then
the parts of its kind from its manifest (containers and volumes, a Service's ports, an
Ingress's rules, or a ConfigMap's key names), for a workload or PVC the pods behind it and
the node each runs on, and its manifest as applied (as `skate get -o yaml --neat` prints
it), closed until you open it. Secrets have no detail page. Pods, Deployments, StatefulSets, DaemonSets and CronJobs
also show their logs live, like `skate logs -f`, with the node each line came from: pause
to read, start from more history, or download what's arrived. Leaving the page ends the
stream on the nodes; up to 8 streams can be open at once. The header shows when a page
has lost its connection to `skate ui`.

The cluster name in the header is a menu of every cluster in your skate config: choosing
one switches the running UI, and every open page, to it. Running log streams stay on the
cluster they started on. It doesn't change your config or the CLI's current context.

The UI can also make everyday changes, each the same as its CLI command:

- **Cordon** or **Uncordon** a node, from the Nodes page (`skate cordon`/`uncordon`).
- **Drain** a node (`skate drain`). The confirm step shows the plan, and a force option
  stops pods that can't leave the node.
- **Restart** a Deployment, StatefulSet or DaemonSet (`skate rollout restart`).
- **Run now** a CronJob (`skate create job --from cronjob/<name>`). It starts the run
  and doesn't wait for it to finish.
- **Delete** a Deployment, StatefulSet, DaemonSet, CronJob, Service, Ingress, ConfigMap or PVC
  (`skate delete`). As with the CLI, a PVC that a pod mounts isn't deleted.

Every action asks you to confirm it first, in a dialog naming the cluster; a delete also needs the
object's name typed. An action runs on the cluster its confirm step named, and is refused
if the UI has switched cluster since. One action runs at a time, and closing the page
doesn't stop one that has started. A restart's scheduler output prints in the terminal
running `skate ui`.

Each list is also available as JSON at `/api/<kind>` (`nodes`, `pods`, `deployments`,
`statefulsets`, `daemonsets`, `cronjobs`, `services`, `ingresses`, `pvcs`, `secrets`, `configmaps`), with
an optional `?namespace=`, and the overview's figures at `/api/overview`.

Building skate from source needs Node.js and npm: the UI's frontend dependencies come from
npm, and the build copies them into the binary (`npm ci` runs on its own if
`node_modules` is missing). The build also compiles the UI's TypeScript (`src/ui/ts/`) and
SCSS (`src/ui/scss/`) with `npm run build`; `npm run lint` checks the SCSS. The built
binary doesn't need any of them.

## Resource usage

`skate top` shows what pods and nodes use, like `kubectl top`:

```shell
skate top pods -A        # each pod's node, CPU in cores and memory
skate top pods -n web api-1 -o yaml
skate top nodes          # each node's CPU and memory, and its share of the node
```

`top pods` takes the same `-n`, `-A` and name as `skate get pods`, and asks each node for
its containers' usage (one `podman stats`). With `-o json` or `-o yaml` it prints
`PodMetrics` (`metrics.k8s.io/v1beta1`) with each container's usage, and `top nodes`
prints `NodeMetrics`; neither prints Pods, and `skate get` never shows usage.

## Running a command in a pod

`skate exec` runs a command in a pod's container, like `kubectl exec`:

```shell
skate exec -n web api-1 -- ls -la /data
skate exec -it deployment/api -- sh     # an interactive shell in the first running pod
skate exec -i -c sidecar api-1 -- sh -c 'cat > /tmp/in' < local-file
```

The target is a pod, or `deployment/`, `statefulset/` or `daemonset/` and a name. The
container is `-c`, else the container that the `kubectl.kubernetes.io/default-container`
annotation names in the pod's applied manifest (the Pod, or its workload's pod
template), else the pod's first container. `-i` passes stdin, and `-t` runs the command
on a terminal. `-t` needs `-i` and a terminal as stdin; otherwise skate ignores it, as
kubectl does. Without a terminal, stdout and stderr stay separate. Skate exits with the
command's exit status, or 128 plus the signal number if a signal ended the command.

Podman runs pods as root, so `skate exec` connects with the admin credential and runs
`sudo podman exec` on the pod's node. It needs the sudo password, as admin operations do.

## Exporting resources

`skate get all` lists user Namespaces, StorageClasses, PVCs, Secrets, ClusterIssuers,
IngressClasses, Services, Deployments, StatefulSets, DaemonSets, CronJobs and Ingresses.
With `-o yaml` it prints one document per resource, in the order apply needs them.

```shell
skate get all -A                                         # a table per kind, every namespace
skate get all -n web -o yaml                             # the stored records
skate get all -A -o yaml --neat --show-values > all.yaml # a full backup; asks for the sudo password
skate apply -f all.yaml                                  # restore it, here or on another cluster
```

By default, `-o yaml` and `-o json` print what skate stored, which `apply` changed:
Secret names and references in the `<name>.<namespace>` form, `skate.io/*` labels and
annotations, and `metadata.generation`. That output can't be applied again as is, and
`get all` says so on stderr. `--neat`, on `get all` and on each kind, prints the
manifests as you applied them instead (`skate.io/` is reserved for skate, so all of it
is removed), and `skate apply -f` accepts them again. It has no effect on nodes or
tables.

Pods work differently, since skate stores the workload, not each of its pods:

```shell
skate get pods -n web -o yaml                  # each pod as it runs
skate get pod dpl-api-0 -n web -o yaml --neat # the manifest it was declared with
```

Without `--neat`, a pod's image, command, args and working directory come from the
container runtime. Everything else is filled in from the pod's source: the Pod you
applied, or the template of the Deployment, StatefulSet, DaemonSet or CronJob that created it. With
`--neat`, skate prints that source as a Pod named after the running one, without
skate's additions. It fails for a pod whose source can't be found or no longer matches
it, for example one left over from an older Deployment template, or one created before
this skate version recorded template hashes, and never prints the running pod in its
place.

Without `--show-values`, Secrets print as `<redacted>` and stderr says so. `apply`
refuses a Secret holding `<redacted>` values, so it never overwrites real ones.
Structured exports with deploy credentials omit protected Namespace documents and warn
on stderr. Use `--show-values` for a backup that includes their grants along with
Secret values. Back up volume data separately.

`skate apply` also reads the `kind: List` that `skate get <kind> -o yaml --neat`
prints. It applies Namespaces first, then StorageClasses, PVCs, Secrets,
ClusterIssuers, IngressClasses, Services, workloads and Ingresses, regardless
of their input order.

## Editing resources

`skate edit` opens one stored resource in `$KUBE_EDITOR`, `$EDITOR` or `vi`, and applies
it when you save, as `skate apply` would.

```shell
skate edit deployment api -n web
skate edit secret/db -n web       # asks for the sudo password
```

The editor shows the manifest as you applied it, without skate's additions. A Secret
shows its real values, base64-encoded in `data`, read over the admin credential. If you
save without changes, nothing is applied. If the file does not parse or the apply fails,
the editor opens again with the error at the top. The edit file has mode `0600` and is
removed at the end.

## Developing

### Mac

Native:

Install the targets:

```shell
rustup target add x86_64-unknown-linux-gnu
rustup target add aarch64-unknown-linux-gnu
````

Install the cross toolchains:

```shell
brew tap messense/macos-cross-toolchains
# install x86_64-unknown-linux-gnu toolchain
brew install x86_64-unknown-linux-gnu
# install aarch64-unknown-linux-gnu toolchain
brew install aarch64-unknown-linux-gnu

#add following to ~/.profile
PATH="${PATH}:/usr/local/Cellar/x86_64-unknown-linux-gnu/13.3.0.reinstall/bin/"
PATH="${PATH}:/usr/local/Cellar/aarch64-unknown-linux-gnu/13.3.0.reinstall/bin/"
# or whatever path brew puts the binaries in

```

```shell
make amd64
## or
make aarch64
```

Or just use [https://github.com/cross-rs/cross](https://github.com/cross-rs/cross)




```shell
make amd64-cross
## or
make aarch64-cross
```

Note: you may need to run this to get cross to work, ([issue](https://github.com/cross-rs/cross/issues/1628)):
```shell
docker run --privileged --rm tonistiigi/binfmt --install amd64
```

### Ubuntu

```shell
# multipass image doesn't have much
sudo apt-get install -y gcc make libssl-dev pkg-config protobuf-compiler
```

# Node access

Skate uses separate credentials for routine deployment and node administration. The
cluster's `default-user` and `default-key` are the deploy SSH credentials; per-node
`user` and `key` override them. `admin-user` and `admin-key` select the administrator
SSH account and key, with optional per-node `admin-user` and `admin-key` overrides.
Older configuration files remain valid. If no admin credential is configured, Skate
falls back to the deploy credential and prints a warning.

Provision deploy public keys in the `skate-deploy` account's `authorized_keys` with
this forced-command format (the node setup generates it):

```text
restrict,command="skatelet gateway-client --id <name>" <key>
```

The gateway accepts one allowlisted request through a root-owned socket. **No
deploy-path operation ever runs caller-controlled code as the deploy UID.** The
`skate` namespace is admin-only; deploy credentials cannot apply, delete, or create
jobs there. Deploy credentials show the existence and protection status of a
Namespace. Creating grants, changing or deleting a protected Namespace, and reading
its full manifest require the admin credential and sudo password.

Secrets read over the deploy path show every value as `<redacted>`. To read the values,
`skate get secret <name> -n <namespace> --show-values` goes over the admin credential
instead and needs the sudo password.

## Node host keys

skate pins each node's SSH host key in the cluster config (`host_key` on the node), and
every connection to the node has to present that key: the CLI's own connections, and a
node's connection to another node when it sends a volume. A node presenting any other key
is refused, naming both fingerprints, because someone may be intercepting the connection.
Without that check, anyone who could redirect a node's address would receive the sudo
password and every Secret applied.

`skate create node` reads the key before it logs in and pins it:

- with `--host-key-fingerprint SHA256:...`, only a key with that fingerprint (print it on
  the node with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`);
- else, if `~/.ssh/known_hosts` lists the key for the host, that key, without asking (a
  different key listed there is refused);
- else, it shows the fingerprint and asks. Without a terminal (scripts, CI) it pins the
  key and says so, as `ssh -o StrictHostKeyChecking=accept-new` would.

Nodes added before pinning existed still work, with a warning on each command, until
you pin them with `skate cluster pin-host-keys` (same rules; `--node NAME` for one node,
`-y` to pin without asking). After reinstalling a node, re-pin it with
`skate cluster pin-host-keys --node NAME --replace`, which shows the pinned and the new
fingerprint and asks before replacing it.

Share the cluster config with the keys already pinned rather than having each developer
pin on first use: that way nobody's first connection is the one that decides.

A volume move to a pinned node needs the sending node's skatelet to be from this version
or later; an older one rejects the request.

## The sudo password

Admin operations (`create node`, `upgrade node`, `apply`/`delete` in the `skate`
namespace, `rollout`, `cluster reschedule`, `exec`) elevate with `sudo -k -S` on the admin
account, so it needs a sudo password; `NOPASSWD` sudo is refused. By default Skate
prompts for it on the terminal once per command and asks again if sudo rejects it.

For automation, the global `--sudo-password-stdin` flag reads the password instead as
the first line of stdin:

```shell
printf '%s\n' "$PW" | skate create node --sudo-password-stdin --name node-1 ...
```

Stdin is read once, when the command starts, and anything after the first line is left
for the command, so `skate apply -f -` takes the password line followed by the
manifests. A password sudo rejects is an error, not a new prompt. Don't pass the
password on the command line or in the environment.

`sind create` does this for its nodes. It configures the `sind` cluster with
`admin_user: skate`, `default_user: skate-deploy`, and `admin_key` and `default_key` both set
to `--ssh-private-key`
(the deploy key comes from its `.pub`), gives each node `--peer-port 22` (`skate` reaches
the containers on mapped ports 2221, 2222, ..., while they reach each other on port 22),
and pipes the sudo password to
`skate create node --sudo-password-stdin`. The password is the first line of
`--sudo-password-file`, or by default `skate-test`, the test-only password the sind
images set.

## Test clusters

For Linux builds on an Apple Silicon Mac, run `make linux-build`. This copies the
current checkout, including uncommitted and untracked files, into the persistent
`skate-builder` Lima VM, builds `skate` and `skatelet` there, and copies them to
`target/linux-aarch64/`. Build only some binaries with `hack/lima-build skatelet`.
It works from any worktree; builds share the VM's cache and run one at a time. Stop
the VM with `hack/lima-build stop`; it keeps its Rust build cache for later runs.

To create a Lima test cluster, provide an SSH key and run:

```sh
SSH_PRIVATE_KEY=~/.ssh/id_ed25519 SSH_PUBLIC_KEY=~/.ssh/id_ed25519.pub DRIVER=lima DISTRO=ubuntu hack/clusterplz create
DRIVER=lima hack/clusterplz skate
```

`skate` prompts for the `skateadmin` sudo password on each node. It defaults to
`skate-test`; set `SKATEADMIN_PASSWORD` to change it. Remove the cluster with
`DRIVER=lima hack/clusterplz remove`.

### End-to-end tests

`tests/e2e_test.rs` runs only when `SKATE_E2E` is set. It drives `target/debug/skate`
against a running cluster, chosen with these environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SKATE_E2E_CONTEXT` | `sind` | skate context to test |
| `SKATE_E2E_NODES` | `sind-node-1,sind-node-2` | comma-separated node names |
| `SKATE_E2E_CONFIG` | `~/.skate/config.yaml` | skate config file, passed as `--skateconfig` |

To run it against a Lima cluster, write its config and point the tests at it:

```sh
SSH_PRIVATE_KEY=~/.ssh/id_ed25519 DRIVER=lima hack/clusterplz config > /tmp/skate-e2e.yaml
SSH_AUTH_SOCK= SKATE_E2E=1 SKATE_E2E_CONTEXT=clusterplz SKATE_E2E_NODES=node-1,node-2 \
  SKATE_E2E_CONFIG=/tmp/skate-e2e.yaml cargo test --test e2e_test -- --nocapture
```

`clusterplz config` prints the `clusterplz` context: `skateadmin` as the admin user,
`skate-deploy` as the deploy user, and each node's host, peer host and subnet. The
tests deploy with the deploy key and check nodes with `skate node-shell`, which uses the
admin key and needs no sudo password.
