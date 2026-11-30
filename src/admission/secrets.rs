// Secret references (design.md, task 3.6). Skate replicates every Secret to every node
// and stores it in podman's secret store as `<name>.<namespace>`, and `skate apply`
// rewrites a pod's references to that form. Podman resolves a reference against the
// whole node store, so a reference to another namespace's `<name>.<other>` would read
// that namespace's Secret. Only `<label>.<pod's namespace>` is admitted.

use crate::validation::parse_fqn;
use k8s_openapi::api::core::v1::Pod;

/// Returns a message for every Secret reference in `pod` that isn't
/// `<dns1123-label>.<namespace>`, and for `imagePullSecrets`.
pub fn check(pod: &Pod, namespace: &str) -> Vec<String> {
    let Some(spec) = pod.spec.as_ref() else {
        return vec![];
    };
    let mut refs: Vec<(String, &str)> = vec![];

    let containers = [
        ("containers", Some(&spec.containers)),
        ("initContainers", spec.init_containers.as_ref()),
    ];
    for (kind, list) in containers {
        for (i, c) in list.into_iter().flatten().enumerate() {
            for (j, e) in c.env.iter().flatten().enumerate() {
                if let Some(r) = e
                    .value_from
                    .as_ref()
                    .and_then(|v| v.secret_key_ref.as_ref())
                {
                    refs.push((
                        format!(
                            "spec.{}[{}].env[{}].valueFrom.secretKeyRef.name",
                            kind, i, j
                        ),
                        &r.name,
                    ));
                }
            }
            for (j, e) in c.env_from.iter().flatten().enumerate() {
                if let Some(r) = e.secret_ref.as_ref() {
                    refs.push((
                        format!("spec.{}[{}].envFrom[{}].secretRef.name", kind, i, j),
                        &r.name,
                    ));
                }
            }
        }
    }
    for (i, v) in spec.volumes.iter().flatten().enumerate() {
        if let Some(name) = v.secret.as_ref().and_then(|s| s.secret_name.as_deref()) {
            refs.push((format!("spec.volumes[{}].secret.secretName", i), name));
        }
    }

    let mut violations: Vec<String> = refs
        .into_iter()
        .filter_map(|(path, name)| {
            let reason = match parse_fqn("Secret reference", name) {
                Ok(fqn) if fqn.namespace == namespace => return None,
                Ok(fqn) => format!("refers to namespace {:?}", fqn.namespace),
                Err(e) => e.to_string(),
            };
            Some(format!(
                "{}: Secret reference {:?} must be <name>.{} (a pod may only use Secrets of its own namespace {:?}): {}",
                path, name, namespace, namespace, reason
            ))
        })
        .collect();

    if spec
        .image_pull_secrets
        .as_ref()
        .is_some_and(|s| !s.is_empty())
    {
        violations.push(
            "spec.imagePullSecrets is not supported: podman kube play does not use it; log in to the registry on each node instead (podman login)".to_string(),
        );
    }
    violations
}
