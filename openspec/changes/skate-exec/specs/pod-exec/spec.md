## Purpose

How `skate exec` runs a command in a pod's container.

## ADDED Requirements

### Requirement: Exec targets
`skate exec` SHALL take a pod name, or `deployment/`, `statefulset/` or `daemonset/` and a name, in the namespace given with `-n` or `default`. A workload SHALL resolve to its first running pod by name. A target with no running pod SHALL be an error.

#### Scenario: Deployment target
- **WHEN** Deployment `api` in `web` has a running pod `api-b` and an exited pod `api-a`
- **THEN** `skate exec -n web deployment/api -- ls` runs `ls` in `api-b`

#### Scenario: No running pod
- **WHEN** pod `web` has exited
- **THEN** `skate exec web -- ls` fails and names the pod's status

### Requirement: Container choice
The command SHALL run in the container named with `-c`, else in the container that the `kubectl.kubernetes.io/default-container` annotation of the pod's applied manifest (the Pod, or its workload's pod template) names, else in the pod's first container. A `-c` name the pod doesn't have SHALL be an error that lists the pod's containers.

#### Scenario: Default container annotation
- **WHEN** Deployment `api` has containers `app` and `sidecar` and its pod template has the annotation `kubectl.kubernetes.io/default-container: sidecar`
- **THEN** `skate exec deployment/api -- ls` runs `ls` in `sidecar`

#### Scenario: Unknown container
- **WHEN** pod `web` has containers `app` and `sidecar` and the user runs `skate exec -c db web -- ls`
- **THEN** the command fails with a message that lists `app, sidecar`

### Requirement: Streams and exit status
With `-i`, the client SHALL pass stdin to the command. With `-t` and `-i` and a local terminal, the command SHALL run on a remote terminal that follows the local terminal's size. Without `-i` or without a local terminal, the client SHALL ignore `-t`, as kubectl does. If a signal ends the command, the client SHALL exit with 128 plus the signal number. Without `-t`, stdout and stderr SHALL stay separate. The client SHALL exit with the command's exit status. Each argument SHALL reach the command unchanged.

#### Scenario: Interactive shell
- **WHEN** a user runs `skate exec -it web -- sh` on a terminal
- **THEN** an interactive shell starts in the container, and a terminal resize reaches it

#### Scenario: Piped input with a terminal flag
- **WHEN** a user runs `echo hi | skate exec -it web -- cat`
- **THEN** the client prints that it can't use a TTY, and `cat` prints `hi` without a remote terminal

#### Scenario: Exit status
- **WHEN** the command exits with status 3
- **THEN** `skate exec` exits with status 3

#### Scenario: Quoted arguments
- **WHEN** an argument holds spaces, quotes or `$`
- **THEN** the command receives it as one unchanged argument

### Requirement: Exec uses the admin credential
`skate exec` SHALL run `sudo podman exec` on the pod's node over the admin credential, with the sudo password as other admin operations use it. The password SHALL NOT appear in the command's output, its stdin or any argv. The client SHALL NOT read local stdin before it has the password. A password that sudo rejects SHALL end the command without reading the user's input as password attempts.

#### Scenario: Terminal hides the password
- **WHEN** a user runs `skate exec -it web -- sh`
- **THEN** the remote terminal does not echo the sudo password
