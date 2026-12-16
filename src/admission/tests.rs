use super::*;
use crate::test_helpers::tempdir::TempDir;
use k8s_openapi::api::core::v1::Pod;
use serde_yaml::Value;

const POLICY: &str = "/etc/skate/policy.yaml";

fn policy(yaml: &str) -> Policy {
    Policy::parse(yaml, POLICY).unwrap()
}

fn no_grants() -> Policy {
    Policy::defaults_only(POLICY)
}

/// A pod in namespace `web` with `spec` (YAML) merged into a minimal spec.
fn pod(spec: &str) -> Pod {
    pod_with(spec, "")
}

fn pod_with(spec: &str, annotations: &str) -> Pod {
    let mut v: Value = serde_yaml::from_str(
        r#"
apiVersion: v1
kind: Pod
metadata:
  name: app.web
  namespace: web
  labels:
    skate.io/name: app
    skate.io/namespace: web
spec:
  containers:
  - name: app
    image: busybox
"#,
    )
    .unwrap();
    if !spec.trim().is_empty() {
        let extra: serde_yaml::Mapping = serde_yaml::from_str(spec).unwrap();
        let s = v["spec"].as_mapping_mut().unwrap();
        for (k, val) in extra {
            s.insert(k, val);
        }
    }
    if !annotations.trim().is_empty() {
        let a: Value = serde_yaml::from_str(annotations).unwrap();
        v["metadata"]
            .as_mapping_mut()
            .unwrap()
            .insert("annotations".into(), a);
    }
    serde_yaml::from_value(v).unwrap()
}

fn with_container_sc(sc: &str) -> Pod {
    pod(&format!(
        "containers:\n- name: app\n  image: busybox\n  securityContext:\n{}",
        indent(sc, 4)
    ))
}

fn with_init_container_sc(sc: &str) -> Pod {
    pod(&format!(
        "initContainers:\n- name: init\n  image: busybox\n  securityContext:\n{}",
        indent(sc, 4)
    ))
}

fn indent(s: &str, n: usize) -> String {
    s.lines()
        .map(|l| format!("{}{}", " ".repeat(n), l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn host_path_pod(path: &str, read_only: bool) -> Pod {
    pod(&format!(
        r#"
containers:
- name: app
  image: busybox
  volumeMounts:
  - name: h
    mountPath: /h
    readOnly: {}
volumes:
- name: h
  hostPath:
    path: {:?}
"#,
        read_only, path
    ))
}

fn denied(policy: &Policy, pod: &Pod) -> AdmissionError {
    admit_pod(policy, "web", pod).expect_err("pod should be rejected")
}

fn missing(policy: &Policy, pod: &Pod) -> Vec<String> {
    denied(policy, pod)
        .missing
        .iter()
        .map(|p| p.to_string())
        .collect()
}

/// Rejected with no grants, admitted when `grant` (a namespace grant body) is given.
fn needs_grant(pod: &Pod, expected_missing: &str, grant: &str) {
    let m = missing(&no_grants(), pod);
    assert_eq!(m, vec![expected_missing.to_string()]);
    let granted = policy(&format!(
        "version: 1\nnamespaces:\n  web:\n{}\n",
        indent(grant, 4)
    ));
    admit_pod(&granted, "web", pod).expect("granted pod should be admitted");
}

#[test]
fn plain_pod_admitted() {
    admit_pod(&no_grants(), "web", &pod("")).unwrap();
}

// --- pod-level fields -----------------------------------------------------------------

#[test]
fn host_network_needs_grant() {
    needs_grant(
        &pod("hostNetwork: true"),
        "hostNetwork",
        "hostNetwork: true",
    );
    admit_pod(&no_grants(), "web", &pod("hostNetwork: false")).unwrap();
}

#[test]
fn host_pid_needs_grant() {
    needs_grant(&pod("hostPID: true"), "hostPID", "hostPID: true");
}

#[test]
fn host_ipc_needs_grant() {
    needs_grant(&pod("hostIPC: true"), "hostIPC", "hostIPC: true");
}

#[test]
fn host_users_true_needs_grant() {
    needs_grant(&pod("hostUsers: true"), "hostUsers", "hostUsers: true");
    admit_pod(&no_grants(), "web", &pod("hostUsers: false")).unwrap();
}

#[test]
fn sysctls_need_grant() {
    needs_grant(
        &pod("securityContext:\n  sysctls:\n  - name: net.core.somaxconn\n    value: '1024'"),
        "sysctl:net.core.somaxconn",
        "sysctls: [net.core.somaxconn]",
    );
    let p = pod("securityContext:\n  sysctls:\n  - name: kernel.shm_rmid_forced\n    value: '1'");
    let granted = policy("version: 1\nnamespaces:\n  web:\n    sysctls: [net.core.somaxconn]\n");
    assert!(admit_pod(&granted, "web", &p).is_err());
}

#[test]
fn pod_seccomp_unconfined_needs_grant() {
    let p = pod("securityContext:\n  seccompProfile:\n    type: Unconfined");
    needs_grant(&p, "seccompProfile:Unconfined", "seccompUnconfined: true");
    let p = pod(
        "securityContext:\n  seccompProfile:\n    type: Localhost\n    localhostProfile: x.json",
    );
    needs_grant(&p, "seccompProfile:Localhost", "seccompUnconfined: true");
    let p = pod("securityContext:\n  seccompProfile:\n    type: RuntimeDefault");
    admit_pod(&no_grants(), "web", &p).unwrap();
}

#[test]
fn pod_apparmor_unconfined_needs_grant() {
    let p = pod("securityContext:\n  appArmorProfile:\n    type: Unconfined");
    needs_grant(&p, "appArmorProfile:Unconfined", "appArmorUnconfined: true");
    let p = pod("securityContext:\n  appArmorProfile:\n    type: RuntimeDefault");
    admit_pod(&no_grants(), "web", &p).unwrap();
}

#[test]
fn pod_selinux_options_need_grant() {
    let p = pod("securityContext:\n  seLinuxOptions:\n    type: spc_t");
    needs_grant(&p, "seLinuxOptions", "seLinuxOptions: true");
}

#[test]
fn pod_run_as_user_and_group_allowed() {
    let p = pod(
        "securityContext:\n  runAsUser: 0\n  runAsGroup: 0\n  fsGroup: 1000\n  supplementalGroups: [10]",
    );
    admit_pod(&no_grants(), "web", &p).unwrap();
}

// --- container-level fields (containers and initContainers) ----------------------------

#[test]
fn privileged_needs_grant() {
    needs_grant(
        &with_container_sc("privileged: true"),
        "privileged",
        "privileged: true",
    );
    needs_grant(
        &with_init_container_sc("privileged: true"),
        "privileged",
        "privileged: true",
    );
    admit_pod(&no_grants(), "web", &with_container_sc("privileged: false")).unwrap();
}

#[test]
fn capabilities_add_needs_grant() {
    let p = with_container_sc("capabilities:\n  add: [NET_ADMIN]\n  drop: [ALL]");
    needs_grant(&p, "capability:NET_ADMIN", "capabilities: [CAP_NET_ADMIN]");
    needs_grant(
        &with_init_container_sc("capabilities:\n  add: [cap_sys_admin]"),
        "capability:SYS_ADMIN",
        "capabilities: [SYS_ADMIN]",
    );
    // drop alone is always fine
    admit_pod(
        &no_grants(),
        "web",
        &with_container_sc("capabilities:\n  drop: [ALL]"),
    )
    .unwrap();
    // a grant for one capability doesn't cover another
    let granted = policy("version: 1\nnamespaces:\n  web:\n    capabilities: [NET_RAW]\n");
    assert!(admit_pod(&granted, "web", &p).is_err());
}

#[test]
fn unmasked_proc_mount_needs_grant() {
    needs_grant(
        &with_container_sc("procMount: Unmasked"),
        "procMount:Unmasked",
        "unmaskedProcMount: true",
    );
    admit_pod(
        &no_grants(),
        "web",
        &with_container_sc("procMount: Default"),
    )
    .unwrap();
    let e = denied(&no_grants(), &with_container_sc("procMount: Other"));
    assert!(e.violations[0].contains("procMount"), "{}", e);
}

#[test]
fn allow_privilege_escalation_allowed() {
    admit_pod(
        &no_grants(),
        "web",
        &with_container_sc("allowPrivilegeEscalation: true"),
    )
    .unwrap();
}

#[test]
fn container_run_as_user_allowed() {
    admit_pod(
        &no_grants(),
        "web",
        &with_container_sc(
            "runAsUser: 0\nrunAsGroup: 0\nrunAsNonRoot: false\nreadOnlyRootFilesystem: true",
        ),
    )
    .unwrap();
}

#[test]
fn container_seccomp_unconfined_needs_grant() {
    needs_grant(
        &with_container_sc("seccompProfile:\n  type: Unconfined"),
        "seccompProfile:Unconfined",
        "seccompUnconfined: true",
    );
    let e = denied(
        &no_grants(),
        &with_container_sc("seccompProfile:\n  type: Bogus"),
    );
    assert!(e.violations[0].contains("seccompProfile"), "{}", e);
}

#[test]
fn container_apparmor_unconfined_needs_grant() {
    needs_grant(
        &with_init_container_sc("appArmorProfile:\n  type: Unconfined"),
        "appArmorProfile:Unconfined",
        "appArmorUnconfined: true",
    );
}

#[test]
fn container_selinux_options_need_grant() {
    needs_grant(
        &with_container_sc("seLinuxOptions:\n  level: s0:c1,c2"),
        "seLinuxOptions",
        "seLinuxOptions: true",
    );
}

// --- volumes ---------------------------------------------------------------------------

#[test]
fn default_volume_types_allowed() {
    let p = pod(r#"
containers:
- name: app
  image: busybox
  volumeMounts:
  - {name: pvc, mountPath: /a}
  - {name: cm, mountPath: /b}
  - {name: sec, mountPath: /c, subPath: key}
  - {name: tmp, mountPath: /d}
volumes:
- name: pvc
  persistentVolumeClaim: {claimName: data}
- name: cm
  configMap: {name: conf}
- name: sec
  secret: {secretName: creds.web}
- name: tmp
  emptyDir: {medium: Memory}
"#);
    admit_pod(&no_grants(), "web", &p).unwrap();
}

#[test]
fn host_path_needs_grant() {
    let p = host_path_pod("/etc", false);
    let e = denied(&no_grants(), &p);
    let msg = e.to_string();
    // spec scenario: names the namespace, the missing grant and the policy file
    assert!(msg.contains("\"web\""), "{}", msg);
    assert!(msg.contains("hostPath:/etc"), "{}", msg);
    assert!(msg.contains("/etc/skate/policy.yaml"), "{}", msg);
    let m = missing(&no_grants(), &p);
    assert_eq!(m.len(), 1);
    // /etc may itself be a symlink (eg to /private/etc on macOS)
    assert!(m[0].starts_with("hostPath:/etc"), "{}", m[0]);
    assert!(m[0].ends_with(" read-write"), "{}", m[0]);
    let granted = policy("version: 1\nnamespaces:\n  web:\n    hostPath:\n    - prefix: /etc\n");
    admit_pod(&granted, "web", &p).unwrap();
}

#[test]
fn other_volume_types_rejected() {
    for (ty, body) in [
        ("nfs", "{server: x, path: /}"),
        ("iscsi", "{targetPortal: x, iqn: y, lun: 0}"),
        ("csi", "{driver: x}"),
        ("downwardAPI", "{}"),
        ("projected", "{}"),
        ("image", "{reference: busybox}"),
    ] {
        let p = pod(&format!("volumes:\n- name: v\n  {}: {}", ty, body));
        let e = denied(&no_grants(), &p);
        assert!(
            e.violations
                .iter()
                .any(|v| v.contains(&format!("volume type {:?}", ty))),
            "{}",
            e
        );
        // no grant can allow it
        let all = policy(
            "version: 1\nnamespaces:\n  web:\n    privileged: true\n    hostPath:\n    - prefix: /\n",
        );
        assert!(admit_pod(&all, "web", &p).is_err());
    }
}

// --- annotations -----------------------------------------------------------------------

#[test]
fn podman_annotations_rejected_whatever_the_grants() {
    let all = policy(
        "version: 1\nnamespaces:\n  web:\n    privileged: true\n    hostUsers: true\n    seccompUnconfined: true\n",
    );
    for key in [
        "io.podman.annotations.userns",
        "io.podman.annotations.privileged",
        "io.podman.annotations.anything",
        "seccomp.security.alpha.kubernetes.io/pod",
        "container.apparmor.security.beta.kubernetes.io/app",
        "bind-mount-options",
        "run.oci.handler",
    ] {
        let p = pod_with("", &format!("{{{:?}: \"x\"}}", key));
        let e = denied(&all, &p);
        assert!(e.violations.iter().any(|v| v.contains(key)), "{}", e);
    }
    // other annotations, including skate's own, are fine
    admit_pod(
        &no_grants(),
        "web",
        &pod_with("", "{io.skate: \"true\", example.com/team: web}"),
    )
    .unwrap();
}

// --- unknown fields --------------------------------------------------------------------

#[test]
fn unknown_fields_rejected() {
    let all =
        policy("version: 1\nnamespaces:\n  web:\n    privileged: true\n    hostNetwork: true\n");
    for (spec, field) in [
        ("runtimeClassName: krun", "runtimeClassName"),
        (
            "ephemeralContainers:\n- name: dbg\n  image: busybox",
            "ephemeralContainers",
        ),
        (
            "containers:\n- name: app\n  image: busybox\n  volumeDevices:\n  - {name: d, devicePath: /dev/sda}",
            "volumeDevices",
        ),
        (
            "containers:\n- name: app\n  image: busybox\n  ports:\n  - {containerPort: 80, hostPort: 80}",
            "hostPort",
        ),
        (
            "containers:\n- name: app\n  image: busybox\n  volumeMounts:\n  - {name: v, mountPath: /v, mountPropagation: Bidirectional}\nvolumes:\n- {name: v, emptyDir: {}}",
            "mountPropagation",
        ),
        (
            "securityContext:\n  windowsOptions: {hostProcess: true}",
            "windowsOptions",
        ),
    ] {
        let e = denied(&all, &pod(spec));
        assert!(
            e.violations.iter().any(|v| v.contains(field)),
            "{}: {}",
            field,
            e
        );
    }
}

#[test]
fn namespace_mismatch_rejected() {
    let p = pod("");
    let e = admit_pod(&no_grants(), "skate", &p).unwrap_err();
    assert!(
        e.violations
            .iter()
            .any(|v| v.contains("metadata.namespace")),
        "{}",
        e
    );
    assert!(
        e.violations
            .iter()
            .any(|v| v.contains("skate.io/namespace")),
        "{}",
        e
    );
}

// --- grant matching --------------------------------------------------------------------

#[test]
fn host_path_traversal_does_not_escape_prefix() {
    let p =
        policy("version: 1\nnamespaces:\n  web:\n    hostPath:\n    - prefix: /var/lib/skate\n");
    let e = denied(&p, &host_path_pod("/var/lib/skate/../../etc", false));
    assert_eq!(e.missing.len(), 1);
    let Privilege::HostPath { canonical, .. } = &e.missing[0] else {
        panic!("{}", e)
    };
    assert!(canonical.ends_with("etc"), "{}", e);
    assert!(!canonical.to_string_lossy().contains("skate"), "{}", e);
    let m = e.missing[0].to_string();
    assert!(
        m.starts_with("hostPath:/var/lib/skate/../../etc (resolves to "),
        "{}",
        m
    );

    // within the prefix is fine, and a sibling with the same string prefix isn't covered
    admit_pod(
        &p,
        "web",
        &host_path_pod("/var/lib/skate/dns/../ingress", false),
    )
    .unwrap();
    assert!(admit_pod(&p, "web", &host_path_pod("/var/lib/skate-other", false)).is_err());
}

#[test]
fn host_path_sub_path_traversal_rejected() {
    let p =
        policy("version: 1\nnamespaces:\n  web:\n    hostPath:\n    - prefix: /var/lib/skate\n");
    let pod = pod(r#"
containers:
- name: app
  image: busybox
  volumeMounts:
  - {name: h, mountPath: /h, subPath: ../../../etc}
volumes:
- {name: h, hostPath: {path: /var/lib/skate}}
"#);
    let e = denied(&p, &pod);
    assert!(e.violations.iter().any(|v| v.contains("subPath")), "{}", e);
}

#[test]
fn host_path_symlink_is_resolved() {
    let dir = TempDir::new();
    let granted = dir.path().join("granted");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&granted).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    // granted/escape -> ../outside
    std::os::unix::fs::symlink(&outside, granted.join("escape")).unwrap();
    // granted/inner -> granted/real
    std::fs::create_dir_all(granted.join("real")).unwrap();
    std::os::unix::fs::symlink(granted.join("real"), granted.join("inner")).unwrap();

    let p = policy(&format!(
        "version: 1\nnamespaces:\n  web:\n    hostPath:\n    - prefix: {:?}\n",
        granted.display().to_string()
    ));
    let escape = granted.join("escape").display().to_string();
    let e = denied(&p, &host_path_pod(&escape, false));
    assert!(e.missing[0].to_string().contains("resolves to"), "{}", e);

    // and via a missing tail under the symlink
    let escape_tail = granted.join("escape/new/dir").display().to_string();
    assert!(admit_pod(&p, "web", &host_path_pod(&escape_tail, false)).is_err());

    let inner = granted.join("inner").display().to_string();
    admit_pod(&p, "web", &host_path_pod(&inner, false)).unwrap();

    // a prefix that is itself a symlink is resolved too
    let link_prefix = dir.path().join("link-to-outside");
    std::os::unix::fs::symlink(&outside, &link_prefix).unwrap();
    let p = policy(&format!(
        "version: 1\nnamespaces:\n  web:\n    hostPath:\n    - prefix: {:?}\n",
        link_prefix.display().to_string()
    ));
    admit_pod(
        &p,
        "web",
        &host_path_pod(&outside.display().to_string(), false),
    )
    .unwrap();
}

#[test]
fn read_only_grant_refuses_writable_mount() {
    let p = policy(
        "version: 1\nnamespaces:\n  monitoring:\n    hostPath:\n    - prefix: /proc\n      readOnly: true\n",
    );
    let mut writable = host_path_pod("/proc", false);
    writable.metadata.namespace = Some("monitoring".to_string());
    writable.metadata.labels = None;
    let e = admit_pod(&p, "monitoring", &writable).unwrap_err();
    assert_eq!(e.missing.len(), 1);
    assert!(e.missing[0].to_string().contains("read-write"), "{}", e);

    let mut read_only = host_path_pod("/proc", true);
    read_only.metadata.namespace = Some("monitoring".to_string());
    read_only.metadata.labels = None;
    admit_pod(&p, "monitoring", &read_only).unwrap();

    // a read-only mount of a *OrCreate hostPath still writes the host
    let mut creates = pod(r#"
containers:
- name: app
  image: busybox
  volumeMounts:
  - {name: h, mountPath: /h, readOnly: true}
volumes:
- {name: h, hostPath: {path: /proc/x, type: DirectoryOrCreate}}
"#);
    creates.metadata.namespace = Some("monitoring".to_string());
    creates.metadata.labels = None;
    assert!(admit_pod(&p, "monitoring", &creates).is_err());
}

#[test]
fn grants_do_not_leak_across_namespaces() {
    let p = policy("version: 1\nnamespaces:\n  monitoring:\n    hostPID: true\n");
    let e = denied(&p, &pod("hostPID: true"));
    assert_eq!(e.namespace, "web");
    assert_eq!(e.missing, vec![Privilege::HostPID]);
    // unlisted namespace gets the (empty) defaults
    let e = denied(&p, &pod("hostNetwork: true"));
    assert_eq!(e.missing, vec![Privilege::HostNetwork]);
}

#[test]
fn error_lists_every_missing_grant() {
    let p = pod(r#"
hostNetwork: true
hostPID: true
containers:
- name: app
  image: busybox
  securityContext: {privileged: true}
"#);
    let e = denied(&no_grants(), &p);
    let msg = e.to_string();
    for want in ["hostNetwork", "hostPID", "privileged", "\"web\"", POLICY] {
        assert!(msg.contains(want), "{} missing from {}", want, msg);
    }
}

// --- whole resources and the default policy --------------------------------------------

fn load_manifest(yaml: &str, namespace: Option<&str>) -> Vec<SupportedResources> {
    serde_yaml::Deserializer::from_str(yaml)
        .filter_map(|doc| {
            let mut v = Value::deserialize(doc).unwrap();
            if v.is_null() {
                return None;
            }
            if let Some(ns) = namespace {
                v["metadata"]["namespace"] = Value::String(ns.to_string());
            }
            Some(SupportedResources::try_from(&v).unwrap().fixup().unwrap())
        })
        .collect()
}

use serde::Deserialize;

const INFRA: [(&str, &str); 2] = [
    ("ingress", include_str!("../../manifests/ingress.yaml")),
    ("coredns", include_str!("../../manifests/coredns.yaml")),
];

#[test]
fn default_policy_admits_skate_infra() {
    let p = Policy::embedded_default(POLICY);
    for (name, yaml) in INFRA {
        let resources = load_manifest(yaml, None);
        assert!(!resources.is_empty());
        for r in resources {
            admit_resource(&p, &r).unwrap_or_else(|e| panic!("{}: {}", name, e));
        }
    }
}

#[test]
fn default_policy_rejects_skate_infra_in_other_namespaces() {
    let p = Policy::embedded_default(POLICY);
    for ns in ["default", "web", "skate-system"] {
        for (name, yaml) in INFRA {
            for r in load_manifest(yaml, Some(ns)) {
                let e = admit_resource(&p, &r)
                    .expect_err(&format!("{} in {} should be rejected", name, ns));
                assert_eq!(e.namespace, ns);
                assert!(e.missing.contains(&Privilege::HostNetwork), "{}", e);
                assert!(
                    e.missing
                        .iter()
                        .any(|m| matches!(m, Privilege::HostPath { .. })),
                    "{}",
                    e
                );
            }
        }
    }
}

#[test]
fn cronjob_template_and_run_pod_admitted() {
    let yaml = r#"
apiVersion: batch/v1
kind: CronJob
metadata:
  name: backup
  namespace: web
spec:
  schedule: "* * * * *"
  jobTemplate:
    spec:
      template:
        spec:
          restartPolicy: OnFailure
          containers:
          - name: c
            image: busybox
"#;
    let r = load_manifest(yaml, None).remove(0);
    admit_resource(&no_grants(), &r).unwrap();

    let bad = yaml.replace(
        "image: busybox",
        "image: busybox\n            securityContext: {privileged: true}",
    );
    let r = load_manifest(&bad, None).remove(0);
    let e = admit_resource(&no_grants(), &r).unwrap_err();
    assert_eq!(e.missing, vec![Privilege::Privileged]);

    // annotations on the cronjob itself end up on the run's pod
    let annotated = yaml.replace(
        "  namespace: web\n",
        "  namespace: web\n  annotations: {io.podman.annotations.userns: host}\n",
    );
    let r = load_manifest(&annotated, None).remove(0);
    assert!(admit_resource(&no_grants(), &r).is_err());
}

#[test]
fn statefulset_template_admitted_at_apply() {
    let yaml = crate::test_helpers::objects::statefulset_yaml("db", "web", 2, "").replace(
        "      containers:",
        "      hostNetwork: true\n      containers:",
    );
    let r = load_manifest(&yaml, None).remove(0);
    let e = admit_resource(&no_grants(), &r).unwrap_err();
    assert_eq!(e.missing, vec![Privilege::HostNetwork]);
    let ok = load_manifest(
        &crate::test_helpers::objects::statefulset_yaml("db", "web", 2, ""),
        None,
    )
    .remove(0);
    admit_resource(&no_grants(), &ok).unwrap();
}

#[test]
fn deployment_template_admitted_at_apply() {
    let yaml = r#"
apiVersion: apps/v1
kind: Deployment
metadata:
  name: app
  namespace: web
spec:
  replicas: 2
  selector: {}
  template:
    spec:
      hostNetwork: true
      containers:
      - name: c
        image: busybox
"#;
    let r = load_manifest(yaml, None).remove(0);
    let e = admit_resource(&no_grants(), &r).unwrap_err();
    assert_eq!(e.missing, vec![Privilege::HostNetwork]);
    let ok = load_manifest(
        &yaml.replace("hostNetwork: true", "hostNetwork: false"),
        None,
    )
    .remove(0);
    admit_resource(&no_grants(), &ok).unwrap();
}

#[test]
fn non_pod_resources_pass() {
    let yaml = "apiVersion: v1\nkind: Secret\nmetadata: {name: s, namespace: web}\ndata: {}\n";
    let r = load_manifest(yaml, None).remove(0);
    admit_resource(&no_grants(), &r).unwrap();
}

// --- Secret references -----------------------------------------------------------------

/// A pod in `web` referencing `name` in every supported way.
fn secret_ref_pod(name: &str) -> Pod {
    pod(&format!(
        r#"
containers:
- name: app
  image: busybox
  env:
  - name: A
    valueFrom:
      secretKeyRef: {{name: "{name}", key: k}}
  envFrom:
  - secretRef: {{name: "{name}"}}
initContainers:
- name: init
  image: busybox
  env:
  - name: A
    valueFrom:
      secretKeyRef: {{name: "{name}", key: k}}
  envFrom:
  - secretRef: {{name: "{name}"}}
volumes:
- name: s
  secret: {{secretName: "{name}"}}
"#
    ))
}

const SECRET_REF_PATHS: [&str; 5] = [
    "spec.containers[0].env[0].valueFrom.secretKeyRef.name",
    "spec.containers[0].envFrom[0].secretRef.name",
    "spec.initContainers[0].env[0].valueFrom.secretKeyRef.name",
    "spec.initContainers[0].envFrom[0].secretRef.name",
    "spec.volumes[0].secret.secretName",
];

#[test]
fn same_namespace_secret_refs_admitted() {
    admit_pod(&no_grants(), "web", &secret_ref_pod("db.web")).unwrap();
}

#[test]
fn cross_namespace_secret_refs_rejected() {
    let e = denied(&no_grants(), &secret_ref_pod("db.kube-system"));
    assert!(e.missing.is_empty());
    assert_eq!(e.violations.len(), SECRET_REF_PATHS.len(), "{}", e);
    for (v, path) in e.violations.iter().zip(SECRET_REF_PATHS) {
        assert!(v.starts_with(path), "{} should start with {}", v, path);
        assert!(v.contains("\"db.kube-system\""), "{}", v);
        assert!(v.contains("namespace \"kube-system\""), "{}", v);
    }
    let msg = e.to_string();
    for want in ["\"app.web\"", "\"web\"", "\"db.kube-system\""] {
        assert!(msg.contains(want), "{} missing from {}", want, msg);
    }
}

#[test]
fn unqualified_or_malformed_secret_refs_rejected() {
    for name in ["db", "db.web.extra", "DB.web", ".web", "db."] {
        let e = denied(&no_grants(), &secret_ref_pod(name));
        assert_eq!(
            e.violations.len(),
            SECRET_REF_PATHS.len(),
            "{}: {}",
            name,
            e
        );
        for v in &e.violations {
            assert!(v.contains(&format!("{:?}", name)), "{}", v);
            assert!(v.contains("must be <name>.web"), "{}", v);
        }
    }
}

#[test]
fn image_pull_secrets_rejected() {
    let e = denied(
        &no_grants(),
        &pod("imagePullSecrets:\n- name: regcred.web\n"),
    );
    assert_eq!(e.violations.len(), 1, "{}", e);
    let v = &e.violations[0];
    assert!(
        v.starts_with("spec.imagePullSecrets is not supported"),
        "{}",
        v
    );
    assert!(v.contains("podman kube play"), "{}", v);
    assert!(v.contains("on each node"), "{}", v);
}

#[test]
fn userns_mode_follows_host_identity_privileges() {
    let all = policy(
        r#"
version: 1
namespaces:
  web:
    privileged: true
    hostNetwork: true
    hostPID: true
    hostIPC: true
    hostUsers: true
    capabilities: [NET_ADMIN]
    sysctls: [net.core.somaxconn]
    seccompUnconfined: true
    hostPath:
    - prefix: /var/lib/skate-test
"#,
    );
    let mode = |p: &Pod| admit_pod(&all, "web", p).unwrap();

    // no host privileges: private userns, whatever the namespace's grants
    assert_eq!(mode(&pod("")), UsernsMode::Auto);
    assert_eq!(
        admit_pod(&no_grants(), "web", &pod("")).unwrap(),
        UsernsMode::Auto
    );

    for spec in [
        "hostNetwork: true",
        "hostPID: true",
        "hostIPC: true",
        "hostUsers: true",
    ] {
        assert_eq!(mode(&pod(spec)), UsernsMode::Host, "{}", spec);
    }
    assert_eq!(
        mode(&with_container_sc("privileged: true")),
        UsernsMode::Host
    );
    assert_eq!(
        mode(&with_init_container_sc("privileged: true")),
        UsernsMode::Host
    );
    assert_eq!(
        mode(&host_path_pod("/var/lib/skate-test/data", false)),
        UsernsMode::Host
    );

    // granted, but not host identity
    assert_eq!(
        mode(&host_path_pod("/var/lib/skate-test/data", true)),
        UsernsMode::Auto
    );
    assert_eq!(
        mode(&with_container_sc("capabilities: {add: [NET_ADMIN]}")),
        UsernsMode::Auto
    );
    assert_eq!(
        mode(&with_container_sc("seccompProfile: {type: Unconfined}")),
        UsernsMode::Auto
    );
    assert_eq!(
        mode(&pod(
            "securityContext: {sysctls: [{name: net.core.somaxconn, value: '1024'}]}"
        )),
        UsernsMode::Auto
    );
}

#[test]
fn admit_resource_returns_userns_mode_of_started_pod() {
    let infra = Policy::embedded_default(POLICY);
    for (name, yaml) in INFRA {
        for r in load_manifest(yaml, None) {
            let mode = admit_resource(&infra, &r).unwrap();
            if matches!(r, SupportedResources::DaemonSet(_)) {
                // ingress and coredns run with hostNetwork
                assert_eq!(mode, Some(UsernsMode::Host), "{}", name);
            }
        }
    }
    let secret = SupportedResources::Secret(Default::default());
    assert_eq!(admit_resource(&no_grants(), &secret).unwrap(), None);
}

// --- the README's policy example ----------------------------------------------------------

/// The YAML block after the `policy-example` marker in README.md.
fn readme_policy() -> Policy {
    let readme = include_str!("../../README.md");
    let (_, rest) = readme
        .split_once("<!-- policy-example")
        .expect("README.md has a policy-example marker");
    let (_, rest) = rest.split_once("```yaml\n").expect("yaml block");
    let (yaml, _) = rest.split_once("```").expect("end of yaml block");
    Policy::parse(yaml, "README.md").unwrap()
}

fn in_namespace(mut p: Pod, ns: &str) -> Pod {
    p.metadata.namespace = Some(ns.to_string());
    p.metadata.labels = None;
    p
}

#[test]
fn readme_policy_example_is_admitted() {
    let p = readme_policy();

    // monitoring: read-only /proc keeps its own user namespace, writes are refused
    let ro = in_namespace(host_path_pod("/proc", true), "monitoring");
    assert_eq!(admit_pod(&p, "monitoring", &ro).unwrap(), UsernsMode::Auto);
    let rw = in_namespace(host_path_pod("/proc", false), "monitoring");
    assert!(admit_pod(&p, "monitoring", &rw).is_err());

    // backup: read-write /srv/backups runs as host root
    let backup = in_namespace(host_path_pod("/srv/backups/db", false), "backup");
    assert_eq!(admit_pod(&p, "backup", &backup).unwrap(), UsernsMode::Host);

    // other namespaces get the empty defaults
    assert!(admit_pod(&p, "web", &host_path_pod("/proc", true)).is_err());
    assert_eq!(admit_pod(&p, "web", &pod("")).unwrap(), UsernsMode::Auto);

    // and it keeps skate's own infra working, like the built-in default
    for (name, yaml) in INFRA {
        for r in load_manifest(yaml, None) {
            admit_resource(&p, &r).unwrap_or_else(|e| panic!("{}: {}", name, e));
        }
    }
}

#[test]
fn pvc_volumes_of_the_pods_namespace_are_admitted() {
    let p = pod(r#"
containers:
- name: app
  image: busybox
volumes:
- name: a
  persistentVolumeClaim: {claimName: skate-web_data}
- name: b
  persistentVolumeClaim: {claimName: skate-web_data_2}
- name: legacy
  persistentVolumeClaim: {claimName: data}
"#);
    admit_pod(&no_grants(), "web", &p).unwrap();
}

#[test]
fn pvc_volumes_of_other_namespaces_are_rejected() {
    for claim in [
        "skate-blog_data",
        "skate-blog_data_0",
        "x_y",
        "skate-web_data_x",
    ] {
        let p = pod(&format!(
            "containers:\n- name: app\n  image: busybox\nvolumes:\n- name: a\n  persistentVolumeClaim: {{claimName: {claim}}}\n"
        ));
        let e = denied(&no_grants(), &p);
        assert!(e.to_string().contains(claim), "{}", e);
    }
}

#[test]
fn cronjob_pod_carries_the_template_labels() {
    use k8s_openapi::api::core::v1::PodTemplateSpec;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;
    let labels = |pairs: &[(&str, &str)]| {
        Some(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
        )
    };
    let cron_meta = ObjectMeta {
        name: Some("tick".to_string()),
        labels: labels(&[("skate.io/name", "tick"), ("skate.io/hash", "h")]),
        ..Default::default()
    };
    let template = PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: labels(&[
                ("app", "tick"),
                ("skate.io/cronjob", "tick"),
                ("skate.io/template-hash", "t"),
            ]),
            ..Default::default()
        }),
        spec: Some(Default::default()),
    };
    let pod = cronjob_pod(&cron_meta, &template, "crn-tick.pe");
    let got = pod.metadata.labels.unwrap();
    assert_eq!(got["skate.io/cronjob"], "tick");
    assert_eq!(got["skate.io/template-hash"], "t");
    assert_eq!(got["app"], "tick");
    assert_eq!(got["skate.io/hash"], "h");
    assert_eq!(got["skate.io/name"], "tick");
}
