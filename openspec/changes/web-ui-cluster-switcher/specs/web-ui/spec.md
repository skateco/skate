# Spec Delta

## ADDED Requirements

### Requirement: Switch cluster from the header
The UI SHALL offer every cluster in the skate config in its header, with the shown cluster
selected. Choosing another SHALL switch the running UI to it for every open page:
- the old cluster's data SHALL no longer be shown
- the new cluster SHALL be refreshed at once
- open pages SHALL update without a reload

Switching SHALL NOT change the skate config file or the CLI's current context.

#### Scenario: Switch
- **WHEN** the user chooses cluster `lab` while viewing `home`
- **THEN** every open page shows that it is waiting for `lab`'s first refresh, then shows `lab`'s data, and `~/.skate/config.yaml` is unchanged

#### Scenario: Refresh in flight
- **WHEN** a refresh of `home` finishes after the user switched to `lab`
- **THEN** its result is discarded and never shown as `lab`'s

#### Scenario: Unknown cluster
- **WHEN** a switch names a cluster that isn't in the config
- **THEN** it is refused with 404 and the shown cluster doesn't change

#### Scenario: Cross-site switch
- **WHEN** a switch request comes from another origin
- **THEN** it is refused with 403 and the shown cluster doesn't change

#### Scenario: Logs keep their cluster
- **WHEN** the user switches clusters while another page streams logs
- **THEN** that stream continues from the cluster it started on until its page closes

### Requirement: Data names its cluster
Every page's title and every JSON response SHALL name the cluster its data came from.

#### Scenario: JSON after a switch
- **WHEN** a client requests `/api/pods` after a switch to `lab` and before `lab`'s first refresh
- **THEN** the response names `lab` and holds no items
