# Tasks

## 1. Protocol (D1, D5, D6)

- [x] 1.1 `VERSION = 3`; `Request::Lease { command }`, `LEASE_EVENT`, `LeaseHolder`; `Request::Apply.expect: Option<Expected>` (serialized only when set). Verify: protocol round-trip tests; an apply without `expect` serializes as before.

## 2. Gateway (D1, D5)

- [x] 2.1 Lease: `flock` on `<var>/write-lease`, holder written, `granted` event, held until input ends or times out; busy sends the holder and fails. Ends the session. Verify: gateway tests "lease granted and released at end of input", "second lease sees the holder", "lease after release is granted".
- [x] 2.2 Compare-and-set: with `expect`, one object only, per-object `flock`, compare with the node's copy, refuse on mismatch. Verify: gateway tests for matching, changed, unexpected copy, and missing copy.

## 3. CLI lease (D2, D3, D4)

- [x] 3.1 `NodeClient::take_write_lease` holds a gateway session with a heartbeat; `WriteLease::acquire` takes every node in name order, backs off and retries on busy, gives up after 2 min. Verify: tests with mock nodes for order, release on busy, waiting message, timeout error naming the holder.
- [x] 3.2 `WriteLease::acquire` / `unless_dry_run` before the refresh in apply, delete, rollout, drain, cluster reschedule, create node and UI write actions. Verify: apply test that the lease is taken before the refresh.

## 4. Expected copies (D5)

- [x] 4.1 `plan_all` sets `expect` on the first Create/Clobber per object and node; `run_planned` sends it. Verify: scheduler tests for absent, present, and a delete-then-create pod carrying none; full `cargo test`.
