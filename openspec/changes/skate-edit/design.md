# Design

## Context

`skate get <kind> <name> -o yaml --neat` prints a stored resource in the form that `skate apply` accepts (`SupportedResources::unfixup`). The deploy path redacts Secret values. `skate get secret --show-values` reads the real values with `cluster_connect_admin` and `SecretValues::Include`. The CLI does not cache cluster state between commands.

## Decisions

- **One read path per kind.** For every kind except Secret, the command refreshes the state with `InfoScope::of([kind])` over the deploy credential. For a Secret, it uses the admin path of `get secret --show-values`. The values stay in memory and in the edit file only. The command does not log them or write them to a cache.
- **Shown manifest.** The command shows the `unfixup` form without `status`, `uid`, `resourceVersion`, `creationTimestamp`, `managedFields` and `generation`. A Secret shows all values in `data` as base64, as `kubectl edit` does. If a value is `<redacted>`, the command stops before it opens the editor.
- **Exact round trip of Secret values.** If the saved `data` is equal to the shown `data` and the file has no `stringData`, the command restores `data` and `stringData` as the user applied them. Thus an edit of other fields does not change the stored values or their form.
- **No change.** The command compares the parsed file with the shown manifest. If they are equal, or if the file is empty after the `#` lines are removed, it prints `Edit cancelled, no changes made.` and exits with status 0.
- **Errors.** A YAML error, more than one resource, a changed kind, name or namespace, a fixup or name validation error, or an apply error reopens the editor. The file then starts with the error as `#` comments. If the user saves the same failed content again, the command stops, keeps the file and gives its path in the error. For a Secret, the command removes the file instead.
- **Edit file.** The command creates the file in the temporary directory with `create_new` and mode `0600`, and removes it on exit, except in the case above.
- **Apply.** The command calls `Apply::apply_supported_resources`, so the write lease, tombstones and the scheduler work as for `skate apply`.
- **Kinds.** Every kind that `skate apply` stores. Nodes and Namespaces are refused. StorageClasses and ClusterIssuers default to the `skate` namespace, all other kinds to `default`.

## Risks / Trade-offs

- [A kept file would hold Secret values in plain text] → The command never keeps the file for a Secret. The user loses the changes instead.
- [A changed apply fails on some nodes] → The editor reopens with the error, and the next save applies the resource again on every node.
