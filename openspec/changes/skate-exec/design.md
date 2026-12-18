# Design

## Context

- `skate node-shell` runs a command over the admin credential with `NodeClient::exec_channel` and copies stdin and output with `node_shell::pump`.
- Admin commands run as `sudo -k -S -p '' sh -c '<script>'`. The first stdin line is the password; the script then checks a marker line, so a `NOPASSWD` rule can't pass the password to the command.
- Podman names a pod `<name>.<namespace>` and its containers `<pod>-<container>`. `GetInfo` reports each pod's containers, with the infra container marked.

## Decisions

### D1. Find the pod from cluster state

- Refresh with a pods-only `InfoScope` over the deploy credential, then locate the pod as `skate logs` does. Pods are sorted by name; the first `Running` one is used.
- Connect to that node only, with the admin credential.

### D2. Choose the container

- `-c` must name a container of the pod, else it is an error listing the containers.
- Else the `kubectl.kubernetes.io/default-container` annotation, if the pod's labels carry it. Podman doesn't report pod annotations in `podman pod ps`, so today this applies only when the skatelet reports it as a label. A stale annotation prints a warning and falls back.
- Else the first non-infra container. With several, a `Defaulted container` note goes to stderr, as kubectl prints.

### D3. Quoting

- Each `podman exec` argument is quoted with `shell_quote`. The script, with the stdin guard, is quoted again for `sh -c`. Unlike `sudo_command`, any text is allowed.

### D4. Streams

- **Without `-t`:** the client checks the password with `ClusterAdmin::checked_password` (a `sudo true`, with the usual re-prompts), then opens the exec channel and writes the password and marker lines, then the user's stdin (none without `-i`). Stdout and stderr stay separate.
- **With `-t`:** the channel requests a PTY of the local `TERM` and size. A PTY echoes input, so the command first runs `stty -echo` and prints `SKATE-EXEC-READY`. The client sends the password only after the marker, and drops the marker from the output. The sudo script runs `stty echo` before `podman exec -t`.
- The local terminal is in raw mode while the command runs. Each `SIGWINCH` sends a window change.

### D5. Exit status

- The remote exit status becomes skate's exit status. A channel that ends without one (a signal) is an error, as in `node-shell`.
