# Tasks

## 1. Command

- [x] 1.1 Add `EditArgs` and the `Edit` command, and parse `<kind> <name>` and `<kind>/<name>`.
- [x] 1.2 Read the resource over the deploy path, and a Secret with its values over the admin path.
- [x] 1.3 Show the `unfixup` form without server metadata, and a Secret with base64 values in `data`.
- [x] 1.4 Open the editor on a `0600` file, and remove the file on exit.
- [x] 1.5 Cancel on no change, reopen on errors, and keep the file when the user gives up.
- [x] 1.6 Apply through `Apply::apply_supported_resources`, and restore unchanged Secret values in their applied form.

## 2. Checks

- [x] 2.1 Unit tests for the no-change path, the Secret round trip, a changed Secret, a redacted Secret, an apply error and the file mode.
- [x] 2.2 Document `skate edit` in the README.
- [ ] 2.3 Edit a Deployment and a Secret on a sind cluster.
