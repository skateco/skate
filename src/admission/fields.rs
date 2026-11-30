// Default-deny field allowlist for pods.
//
// Why walk the serialized pod: skatelet deserializes manifests into k8s-openapi types and
// re-serializes them for `podman kube play`, so podman only ever sees fields k8s-openapi
// knows about. Walking `serde_json::to_value(&pod)` therefore inspects exactly what podman
// will be given. Any key not listed below rejects the pod, including fields a future
// k8s-openapi upgrade adds (eg a new securityContext or volume field), until someone
// classifies them here. Fields that carry host privileges are allowed by the walk only
// because `classify` inspects them; see classify.rs.
//
// `Opaque` subtrees are accepted without inspection. They are used only for
// scheduling-only fields (`affinity`, `topologySpreadConstraints`) that podman ignores,
// for `status`, which podman never reads, and for `imagePullSecrets`, which secrets.rs
// always rejects with its own message.

use serde_json::Value;

#[derive(Debug)]
pub enum Shape {
    /// A scalar (string, number, bool) or null.
    Leaf,
    /// Anything; not inspected.
    Opaque,
    /// An object with only these keys. `kind` names what a key is in errors, eg "field"
    /// or "volume type".
    Obj {
        kind: &'static str,
        fields: &'static [(&'static str, Shape)],
    },
    /// A list whose items all have this shape.
    List(&'static Shape),
    /// An object with arbitrary keys and values of this shape (eg labels).
    Map(&'static Shape),
}

use Shape::{Leaf, List, Map, Opaque};

const fn obj(fields: &'static [(&'static str, Shape)]) -> Shape {
    Shape::Obj {
        kind: "field",
        fields,
    }
}

const LEAVES: Shape = List(&Leaf);
const STRING_MAP: Shape = Map(&Leaf);

const METADATA: Shape = obj(&[
    ("name", Leaf),
    ("namespace", Leaf),
    ("labels", STRING_MAP),
    // checked for podman-interpreted keys in classify.rs
    ("annotations", STRING_MAP),
    ("generation", Leaf),
]);

const SECCOMP_PROFILE: Shape = obj(&[("type", Leaf), ("localhostProfile", Leaf)]);
const APPARMOR_PROFILE: Shape = obj(&[("type", Leaf), ("localhostProfile", Leaf)]);
const SELINUX_OPTIONS: Shape = obj(&[
    ("user", Leaf),
    ("role", Leaf),
    ("type", Leaf),
    ("level", Leaf),
]);

const POD_SECURITY_CONTEXT: Shape = obj(&[
    // only meaningful under userns=host, which needs a host-identity grant (design.md D2)
    ("runAsUser", Leaf),
    ("runAsGroup", Leaf),
    ("runAsNonRoot", Leaf),
    ("fsGroup", Leaf),
    ("supplementalGroups", LEAVES),
    ("sysctls", List(&obj(&[("name", Leaf), ("value", Leaf)]))),
    ("seccompProfile", SECCOMP_PROFILE),
    ("appArmorProfile", APPARMOR_PROFILE),
    ("seLinuxOptions", SELINUX_OPTIONS),
]);

const CONTAINER_SECURITY_CONTEXT: Shape = obj(&[
    ("privileged", Leaf),
    ("capabilities", obj(&[("add", LEAVES), ("drop", LEAVES)])),
    ("procMount", Leaf),
    ("allowPrivilegeEscalation", Leaf),
    ("readOnlyRootFilesystem", Leaf),
    ("runAsUser", Leaf),
    ("runAsGroup", Leaf),
    ("runAsNonRoot", Leaf),
    ("seccompProfile", SECCOMP_PROFILE),
    ("appArmorProfile", APPARMOR_PROFILE),
    ("seLinuxOptions", SELINUX_OPTIONS),
]);

const EXEC_ACTION: Shape = obj(&[("command", LEAVES)]);
const HTTP_GET_ACTION: Shape = obj(&[
    ("host", Leaf),
    (
        "httpHeaders",
        List(&obj(&[("name", Leaf), ("value", Leaf)])),
    ),
    ("path", Leaf),
    ("port", Leaf),
    ("scheme", Leaf),
]);
const TCP_SOCKET_ACTION: Shape = obj(&[("host", Leaf), ("port", Leaf)]);

const PROBE: Shape = obj(&[
    ("exec", EXEC_ACTION),
    ("httpGet", HTTP_GET_ACTION),
    ("tcpSocket", TCP_SOCKET_ACTION),
    ("grpc", obj(&[("port", Leaf), ("service", Leaf)])),
    ("initialDelaySeconds", Leaf),
    ("periodSeconds", Leaf),
    ("timeoutSeconds", Leaf),
    ("successThreshold", Leaf),
    ("failureThreshold", Leaf),
    ("terminationGracePeriodSeconds", Leaf),
]);

const LIFECYCLE_HANDLER: Shape = obj(&[
    ("exec", EXEC_ACTION),
    ("httpGet", HTTP_GET_ACTION),
    ("tcpSocket", TCP_SOCKET_ACTION),
    ("sleep", obj(&[("seconds", Leaf)])),
]);

const KEY_REF: Shape = obj(&[("name", Leaf), ("key", Leaf), ("optional", Leaf)]);

const ENV_VAR: Shape = obj(&[
    ("name", Leaf),
    ("value", Leaf),
    (
        "valueFrom",
        obj(&[
            ("configMapKeyRef", KEY_REF),
            ("secretKeyRef", KEY_REF),
            (
                "fieldRef",
                obj(&[("apiVersion", Leaf), ("fieldPath", Leaf)]),
            ),
            (
                "resourceFieldRef",
                obj(&[
                    ("containerName", Leaf),
                    ("divisor", Leaf),
                    ("resource", Leaf),
                ]),
            ),
        ]),
    ),
]);

const NAME_REF: Shape = obj(&[("name", Leaf), ("optional", Leaf)]);

const CONTAINER: Shape = obj(&[
    ("name", Leaf),
    ("image", Leaf),
    ("imagePullPolicy", Leaf),
    ("command", LEAVES),
    ("args", LEAVES),
    ("workingDir", Leaf),
    // no hostPort/hostIP: publishing on the host is not classified
    (
        "ports",
        List(&obj(&[
            ("containerPort", Leaf),
            ("name", Leaf),
            ("protocol", Leaf),
        ])),
    ),
    ("env", List(&ENV_VAR)),
    (
        "envFrom",
        List(&obj(&[
            ("prefix", Leaf),
            ("configMapRef", NAME_REF),
            ("secretRef", NAME_REF),
        ])),
    ),
    (
        "resources",
        obj(&[("limits", STRING_MAP), ("requests", STRING_MAP)]),
    ),
    // no mountPropagation, recursiveReadOnly or subPathExpr
    (
        "volumeMounts",
        List(&obj(&[
            ("name", Leaf),
            ("mountPath", Leaf),
            ("readOnly", Leaf),
            ("subPath", Leaf),
        ])),
    ),
    ("livenessProbe", PROBE),
    ("readinessProbe", PROBE),
    ("startupProbe", PROBE),
    (
        "lifecycle",
        obj(&[
            ("postStart", LIFECYCLE_HANDLER),
            ("preStop", LIFECYCLE_HANDLER),
        ]),
    ),
    ("securityContext", CONTAINER_SECURITY_CONTEXT),
    ("stdin", Leaf),
    ("stdinOnce", Leaf),
    ("tty", Leaf),
    ("terminationMessagePath", Leaf),
    ("terminationMessagePolicy", Leaf),
    // sidecar init containers
    ("restartPolicy", Leaf),
]);

const KEY_TO_PATH: Shape = List(&obj(&[("key", Leaf), ("path", Leaf), ("mode", Leaf)]));

const VOLUME: Shape = Shape::Obj {
    kind: "volume type",
    fields: &[
        ("name", Leaf),
        // a podman named volume
        (
            "persistentVolumeClaim",
            obj(&[("claimName", Leaf), ("readOnly", Leaf)]),
        ),
        (
            "configMap",
            obj(&[
                ("name", Leaf),
                ("items", KEY_TO_PATH),
                ("defaultMode", Leaf),
                ("optional", Leaf),
            ]),
        ),
        (
            "secret",
            obj(&[
                ("secretName", Leaf),
                ("items", KEY_TO_PATH),
                ("defaultMode", Leaf),
                ("optional", Leaf),
            ]),
        ),
        ("emptyDir", obj(&[("medium", Leaf), ("sizeLimit", Leaf)])),
        // needs a grant, see classify.rs
        ("hostPath", obj(&[("path", Leaf), ("type", Leaf)])),
    ],
};

const POD_SPEC: Shape = obj(&[
    ("containers", List(&CONTAINER)),
    ("initContainers", List(&CONTAINER)),
    ("volumes", List(&VOLUME)),
    // host namespaces and identity, classified
    ("hostNetwork", Leaf),
    ("hostPID", Leaf),
    ("hostIPC", Leaf),
    ("hostUsers", Leaf),
    ("securityContext", POD_SECURITY_CONTEXT),
    ("shareProcessNamespace", Leaf),
    ("restartPolicy", Leaf),
    ("terminationGracePeriodSeconds", Leaf),
    ("activeDeadlineSeconds", Leaf),
    ("hostname", Leaf),
    ("subdomain", Leaf),
    (
        "hostAliases",
        List(&obj(&[("ip", Leaf), ("hostnames", LEAVES)])),
    ),
    ("dnsPolicy", Leaf),
    (
        "dnsConfig",
        obj(&[
            ("nameservers", LEAVES),
            ("searches", LEAVES),
            ("options", List(&obj(&[("name", Leaf), ("value", Leaf)]))),
        ]),
    ),
    // always rejected, with an explanation, in secrets.rs
    ("imagePullSecrets", Opaque),
    ("serviceAccount", Leaf),
    ("serviceAccountName", Leaf),
    ("automountServiceAccountToken", Leaf),
    ("enableServiceLinks", Leaf),
    // scheduling only; skate's scheduler uses nodeName/nodeSelector, podman ignores these
    ("nodeName", Leaf),
    ("nodeSelector", STRING_MAP),
    ("affinity", Opaque),
    ("topologySpreadConstraints", Opaque),
    (
        "tolerations",
        List(&obj(&[
            ("key", Leaf),
            ("operator", Leaf),
            ("value", Leaf),
            ("effect", Leaf),
            ("tolerationSeconds", Leaf),
        ])),
    ),
    ("priority", Leaf),
    ("priorityClassName", Leaf),
    ("schedulerName", Leaf),
]);

pub const POD: Shape = obj(&[
    ("apiVersion", Leaf),
    ("kind", Leaf),
    ("metadata", METADATA),
    ("spec", POD_SPEC),
    ("status", Opaque),
]);

/// Walks `value` against `shape` and returns a message for every disallowed key or
/// mistyped value, with its path (eg `spec.containers[0].volumeDevices`).
pub fn check(value: &Value, shape: &Shape) -> Vec<String> {
    let mut errs = vec![];
    walk(value, shape, "", &mut errs);
    errs
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{}.{}", path, key)
    }
}

fn walk(value: &Value, shape: &Shape, path: &str, errs: &mut Vec<String>) {
    if value.is_null() {
        return;
    }
    let shown = if path.is_empty() { "<root>" } else { path };
    match shape {
        Opaque => {}
        Leaf => {
            if value.is_object() || value.is_array() {
                errs.push(format!("{}: expected a scalar value", shown));
            }
        }
        List(item) => match value.as_array() {
            Some(items) => {
                for (i, v) in items.iter().enumerate() {
                    walk(v, item, &format!("{}[{}]", path, i), errs);
                }
            }
            None => errs.push(format!("{}: expected a list", shown)),
        },
        Map(val) => match value.as_object() {
            Some(m) => {
                for (k, v) in m {
                    walk(v, val, &join(path, k), errs);
                }
            }
            None => errs.push(format!("{}: expected an object", shown)),
        },
        Shape::Obj { kind, fields } => match value.as_object() {
            Some(m) => {
                for (k, v) in m {
                    match fields.iter().find(|(name, _)| name == k) {
                        Some((_, s)) => walk(v, s, &join(path, k), errs),
                        None => errs.push(format!("{}: {} {:?} is not allowed", shown, kind, k)),
                    }
                }
            }
            None => errs.push(format!("{}: expected an object", shown)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_minimal_pod() {
        let v = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "a", "labels": {"x": "y"}},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        assert!(check(&v, &POD).is_empty());
    }

    #[test]
    fn rejects_unknown_fields_anywhere() {
        let cases = [
            (
                json!({"spec": {"ephemeralContainers": []}}),
                "spec: field \"ephemeralContainers\"",
            ),
            (
                json!({"spec": {"runtimeClassName": "krun"}}),
                "spec: field \"runtimeClassName\"",
            ),
            (
                json!({"spec": {"containers": [{"name": "c", "volumeDevices": []}]}}),
                "spec.containers[0]: field \"volumeDevices\"",
            ),
            (
                json!({"spec": {"containers": [{"ports": [{"containerPort": 80, "hostPort": 80}]}]}}),
                "spec.containers[0].ports[0]: field \"hostPort\"",
            ),
            (
                json!({"spec": {"containers": [{"volumeMounts": [{"name": "v", "mountPath": "/a", "mountPropagation": "Bidirectional"}]}]}}),
                "spec.containers[0].volumeMounts[0]: field \"mountPropagation\"",
            ),
            (
                json!({"spec": {"securityContext": {"windowsOptions": {}}}}),
                "spec.securityContext: field \"windowsOptions\"",
            ),
            (
                json!({"metadata": {"ownerReferences": []}}),
                "metadata: field \"ownerReferences\"",
            ),
            (
                json!({"spec": {"volumes": [{"name": "v", "nfs": {"server": "x"}}]}}),
                "spec.volumes[0]: volume type \"nfs\" is not allowed",
            ),
            (
                json!({"spec": {"containers": {}}}),
                "spec.containers: expected a list",
            ),
            (
                json!({"spec": {"hostNetwork": {}}}),
                "spec.hostNetwork: expected a scalar",
            ),
        ];
        for (v, expected) in cases {
            let errs = check(&v, &POD);
            assert!(
                errs.iter().any(|e| e.contains(expected)),
                "expected {:?} in {:?}",
                expected,
                errs
            );
        }
    }
}
