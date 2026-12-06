## ADDED Requirements

### Requirement: Search a list
With JavaScript, each list page SHALL offer a search box that shows only the rows whose name contains the typed text, ignoring case, as the user types. The search SHALL be kept in the URL, SHALL still apply after a live update, and SHALL say when no row matches. Without JavaScript, lists SHALL be shown in full with no search box.

#### Scenario: Search pods
- **WHEN** the user types `API` in the Pods page's search box
- **THEN** only pods whose name contains `api` are listed

#### Scenario: Survives an update
- **WHEN** a refresh arrives while the search holds `api`
- **THEN** the list still shows only matching pods, including any new one

#### Scenario: No match
- **WHEN** no row's name contains the search text
- **THEN** the list says nothing matches instead of showing an empty table

### Requirement: Sort a list
With JavaScript, each column header of a list SHALL sort its rows when chosen, ascending first and descending when chosen again, comparing numbers and ages by value. The sort SHALL be kept in the URL and SHALL still apply after a live update, and the sorted column SHALL be marked for assistive technology.

#### Scenario: Sort by age
- **WHEN** the user chooses the AGE header on the Pods page with pods aged `2h`, `5m` and `1d`
- **THEN** the rows are ordered `5m`, `2h`, `1d`, and choosing it again reverses them

#### Scenario: Sort kept after an update
- **WHEN** a refresh arrives while the list is sorted by RESTARTS
- **THEN** the list is still sorted by RESTARTS

### Requirement: Detail page sections
Below its card, a detail page SHALL show the parts of its kind read from the applied manifest: containers and volumes for workloads and pods, ports for a Service, rules for an Ingress, and key names without values for a ConfigMap. It SHALL show the pods behind a Deployment, DaemonSet or CronJob, and the pods mounting a PVC, with the node each runs on. Last, it SHALL show the manifest as applied (as `skate get <kind> <name> -o yaml --neat` prints it), collapsed until opened.

#### Scenario: Service ports
- **WHEN** the user opens the detail page of Service `api` with port 80 targeting 8080
- **THEN** the page lists the port and its target

#### Scenario: ConfigMap keys without values
- **WHEN** the user opens the detail page of ConfigMap `app-config` with key `LOG_LEVEL`
- **THEN** its keys section lists `LOG_LEVEL`, and the value appears only in the manifest once opened

#### Scenario: Manifest stays open
- **WHEN** the user opens the manifest and a refresh arrives
- **THEN** the manifest stays open

## MODIFIED Requirements

### Requirement: Detail page for each object
Every Deployment, DaemonSet, CronJob, pod, Service, Ingress, PVC and ConfigMap in a list
SHALL link to a detail page. The page SHALL open with a card naming the object's kind and
name, holding its actions, its list row's fields with its status as a chip, and its labels.
It SHALL update after each refresh like the lists. Secrets SHALL NOT have a detail page.

#### Scenario: Deployment detail
- **WHEN** the user follows the link for Deployment `api` in `web`
- **THEN** the page shows a card for `api` with its fields, labels and Restart and Delete actions, then its containers with their images, and its pods with their nodes, each pod linking to its own page

#### Scenario: Object removed
- **WHEN** a refresh no longer finds the object a detail page shows
- **THEN** the page says it no longer exists instead of showing stale data

#### Scenario: No secret detail
- **WHEN** a client requests a detail page for a Secret
- **THEN** it gets 404 and no Secret data
