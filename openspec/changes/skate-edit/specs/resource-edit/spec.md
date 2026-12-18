# Spec Delta

## Purpose

Let users change one stored resource in an editor, as `kubectl edit` does.

## ADDED Requirements

### Requirement: Edit a resource in an editor
`skate edit <kind> <name> [-n <namespace>]` and `skate edit <kind>/<name>` SHALL open the stored resource as YAML in `$KUBE_EDITOR`, else `$EDITOR`, else `vi`. The YAML SHALL be the form that `skate apply` accepts, without skate's labels and annotations, `status` and server metadata. On save, the command SHALL apply the file through the same path as `skate apply`. It SHALL support every kind that `skate apply` stores, and SHALL refuse Nodes and Namespaces.

#### Scenario: Change an image
- **WHEN** a user runs `skate edit deployment api -n web` and changes the image
- **THEN** skate applies the Deployment with the new image, as `skate apply` would

#### Scenario: Unknown resource
- **WHEN** a user runs `skate edit deployment nope -n web` and no such Deployment exists
- **THEN** the command fails and opens no editor

### Requirement: No change cancels the edit
If the saved file is empty, or holds the same manifest as shown, the command SHALL print `Edit cancelled, no changes made.`, SHALL apply nothing, and SHALL exit with status 0.

#### Scenario: Save without changes
- **WHEN** a user saves the file without changes
- **THEN** the command prints `Edit cancelled, no changes made.` and the cluster does not change

### Requirement: Errors reopen the editor
If the file does not parse, holds more than one resource, changes the kind, name or namespace, or fails to apply, the command SHALL reopen the editor with the error as `#` comments at the top of the file. If the user saves the same failed content again, the command SHALL stop with an error that gives the path of the kept file. For a Secret, the command SHALL remove the file and SHALL NOT give a path.

#### Scenario: Rejected apply
- **WHEN** a node rejects the edited resource
- **THEN** the editor reopens with the rejection at the top of the file

#### Scenario: User gives up
- **WHEN** the editor reopens with an error and the user saves it again without changes
- **THEN** the command fails, and the error gives the path of the file that holds the changes

### Requirement: Secrets show and keep their real values
For a Secret, the command SHALL read the values over the admin credential and SHALL show each value base64-encoded in `data`. It SHALL NOT write the values to the cluster state or to log output. If the saved `data` is equal to the shown `data`, the applied Secret SHALL keep its values in the form the user applied them. If a value is redacted, the command SHALL fail before it opens the editor.

#### Scenario: Secret round trip
- **WHEN** a user applied a Secret with `stringData: {password: hunter2}`, runs `skate edit secret db -n web` and changes only its `type`
- **THEN** the editor shows `password: aHVudGVyMg==` in `data`, and skate applies the Secret with `stringData: {password: hunter2}` and the new `type`

### Requirement: The edit file is private
The command SHALL create the edit file with mode `0600` and SHALL remove it when the command ends, except when the user gives up after an error.

#### Scenario: File removed
- **WHEN** an edit is applied or cancelled
- **THEN** the edit file no longer exists
