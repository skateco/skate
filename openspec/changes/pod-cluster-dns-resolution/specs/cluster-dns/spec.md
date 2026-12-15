# Spec Delta

## Purpose

Defines how pods and nodes in a skate cluster resolve cluster service and pod names, and public names, without per-pod configuration.

## ADDED Requirements

### Requirement: Pods resolve cluster names
A pod on the skate network SHALL resolve `<svc>.<ns>.svc.cluster.skate` and `<name>.<ns>.pod.cluster.skate` for objects on any node, with no per-pod configuration. The answers SHALL be the same as the answers the node host gets.

#### Scenario: Service on another node
- **WHEN** a pod on node `a` looks up `web.demo.svc.cluster.skate`, and the Service `web` in namespace `demo` exists
- **THEN** the lookup returns the Service's cluster address

#### Scenario: Pod on another node
- **WHEN** a pod on node `a` looks up the name of a pod that runs on node `b`
- **THEN** the lookup returns the address of that pod on node `b`

### Requirement: Pods resolve public names
A pod on the skate network SHALL resolve names outside `cluster.skate` through the resolvers that the node host uses.

#### Scenario: Public name
- **WHEN** a pod looks up `example.com`
- **THEN** the lookup returns the same addresses as a lookup on the node host

### Requirement: Cluster DNS survives a reboot
After a node restarts, pods on the node SHALL resolve cluster names and public names without manual action, whatever order podman starts the pods in.

#### Scenario: Node reboot
- **WHEN** a node restarts and its pods start again
- **THEN** a pod on that node resolves a Service name and a public name

### Requirement: Pod nameservers come after the cluster resolver
A pod that sets `dnsConfig.nameservers` SHALL get the cluster resolver first and its own nameservers after it.

#### Scenario: Custom nameserver
- **WHEN** a pod sets `dnsConfig.nameservers: [1.1.1.1]`
- **THEN** the pod's resolver configuration names `169.254.53.53`, then `1.1.1.1`
