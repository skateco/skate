// Node-side admission (design.md D2, specs/workload-admission). Every pod skatelet starts,
// and every pod template it stores, is checked against the node policy first:
//
// 1. fields.rs: the serialized pod must only contain allowlisted fields (default-deny).
// 2. classify.rs: work out the host privileges the pod needs, and reject anything no
//    grant can allow (eg podman annotations).
// 3. secrets.rs: Secret references must stay within the pod's namespace, and
//    imagePullSecrets is rejected.
// 4. here: subtract the namespace's grants; anything left over rejects the pod.
// 5. here: pick the pod's user namespace mode (design.md D1) from the same
//    classification, so the gate and the mode can't disagree.

mod classify;
mod fields;
pub mod policy;
mod secrets;
mod volumes;

pub use classify::Privilege;
#[cfg(test)]
pub use policy::load_node_policy;
pub use policy::{POLICY_PATH, Policy};

use crate::supported_resources::SupportedResources;
use crate::util::{GetSkateLabels, SkateLabels, get_skate_label_value};
use classify::canonicalize;
use k8s_openapi::api::core::v1::{Pod, PodTemplateSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use policy::{Grants, normalize_capability};
use std::fmt::{Display, Formatter};
use std::path::Path;

#[derive(Debug, PartialEq)]
pub struct AdmissionError {
    pub pod: String,
    pub namespace: String,
    pub policy: String,
    /// Privileges the namespace is not granted.
    pub missing: Vec<Privilege>,
    /// Fields or values that no grant allows.
    pub violations: Vec<String>,
}

impl Display for AdmissionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "admission denied for pod {:?} in namespace {:?}",
            self.pod, self.namespace
        )?;
        if !self.missing.is_empty() {
            let missing: Vec<_> = self.missing.iter().map(|p| p.to_string()).collect();
            write!(
                f,
                "; namespace {:?} is not granted: {}",
                self.namespace,
                missing.join(", ")
            )?;
        }
        if !self.violations.is_empty() {
            write!(f, "; not allowed: {}", self.violations.join(", "))?;
        }
        write!(f, " (policy: {})", self.policy)
    }
}

impl std::error::Error for AdmissionError {}

/// The user namespace a pod is played in, passed to `podman kube play` as `--userns`.
/// See design.md D1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsernsMode {
    /// A private user namespace: container root maps to an unprivileged host UID.
    Auto,
    /// The host user namespace: container root is host root.
    Host,
}

impl UsernsMode {
    pub fn podman_arg(&self) -> &'static str {
        match self {
            UsernsMode::Auto => "--userns=auto",
            UsernsMode::Host => "--userns=host",
        }
    }

    /// `Host` if the pod needs any host-identity privilege, else `Auto`. Only called on
    /// an admitted pod, so every privilege in `needed` is granted.
    ///
    /// A read-only hostPath stays on `Auto`: a plain bind mount never changes host
    /// ownership, and an unprivileged UID can still read world-readable files. A
    /// read-write hostPath needs `Host` to write root-owned files. `hostUsers: true` is
    /// an explicit request for the host user namespace.
    fn for_privileges(needed: &[Privilege]) -> Self {
        let host = needed.iter().any(|p| match p {
            Privilege::Privileged
            | Privilege::HostNetwork
            | Privilege::HostPID
            | Privilege::HostIPC
            | Privilege::HostUsers => true,
            Privilege::HostPath { writable, .. } => *writable,
            Privilege::Capability(_)
            | Privilege::Sysctl(_)
            | Privilege::Seccomp(_)
            | Privilege::AppArmor(_)
            | Privilege::SELinuxOptions
            | Privilege::UnmaskedProcMount => false,
        });
        if host {
            UsernsMode::Host
        } else {
            UsernsMode::Auto
        }
    }
}

fn covered(grants: &Grants, p: &Privilege) -> bool {
    match p {
        Privilege::Privileged => grants.privileged,
        Privilege::HostNetwork => grants.host_network,
        Privilege::HostPID => grants.host_pid,
        Privilege::HostIPC => grants.host_ipc,
        Privilege::HostUsers => grants.host_users,
        Privilege::Capability(cap) => grants
            .capabilities
            .iter()
            .any(|g| normalize_capability(g) == *cap),
        Privilege::HostPath {
            canonical,
            writable,
            ..
        } => grants.host_path.iter().any(|g| {
            // a grant prefix that can't be resolved covers nothing
            let Ok(prefix) = canonicalize(Path::new(&g.prefix)) else {
                return false;
            };
            // component-wise: /var/lib/skate does not cover /var/lib/skate-other
            canonical.starts_with(&prefix) && (!writable || !g.read_only)
        }),
        Privilege::Sysctl(s) => grants.sysctls.iter().any(|g| g == s),
        Privilege::Seccomp(_) => grants.seccomp_unconfined,
        Privilege::AppArmor(_) => grants.app_armor_unconfined,
        Privilege::SELinuxOptions => grants.se_linux_options,
        Privilege::UnmaskedProcMount => grants.unmasked_proc_mount,
    }
}

/// Admits `pod` as a pod of `namespace`. The pod's own namespace fields, if set, must
/// match. Returns the user namespace mode the pod must be played with.
pub fn admit_pod(
    policy: &Policy,
    namespace: &str,
    pod: &Pod,
) -> Result<UsernsMode, AdmissionError> {
    let mut violations = vec![];

    match serde_json::to_value(pod) {
        Ok(v) => violations.extend(fields::check(&v, &fields::POD)),
        Err(e) => violations.push(format!("failed to serialize pod: {}", e)),
    }

    let meta = &pod.metadata;
    if let Some(ns) = meta.namespace.as_deref()
        && ns != namespace
    {
        violations.push(format!(
            "metadata.namespace {:?} does not match namespace {:?}",
            ns, namespace
        ));
    }
    if let Some(ns) = get_skate_label_value(&meta.labels, &SkateLabels::Namespace)
        && ns != namespace
    {
        violations.push(format!(
            "label {} {:?} does not match namespace {:?}",
            SkateLabels::Namespace,
            ns,
            namespace
        ));
    }

    violations.extend(secrets::check(pod, namespace));
    violations.extend(volumes::check(pod, namespace));

    let classification = classify::classify(pod);
    violations.extend(classification.violations);

    let grants = policy.grants_for(namespace);
    let missing: Vec<_> = classification
        .needed
        .iter()
        .filter(|p| !covered(grants, p))
        .cloned()
        .collect();

    if missing.is_empty() && violations.is_empty() {
        return Ok(UsernsMode::for_privileges(&classification.needed));
    }
    Err(AdmissionError {
        pod: meta.name.clone().unwrap_or_default(),
        namespace: namespace.to_string(),
        policy: policy.source.clone(),
        missing,
        violations,
    })
}

fn template_pod(template: &PodTemplateSpec, name: &str) -> Pod {
    let mut metadata = template.metadata.clone().unwrap_or_default();
    if metadata.name.is_none() {
        metadata.name = Some(name.to_string());
    }
    Pod {
        metadata,
        spec: template.spec.clone(),
        status: None,
    }
}

/// The pod a cronjob run starts. Shared with `CronjobController::run` so that apply-time
/// admission checks exactly what the job will play.
pub fn cronjob_pod(metadata: &ObjectMeta, template: &PodTemplateSpec, name: &str) -> Pod {
    let mut pod = Pod {
        spec: template.spec.clone(),
        metadata: metadata.clone(),
        ..Default::default()
    };
    pod.metadata.name = Some(name.to_string());
    // the template's labels (`skate.io/cronjob`, `skate.io/template-hash`, the user's own)
    // go on the pod too, so it can be traced back to its job template
    if let Some(template_labels) = template.metadata.as_ref().and_then(|m| m.labels.clone()) {
        pod.metadata
            .labels
            .get_or_insert_with(Default::default)
            .extend(template_labels);
    }
    if let Some(spec) = pod.spec.as_mut() {
        spec.restart_policy = Some("Never".to_string());
    }
    pod
}

/// Admits every pod `resource` would start: the pod itself, or the pod template of a
/// deployment, statefulset, daemonset or cronjob. Returns the user namespace mode of the pod it
/// starts. Other resources start no pods, always pass and return `None`.
/// Expects `validate_resource_names` to have passed.
pub fn admit_resource(
    policy: &Policy,
    resource: &SupportedResources,
) -> Result<Option<UsernsMode>, AdmissionError> {
    match resource {
        SupportedResources::Pod(p) => {
            admit_pod(policy, &p.metadata.namespaced_name().namespace, p).map(Some)
        }
        SupportedResources::Deployment(d) => {
            let ns = d.metadata.namespaced_name();
            let template = d
                .spec
                .as_ref()
                .map(|s| s.template.clone())
                .unwrap_or_default();
            admit_pod(policy, &ns.namespace, &template_pod(&template, &ns.name)).map(Some)
        }
        SupportedResources::StatefulSet(d) => {
            let ns = d.metadata.namespaced_name();
            let template = d
                .spec
                .as_ref()
                .map(|s| s.template.clone())
                .unwrap_or_default();
            admit_pod(policy, &ns.namespace, &template_pod(&template, &ns.name)).map(Some)
        }
        SupportedResources::DaemonSet(d) => {
            let ns = d.metadata.namespaced_name();
            let template = d
                .spec
                .as_ref()
                .map(|s| s.template.clone())
                .unwrap_or_default();
            admit_pod(policy, &ns.namespace, &template_pod(&template, &ns.name)).map(Some)
        }
        SupportedResources::CronJob(c) => {
            let ns = c.metadata.namespaced_name();
            let template = c
                .spec
                .as_ref()
                .and_then(|s| s.job_template.spec.as_ref())
                .map(|s| s.template.clone())
                .unwrap_or_default();
            // the template's own metadata, and the pod a run actually plays
            admit_pod(policy, &ns.namespace, &template_pod(&template, &ns.name))?;
            let pod_name = format!("crn-{}.{}", ns.name, ns.namespace);
            admit_pod(
                policy,
                &ns.namespace,
                &cronjob_pod(&c.metadata, &template, &pod_name),
            )
            .map(Some)
        }
        SupportedResources::Ingress(_)
        | SupportedResources::Secret(_)
        | SupportedResources::ConfigMap(_)
        | SupportedResources::Service(_)
        | SupportedResources::ClusterIssuer(_)
        | SupportedResources::Namespace(_)
        | SupportedResources::PersistentVolumeClaim(_)
        | SupportedResources::IngressClass(_)
        | SupportedResources::StorageClass(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests;
