# Tasks

## 1. Test VMs and spike: podman user-namespace support

- [x] 1.1 Add a Lima backend to hack/clusterplz (`DRIVER=lima DISTRO=ubuntu|fedora`). Ship a node template at hack/lima/skate-node.yaml with `vmType: vz`, `mounts: []`, and two networks: vzNAT, which the host can reach (used as skate's `--host`), and `lima: user-v2`, which links the VMs to each other (`--peer-host`). vzNAT alone isolates VMs from each other. Also provision a `skateadmin` user with password sudo and no NOPASSWD. Keep the multipass backend as the default. Verified by: `DRIVER=lima DISTRO=fedora hack/clusterplz create` brings up 2 nodes that can ping each other's IPs, `ssh skateadmin@<ip> sudo -n true` fails (password required), and `hack/clusterplz ips` lists both nodes.
- [x] 1.2 On each target distro (Ubuntu 24.04 and Fedora 42/43 on the 1.1 VMs; FCOS stable via hack/coreos), check whether `podman kube play` honours `--userns=auto`, `hostUsers: false` and skatelet-set userns annotations. Record the results as a version table in design.md. Verified by: the table names the podman and kernel floor for each distro.
- [x] 1.3 Under `userns=auto`, test each allowed volume type (named volume, configMap, secret, emptyDir) and a granted hostPath via idmapped mount. Record read/write behaviour and host ownership afterwards in design.md. Verified by: the recorded results confirm hostPath ownership is unchanged.
- [x] 1.4 Settle the mechanism (flag, manifest field or annotation) and the podman version floor. Update design.md D1 and the risks section to match. Verified by: design.md has no remaining "spike" hedges.

## 2. Boundary validation and escaping (fixes a live injection risk)

- [x] 2.1 Add DNS-1123 validation for namespace and name, applied on the node to every resource before scheduling, templating or path construction. Verified by: unit tests cover newline, `/`, uppercase, whitespace and over-length names.
- [x] 2.2 Switch unit/timer templating to explicit systemd-safe escaping instead of handlebars' default HTML escaping. Verified by: unit tests render cron and service units with hostile values, and the output contains no injected directives.
- [x] 2.3 Remove the caller-controlled `--out` path from `skatelet ipvs sync`. Derive the path from the validated service name. Update the unit template. Verified by: a unit test asserts the derived path, and the existing ipvs tests pass.
- [x] 2.4 Mirror name validation in the client for early errors. Verified by: `skate apply` on a manifest with an invalid name fails before connecting, shown by a unit test on the planning path.

## 3. Admission gate and policy (L1)

- [x] 3.1 Define the policy file format (version, defaults, per-namespace grants including hostPath prefixes with readOnly) and a loader that rejects unknown keys. Verified by: unit tests for valid, invalid and missing policy files.
- [x] 3.2 Implement default-deny classification over the field table in design.md D2, covering pod and container security contexts, volume types and the `io.podman.annotations.*` ban. Verified by: one unit test per field in the table, plus an unknown-field test.
- [x] 3.3 Implement grant matching, including hostPath canonicalisation (`..` and symlinks) and readOnly enforcement. Error messages name the namespace, the missing grants and the policy path. Verified by: unit tests for traversal, symlink, read-only and cross-namespace cases.
- [x] 3.4 Wire admission into every pod start path: `apply_play` (pods, deployments, daemonsets) and CronJob job creation. Verified by: tests show a rejected pod never reaches the podman exec mock on either path.
- [x] 3.5 Ship a default policy that grants the `skate` namespace exactly what ingress and coredns need. Verified by: a test admits manifests/ingress.yaml and manifests/coredns.yaml under the default policy and rejects them in any other namespace.
- [x] 3.6 Close cross-namespace Secret references. (a) Make the client's secret-name rewrite (`<name>` to `<name>.<ns>`) cover `env[].valueFrom.secretKeyRef` and `envFrom[].secretRef` for containers and initContainers, and `volumes[].secret`, for bare Pods as well as Deployment, DaemonSet and CronJob templates. (b) Reject `imagePullSecrets` at admission; podman kube play doesn't support it. (c) On the node, reject any Secret reference that isn't `<label>.<pod's namespace>`. Verified by: fixup unit tests for each reference type on both bare Pods and templates; admission tests where same-namespace references are admitted and cross-namespace, unsuffixed and `imagePullSecrets` ones are rejected; and the existing scheduled-pods-admitted tests still passing.

## 4. User-namespace isolation (L1)

- [x] 4.1 Apply the mechanism chosen in 1.4: `userns=auto` by default, `userns=host` only for admitted pods with host-identity grants, on both pod start paths. Verified by: unit tests assert the podman arguments for granted and ungranted pods, including CronJob runs.
- [x] 4.2 Raise the podman version floor and check the kernel in node validation. Verified by: `validate_podman_version` tests reject versions below the new floor, with an error naming the installed and minimum versions.
- [x] 4.3 Add a non-overlapping subuid/subgid allocation for `containers` to node setup. Verified by: a unit test on the allocation function using existing `/etc/subuid` content.
- [x] 4.4 Extend the e2e test so a pod writes `id -u` from inside a container, and assert the host UID is non-zero and unprivileged. Verified by: the e2e test passes on a sind or clusterplz cluster.
- [x] 4.5 Document isolation, the default policy, how to add grants, and the breaking volume-ownership note in README.md (or the docs it links to). Verified by: the documented grant example is admitted by the gate test fixtures.

## 5. Secret redaction

- [x] 5.1 Make `skatelet system info` redact Secret `data`/`stringData` values (keeping the keys) by default. Add an `--include-secret-values` flag, used only by node propagation in `skate create node` (`propagate_static_resources`), which is an admin operation. The gateway (group 6) must not expose the flag. Verified by: unit tests on the info builder for both modes, `skate get secret` showing keys with empty values, and a test that propagation requests values.
- [x] 5.2 Confirm unchanged-secret detection still uses the hash label after redaction. Verified by: a scheduler unit test where reapplying an identical secret is planned as Unchanged.

## 6. Gateway protocol and request routing (L2)

- [x] 6.1 Define the framed protocol: length-prefixed JSON, a hello with version and id, a tagged request enum for the allowlisted operations, streamed output frames, a final status frame, and size limits. Verified by: round-trip and malformed-frame unit tests, including oversize rejection and version mismatch.
- [x] 6.2 Implement `skatelet gateway` (reads one request from stdin/stdout or a socket, validates, admits, dispatches, writes audit records to the journal), reusing the existing apply, delete, info, logs, cordon and create-job handlers. Verified by: unit tests per operation, and a test that non-allowlisted operations are rejected.
- [x] 6.3 Implement `skatelet gateway-client --id <name>`: relay only, no exec or file operations based on input. Verified by: a test that it forwards bytes and injects the bound id into the hello.
- [x] 6.4 Move client operations onto the protocol: apply, delete, get/info, logs (replacing the direct `sudo podman` calls in logs.rs, including the for-loop pipeline), cordon/uncordon and create job. Remove base64 shell pipelines. Verified by: a grep shows no `sudo` in client deploy-path commands, and existing unit tests pass.
- [x] 6.5 Add fuzz or property tests for the frame decoder and manifest decoding in the gateway. Verified by: the fuzz target runs for a fixed budget in `make` or CI without crashing.
- [x] 6.6 Reserve the `skate` namespace (and any namespace the policy marks as admin-only) for the admin path. The gateway rejects deploy-path apply, delete and create-job requests targeting it. Verified by: a gateway unit test where a deploy-path apply into `skate` is rejected and audited, and the admin path still installs ingress and coredns.

## 7. Deploy access path (L3)

- [x] 7.1 Add `skate-gateway.socket` (`Accept=yes`, `SocketGroup=skate-deploy`, mode 0660) and an unsandboxed `skate-gateway@.service` (containers it starts inherit any sandbox; see design D3). Verified by: a gateway request succeeds through the socket on a test node, and a pod it starts can write a granted hostPath and pull an image.
- [x] 7.2 Have the gateway check `SO_PEERCRED` group membership. Verified by: a test node where a non-deploy user connecting to the socket is refused.
- [x] 7.3 Split config into an admin pair (`admin-user`/`admin-key`) and a deploy pair (the existing `default-user`/`default-key`, with node overrides), and make each command pick the correct pair. Verified by: unit tests on credential selection for apply and create node.
- [x] 7.4 Document the deploy-key setup and the invariant from design.md D3 (no caller-controlled code as the deploy UID). Verified by: the docs include the authorized_keys line format produced by setup.

## 8. Admin provisioning (L3)

- [x] 8.1 Define the declarative node spec (packages, containers.conf, hooks, resolver config, rsyslog, subuid, units, policy, deploy user and keys) and generate it from cluster config on the client. Verified by: snapshot tests of the generated spec.
- [x] 8.2 Implement `skatelet admin setup --spec <file> [--dry-run]` to converge the node idempotently, porting the steps from `create/node.rs`. Verified by: on a test node, a second run reports no changes, and `--dry-run` changes nothing.
- [x] 8.3 Have setup install deploy access: the `skate-deploy` user and group, `authorized_keys` lines with `restrict,command="skatelet gateway-client --id <name>"`, and removal of revoked keys. Verified by: on a test node, an added key reaches the gateway, a removed key is refused, and a deploy shell request gets no shell.
- [x] 8.4 Implement the client side: upload a staging directory (binary, sha256, spec) with mode 0600, prompt for the sudo password, run a single `sudo -S -p ''` elevation with the password sent once on channel stdin, and zeroise it afterwards. Never print or log the password. Verified by: on a test node, provisioning succeeds with password sudo and no NOPASSWD entry, a wrong password changes nothing, and the password does not appear in `ps` output captured during the run or in the skate logs.
- [x] 8.5 Verify the binary checksum before install, and abort without touching the existing binary on mismatch. Verified by: a test node run with a tampered binary aborts.
- [x] 8.6 Route upgrades, peer changes and policy changes through the admin path, and remove the `sudo skatelet peers set` and `routes` calls from the deploy path. Verified by: a grep shows no internal skatelet subcommands called from the client deploy path.
- [x] 8.7 Update hack/clusterplz and the install scripts so they no longer configure `NOPASSWD:ALL`, and document admin provisioning in README.md. Verified by: a clusterplz cluster provisions end to end with password sudo.
- [x] 8.8 Let admins grant namespaces: add a policy section (per-namespace grants, same schema as policy.yaml) to the cluster config, merge it with the shipped `skate` grants into the node spec's policy, and reject a config that tries to change the `skate` grants. Verified by: spec generation tests for an added `monitoring` grant and a rejected `skate` override; on a Lima node, re-running create node installs the grant and a pod in that namespace can write its granted hostPath (closing 7.1's remaining check).

## 9. Integration checks

- [x] 9.1 Run the e2e suite on a freshly provisioned cluster (`cargo test --test e2e_test`) with all hack/test-*.yaml manifests. Verified by: everything passes with `userns=auto` and the default policy.
- [x] 9.2 On a test cluster, attempt each attack path from the specs using only the deploy key: a privileged pod, `hostPath: /`, a podman annotation, a name injection, running a shell, using sudo, setting peers, and reading a secret. Verified by: every attempt is refused and audited.
- [ ] 9.3 Confirm `openspec validate rootless-hybrid-hardening --strict` passes, and update the design and specs for anything implementation changed.
- [x] 9.4 Make the e2e harness target any cluster: read the skate context and node names from environment variables (defaulting to today's `sind` values), and document running it against a Lima clusterplz cluster. Verified by: `SKATE_E2E=1 cargo test --test e2e_test` passes against the Lima cluster, including the userns test from 4.4.
- [x] 9.5 Close the gaps from the 9.2 run: (a) `skate apply` (and other deploy commands) exit non-zero when a node rejects a resource; (b) `skatelet gateway-client` fails promptly with a clear error when no hello arrives within a short timeout, instead of hanging; (c) verify live on the Lima cluster what 9.2 left unverified: hand-crafted gateway frames (unknown operations, extra fields, oversized frame, wrong version, a second request, a mismatched hello id), `volumeDevices`, unknown pod fields, seccomp/AppArmor unconfined fields, agent forwarding and scp/sftp as skate-deploy, `describe`/GetInfo redaction, and logs requests for another namespace or arbitrary units. Verified by: unit tests for (a) and (b), and a table of the live results for (c).

## Workflow follow-up

- Archive the change after review.
