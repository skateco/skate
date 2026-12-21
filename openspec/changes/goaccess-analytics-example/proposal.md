# Proposal

## Why

Prometheus shows how much traffic each site receives. Operators also want to see popular URLs, referring sites and estimated daily visitors across ingress nodes without adding tracking scripts to their sites.

## What Changes

- Add an optional example under `examples/goaccess/` for clusters where Podman writes ingress logs to journald.
- Check the running ingress container's logging driver and journal access on every node before installation. Explain that all deploy credential holders can use the agent namespace's grants.
- Run a Vector agent on each node. Mask client addresses and remove sensitive URL data before buffering or forwarding selected records.
- Run a Vector receiver, GoAccess and NGINX in one pod. Generate a private HTML report every minute and keep history on a persistent volume with configurable retention.
- Verify that delayed requests appear in the report after an outage, including across log rotation. Document setup, verification, limitations, recovery from storage loss and removal in plain English.

## Capabilities

### New Capabilities

- `ingress-visitor-analytics`: Collect site traffic across nodes and publish a private GoAccess report from existing ingress logs.

### Modified Capabilities

None.

## Impact

The example assumes a trusted cluster network and trusted deploy credential holders. It needs read access to each node's journal, a dedicated writable state directory on each node, a central volume and three container images. It requires no changes to Skate binaries, default policy, ingress templates, Prometheus or hosted applications. It adds no visitor tracking to the default installation.
