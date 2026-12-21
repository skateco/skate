# Upgrading

## Persistent Namespace grants

Pause cluster writes and node joins during the upgrade. Use the same release of
the CLI and skatelet. Back up the old config, each node's SQLite database, and
its installed `/etc/skate/policy.yaml`. Protect these backups as sensitive data.

1. With the old CLI on `PATH`, export a proposed Namespace inventory. The converter
   requires [ruamel.yaml](https://pypi.org/project/ruamel.yaml/) in its Python environment.
   Use `--skateconfig` for a non-default configuration file and repeat `--namespace`
   for each empty namespace known to your team.

   ```shell
   umask 077
   hack/migrate-access-policy.py --context production --discover --namespace empty > namespaces.yaml
   ```

   Review the result alongside the installed policy on **each** node. Discovery
   reads resources, Pods and implicit PVCs. The installed files may contain grants
   absent from the local config, and there may be different grants for the same
   name on different nodes.
2. Remove the legacy `policy` key from the active cluster configuration. Upgrade
   every node with the new CLI, for example `skate upgrade --context production node node-1`.
   The first successful setup adopts existing resource namespaces and valid local
   custom grants. It prints the adoption, for example
   `changed   namespaces: recorded 7 namespaces, 2 with grants, adopted from the legacy node state`.
   Check that every node prints this line. It records the migration so later setup
   runs preserve changes and revocations. If setup rejects an invalid or unrepresentable policy, resolve
   the reported issue as an administrator using the backed-up originals for review,
   then retry the upgrade. The old policy file is preserved on validation failure.
3. Review each node's migrated inventory with the password-authenticated admin
   connection. To inspect an individual node, log in with the admin account and run
   `sudo skatelet admin namespace-inventory-v1`. Resolve differences by deciding which
   grants to keep, if any, and putting that complete definition in the proposed
   manifest. Applying a plain manifest to a protected namespace revokes its grants.
   Add approved node-only grants to the proposed inventory before applying it.

   Grants that only some nodes had stay on those nodes after the upgrade.
   `skate get namespace` and the dry run do not show them. To find them, run
   the full admin export:

   ```shell
   skate get all --context production -A -o yaml --show-values > /dev/null
   ```

   It stops at the first namespace that is not the same on all nodes, with
   `Namespace NAME is present only on [NODES]` or `Namespace NAME differs on [NODES] and NODE`.
   Put one complete Namespace for that name in `namespaces.yaml`. Include the
   grants to keep them on all nodes. Omit the annotation to revoke them. The dry
   run then shows `Would update` or `Would repair` for that Namespace. A repair
   also shows the state on each node. Apply, then run the export again until it succeeds.

   ```shell
   skate apply --context production --dry-run -f namespaces.yaml
   skate apply --context production -f namespaces.yaml
   skate get all --context production -A -o yaml --neat --show-values > verified.yaml
   ```

   Verify the full export and the per-node inventories agree, then check admission
   for representative workloads with and without grants. Resume writes after all
   nodes confirm activation. Existing workloads continue running through adoption.
4. Rollback. Use the new CLI until you restore the legacy configuration.
   1. Pause writes on each node:
      `sudo systemctl stop skate-gateway.socket skate-routes.timer skate-dns.timer skate-ipvsmon.timer`
   2. Export the effective grants:
      `skate get all --context production -A -o yaml --neat --show-values > rollback-export.yaml`
   3. Decide which grants to keep. Compare the export with each node's backed-up
      `/etc/skate/policy.yaml`. Do not restore the backed-up policy file. The new
      release keeps `/etc/skate/policy.yaml` in the legacy format with the effective
      grants, and the old skatelet reads it. A restored file brings back revoked grants.
   4. Put the kept grants in the `policy` key of the legacy configuration. Do not
      restore the backed-up configuration unchanged. The old `skate upgrade node` and
      `skate create node` write this key to every node and bring back revoked grants.
      The legacy configuration cannot keep grants on only some nodes.
   5. On each node, install the old skatelet and the backed-up database together:
      `sudo install -m 0755 skatelet /usr/local/bin/skatelet` and
      `sudo install -m 0644 db-NODE.sqlite /var/lib/skate/db.sqlite`.
      The old skatelet cannot open the new database. The restored database loses
      changes made since the backup: deleted resources return and new resources are
      missing. Running containers continue. Check `skate get all -A` and correct the differences.
   6. A node that joined after the backup has no old database. Move
      `/var/lib/skate/db.sqlite` aside, install the old skatelet, and run the old
      `skate create node` again. Do not pass `--user` or `--key`. Alternatively, delete the node first.
   7. Verify `sudo cat /etc/skate/policy.yaml` on each node against the kept grants.
      Test one admitted and one refused workload for each revoked grant. Then start
      the units again:
      `sudo systemctl start skate-gateway.socket skate-routes.timer skate-dns.timer skate-ipvsmon.timer`

   To upgrade again, follow steps 1 to 3. The admin export can stop at a namespace
   that differs between nodes. Apply the converter output to repair it.

### Ingress classes

**Drain every node before upgrading.** No access settings are migrated.
Remove `ingress.defaultAllowSourceRanges` from the cluster configuration
before using the new CLI. Keep `ingress.metrics` as configured.
The Ingress annotation `nginx.ingress.kubernetes.io/whitelist-source-range`
is ignored. Recreate any narrower policy as an [IngressClass](README.md#ingress-source-ranges).

Review the stored Ingresses first. Previously ignored `spec.ingressClassName`
values now take effect. In particular, `external` initially allows everyone.
An omitted name selects `internal`. Sites without a valid class deny application
access until the policy exists. Every node must run the matching skatelet
before applying classes or Ingresses.

After upgrading all nodes, run `skate create cluster-resources`. On an empty
class inventory it previews the stored routes and requests confirmation before
initializing classes. Review the ranges on every node. Unknown names such as
`nginx` remain denied until corrected or defined. For unattended setup after
reviewing these effects, pass `--accept-ingress-classes` to `skate create
cluster-resources` or `skate create node`. This still prints the preview.

Repeated provisioning keeps edited classes. If initialization was interrupted,
review the [initial class manifests](examples/ingress-classes-defaults.yaml).
Only if both original policies are intended, run
`skate apply -f examples/ingress-classes-defaults.yaml`. This makes `external`
public. For edited policies, reapply your own manifests instead. Retry
`skate create cluster-resources` once the class copies agree.

Verify `skate get ingressclass`, `skate get ingress` and actual requests from
allowed and denied clients on each node before restoring traffic. Keep nodes
isolated during rollback until you have verified the older policy independently.

### Ingress image 1.2.0 and optional Prometheus metrics

Leave metrics disabled while upgrading from 1.0.6 or 1.1.1. Follow the
steps below with your current image running. Once all nodes run 1.2.0,
follow the [metrics setup](README.md#ingress-metrics) to enable scraping.
Before any image or skatelet rollback, disable metrics on every node and
verify the listener is closed. Earlier images lack the required Lua modules.

### Upgrade ingress and verify hybrid TLS 1.3

1. Install the matching CLI. Back up Ingress manifests and each node's
   `/var/lib/skate/ingress/`. Keep unupgraded nodes out of public traffic.
2. Keep the current image running. Run `skate upgrade node <name>` one node at a time.
   Expect missing classes to deny application access until initialization. If an upgrade fails, keep the node isolated, fix the error and retry.
3. After you upgrade all nodes, including cordoned nodes, run
   `skate create cluster-resources`. The CLI lists any nodes that block the
   upgrade. This command installs ingress 1.2.0 and reapplies CoreDNS on all
   nodes. Connections may drop. `skate create node` also applies these resources.
4. Apply the intended policies and verify allowed and denied requests on both ports, redirects, WebSockets and certificates. Verify each node with OpenSSL 3.5 or newer. Replace the IP and hostname below.

```sh
openssl s_client -connect 192.0.2.1:443 -servername site.example.org \
  -verify_hostname site.example.org -verify_return_error -tls1_3 \
  -groups X25519MLKEM768 -brief </dev/null
```

Look for `Negotiated TLS1.3 group: X25519MLKEM768`. Repeat with `-groups X25519`
and look for `Peer Temp Key: X25519` to confirm conventional fallback.

### Recovery and rollback

- **Unreachable node** — Reconnect the node and retry. If the node is
  permanently lost, isolate it and run `skate delete node <name>` before
  adding a replacement. This removes the node from your local configuration.
  It does not stop workloads on the old machine.
- **Missing routes after 1.1.0** — Image 1.1.1 repairs stock legacy templates
  and preserves local edits. Run `skate upgrade node <name>` to rebuild routes
  from stored manifests. Verify every host before restoring traffic.
- **Image rollback** — Reapply the ingress DaemonSet with 1.0.6. Keep the
  current skatelet to retain access controls with conventional TLS.
- **Older skatelet rollback** — Versions predating private ingress can expose
  routes publicly. Isolate the node first, restore image 1.0.6 and recover
  the removed per-site files from backup. Verify access before restoring traffic.

### Pending ingress changes

If ingress is unavailable, deletion updates the database but old routes may
remain live. Peer reconfiguration can also report pending activation. Isolate
the node, restore the container or fix the manifest, then verify access.
The routes timer retries every minute. Rerun any failed node upgrade.

## StatefulSets

Skate now runs StatefulSets. See "StatefulSets" in the README.

Install the new `skate` and the new skatelet together. The skatelet protocol has a new
resource kind, a container health field and a pod filter, and its version is now 5. An old
skatelet refuses the new `skate` with "protocol version mismatch".

1. Install the new `skate`.
2. Run `skate upgrade node <name>` on every node.

A pod's DNS record now resolves only when each of its containers is healthy, also for
Deployment and DaemonSet pods. Before, a bug turned the record on at the first check,
while a health check was still `starting`. A container whose health check fails keeps
its pod's record off. Skate now checks for up to 5 minutes, not 1 minute.

## Services select host-network pods

A Service can now select a `hostNetwork` pod. Before, such a pod got no DNS record, so the
Service had no backend for it. Now its backend is its node's address and the `targetPort`.

1. Run `skate upgrade node <name>` on every node. Setup writes `/var/lib/skate/node_address`.
2. Create the host-network pods again, for example with
   `skate rollout restart -n <namespace> deployment/<name>`. A pod gets its DNS record only
   when it starts.

A host-network DaemonSet, such as coredns or node exporter, now also gets a record in
`pod.cluster.skate`.

If you change a node's `peer_host` later, create its host-network pods again after
`skate upgrade node`. Their records keep the old address until they start again.

## One Service IP on every node

Before, each node gave a Service its own IP, so a Service could have a different IP on each
node. Now `skate` gives each Service one IP and sends it to every node. See "Service virtual IPs" in
the README.

Skate now refuses a `spec.clusterIP` outside `10.30.0.0/16`, a reserved address, or an IP
that another Service has. Before, the node ignored the IP that you set.

Install the new `skate` and the new skatelet together. An old `skate` with a new skatelet
gives an IP per node, as before. A new `skate` with an old skatelet keeps the IP that the
old node gave.

To give each existing Service one IP:

1. Install the new `skate`.
2. Run `skate upgrade node <name>` on every node.
3. Run `skate cluster reschedule --dry-run`. Look at the Service lines.
4. Run `skate cluster reschedule`.

Step 4 writes every Service again once. A Service that has the same IP on every node keeps
it. A Service with different IPs gets one IP: an IP that one of its nodes already has, when
no other Service has it, else a free IP. On the nodes where the IP changes, traffic to the
Service stops for a short time, and clients that saved the old IP must resolve the name
again. If a node refuses an IP because another Service still has it there, run step 4 again.

A headless Service (`clusterIP: None`) now gets a cluster IP, and `skate` prints a warning.
Before, the node gave it an IP with no warning.

To roll back, install the old `skate` and the old skatelet. The Services keep their IPs. The
old skatelet does not check which IPs are in use, so a Service that you create after the
rollback can get the IP of another Service. Delete and apply such a Service again until it
gets a free IP.

## Cluster DNS for pods

Pods can now resolve `<service>.<namespace>.svc.cluster.skate` and
`<pod>.<namespace>.pod.cluster.skate`. Before, only the node hosts could resolve these names.
Each node now has the dummy interface `skate-dns` with the address `169.254.53.53`. coredns
answers on port 53 of this address, and podman gives the address to each new container as
its nameserver. See "Cluster DNS" in the README.

Do these steps in this order:

1. Install the new `skate`.
2. Run `skate upgrade node <name>` on every node. Setup adds `skate-dns.service` and
   `skate-dns.timer`, sets
   `dns_servers` in `/etc/containers/containers.conf`, and lets the `skate` namespace mount
   `/etc/resolv.conf` read-only.
3. Run `skate create cluster-resources` to apply the new coredns manifest.
4. Create your pods again, for example with
   `skate rollout restart deployment/<name> -n <namespace>`. Podman writes the new nameserver
   only into new containers.

Do steps 2 and 3 together, and do step 3 only after step 2 on every node:

- Step 3 deletes the old coredns pod before it creates the new one. A node without the new
  policy refuses the new pod. That node then has no coredns, and no `cluster.skate` names.
- After step 2, new containers use `169.254.53.53`, but only the new coredns answers there.
  Until step 3, containers that start on the node cannot resolve any name. This includes
  CronJob pods. Create them again after step 3.

The kernel must have the `dummy` module. Without it, step 2 fails with "load the dummy kernel
module". On some minimal kernels, install the extra kernel modules package.

If the node runs a standalone dnsmasq, the skate drop-in `/etc/dnsmasq.d/skate.conf` now
sets `bind-dynamic` and `except-interface=skate-dns`. dnsmasq then listens on each address
and leaves port 53 on `169.254.53.53` to coredns.

## Pods reach Service virtual IPs

Before, a pod could not connect to a Service virtual IP (`10.30.0.0/16`). The connection
failed with "No route to host". Now each node makes the virtual IP range local, and keeps the
new nftables tables `ip skate-services` and `arp skate-services`. See "Service virtual IPs" in the README.

Run `skate upgrade node <name>` on every node. The first IPVS sync after the upgrade adds the
route and the tables, and applies the node-port table again. You do not need to apply the
Services again.

To roll back a node, install the old skatelet, then run these commands on the node:

```shell
sudo ip route del local 10.30.0.0/16 dev lo table local
sudo nft delete table ip skate-services
sudo nft delete table arp skate-services
```

## NodePort Services and the nftables package

Skate now serves Services with `type: NodePort`, and refuses `type: LoadBalancer` and
`type: ExternalName`. Before, it accepted these types and did nothing with them. See
"NodePort Services" in the README.

Nodes need the `nftables` package. Run `skate upgrade node <name>` on every node. Setup
installs the package and the new skatelet. A NodePort Service on a node with an old
skatelet gets no node port there, and `skate apply` prints a warning that names the node.

A Service that you applied with `type: NodePort` before this change has no node port yet.
Apply it again to give it one.

`skate create node` and `skate cluster reschedule` skip, with a warning, a stored Service
that skate now refuses, for example `type: LoadBalancer`. Change the Service to `ClusterIP`
or `NodePort` and apply it again, or delete it.

After the upgrade, the first sync on each node rewrites the keepalived configuration of
every Service and reloads keepalived once.

To roll back a node, install the old skatelet, then run
`sudo nft delete table ip skate-nodeports` on the node. The old skatelet does not remove
the table.

## Routes repaired each minute, and a route status on each node

Each node now applies its routes to the other nodes' pod subnets each minute, through the new
`skate-routes.timer`. Before, `skate-routes.service` added the routes only once, at boot. If
the system removed a route later, nothing added it again. Each run writes
`/var/lib/skate/routes.status`, with the time of the run and each route that it found.

`skate get nodes` and `skate ui` show a node message when this file is missing, is older than
5 minutes, or lists a missing route. The node stays Healthy, so it still gets pods.

Run `skate upgrade node <name>` on every node. Setup installs and starts the timer, and runs
`skate-routes.service` once. Until then, a node with the new skatelet shows "Routes status
missing", and a node with an old skatelet shows no route message. `systemctl status
skate-routes.service` now shows "inactive" between runs. Use
`systemctl list-timers skate-routes.timer` to see the runs.

## Delete tombstones and gateway protocol 4

A delete that can't reach every node now leaves a tombstone on the nodes it reaches, so a
node that was offline can't bring the object back when it returns. The next `skate apply`
of that kind, or `skate cluster reschedule`, deletes the leftover copy and forgets the
tombstones once every node has seen the delete. Until then, commands warn about it and
`skate ui` lists it under Needs attention. Tombstones older than 90 days are dropped, so a
node offline for longer than that can still bring objects back.

This needs gateway protocol 4: install the new `skate`, then run `skate upgrade node <name>`
on every node. Deletes made before the upgrade left no tombstone, so delete any object they
left behind again.

## Write lease and gateway protocol 3

Commands that change a cluster now take a write lease on every node before they read it,
and applies are refused if a node's copy changed since they were planned. This needs
gateway protocol 3, so a client and a node from either side of this change fail at the
handshake. Install the new `skate`, then run `skate upgrade node <name>` on every node
before running any other command against the cluster. Developers with deploy keys need
the new `skate` too.

## Pinned SSH host keys

`skate create node` now pins each new node's SSH host key in the cluster config, and every
connection to a pinned node refuses any other key. Nodes added before this still work, with
a warning on each command, until you pin them:

```shell
skate cluster pin-host-keys
```

Check each fingerprint against the node (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`)
before you accept it, then share the cluster config with the keys pinned. A volume move to
a pinned node needs the sending node's skatelet from this release or later.

## DaemonSet pods named by machine id

DaemonSet pods are now named `dms-<daemonset>-<machine id>` (the first 8 characters of
the node's `/etc/machine-id`) rather than `dms-<daemonset>-<node name>`, so renaming a
node no longer leaves its pods with another node's name. Upgrade the CLI and every
node's skatelet together: the skatelet now reports the machine id, and the CLI needs it
to apply a DaemonSet. The next apply of each DaemonSet replaces its pod on each
node: the old pod stops, then the new one starts.

Nodes cloned from one image can share a machine id; apply then fails, naming them. Give
each a new one (`rm /etc/machine-id && systemd-machine-id-setup`).

## v1.0.x to persistent volumes

This release adds `PersistentVolumeClaim`s (see [Persistent volumes](./README.md#persistent-volumes)).
Run `skate upgrade node` on every node first: it reserves the cluster's pinned ID region
in `/etc/subuid` and `/etc/subgid`, and pods that mount a PVC can't start without it.

### Volume data from v1.0 isn't carried over

On v1.0, a pod's `claimName: data` became a podman volume named `data` on whatever node
ran the pod. Now each claim is a PVC backed by a new, namespaced volume,
`skate-<namespace>_<claim>` (`skate-<namespace>_<claim>_<replica>` for each Deployment
replica, starting at `_0` even with one replica). Pods start with these new volumes
empty. Skate doesn't copy the old data or delete the old volume, so the old volume stays
on its node until you remove it.

Claims in DaemonSets aren't PVCs. They still mount the volume named after the
`claimName`, so they keep their data.

CronJob claims became PVCs in a later release. After upgrading to it, the next apply of
a CronJob moves its runs to a new, empty `skate-<namespace>_<claim>` volume; the old
volume stays. Restore it the same way, deleting the CronJob in step 3
(`skate delete cronjob -n web <name>`).

### Restoring a volume by hand

For each claim whose data you want to keep, with `web` and `data` standing for the
namespace and claim:

1. On the node that ran the v1.0 pod, export the old volume and note the host UID and GID
   that container root had (the owner of the volume root):

   ```shell
   sudo podman volume export data --output data.tar
   sudo stat -c '%u %g' "$(sudo podman volume inspect data --format '{{.Mountpoint}}')"
   ```

2. Apply the manifest with the new skate. The PVC gets a home node and a UID base, and
   the pod creates its new, empty volume there:

   ```shell
   skate apply -f app.yaml
   skate describe pvc -n web data    # note "Home node" and "UID base"
   ```

3. Delete the workload (`skate delete deployment -n web <name>`, or the pod). The volume
   and the PVC stay.

4. Copy `data.tar` to the home node and import it into the new volume (use the replica's
   volume, such as `skate-web_data_0`, for a Deployment):

   ```shell
   sudo podman volume import skate-web_data data.tar
   ```

5. The tar keeps the old host IDs, which the new pod can't write. Shift every owner from
   the old block to the PVC's block, with `OLD_UID`/`OLD_GID` from step 1 and `NEW` the
   UID base from step 2:

   ```shell
   MP=$(sudo podman volume inspect skate-web_data --format '{{.Mountpoint}}')
   sudo find "$MP" -exec sh -c '
     ou=$1 og=$2 new=$3; shift 3
     for f; do
       u=$(stat -c %u "$f"); g=$(stat -c %g "$f")
       if [ "$u" -ge "$ou" ] && [ "$u" -lt $((ou + 1024)) ]; then u=$((u - ou + new)); fi
       if [ "$g" -ge "$og" ] && [ "$g" -lt $((og + 1024)) ]; then g=$((g - og + new)); fi
       chown -h "$u:$g" "$f"
     done' sh "$OLD_UID" "$OLD_GID" "$NEW" {} +
   ```

   If every file belongs to container root, `sudo chown -R "$NEW:$NEW" "$MP"` does the
   same. Files a v1.0 pod could no longer write (shown as `65534` inside it) were written
   under an earlier block; give them the right owner by hand.

6. Re-apply the manifest. The pod starts on the home node with the restored data. Once
   it works, remove the old volume with `sudo podman volume rm data` on the old node.

## v0.5.x to v1.0.0

v1.0.0 hardens nodes: pods get their own user namespace, a node-side admission policy
decides which host privileges a pod may have, and node access is split into an admin
credential and a deploy credential. See [Workload isolation](./README.md#workload-isolation)
and [Node access](./README.md#node-access) for how each works.

**There is no in-place upgrade.** Existing clusters must be recreated with v1.0.0.
`skate upgrade node` does not take a v0.5.x node to v1.0.0.

### What breaks

#### Existing data isn't writable by pods

Pods run with `podman kube play --userns=auto`, so root inside a container is an
unprivileged UID on the host. Volumes and host paths written by v0.5.x, and anything
else owned by host root, can't be written by an isolated pod. Named volumes that podman
creates under v1.0.0 work as before.

A pod runs as host root only when its namespace is granted a host privilege and the pod
uses one (for example a read-write `hostPath`). Skate never uses `:U` or idmapped mounts,
so it won't change the ownership of existing files for you.

#### Pods that use host privileges are rejected until granted

Each node checks every pod against `/etc/skate/policy.yaml` and rejects anything not
granted. Apart from the `skate` namespace, which gets what coredns and the ingress need,
every namespace is granted nothing. Manifests that worked on v0.5.x are now rejected if
they use any of:

- `privileged`, `hostNetwork`, `hostPID`, `hostIPC` or `hostUsers`
- `hostPath` volumes, or any volume type other than named volumes
- added capabilities, devices, `procMount` or `sysctls`
- unconfined seccomp, AppArmor or SELinux settings
- `io.podman.annotations.*` and similar Podman annotations (always rejected)

Pod fields the admission gate doesn't recognise are rejected too. Grant what each
namespace needs in the cluster's `policy` map before applying on v1.0.0. Current
releases use [Namespace grants](./README.md#the-policy).

#### Resource names must be DNS-1123

Namespaces and names must be DNS-1123 labels (pod names and `metadata.name` may be
subdomains). Names that v0.5.x accepted, such as ones with uppercase letters or
underscores, are rejected by the client and by the node.

#### Admin and deploy access are separate

v0.5.x used one SSH account with sudo for everything. v1.0.0 uses two:

- **Admin**: `create node`, `upgrade node`, `refresh`, `rollout`, `cluster reschedule`,
  and `apply`/`delete` in the `skate` namespace. Uses `admin-user`/`admin-key` and
  elevates with `sudo -k -S`, so the admin account needs a **sudo password**. Skate
  refuses `NOPASSWD` sudo. You're prompted once per command; use
  `--sudo-password-stdin` in scripts.
- **Deploy**: `apply`, `delete`, `get`, `describe`, `logs`, `cordon` and job creation
  outside the `skate` namespace. Uses `default-user`/`default-key` (or per-node
  `user`/`key`). It connects as the `skate-deploy` account that `skate create node`
  creates, has no sudo, and can only reach the skatelet gateway through a forced
  command.

Update each cluster in `~/.skate/config.yaml`:

```yaml
clusters:
- name: home
  admin-user: alice            # an existing account with password sudo
  admin-key: ~/.ssh/id_ed25519
  default-user: skate-deploy   # always skate-deploy
  default-key: ~/.ssh/id_ed25519
  nodes:
  - name: node-1
    host: 192.168.1.10
    subnet-cidr: 20.1.0.0/16
```

- Set `default-user` to `skate-deploy`, and remove per-node `user` overrides that name
  another account. Deploy commands that connect as your own login fail with
  `Permission denied` on the gateway socket.
- `skate create node` installs `<default-key>.pub` (or the keys listed in
  `deploy_keys`) for `skate-deploy`. The admin and deploy keys can be the same key.
- Without `admin-user`/`admin-key`, Skate prints a warning and uses the deploy
  credential for admin commands. Those commands then fail, because `skate-deploy` has
  no sudo. Configure the admin credential.

#### Secret values are redacted on the deploy path

`skate get secret` returns each Secret's keys with every value shown as `<redacted>`,
all under `stringData` (keys from `data` move there too). Secrets can still be created,
updated and listed. Keep the source of each Secret outside the cluster.

On v1.0.0 nodes, values are shown as empty strings instead, so a Secret looks empty in
`-o yaml`/`-o json` output even though the node still holds its values. Redaction runs
on the node, so `<redacted>` appears once the nodes run skatelet v1.0.1 or newer.

To read a Secret's values, use the admin credential:

```shell
skate get secret config -n homepage --show-values
```

It asks for the admin sudo password (or takes it from `--sudo-password-stdin`) and
prints the Secret as YAML. Values under `data` are base64.

#### `cluster reschedule` on v1.0.0 and v1.0.1 erases Secret values

On v1.0.0 and v1.0.1, `skate cluster reschedule` read Secrets redacted and re-applied
them, overwriting every Secret on every node with empty or `<redacted>` values. If you
ran it, re-apply each Secret from its source manifest with skate v1.0.3 or newer.
The scheduler now refuses to apply a Secret holding `<redacted>`.

Don't use `cluster reschedule` on v1.0.2: it keeps Secret values, but fails to apply
any workload with `Permission denied`. Use v1.0.3 or newer.

#### Deploy commands exit non-zero on any node failure

If any node rejects or fails an operation, `skate apply` (and the other deploy
commands) print each failure and exit non-zero. Check scripts that treat a partial
failure as success.

#### Client and nodes must be the same version

All node access now goes through skatelet's versioned gateway protocol. A client and a
node with different protocol versions fail at the handshake, so a v0.5.x client can't
manage v1.0.0 nodes, or the reverse.

#### Higher minimum versions

Nodes need Linux 6.8 or newer and Podman 4.9.3 or newer (the Ubuntu 24.04 baseline).
`skate create node` checks both before it changes anything on the node.

### Upgrade steps

1. Back up any data your workloads keep in volumes or host paths, and the source of
   every Secret.
2. Check that each node runs Linux 6.8+ and has (or can install) Podman 4.9.3+.
3. Create an admin account with password sudo on each node, and add your admin SSH
   key to it.
4. Install the v1.0.0 `skate` client.
5. Update `~/.skate/config.yaml` as shown above: `admin-user`/`admin-key`,
   `default-user: skate-deploy`, and a `policy` map for any namespace that needs host
   privileges.
6. Make sure every resource name is DNS-1123, and remove Podman annotations from your
   manifests.
7. Recreate the cluster on clean nodes (or nodes with all v0.5.x skate state removed)
   with `skate create node` for each node. This installs skatelet, the gateway, the
   policy and the `skate-deploy` account.
8. Restore data, making it writable by the pod's mapped UID or granting the namespace
   a read-write `hostPath` if it must stay owned by host root.
9. Re-apply your manifests.

### Rolling back

Reinstall the v0.5.x `skate` client and skatelet, and recreate the cluster with them.
