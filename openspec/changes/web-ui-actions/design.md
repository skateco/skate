# Design

## Context

See proposal.md for why. The UI keeps one active cluster in a watch channel, refreshes it
on an interval into a shared `Snapshot`, and streams logs through a `LogSource` trait, so
router tests can script it. Every non-`GET` request already needs the session cookie and a
same-origin `Origin`. `web-ui-api-actions` gives `api` one typed, non-printing function
per action.

## Goals / Non-Goals

**Goals:**
- The four actions from pages the user already uses, with graded confirmation, never on
  the wrong cluster, and never half-done because a tab closed.

**Non-Goals:**
- Apply (its own change), admin actions, bulk actions, undo.
- An activity log, or progress that other tabs can see.

## Approaches

Agreed in conversation:
- **One request per action (chosen).** A form posts and the response is the outcome. It
  reuses forms, htmx and the existing guard, and is the simplest to secure and test. A
  slow restart holds its request open, which the spawn in D4 makes safe.
- **Background jobs with progress over SSE.** These handle slow actions and show other
  tabs what's happening, but need job state, events and cleanup. Rejected for these four.
  It may suit apply.
- **Shelling out to the `skate` CLI.** Rejected: errors come back as text, and it
  bypasses the UI's chosen cluster.

## Decisions

### D1. Routes

- `GET /actions/{kind}/{namespace}/{name}/{action}` returns the confirm step.
- `POST` to the same path runs the action.
- Nodes use `/actions/node/{name}/{cordon|uncordon}`.
- Unknown kinds or actions, and pairs the spec doesn't allow, are 404.
- With htmx, the confirm step swaps into an actions panel on the page. Without JS, the
  `GET` is a full page with the same form.

### D2. Graded confirmation (agreed)

- The confirm step names the action, the object and the cluster.
- Delete adds a text field labelled with the object's name, and the server checks that
  it matches. On a mismatch it returns 400 with the confirm step again. The check is
  server-side, so it holds without JS.
- Cancel just clears the panel.

### D3. The form names its cluster

The confirm form carries a hidden `cluster` field, set from the snapshot the page was
rendered from. `POST` returns 409 with "The UI switched to `<cluster>`; reload to act
there" if the active cluster differs. The action then runs against that named cluster,
not by reading the channel again, so a switch mid-action can't redirect it.

### D4. Runner: one at a time, and not cancellable

- `AppState` gains `actions: Arc<dyn ActionRunner>`, mirroring `LogSource`. The real
  runner connects to the named cluster, refreshes its state where needed, and calls the
  `api` function. Router tests use a scripted runner.
- A `tokio::sync::Mutex<()>` held with `try_lock` allows one action at a time; while
  it's held a `POST` gets 409 "Another action is running".
- The handler spawns the action, holding the lock guard inside the task, and awaits the
  `JoinHandle`. If the client goes away, the handler future is dropped but the task runs
  to the end.
- The scheduler that a restart goes through isn't `Send` (its plugins are `dyn` traits
  without `Send`), so the SSH runner runs each action on a blocking thread with
  `Handle::block_on`, rather than making the scheduler `Send`.

### D5. Outcome and refresh

- The response is an outcome fragment in the actions panel:
  - a success line, such as "Restarted Deployment shop/web on home.", or "Started a run
    of CronJob shop/nightly on home, node slop."
  - or the error, listing each node's error
- For delete, nodes that weren't reachable count as failures: "slim couldn't be reached;
  the object may remain there".
- After a delete that succeeded, the panel links back to the list. The detail page then
  shows that the object no longer exists, as it already does for a missing object.
- After any action the runner wakes the poller, via a `Notify` beside the active-cluster
  channel, so a refresh starts at once.

### D6. Where the buttons go

- **Detail pages:** an actions bar under the heading, showing only the actions the spec
  allows for that kind.
- **Nodes tab:** a Cordon or Uncordon button per row, chosen from the snapshot's cordon
  state.
- **Delete** is styled as destructive, and set apart from the other actions.

### D7. Run-now job name

`<cronjob>-manual-<unix seconds>`, cut to a DNS-1123 label's 63 characters by shortening
the CronJob's part. The skatelet only validates this name: the run's pod is named after the
CronJob (`crn-<name>.<namespace>`), so the outcome names the CronJob and node, not the
job.

## Risks / Trade-offs

- [A restart's request can run for minutes] → The spinner stays and the action finishes
  even if the tab goes (D4). htmx's default timeout is none.
- [htmx doesn't swap error responses by default, so a 400 or 409 would show nothing] →
  The page's htmx config swaps 4xx and 5xx responses too, so refusals and failures show
  in the panel.
- [The `schedule_resources` progress for a restart prints in the terminal running `skate
  ui`] → Acceptable until the apply change, as noted in `web-ui-api-actions`.
- [Testing against `home`, the user's real cluster] → The browser check runs only on
  objects created in a throwaway namespace `skate-ui-test`, which is removed afterwards.
  Existing namespaces aren't touched. Cordon affects a whole node, so it's checked in a
  browser only if the user says yes at the time; otherwise it relies on router tests.
