# Design

## Context

- `skate node-shell` runs a command over the admin credential with `NodeClient::exec_channel` and copies stdin and output with `node_shell::pump`.
- Admin commands run as `sudo -k -S -p '' sh -c '<script>'`. The first stdin line is the password; the script then checks a marker line, so a `NOPASSWD` rule can't pass the password to the command.
- Podman names a pod `<name>.<namespace>` and its containers `<pod>-<container>`. `GetInfo` reports each pod's containers, with the infra container marked.

## Decisions

### D1. Find the pod from cluster state

- Refresh over the deploy credential with an `InfoScope` of the pods and the stored Pods, Deployments, StatefulSets, DaemonSets and CronJobs, then locate the pod as `skate logs` does. Pods are sorted by name; the first `Running` one is used.
- Connect to that node only, with the admin credential.

### D2. Choose the container

- `-c` must name a container of the pod, else it is an error listing the containers.
- Else the `kubectl.kubernetes.io/default-container` annotation of the pod's applied manifest. `podman kube play` doesn't keep manifest annotations on the pod, so the manifest comes from `pod_source::resolve_source`: the stored Pod record, or the pod template of its workload, while it matches the running pod. An annotation that names no container prints a warning and falls back.
- Else the first non-infra container. With several, a `Defaulted container` note goes to stderr, as kubectl prints.

### D3. Quoting

- Each `podman exec` argument is quoted with `shell_quote`. The script, with the stdin guard, is quoted again for `sh -c`. Unlike `sudo_command`, any text is allowed.

### D4. Streams

- `-t` needs `-i` and a local terminal, as in kubectl. Without `-i`, `-t` is ignored. With `-i` and no local terminal, `-t` is ignored with kubectl's warning `Unable to use a TTY - input is not a terminal or the right kind of file`.
- The client checks the password before it reads the local terminal. Only then does it set raw mode (with `-t`) and start the stdin reader (with `-i`), so a password prompt and the command's stdin never read the terminal at the same time.
- **Without `-t`:** the client checks the password with `ClusterAdmin::checked_password` (a `sudo true`, with the usual re-prompts), then opens the exec channel and writes the password and marker lines, then the user's stdin (none without `-i`). Stdout and stderr stay separate.
- **With `-t`:** the channel requests a PTY of the local `TERM` and size. A PTY echoes input, so the command first runs `stty -echo` and prints `SKATE-EXEC-READY`. The client sends the password and marker lines only after the marker, and drops the marker from the output. It waits at most 15 seconds and 64 KiB of output for the marker. The login shell reads the two lines and gives them to sudo on a pipe (with the `printf` builtin, so the password is in no argv). If sudo rejects the password, sudo reads end of input and exits, and no keystroke becomes a password attempt. The sudo script then takes `/dev/tty` as stdin and runs `stty echo` before `podman exec -t`.
- The local terminal is in raw mode while the command runs. Each `SIGWINCH` sends a window change. On `SIGTERM`, `SIGHUP` or `SIGQUIT`, the client restores the terminal and exits with 128 plus the signal number.

### D5. Exit status

- The remote exit status becomes skate's exit status. If the channel sends an exit signal instead, skate exits with 128 plus the signal number, as kubectl does. A channel that ends with neither is an error, as in `node-shell`.
