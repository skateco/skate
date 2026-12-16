# node-host-keys Specification

## Purpose

Defines how skate pins each node's SSH host key and checks it on every connection, so a
host standing in for a node is refused before it receives credentials or Secrets.

## Requirements

### Requirement: Check pinned host keys on CLI connections
When a node has a `host_key` in the cluster config, every SSH connection the CLI makes to
it, as the deploy or the admin user, SHALL be refused unless the node presents that key.
The error SHALL name the node, the pinned and presented SHA256 fingerprints, and
`skate cluster pin-host-keys --node <name> --replace`.

#### Scenario: Node presents its pinned key
- **WHEN** `skate get pods` connects to node `n1` and `n1` presents its pinned key
- **THEN** the command proceeds as before

#### Scenario: Node presents another key
- **WHEN** node `n1` presents a key other than its pinned one
- **THEN** the connection is refused before login, and the error names both fingerprints and the re-pin command

### Requirement: Warn about unpinned nodes
A node without `host_key` SHALL still be connected, and the CLI SHALL print one warning
per node per command saying its identity isn't checked and naming `skate cluster pin-host-keys`.

#### Scenario: Cluster from before pinning
- **WHEN** a command connects to a node with no `host_key`
- **THEN** it works as before and prints the warning once for that node

### Requirement: Pin on node creation
`skate create node` SHALL read the node's host key before logging in and store it as the
node's `host_key`. It SHALL accept the key only if: it matches `--host-key-fingerprint`
when given; else `~/.ssh/known_hosts` lists it for the host; else the user confirms the
shown fingerprint, or there is no terminal to ask on, in which case it SHALL say it pinned
the key. A known_hosts entry with a different key, a fingerprint mismatch or a declined
prompt SHALL fail the command before it logs in. Re-creating a node at the same host and
port SHALL require its pinned key.

#### Scenario: Fingerprint given
- **WHEN** `skate create node --host-key-fingerprint SHA256:abc ...` runs and the node presents a key with another fingerprint
- **THEN** the command fails before logging in and the config is unchanged

#### Scenario: Scripted creation
- **WHEN** `skate create node` runs without a terminal and known_hosts doesn't list the host
- **THEN** the presented key is pinned and a line says so

### Requirement: Pin and re-pin existing nodes
`skate cluster pin-host-keys` SHALL pin every node (or each `--node`) without a key, by the
same acceptance rules, asking unless `-y`. Nodes already pinned SHALL be left unchanged
unless `--replace` is given; with it, a changed key SHALL be shown next to the pinned one
and asked about. `--host-key-fingerprint` SHALL require exactly one `--node`. Keys pinned
SHALL be saved even if other nodes fail, and the command SHALL then fail naming those.

#### Scenario: Reinstalled node
- **WHEN** `skate cluster pin-host-keys --node n1 --replace -y` runs and `n1` presents a new key
- **THEN** the new key replaces the pinned one in the config

#### Scenario: Already pinned
- **WHEN** `skate cluster pin-host-keys` runs without `--replace` and `n1` is pinned
- **THEN** `n1`'s key is unchanged, whatever it presents

### Requirement: Check the target's key on node-to-node transfers
For a volume send or transfer probe to a target with a pinned key, the CLI SHALL pass the
key in the request, and the source node SHALL refuse a target presenting another key
before logging in. With no pinned key the request SHALL omit the field and the source
SHALL accept the target.

#### Scenario: Target impersonated during a move
- **WHEN** a volume move's target presents a key other than its pinned one to the source
- **THEN** the source refuses it before asking the CLI for a signature, and the move fails with both fingerprints
