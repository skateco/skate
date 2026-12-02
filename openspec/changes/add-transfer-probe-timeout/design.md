# Design

## Context

`transfer_probe::probe_and_save` (called from `create/node.rs` and `upgrade.rs`) connects to the cluster, then `probe_nodes` picks a reference and calls `probe`, which builds a `MoveSigner` and awaits `client.volume_send(Request::TransferProbe { .. })` — the skatelet sends `PROBE_BYTES` (32 MiB) to the reference and reports a `ProbeResult`. `skate cluster probe-transfer` calls `probe_nodes` directly. Nothing is printed until a result or error comes back.

## Goals / Non-Goals

**Goals:** visible start message; 10 s bound on the transfer only for create/upgrade; opt-out flag.

**Non-Goals:** making the bound configurable; changing probe size or the skatelet protocol; adding a bound to `skate cluster probe-transfer`.

## Decisions

- **Timeout location: client side, around `volume_send` only.** `probe` takes an `Option<Duration>` and wraps just the `volume_send(..)` await in `tokio::time::timeout`. Signer setup and the cluster connect stay outside, so the 10 s is "the transfer part". Alternative: send a deadline to the skatelet in the request — more precise but needs a protocol change and a skatelet upgrade on every node; not worth it for an estimate.
- **Timeout is a distinct outcome.** `probe` returns a typed error (e.g. `ProbeError::TimedOut(Duration)` vs `Failed(String)`) so `probe_nodes` can print the specific message: `probing node X's transfer rate to Y took over 10s; skipped. Run 'skate cluster probe-transfer --node X' at another time to measure it.` The node's rate stays as it was, same as any failed probe.
- **Plumbing:** `probe_nodes(cluster, conns, nodes, limit: Option<Duration>)`; `probe_and_save` passes `Some(NODE_SETUP_PROBE_LIMIT)` (10 s const); `cluster probe-transfer` passes `None`. The start line (`- probing node X's transfer rate to Y (32 MiB)...`) is printed in `probe_nodes` before `probe`, so the explicit command gets it too.
- **Flag:** `--skip-transfer-probe` (bool) on `CreateNodeArgs` and upgrade `NodeArgs`; when set, the callers skip `probe_and_save` (upgrade also skips the `needs_probe` check).

## Risks / Trade-offs

- [Dropping the `volume_send` future may leave the remote send running briefly] → dropping the gateway session closes the SSH channel, which ends the skatelet process; the reference's probe sink discards data and exits on EOF. Verify in the e2e/unit test that a timed-out probe doesn't leave the command hanging.
- [Slow-but-working links (< ~3.2 MiB/s) never get a rate from create/upgrade] → the message points to `skate cluster probe-transfer`, which has no bound; moves fall back to the default rate meanwhile.
