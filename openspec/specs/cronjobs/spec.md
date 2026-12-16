# cronjobs Specification

## Purpose

How skate runs CronJobs on a node: their schedule, their runs, and pausing them.

## Requirements

### Requirement: Suspended CronJobs don't run
A CronJob applied with `spec.suspend: true` SHALL be stored with its timer stopped and disabled, and SHALL NOT run at apply. A run still active SHALL be stopped. Unlike Kubernetes, which lets an active run finish, this keeps volumes still while suspended. Applying it again with `suspend` false or unset SHALL resume its schedule.

#### Scenario: Suspend a CronJob
- **GIVEN** CronJob `web/backup` with an active run
- **WHEN** the user applies `web/backup` with `spec.suspend: true`
- **THEN** the run is stopped, no run starts at its next scheduled time, and `skate get cronjob -n web` shows `SUSPEND` `True`

#### Scenario: Resume a CronJob
- **GIVEN** CronJob `web/backup` is suspended
- **WHEN** the user applies it with `spec.suspend: false`
- **THEN** it runs at its next scheduled time, and `skate get cronjob -n web` shows `SUSPEND` `False`
