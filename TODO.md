### TODO

- Install
    - [ ] More idempotent install
    - [ ] Separate peer/private ip for each node.

      Since we use ssh, we need the client reachable ip to communicate, but then we need the private ip for each node to
      reach the other nodes dns
- Scheduling
    - [ ] Respect terminationGracePeriodSeconds when killing pods.
      Possibly already done by podman.
    - [ ] Deployment, Daemonset labels arent respected, need to somehow be added to pods, perhaps prefixed
- Pods
    - [ ] Store manifest in store so CNI plugin can get access
- Namespace
    - [ ] `skate delete namespace` leaves bare Pods and Secrets behind.

      It only deletes resources skatelet tracks in its db (`list_resources_by_namespace` in
      `src/skatelet/delete.rs`): deployments, daemonsets, cronjobs, ingresses, services. Bare Pods
      and Secrets aren't in the db, so they stay on the nodes while the command reports success.
      Either track them in the db or also delete podman pods/secrets labelled with the namespace.
- CronJob
    - [ ] logs for cronjobs across runs
    - [ ] ForbidConcurrent
- Secret
    - [ ] Support private registry secrets
        - WONTFIX: This is done in k8s by attaching the secret to the default service account, or by adding the
          secret
          to the pod manifest. Since we don't want to have to deal with creating service accounts, and since podman
          kube play doesn't support imagePullSecrets, one has to login to the registry manually per node.
    -
- ClusterIssuer
    - [ ] email
- Volumes
    - [ ] Create path on host if it doesn't exist like docker (maybe there's a flag for that).

- Networking
    - [ ] Debug why setting up routes again breaks existing container -> route
        - Most likely to do with force deleting the podman network
    - [ ] Vpn like wireguard etc
- DNS
    - [ ] something more barebones than coredns??
    - [ ] Leave resolvd in place: dns should fallback to host dns
- Ingress
    - [ ] Support gateway api
    - [ ] Recreate & fix whatever breaks the sighup reload.
- OCI
    - [ ] Get pod config from store and not podman
- ConfigMap
    - [ ] Store on disk and load via kube play --configmap

- Service
    - [ ] use quorum_up and quorum_down in keepalived to toggle a 503 in ingress.

- [ ] Skate in podman/docker SIND. Copy Kinder node.

### Known bugs

Found while building `skate ui` (PRs #339 to #347).

- CLI
    - [ ] `--context` is ignored by `skate apply` and `skate cluster reschedule`.

      They pass `config.current_context` to `Config::active_cluster` instead of
      `args.config.context`, so they act on the current context whatever `--context` says.
      `cordon`, `uncordon` and `rollout restart` had the same bug; #346 fixes those.
    - [ ] `skate create job --from cronjob/<name>` panics if the state refresh fails.

      It calls `.expect("failed to refresh state")` on `refreshed_state` instead of returning
      the error.
    - [ ] The job name given to `skate create job` is ignored.

      The skatelet validates it but runs the CronJob's own pod (`crn-<name>.<namespace>`),
      so a manual run can't be told apart from a scheduled one by name.
    - [ ] `skate delete <kind>` reports success when a node couldn't be reached.

      Unreachable nodes are left out of the connections, printed on stderr, and the command
      still prints "deleted". The object stays on those nodes.
    - [ ] `skate delete namespace <ns>` prints `deleted namespace <ns>.<ns>`.
- CronJob
    - [ ] `skate delete cronjob` leaves the pod of a manual run behind.

      After `skate create job --from cronjob/hello`, deleting the CronJob (and its namespace)
      left the run's exited pod on its node; only a node shell removes it.
- DaemonSet
    - [ ] `skate get daemonset <name>` lists no pods.

      Pods are matched to a named DaemonSet by their Deployment label, which DaemonSet pods
      don't have. Without a name, pods are counted correctly.
    - [ ] The NODESELECTOR column of `skate get daemonset` is always blank.

      It reads `spec.selector.nodeSelector` as a string; the node selector is the map at
      `spec.template.spec.nodeSelector`.
- Rollout
    - [ ] `skate rollout restart` warns about IPVS cleanup for a Deployment with no Service.

      Stopping each old pod tries to start `skate-ipvsmon-<deployment>.service`, which only
      exists with a Service of the same name, and prints a warning each time.
