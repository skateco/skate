# Spec Delta

## ADDED Requirements

### Requirement: Pods and nodes reach a Service's virtual IP
A pod on the skate network, the node itself, and a host-network pod SHALL connect to the virtual IP that their node gave a Service. Each node SHALL balance these connections over the Service's backends on all nodes, and the replies SHALL reach the client.

#### Scenario: Pod and backends on other nodes
- **WHEN** a pod on node A connects to a Service whose backends are all on node B
- **THEN** the connection succeeds, and repeated connections are spread over the backends

#### Scenario: Pod and backend on the same node
- **WHEN** a pod on node A connects to a Service with a backend on node A, which can be the client pod itself
- **THEN** the connection succeeds

#### Scenario: Node and ingress
- **WHEN** the node or a host-network pod, such as the ingress, connects to a Service's virtual IP
- **THEN** the connection succeeds for backends on any node

#### Scenario: After a reboot or a firewall flush
- **WHEN** a node reboots, or its nftables rules are flushed
- **THEN** within about 2 seconds after the sync runs again, pods and the node reach virtual IPs again

#### Scenario: No other node takes the traffic
- **WHEN** a node that does not have the virtual IP range as local addresses yet sends traffic to a virtual IP
- **THEN** no other node answers for that address, and no other node's Service gets the traffic

#### Scenario: Virtual IP port with a node-port number
- **WHEN** a client connects to a Service's virtual IP on a port that is also a node port of another Service
- **THEN** the connection goes to the Service of the virtual IP
