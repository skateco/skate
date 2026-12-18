# Proposal

## Why

To look inside a running container, a user must find the pod's node, start `skate node-shell` there and run `sudo podman exec` with podman's container name. `kubectl exec` users expect one command for this.

## What Changes

- **`skate exec [-n ns] [-c container] [-i] [-t] <target> -- <command>...`**, like `kubectl exec`.
  - The target is a pod, or `deployment/`, `statefulset/` or `daemonset/` and a name. A workload resolves to its first running pod by name.
  - The container is `-c`, else the `kubectl.kubernetes.io/default-container` annotation when the node reports it, else the first container.
  - `-i` passes stdin. `-t` runs the command on a remote terminal, with the local terminal in raw mode and its size sent on each resize.
  - Skate exits with the remote command's exit status.
- **Admin path.** Podman runs pods as root and the deploy credential reaches only the gateway, so the command runs as `sudo podman exec` over the admin credential, with the sudo password.
- **Out of scope:** a gateway operation for exec on the deploy path, ephemeral containers, and `kubectl cp`.

## Capabilities

### New Capabilities

- `pod-exec`: `skate exec`, its targets, container choice, streams and exit status.

### Modified Capabilities

- None. `node-access` already limits the deploy credential to the gateway; exec uses the admin credential.

## Impact

- **CLI:** `src/pod_exec.rs`, registered in `src/skate.rs`.
- **SSH:** `NodeClient::exec_pty_channel` and `ExecChannel::resize` for the remote terminal.
- **Admin path:** `src/admin_session.rs` gains `sudo_stream_command`, `sudo_stream_preamble` and `ClusterAdmin::checked_password`.
- **No change** to the gateway protocol or the skatelet.
