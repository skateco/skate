# Website traffic with GoAccess

Run one Vector agent per node. The agents send selected ingress requests to one
receiver. GoAccess updates a private HTML report every minute. Your sites need
no tracking scripts. Prometheus and Loki are optional.

## Check access first

Use this example only on a trusted network where **every deploy key holder
can be trusted with all node logs**. Anyone who can deploy to `goaccess-agents`
can use its grants, including for another pod. The grants allow reading the
whole journal and writing to one state directory. A writable host path gives
the pod host identity. A pod with these grants can run as host root in that
directory. It can then plant a setuid binary that gives root to other host
users. Mount the state directory with `nosuid,nodev` to prevent this. A
separate namespace does not restrict deploy keys.

Run the following checks as root on **each** node. Use the same journal GID
on every node. The example uses 999. Check `getent group systemd-journal`
and change the GID here and in `vector-agent.yaml` if necessary. Stop if the
IDs differ. An extra group ID can grant access to an unrelated service on
another node. Check that UID 65532 is unused or reserved for this agent.

The example uses a persistent journal in `/var/log/journal`. Check the
running container, since it can override Podman's default. This probe sends
a local request to the default server. It does not print any access logs.

```sh
set -eu
fail() { echo "$(hostname): $*" >&2; exit 1; }
gid=999
id=$(podman ps -q --filter label=skate.io/daemonset=nginx-ingress \
  --filter label=skate.io/namespace=skate)
test "$(echo "$id" | grep -c .)" = 1 || fail "expected one ingress container"
driver=$(podman inspect --format '{{.HostConfig.LogConfig.Type}}' "$id")
test "$driver" = journald || fail "ingress uses $driver, expected journald"
test "$(getent group systemd-journal | cut -d: -f3)" = "$gid" || fail "journal GID mismatch"
name=$(podman inspect --format '{{.Name}}' "$id")
path="/goaccess-check-$(date +%s)-$$"
curl -sS --noproxy '*' -o /dev/null "http://127.0.0.1$path" || fail "ingress unavailable"
sleep 1
journalctl -q -b --no-pager -o cat "CONTAINER_NAME=${name#/}" --since '1 min ago' |
  grep -F "$path" | grep -Eq '"nginx_access": *true' || fail "no JSON access record"
```

Create a dedicated directory for Vector's cursor and disk queue. Use a new,
empty directory on first installation. Leave the host journal permissions
unchanged. Check that the agent identity can read the same request and write
its state. Run this in the same shell.

```sh
install -d -m 0700 -o 65532 -g 65532 /var/lib/goaccess-agent
image=docker.io/timberio/vector:0.64.0-debian@sha256:1f0ce3c49f5638c500967fb377750e5cc01b35bfa83a552b2df2e86084c61cb8
podman run --rm --network none --userns=host --user "65532:$gid" \
  -v /var/log/journal:/journal:ro -v /var/lib/goaccess-agent:/state \
  --entrypoint sh "$image" -ec '
    id
    touch /state/.probe && rm /state/.probe
    journalctl -q -b -D /journal --no-pager -o cat "CONTAINER_NAME=$1" --since "5 min ago" |
      grep -Fq "$2"
  ' sh "${name#/}" "$path" || fail "agent cannot read ingress journal or write state"
```

Stop on any error. Check group membership, the journal path and host security
policy. Do not mount the entire host, relabel the journal or disable SELinux.

Add only these grants under the cluster's existing `policy` in your Skate
configuration. Run `skate upgrade node <name>` for each node after checking
the active context.

```yaml
policy:
  goaccess-agents:
    hostPath:
      - prefix: /var/log/journal
        readOnly: true
      - prefix: /var/lib/goaccess-agent
```

## Install

Use a trusted cluster network. The agents send records to an internal Vector
Service on TCP port 6000 without encryption or authentication. Anyone who
can reach it can submit data. Keep this port off public networks. The
dashboard Service also allows direct access from inside the cluster.

1. Edit `sites` in `vector-agent.yaml`. Use the exact hostnames of sites you
   run. Exclude the report host. Check that the journal GID matches your nodes.
2. Check free disk space on each node. Allow **512 MiB per agent** for its
   disk queue, plus room for journal files and state. If the receiver stops,
   the queue fills and Vector blocks collection. Ingress keeps serving traffic.
   Vector resumes from its saved cursor, but unread entries can expire or be
   lost on reboot. It reads only the current boot and starts with new entries
   on first installation. Retries or crashes can cause gaps or duplicates.
3. From this directory, install the central pod first. Wait for all containers
   to start. Confirm the claim has a home node.

   ```sh
   skate apply -f goaccess.yaml
   skate get pods -n goaccess
   skate get pvc -n goaccess
   ```

4. Start the agents. Check that one runs on every ingress node.

   ```sh
   skate apply -f vector-agent.yaml
   skate get pods -n goaccess-agents
   ```

## Read the report

Request the same page through two nodes from one client. Use the same user
agent and source address. Replace the host and both node IPs below.

```sh
host=www.example.test
for ip in 192.0.2.10 192.0.2.11; do
  curl --resolve "$host:443:$ip" -A 'Mozilla/5.0' "https://$host/" -o /dev/null
done
```

From inside the cluster, open
`http://dashboard.goaccess.svc.cluster.skate:8080/`. The server returns 404
until the first report is ready. Allow a minute for each update. On a quiet
site, look for two requests and one daily visitor. The URLs include the site
name. Known crawlers are excluded. Common static files have their own panel.
Port 80 responses with status 301 are skipped to avoid counting the default
HTTPS redirect twice. This also skips matching application redirects.

These are requests and estimates. API calls count too. GoAccess estimates
visitors from the masked address and user agent each UTC day. Shared networks
or proxies can merge visitors. Changing devices or addresses can count a
person twice.

The agent masks IPv4 addresses to /24 and IPv6 to /48 before queuing. It
removes request queries and keeps only the referring site's scheme and host.
Paths and user agents can still identify people. The original journal on
each node still contains full access logs. Its retention is unchanged.

## Publish the report only if needed

Edit `ingress.yaml`. Replace `analytics.example.test` with your report hostname.
The Ingress uses the default `internal` class. That class allows only
private network addresses, so devices on your LAN or VPN can read the report.
Skate checks the direct TCP peer and ignores forwarded headers. A router that
translates public traffic can make all clients look private. Check this
before you publish. To allow fewer clients, create an IngressClass with
narrower source ranges and set `spec.ingressClassName` to it.

Run `skate apply -f ingress.yaml`. Open `https://<report-host>/` from a
private address. Test from a public address too. Expect HTTP 403 even with
`X-Forwarded-For` set to a private IP. Only `/` serves the completed report.
The class does not protect direct access to the internal Service.

## Storage

Keep one replica. The receiver writes one JSON file per UTC **arrival** day
on the `reports` claim. GoAccess counts each request on its original UTC day.
The report loop runs once a minute. It waits for the previous run to finish.
An incomplete final line defers that file. A failed refresh leaves the last
complete report in place.

Set these environment variables in `goaccess.yaml` to positive integers.

- `HISTORY_DAYS` defaults to 90. GoAccess keeps the most recent 90 days
  with traffic. Quiet days do not force older data out.
- `INPUT_DAYS` defaults to 2. Keep today's and yesterday's input. After a
  successful refresh, the loop moves older, closed files to `expired/` and
  empties them. Leave these files in place. Each reserves one inode per
  active day. Reusing an inode can make GoAccess skip delayed requests.

Allow room for the input, two database copies and two HTML reports during
refresh. Check free space and inodes on the home node. Failed updates can
leave more input on disk. A file copy to another volume can change inodes
and invalidate GoAccess resume markers.

## Troubleshooting

```sh
skate logs daemonset/vector -n goaccess-agents --tail 30
skate logs deployment/analytics -n goaccess --tail 30
skate get pvc -n goaccess
```

- **Missing site** — Check the hostname in `sites`, the application port
  and the redirect filter. Repeat the per-node request check above.
- **Journal permission error** — Repeat the agent probe on the affected
  node. Verify its GID, mount path and state directory owner.
- **Queue growing** — Run `du -sh /var/lib/goaccess-agent/buffer` on each
  node. Check receiver logs, Service DNS and TCP port 6000. Restore the
  receiver before unread journal entries expire. Keep the queue intact.
- **Stale report** — Check the home node, disk space and report errors.
  Check the date and size of files in `/data/incoming` inside the report
  container. An incomplete final line defers its file. The report skips
  invalid lines and logs their count. Do not post log records in support
  requests.

After editing a ConfigMap, apply its manifest again and restart the
corresponding workload with `skate rollout restart daemonset/vector -n
goaccess-agents` or `skate rollout restart deployment/analytics -n goaccess`.

## Recover the receiver

A `skate-local` claim stays on its home node. Use `skate get pvc -n goaccess`
to find it. For a temporary outage, bring that node back. Check the original
report and wait for queued requests to appear on their original UTC dates.

For permanent loss, isolate the failed node first. It must not rejoin with
the old receiver running. Remove it from the active cluster configuration
with `skate delete node <name>` and restore scheduling on the remaining nodes.
This command changes the local cluster configuration. Update other operators'
copies too. Leave the old claim alone. Skate refuses to delete it while its
home node is unreachable.

Make a recovery copy of `goaccess.yaml`. Choose a new Deployment name, a new
PVC name and matching `claimName`. Change the Deployment selector, pod label
and both Service selectors to the same new `app.kubernetes.io/name` value.
Keep the Service names, ports and namespace. Apply the copy and check that
only the replacement receives traffic after the Services converge. Keep
using this copy for updates. The new volume starts with no history. Only
records still queued on surviving nodes can replay automatically. Keep
independent backups if you need to recover older reports.

## Remove the example

Remove the optional Ingress first. Wait for delivery to catch up, then stop
the agents. Check that the final requests appear after the next refresh
before stopping the central pod.

```sh
skate delete ingress dashboard -n goaccess  # if installed
skate delete daemonset vector -n goaccess-agents
skate delete configmap agent -n goaccess-agents
# Wait for the final report here.
skate delete deployment analytics -n goaccess
skate delete service receiver -n goaccess
skate delete service dashboard -n goaccess
skate delete configmap analytics -n goaccess
```

Remove the two host path grants from the Skate configuration and run
`skate upgrade node <name>` on every node. The claim and agent directories
remain. **Deleting the namespace also deletes its PVCs and their data.**

Only to discard the history permanently, run
`skate delete pvc reports -n goaccess`. To discard the cursors and any
undelivered records, remove the dedicated `/var/lib/goaccess-agent` directory
on each node after the agents stop. Never remove the host journal.

## Test locally

Run `python3 test.py` with Docker and yq v4. The tests use the pinned images
and synthetic records. They do not connect to a cluster.
