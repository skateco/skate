# Design

## Context

See proposal.md for why. `skate describe` has a `Describer<T>` trait whose `find` takes
the clap args and whose `print` writes to stdout. `skate logs` calls
`NodeClient::logs(kind, name, namespace, follow, tail)` on every node; the real client
runs the gateway's `Logs` request and prints each `GatewayOutput::Stdout`/`Stderr` chunk
as it arrives. `logs.rs` has three copies of the same fan-out (`log_pod`,
`log_child_pods`, `log_journalctl`): they differ only in the kind string they pass.

## Goals / Non-Goals

**Goals:**
- Typed describe results and a log stream the UI can consume, with `skate describe` and
  `skate logs` printing exactly what they print today.
- `api` stands on its own: nothing in `api` imports from `get`.

**Non-Goals:**
- Filling in `describe pod` and `describe deployment` (no-ops today).
- Any UI, SSE or TypeScript. The UI's log view uses this in the read-only views change.
- Changing the gateway protocol or the skatelet.

## Decisions

### D1. Log output goes to a channel

`NodeClient::logs` takes an `api::LogRequest { kind, name, namespace, follow, tail }` and a
`tokio::sync::mpsc::UnboundedSender<LogChunk>`, where
`LogChunk { node: String, stream: Stdout | Stderr, text: String }`. `gateway_logs` sends
each gateway output chunk on it instead of printing.
Alternative: a `&mut dyn FnMut` callback, as `GatewaySession::run` takes. That was
rejected because a callback ties the reader to the node futures, while a channel lets the
UI's SSE handler read in another task and lets the CLI print while `follow` runs forever.
Unbounded, because log output is already rate-limited by the nodes, and dropping or
blocking a node's chunks would change what `skate logs` prints.

### D2. `api::logs` fans out and reports per node

`api::logs(conns, &LogRequest, tx)` runs the request on every node concurrently and
returns when all finish (never, with `follow`, until cancelled), giving each node's
`Result`. Callers decide what an error means. The CLI keeps today's rule: an error only
if every node failed (listing each message as before), otherwise each node's error on
stderr. The three copies in `logs.rs` become one call with the kind from the identifier
(`pod`, `deployment`, `daemonset`, `cronjob`).

The CLI joins `api::logs` with a loop that prints chunks as they arrive, stdout to stdout
and stderr to stderr. The loop ends when `api::logs` returns and drops the sender, so
output order is the order chunks arrive, as today.

### D3. Describe functions return typed values

`api::describe_node(state, name) -> Option<NodeState>`,
`api::describe_pvc(state, namespace, name) -> Option<PvcDescription>` (the PVC and the
`(pod, node)` pairs that mount it) and
`api::describe_configmap(state, namespace, name) -> Option<ConfigMap>`. `describe.rs` keeps
its text formatting (`describe_pvc`, `describe_configmap`) and calls these. The
`Describer` trait goes, since `find` was its only reason to exist.

### D4. `pod_source` moves to `api`

`get/pod_source.rs` becomes `api/pod_source.rs` unchanged; `get/pod.rs` and
`api::pods` import it from there.

### D5. Pin output first

As in `web-ui-api-groundwork`: before each command moves, a test pins what it prints. For
describe, the existing tests of `describe_pvc` and `describe_configmap` already pin the
text; a new test pins `describe node`'s YAML. For logs, tests with mock nodes pin the request
`skate logs` sends each node and its error rule; the printed text can't be captured today
(only the real gateway path prints), so the chunk tests come with the channel.

## Risks / Trade-offs

- [`NodeClient::logs` is a trait method, so every implementation and mock changes] →
  There is one real client and one mock; the mock gains scripted chunks for the log tests.
- [Printing through a channel could reorder stdout and stderr relative to today] → Chunks
  keep arrival order on one channel, and the CLI writes each as it's received, as the
  callback did.
- [With `follow`, the CLI's print loop must not wait for `api::logs` to return] → The
  print loop and `api::logs` run joined, not one after the other.
