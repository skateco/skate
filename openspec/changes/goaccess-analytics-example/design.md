# Design

## Context

Skate's ingress writes JSON access records to standard output. The sample targets Linux nodes where Podman stores those records in journald. The current format includes a request line, direct peer address, host, user agent, referrer, status, response size, port and ISO timestamp. It lacks response content type and browser navigation intent. The default server and internal hooks can also emit access records.

A read-only host mount alone leaves a Skate pod in a private user namespace. DaemonSet claims are node-local Podman volumes. A Deployment using a `skate-local` PVC stays on the volume's home node. See the admission and persistent volume sections of the repository README.

## Goals / Non-Goals

Provide one combined, periodically updated report for a trusted operator. Keep collection independent of request handling and preserve existing site configuration. The report estimates daily audiences. It cannot identify individuals, measure client-side navigation or reliably distinguish an HTML view from an API request. Separate tenant dashboards, real-time WebSockets, GeoIP downloads, Loki and changes to Skate are out of scope.

## Decisions

### Collect on each node

Ship `examples/goaccess/vector-agent.yaml` with a ConfigMap and a Vector DaemonSet in `goaccess-agents`. Each agent reads the local journal and forwards selected events to an internal Vector Service. This avoids interleaved CLI output and changes to ingress logging.

Check every running ingress container with `podman inspect --format '{{.HostConfig.LogConfig.Type}}' <container>`. Stop if the result differs from `journald` or a test request produces no structured ingress record. The Podman default alone cannot establish this.

Only the `skate` namespace is admin-only. Every deploy credential holder can use the grants in `goaccess-agents`, including for a different workload. A writable host path gives a pod host identity. Anyone with deploy access could read other workloads' journals and run as host root in the agent state directory. Recommend a `nosuid,nodev` mount for that directory. Proceed only if all deployers are trusted with this access.

Grant just the active journal directory read-only and a dedicated state directory read-write. Never grant the host root directory, mount the Podman socket or change journal permissions. Use a Vector image with `journalctl` and a non-root UID that can write state. Accept only standard HTTP methods, since GoAccess rejects others. Log and skip invalid records in the report, so one bad record cannot block later updates. Before installing the DaemonSet, run a probe under the intended pod settings on every node. Check effective groups, journal reads after rotation and state writes. If journal GIDs differ, verify a common safe mapping or stop. Do not assume Podman applies supplemental groups.

Keep the journal cursor and a 512 MiB disk buffer per agent on the state mount. Set `when_full: block` so a full buffer slows collection while ingress continues to serve traffic. Set `current_boot_only: true` for compatibility with the agent's journal reader. Persisted queued records can survive a restart, but unread journal entries from a previous boot or expired journal files can be lost. See the [Vector journald source](https://vector.dev/docs/reference/configuration/sources/journald/) and [Vector sink](https://vector.dev/docs/reference/configuration/sinks/vector/).

Match ingress container metadata across replacements, then require valid JSON, `nginx_access: true`, application port 80 or 443 and an exact operator-selected hostname. Exclude the report host, certificate challenges and infrastructure requests. Drop port 80 responses with status 301 to avoid counting the default HTTPS redirect twice. This also omits application redirects with that signature. A marker or client-supplied host alone is insufficient.

### Reduce data before it leaves the node

Construct a new event from an allowlist of fields. Use UTC, host, method, path, status, size, duration, masked peer address, user agent and referring hostname. Normalise timestamps before GoAccess parsing. The tested parser did not accept the offset colon in the current ISO timestamp with its numeric offset format. Drop the query from the request line and parse the referrer separately. GoAccess's request query filter alone retained referrer queries in testing. Drop invalid records or omit an invalid optional referrer. Never forward the original journal envelope or include raw events in diagnostics.

Mask addresses consistently on every node before the disk buffer. Start with IPv4 /24 and IPv6 /48. The same masked address and user agent on one UTC day can represent several people, especially behind NAT. A changed address or device can count someone twice. Retained paths and user agents can still contain identifying information. Operators must select sites accordingly. This example does not alter source journal retention.

### Receive and store centrally

Ship `goaccess.yaml` in the `goaccess` namespace with ConfigMaps, internal Services, one explicit `skate-local` PVC and a single-replica Deployment containing Vector, GoAccess and NGINX. The central pod needs no host grants. Use the Vector protocol over TCP on port 6000. Keep intake off Ingress and NodePort. A ClusterIP does not authenticate peers. Use this example only on a trusted network or add authenticated transport and access controls.

At the receiver, derive a file key from its current UTC date before the file sink. Use that explicit key in the path and omit it from the JSON output. Never derive paths from the original event time or client input. Write one record per line. A delayed request goes into today's file with its original UTC timestamp, so it counts on the day of the request. Retries or crashes can still cause duplicates or gaps.

### Expire input without reusing file identities

Pin GoAccess 1.13.1 for the initial example. Its [resume markers](https://goaccess.io/man#persistence) use the file's inode and a prefix fingerprint. Reusing an inode for different data can trigger a timestamp fallback. A local test with two distinct delayed records sharing a timestamp produced three total requests instead of four after reuse. Feeding GoAccess a pipe also risks skipping late records.

Use one append-only file per UTC receipt day. After the input window expires, confirm the writer has closed the file, the final line is complete and a successful report run has consumed it. Move it out of the input set on the same filesystem and truncate it in place. Keep that empty file for the lifetime of the database to reserve its inode. Make this step restartable and never pass empty placeholders back to GoAccess. This costs one inode per active day. Never unlink the placeholders during routine cleanup.

In the same local test, retaining the old inode and using a fresh file produced all four requests and the repeat run still showed four. Verify that result on the actual PVC with the pinned images before relying on it. Do not assume an ordinary file copy preserves resume markers across a volume restore.

### Publish a complete snapshot every minute

Use a single scheduled loop inside the GoAccess container. Map sanitised JSON fields in a ConfigMap. Present a valid referring hostname as a URL with just a scheme, hostname and root path for the referring-sites panel. Keep the host in URL grouping, exclude known crawlers, configure static file extensions and hide the Hosts panel. Use a UTC day boundary and feed files directly to GoAccess.

Start with an empty database only on first use. Persist after processing and restore on subsequent runs. Read retained files in order, including the previous rotation, and handle incomplete trailing lines without skipping the completed record. Use a single writer, skip overlapping runs and keep the last good report on an empty input or failure. Generate a temporary HTML file and rename it atomically on the same filesystem. Surface failures on stderr without raw records. Verify the selected image includes the tools needed for the loop.

Default to 90 days of GoAccess history and two days of processed input records. Make both settings configurable. Warn about disk pressure during prolonged failures. Serve only the completed report via an exact NGINX location on a read-only mount. Block all other paths, including temporary files, logs and database files. No directory listing or WebSocket service is needed.

### Restrict external access

Ship `ingress.yaml` separately with a placeholder hostname. Use the default `internal` IngressClass, which allows only private networks. Skate ignores per-Ingress source range annotations. Require operators to check NAT and verify both private and public clients. Operators who need fewer clients select an IngressClass with narrower ranges. The dashboard Service remains reachable inside the trusted cluster.

## Risks / Trade-offs

- Journal paths, permissions and SELinux rules vary → test the actual agent identity on supported nodes and document unsupported environments without weakening host security.
- Interrupted writes and rotation can affect counts → test equal timestamps, restarts, split lines, day boundaries and report failures using known input.
- A local PVC ties the receiver to a node → document the outage window, buffer capacity, disk checks and recovery. Replicas would create separate volumes and split history.
- Masking and crawler detection are imperfect → label estimates clearly and document the impact of proxies, shared networks, static assets and API calls.

## Migration Plan

In `examples/goaccess/README.md`, explain the trust checks before granting access. Verify journal access, configure the site list and install the central pod before starting the agents. Test two nodes before adding the optional Ingress.

For a temporary outage, restore the original node and PVC. Check that queues drain and the report includes buffered requests on their original days. For permanent loss, isolate the failed node so the old receiver cannot return, restore cluster membership and scheduling, then deploy a replacement with a new name, unique selector and fresh claim. Switch the existing Services to the replacement only. Skate refuses to delete a PVC while its home node is unreachable. Leave that claim alone. A fresh database starts with no history. Only surviving queues can replay their buffered data. Automatic backup and recovery of lost history are outside this example.

For removal, remove the Ingress, let queues drain, stop agents, publish a final report, stop the central workload and revoke grants. Preserve the PVC and local state by default. Document destructive cleanup separately, including the effects of namespace removal.
