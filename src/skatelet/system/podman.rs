use crate::util::SkateLabels;
use chrono::{DateTime, Local};
use k8s_openapi::api::core::v1::{Container, Pod, PodSpec, PodStatus as K8sPodStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use strum_macros::{Display, EnumString};
use tabled::Tabled;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanSecret {
    #[serde(rename = "ID")]
    pub id: String,
    pub created_at: DateTime<Local>,
    pub updated_at: DateTime<Local>,
    pub spec: PodmanSecretSpec,
    pub secret_data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanSecretSpec {
    pub name: String,
    pub driver: PodmanSecretDriver,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanSecretDriver {
    pub name: String,
    pub options: HashMap<String, String>,
}

#[derive(Clone, Debug, EnumString, Display, Serialize, Deserialize, PartialEq)]
pub enum PodmanPodStatus {
    Created,
    Running,
    Stopped,
    Exited,
    Dead,
    Degraded,
    Error,
}

impl PodmanPodStatus {
    fn to_pod_phase(&self) -> String {
        match self {
            PodmanPodStatus::Running => "Running",
            PodmanPodStatus::Stopped => "Succeeded",
            PodmanPodStatus::Exited => "Succeeded",
            PodmanPodStatus::Dead => "Failed",
            PodmanPodStatus::Degraded => "Running",
            PodmanPodStatus::Created => "Pending",
            PodmanPodStatus::Error => "Failed",
        }
        .to_string()
    }
    fn from_pod_phase(phase: &str) -> Self {
        match phase {
            "Running" => PodmanPodStatus::Running,
            // lossy
            "Succeeded" => PodmanPodStatus::Exited,
            "Failed" => PodmanPodStatus::Dead,
            "Pending" => PodmanPodStatus::Created,
            _ => PodmanPodStatus::Created,
        }
    }
}

#[derive(Tabled, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[tabled(rename_all = "UPPERCASE")]
pub struct PodmanPodInfo {
    pub id: String,
    pub name: String,
    pub status: PodmanPodStatus,
    pub created: DateTime<Local>,
    #[tabled(skip)]
    pub labels: BTreeMap<String, String>,
    #[tabled(skip)]
    pub containers: Option<Vec<PodmanContainerInfo>>,
}

pub enum PodParent {
    DaemonSet,
    Deployment,
    StatefulSet,
}

impl PodmanPodInfo {
    pub fn name(&self) -> String {
        self.labels
            .get(&SkateLabels::Name.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }
    pub fn namespace(&self) -> String {
        self.labels
            .get(&SkateLabels::Namespace.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }
    pub fn deployment(&self) -> String {
        self.labels
            .get(&SkateLabels::Deployment.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }
    pub fn statefulset(&self) -> String {
        self.labels
            .get(&SkateLabels::Statefulset.to_string())
            .cloned()
            .unwrap_or_default()
    }
    pub fn daemonset(&self) -> String {
        self.labels
            .get(&SkateLabels::Daemonset.to_string())
            .cloned()
            .unwrap_or("".to_string())
    }

    pub fn matches_parent_ns_name(
        &self,
        parent: PodParent,
        parent_name: &str,
        parent_ns: &str,
    ) -> bool {
        let ns = match parent_ns.is_empty() {
            true => "",
            false => parent_ns,
        };

        if !ns.is_empty() && self.namespace() != ns {
            return false;
        }

        if !parent_name.is_empty() {
            match parent {
                PodParent::DaemonSet => {
                    if self.daemonset() != parent_name {
                        return false;
                    }
                }
                PodParent::Deployment => {
                    if self.deployment() != parent_name {
                        return false;
                    }
                }
                PodParent::StatefulSet => {
                    if self.statefulset() != parent_name {
                        return false;
                    }
                }
            }
        }

        if ns.is_empty() && parent_name.is_empty() && self.namespace() == "skate" {
            return false;
        }

        true
    }
}

impl From<Pod> for PodmanPodInfo {
    fn from(value: Pod) -> Self {
        PodmanPodInfo {
            id: value.metadata.uid.unwrap_or("".to_string()),
            name: value.metadata.name.unwrap_or("".to_string()),
            status: PodmanPodStatus::from_pod_phase(
                value
                    .status
                    .and_then(|s| s.phase)
                    .unwrap_or("".to_string())
                    .as_str(),
            ),
            created: value
                .metadata
                .creation_timestamp
                .map(|ts| DateTime::from(ts.0))
                .unwrap_or(Local::now()),
            labels: value.metadata.labels.unwrap_or_default(),
            containers: None, // TODO
        }
    }
}

impl From<&PodmanPodInfo> for Pod {
    fn from(val: &PodmanPodInfo) -> Self {
        let pod_prefix = format!("{}-", val.name);
        let containers = val
            .containers
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|c| !c.is_infra(&pod_prefix))
            .map(|c| (c, c.runtime.clone().unwrap_or_default()))
            .map(|(c, runtime)| Container {
                args: runtime.args,
                command: runtime.command,
                env: None,
                env_from: None,
                image: runtime.image,
                image_pull_policy: None,
                lifecycle: None,
                liveness_probe: None,
                name: c.container_name(&pod_prefix),
                ports: None,
                readiness_probe: None,
                resize_policy: None,
                resources: None,
                restart_policy: None,
                security_context: None,
                startup_probe: None,
                stdin: None,
                stdin_once: None,
                termination_message_path: None,
                termination_message_policy: None,
                tty: None,
                volume_devices: None,
                volume_mounts: None,
                working_dir: runtime.working_dir,
            });
        Pod {
            metadata: ObjectMeta {
                annotations: None,
                creation_timestamp: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    DateTime::from(val.created),
                )),
                deletion_grace_period_seconds: None,
                deletion_timestamp: None,
                finalizers: None,
                generate_name: None,
                generation: None,
                labels: match val.labels.len() {
                    0 => None,
                    _ => Some(
                        val.labels
                            .iter()
                            .filter_map(|(k, v)| {
                                if k.starts_with("nodeselector/")
                                    || k.starts_with(
                                        crate::spec::node_helpers::REQUESTS_LABEL_PREFIX,
                                    )
                                {
                                    None
                                } else {
                                    Some((k.clone(), v.clone()))
                                }
                            })
                            .collect(),
                    ),
                },
                managed_fields: None,
                name: Some(val.name.clone()),
                namespace: Some(val.namespace()),
                owner_references: None,
                resource_version: None,
                self_link: None,
                uid: Some(val.id.clone()),
            },
            spec: Some(PodSpec {
                active_deadline_seconds: None,
                affinity: None,
                automount_service_account_token: None,
                containers: containers.collect(),
                dns_config: None,
                dns_policy: None,
                enable_service_links: None,
                ephemeral_containers: None,
                host_aliases: None,
                host_ipc: None,
                host_network: None,
                host_pid: None,
                host_users: None,
                hostname: None,
                image_pull_secrets: None,
                init_containers: None,
                node_name: None,
                node_selector: Some(
                    val.labels
                        .iter()
                        .filter_map(|(k, v)| {
                            if k.starts_with("nodeselector/") {
                                Some((
                                    (*k.clone())
                                        .strip_prefix("nodeselector/")
                                        .unwrap_or(k)
                                        .to_string(),
                                    (*v).clone(),
                                ))
                            } else {
                                None
                            }
                        })
                        .collect::<BTreeMap<String, String>>(),
                )
                .filter(|s| !s.is_empty()),
                os: None,
                overhead: None,
                preemption_policy: None,
                priority: None,
                priority_class_name: None,
                readiness_gates: None,
                resource_claims: None,
                resources: None,
                restart_policy: None,
                runtime_class_name: None,
                scheduler_name: None,
                scheduling_gates: None,
                security_context: None,
                service_account: None,
                service_account_name: None,
                set_hostname_as_fqdn: None,
                share_process_namespace: None,
                subdomain: None,
                termination_grace_period_seconds: None,
                tolerations: None,
                topology_spread_constraints: None,
                volumes: None,
            }), // TODO
            status: Some(K8sPodStatus {
                conditions: None,
                container_statuses: None,
                ephemeral_container_statuses: None,
                host_ip: None,
                host_ips: None,
                init_container_statuses: None,
                message: None,
                nominated_node_name: None,
                phase: Some(val.status.to_pod_phase()),
                pod_ip: None,
                pod_ips: None,
                qos_class: None,
                reason: None,
                observed_generation: None,
                resize: None,
                resource_claim_statuses: None,
                start_time: None,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PodmanContainerInfo {
    pub id: String,
    pub names: String,
    pub status: String,
    pub restart_count: Option<usize>,
    /// The container's configuration from `podman container inspect`. Absent from
    /// `podman pod ps` and from skatelets older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<ContainerRuntimeSpec>,
}

impl PodmanContainerInfo {
    /// Whether this is the pod's infra container, which isn't part of its spec. Older
    /// skatelets don't report it, so fall back to podman's `<id>-infra` naming.
    pub(crate) fn is_infra(&self, pod_prefix: &str) -> bool {
        match &self.runtime {
            Some(r) => r.infra,
            None => !self.names.starts_with(pod_prefix) && self.names.ends_with("-infra"),
        }
    }

    /// The container's name in the manifest: podman names it `<pod name>-<name>`.
    pub(crate) fn container_name(&self, pod_prefix: &str) -> String {
        self.names
            .strip_prefix(pod_prefix)
            .unwrap_or(&self.names)
            .to_string()
    }
}

/// The container configuration skate reports for `skate get pods`: only fields with a
/// faithful Kubernetes form. Environment, mounts and ports are left out on purpose (env
/// holds resolved Secret values and image defaults), so they come from the manifest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerRuntimeSpec {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub infra: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The container's health check status from `podman container inspect`
    /// (`healthy`, `starting`, `unhealthy`), `None` without a health check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

/// `Entrypoint` is an array in newer podman and a space-joined string in older ones.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    Vec(Vec<String>),
    String(String),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            StringOrVec::Vec(v) => v,
            StringOrVec::String(s) => s.split_whitespace().map(str::to_string).collect(),
        }
    }
}

/// The parts of `podman container inspect` output skate reads. Everything else,
/// notably `Config.Env`, is ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanContainerInspect {
    pub id: String,
    #[serde(default)]
    pub is_infra: bool,
    #[serde(default)]
    pub config: PodmanContainerInspectConfig,
    #[serde(default)]
    pub state: PodmanContainerInspectState,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanContainerInspectState {
    /// `Healthcheck` in podman before 4.3.
    #[serde(default, alias = "Healthcheck")]
    health: Option<PodmanContainerInspectHealth>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanContainerInspectHealth {
    #[serde(default)]
    status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PodmanContainerInspectConfig {
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    entrypoint: Option<StringOrVec>,
    #[serde(default)]
    cmd: Option<Vec<String>>,
    #[serde(default)]
    working_dir: Option<String>,
}

impl From<PodmanContainerInspect> for ContainerRuntimeSpec {
    fn from(c: PodmanContainerInspect) -> Self {
        let non_empty = |v: Vec<String>| (!v.is_empty()).then_some(v);
        ContainerRuntimeSpec {
            infra: c.is_infra,
            image: c.config.image.filter(|i| !i.is_empty()),
            command: c
                .config
                .entrypoint
                .map(StringOrVec::into_vec)
                .and_then(non_empty),
            args: c.config.cmd.and_then(non_empty),
            working_dir: c.config.working_dir.filter(|w| !w.is_empty() && w != "/"),
            health: c.state.health.map(|h| h.status).filter(|s| !s.is_empty()),
        }
    }
}

/// Fills each container's `runtime` from `podman container inspect` output.
pub(crate) fn attach_runtime_specs(
    pods: &mut [PodmanPodInfo],
    inspected: Vec<PodmanContainerInspect>,
) {
    let mut by_id: HashMap<String, ContainerRuntimeSpec> = inspected
        .into_iter()
        .map(|c| (c.id.clone(), c.into()))
        .collect();
    for c in pods
        .iter_mut()
        .flat_map(|p| p.containers.iter_mut().flatten())
    {
        c.runtime = by_id.remove(&c.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `podman pod ps --format json`, as an older skatelet reported it.
    const POD_PS: &str = r#"[{"Id":"pod1","Name":"app.web","Status":"Running","Created":"2026-12-01T10:00:00+01:00","Labels":{"skate.io/name":"app","skate.io/namespace":"web"},"Containers":[{"Id":"c-infra","Names":"0123abcd-infra","Status":"running","RestartCount":0},{"Id":"c-app","Names":"app.web-app","Status":"running","RestartCount":2}]}]"#;

    /// `podman container inspect` for the two containers, trimmed. `Env` holds a
    /// resolved Secret value, which must never be reported.
    const INSPECT: &str = r#"[
      {"Id":"c-infra","IsInfra":true,"Config":{"Image":"localhost/podman-pause:5","Entrypoint":["/catatonit","-P"],"Cmd":null,"WorkingDir":"/","Env":[]}},
      {"Id":"c-app","IsInfra":false,"Config":{"Image":"docker.io/library/busybox:latest","Entrypoint":"/bin/sh -c","Cmd":["sleep 3600"],"WorkingDir":"/srv","Env":["PATH=/usr/bin","PASSWORD=hunter2"]}}
    ]"#;

    fn inspected_pods() -> Vec<PodmanPodInfo> {
        let mut pods: Vec<PodmanPodInfo> = serde_json::from_str(POD_PS).unwrap();
        let inspected: Vec<PodmanContainerInspect> = serde_json::from_str(INSPECT).unwrap();
        attach_runtime_specs(&mut pods, inspected);
        pods
    }

    #[test]
    fn live_pod_carries_the_inspected_container_configuration() {
        let pods = inspected_pods();
        let pod: Pod = (&pods[0]).into();
        let containers = pod.spec.unwrap().containers;
        // the infra container isn't part of the spec
        assert_eq!(containers.len(), 1, "{containers:?}");
        let c = &containers[0];
        assert_eq!(c.name, "app");
        assert_eq!(c.image.as_deref(), Some("docker.io/library/busybox:latest"));
        // a space-joined Entrypoint from older podman is split
        assert_eq!(
            c.command,
            Some(vec!["/bin/sh".to_string(), "-c".to_string()])
        );
        assert_eq!(c.args, Some(vec!["sleep 3600".to_string()]));
        assert_eq!(c.working_dir.as_deref(), Some("/srv"));
        assert!(c.env.is_none());
    }

    #[test]
    fn container_health_is_read_from_inspect() {
        let inspect = r#"[
          {"Id":"a","Config":{},"State":{"Health":{"Status":"healthy"}}},
          {"Id":"b","Config":{},"State":{"Healthcheck":{"Status":"unhealthy"}}},
          {"Id":"c","Config":{},"State":{"Health":{"Status":""}}},
          {"Id":"d","Config":{},"State":{"Status":"running"}}
        ]"#;
        let inspected: Vec<PodmanContainerInspect> = serde_json::from_str(inspect).unwrap();
        let health: Vec<Option<String>> = inspected
            .into_iter()
            .map(|c| ContainerRuntimeSpec::from(c).health)
            .collect();
        assert_eq!(
            health,
            [Some("healthy".into()), Some("unhealthy".into()), None, None]
        );
    }

    #[test]
    fn runtime_environment_never_leaves_the_node() {
        let report = serde_json::to_string(&inspected_pods()).unwrap();
        assert!(!report.contains("hunter2"), "{report}");
        assert!(!report.contains("PASSWORD"), "{report}");
        let pod: Pod = (&inspected_pods()[0]).into();
        assert!(!serde_json::to_string(&pod).unwrap().contains("hunter2"));
    }

    #[test]
    fn older_skatelet_reports_still_parse() {
        // what an older skatelet sends: no runtime configuration
        let pods: Vec<PodmanPodInfo> = serde_json::from_str(POD_PS).unwrap();
        let wire = serde_json::to_string(&pods).unwrap();
        assert!(!wire.contains("Runtime"), "{wire}");
        let parsed: Vec<PodmanPodInfo> = serde_json::from_str(&wire).unwrap();
        let pod: Pod = (&parsed[0]).into();
        let containers = pod.spec.unwrap().containers;
        assert_eq!(containers.len(), 1, "{containers:?}");
        assert_eq!(containers[0].name, "app");
        assert!(containers[0].image.is_none());

        // and a new report round-trips
        let wire = serde_json::to_string(&inspected_pods()).unwrap();
        let parsed: Vec<PodmanPodInfo> = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed, inspected_pods());
    }

    /// Bounds how much the inspected configuration adds to `system info` per container
    /// (openspec export-pod-spec-yaml, task 3.4).
    #[test]
    fn runtime_configuration_adds_a_bounded_amount_per_container() {
        let without: Vec<PodmanPodInfo> = serde_json::from_str(POD_PS).unwrap();
        let before = serde_json::to_string(&without).unwrap().len();
        let after = serde_json::to_string(&inspected_pods()).unwrap().len();
        let per_container = (after - before) / 2;
        // image, command, args and working dir of a typical container
        assert!(per_container < 200, "{per_container} bytes per container");
        // a node with 100 such containers grows by about 20 KB
        assert!(per_container * 100 < 20_000);
    }
}
