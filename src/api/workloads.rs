//! Typed views of workloads: Deployments, StatefulSets, DaemonSets and CronJobs.
use super::{Filter, catalogued};
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::system::podman::{PodParent, PodmanPodInfo, PodmanPodStatus};
use crate::state::state::ClusterState;
use crate::util::{NamespacedName, SkateLabels, get_skate_label_value};
use chrono::{DateTime, Local};
use k8s_openapi::api::batch::v1::CronJob;
use serde::Serialize;
use std::collections::HashMap;

/// How a workload's pods are doing.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct PodCounts {
    /// Pods the workload has, on every node.
    pub total: usize,
    /// Of those, the ones podman reports as running.
    pub running: usize,
    /// When the oldest of them was created, `None` without pods.
    pub oldest_created: Option<DateTime<Local>>,
}

impl PodCounts {
    fn of(pods: &[&PodmanPodInfo]) -> Self {
        PodCounts {
            total: pods.len(),
            running: pods
                .iter()
                .filter(|p| p.status == PodmanPodStatus::Running)
                .count(),
            oldest_created: pods.iter().map(|p| p.created).min(),
        }
    }
}

/// Every pod podman reports, across nodes.
fn all_pods(state: &ClusterState) -> impl Iterator<Item = &PodmanPodInfo> {
    state
        .nodes
        .iter()
        .filter_map(|n| n.host_info.as_ref()?.system_info.as_ref()?.pods.as_ref())
        .flatten()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct DeploymentSummary {
    pub namespace: String,
    pub name: String,
    pub pods: PodCounts,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

/// The Deployments in `state` that `filter` selects, with their pods.
pub(crate) fn deployments(state: &ClusterState, filter: &Filter) -> Vec<DeploymentSummary> {
    let mut pods: HashMap<NamespacedName, Vec<&PodmanPodInfo>> = HashMap::new();
    for p in all_pods(state) {
        let deployment = p.deployment();
        if deployment.is_empty()
            || !p.matches_parent_ns_name(PodParent::Deployment, filter.name(), filter.namespace())
        {
            continue;
        }
        let ns = get_skate_label_value(&Some(p.labels.clone()), &SkateLabels::Namespace)
            .unwrap_or("default".to_string());
        pods.entry(NamespacedName::from(format!("{deployment}.{ns}").as_str()))
            .or_default()
            .push(p);
    }
    catalogued(state, ResourceType::Deployment, filter)
        .into_iter()
        .map(|d| DeploymentSummary {
            namespace: d.name.namespace.clone(),
            name: d.name.name.clone(),
            pods: PodCounts::of(pods.get(&d.name).map(Vec::as_slice).unwrap_or_default()),
            manifest: d.manifest.clone().unwrap_or_default(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct StatefulSetSummary {
    pub namespace: String,
    pub name: String,
    /// `spec.replicas`, 1 when unset.
    pub desired: i32,
    /// Its pods that are ready: running, each container running and healthy or without a
    /// health check (statefulsets design D6).
    pub ready: usize,
    pub pods: PodCounts,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

/// The StatefulSets in `state` that `filter` selects, with their pods.
pub(crate) fn statefulsets(state: &ClusterState, filter: &Filter) -> Vec<StatefulSetSummary> {
    let mut pods: HashMap<String, Vec<&PodmanPodInfo>> = HashMap::new();
    for p in all_pods(state) {
        let sts = p.statefulset();
        if sts.is_empty()
            || !p.matches_parent_ns_name(PodParent::StatefulSet, filter.name(), filter.namespace())
        {
            continue;
        }
        pods.entry(format!("{sts}.{}", p.namespace()))
            .or_default()
            .push(p);
    }
    catalogued(state, ResourceType::StatefulSet, filter)
        .into_iter()
        .map(|s| {
            let own = pods
                .get(&s.name.to_string())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let desired = s
                .manifest
                .as_ref()
                .and_then(|m| serde_yaml::from_value(m.clone()).ok())
                .map(|sts| {
                    crate::supported_resources::SupportedResources::statefulset_replicas(&sts)
                })
                .unwrap_or(1);
            StatefulSetSummary {
                namespace: s.name.namespace.clone(),
                name: s.name.name.clone(),
                desired,
                ready: own
                    .iter()
                    .filter(|p| crate::scheduler::pod_ready(p))
                    .count(),
                pods: PodCounts::of(own),
                manifest: s.manifest.clone().unwrap_or_default(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct DaemonSetSummary {
    pub namespace: String,
    pub name: String,
    /// Nodes it should run on: every node in the cluster.
    pub desired: usize,
    pub pods: PodCounts,
    /// `spec.template.spec.nodeSelector` as `k=v,k2=v2`, empty when there is none.
    pub node_selector: String,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

/// The DaemonSets in `state` that `filter` selects, with their pods.
pub(crate) fn daemonsets(state: &ClusterState, filter: &Filter) -> Vec<DaemonSetSummary> {
    let mut pods: HashMap<String, Vec<&PodmanPodInfo>> = HashMap::new();
    for p in all_pods(state) {
        let daemonset = p.daemonset();
        if daemonset.is_empty()
            || !p.matches_parent_ns_name(PodParent::DaemonSet, filter.name(), filter.namespace())
        {
            continue;
        }
        pods.entry(format!("{daemonset}.{}", p.namespace()))
            .or_default()
            .push(p);
    }
    catalogued(state, ResourceType::DaemonSet, filter)
        .into_iter()
        .map(|d| DaemonSetSummary {
            namespace: d.name.namespace.clone(),
            name: d.name.name.clone(),
            desired: state.nodes.len(),
            pods: PodCounts::of(
                pods.get(&d.name.to_string())
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
            ),
            node_selector: node_selector(d.manifest.as_ref()),
            manifest: d.manifest.clone().unwrap_or_default(),
        })
        .collect()
}

/// The pod template's `nodeSelector` in `manifest`, as `k=v,k2=v2` in key order.
fn node_selector(manifest: Option<&serde_yaml::Value>) -> String {
    let Some(map) = manifest
        .and_then(|m| {
            m.get("spec")?
                .get("template")?
                .get("spec")?
                .get("nodeSelector")
        })
        .and_then(|v| v.as_mapping())
    else {
        return String::new();
    };
    let mut pairs: Vec<String> = map
        .iter()
        .filter_map(|(k, v)| {
            let v = match v {
                serde_yaml::Value::String(s) => s.clone(),
                serde_yaml::Value::Null => String::new(),
                other => serde_yaml::to_string(other).ok()?.trim().to_string(),
            };
            Some(format!("{}={}", k.as_str()?, v))
        })
        .collect();
    pairs.sort();
    pairs.join(",")
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct CronJobSummary {
    pub namespace: String,
    pub name: String,
    pub schedule: String,
    pub time_zone: Option<String>,
    /// `spec.suspend`: a suspended CronJob doesn't run.
    pub suspend: bool,
    pub created_at: DateTime<Local>,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for CronJobSummary {
    fn from(item: &ObjectListItem) -> Self {
        let manifest = item.manifest.clone().unwrap_or_default();
        let spec = serde_yaml::from_value::<CronJob>(manifest.clone())
            .unwrap_or_default()
            .spec
            .unwrap_or_default();
        CronJobSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            schedule: spec.schedule,
            time_zone: spec.time_zone,
            suspend: spec.suspend.unwrap_or(false),
            created_at: item.created_at,
            manifest,
        }
    }
}

/// The CronJobs in `state` that `filter` selects.
pub(crate) fn cronjobs(state: &ClusterState, filter: &Filter) -> Vec<CronJobSummary> {
    catalogued(state, ResourceType::CronJob, filter)
        .into_iter()
        .map(CronJobSummary::from)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PodSummary {
    pub namespace: String,
    pub name: String,
    /// The node podman runs it on.
    pub node: String,
    /// Podman's pod status, eg `Running` or `Degraded`.
    pub status: String,
    /// Containers in the pod, as podman reports them.
    pub containers: usize,
    /// Of those, the ones running.
    pub ready: usize,
    /// Restarts across its containers.
    pub restarts: usize,
    pub created: DateTime<Local>,
    /// The pod as it runs: the runtime's view, with what it doesn't report filled in from
    /// the pod's source.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
    /// What it uses, when its node reported it: only the UI and `skate top` fill it in
    /// (openspec change `pod-usage`, design D5).
    pub usage: Option<super::PodUsage>,
}

/// The pods in `state` that `filter` selects, matched by podman id or skate name.
pub(crate) fn pods(state: &ClusterState, filter: &Filter) -> Vec<PodSummary> {
    pods_where(state, |p| filter.matches(&p.namespace(), &p.id, &p.name()))
}

/// The pods behind workload `name` in `namespace`: those whose skate label for `kind`
/// (`deployment`, `statefulset`, `daemonset` or `cronjob`) names it. Empty for any other kind.
pub(crate) fn workload_pods(
    state: &ClusterState,
    kind: &str,
    namespace: &str,
    name: &str,
) -> Vec<PodSummary> {
    let label = match kind {
        "deployment" => SkateLabels::Deployment,
        "statefulset" => SkateLabels::Statefulset,
        "daemonset" => SkateLabels::Daemonset,
        "cronjob" => SkateLabels::Cronjob,
        _ => return vec![],
    }
    .to_string();
    pods_where(state, |p| {
        p.namespace() == namespace && p.labels.get(&label).map(String::as_str) == Some(name)
    })
}

/// Every pod on node `node`, in every namespace including skate's own: a node's page is
/// about the machine (openspec change `web-ui-node-detail`, design D4).
pub(crate) fn node_pods(state: &ClusterState, node: &str) -> Vec<PodSummary> {
    pods_where(state, |_| true)
        .into_iter()
        .filter(|p| p.node == node)
        .collect()
}

/// Every pod in `state` that `keep` accepts, with the node it runs on.
fn pods_where(state: &ClusterState, keep: impl Fn(&PodmanPodInfo) -> bool) -> Vec<PodSummary> {
    state
        .nodes
        .iter()
        .filter_map(|n| {
            let pods = n.host_info.as_ref()?.system_info.as_ref()?.pods.as_ref()?;
            Some(pods.iter().map(move |p| (n.node_name.as_str(), p)))
        })
        .flatten()
        .filter(|(_, p)| keep(p))
        .map(|(node, p)| {
            let containers = p.containers.as_deref().unwrap_or_default();
            let live = super::pod_source::live_pod(state, p);
            PodSummary {
                namespace: p.namespace(),
                name: p.name(),
                node: node.to_string(),
                status: p.status.to_string(),
                containers: containers.len(),
                ready: containers.iter().filter(|c| c.status == "running").count(),
                restarts: containers
                    .iter()
                    .map(|c| c.restart_count.unwrap_or_default())
                    .sum(),
                created: p.created,
                manifest: serde_yaml::to_value(live).unwrap_or(serde_yaml::Value::Null),
                usage: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::{node_state, stored_record};
    use std::collections::BTreeMap;

    fn pod(name: &str, labels: &[(SkateLabels, &str)], status: PodmanPodStatus) -> PodmanPodInfo {
        let mut l = BTreeMap::from([
            (SkateLabels::Name.to_string(), name.to_string()),
            (SkateLabels::Namespace.to_string(), "web".to_string()),
        ]);
        l.extend(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        PodmanPodInfo {
            id: name.into(),
            name: format!("{name}.web"),
            status,
            created: Local::now(),
            labels: l,
            containers: None,
        }
    }

    fn state() -> ClusterState {
        let mut node = node_state("node-1");
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources = vec![
            stored_record(
                "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers: [{name: app, image: busybox}]\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: agent, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers: [{name: app, image: busybox}]\n",
                |_| {},
            ),
        ];
        si.pods = Some(vec![
            pod(
                "api-1",
                &[(SkateLabels::Deployment, "api")],
                PodmanPodStatus::Running,
            ),
            pod(
                "api-2",
                &[(SkateLabels::Deployment, "api")],
                PodmanPodStatus::Exited,
            ),
            pod(
                "agent-1",
                &[(SkateLabels::Daemonset, "agent")],
                PodmanPodStatus::Running,
            ),
        ]);
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    #[test]
    fn deployments_count_their_pods() {
        let d = deployments(&state(), &Filter::default());
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].pods.total, d[0].pods.running), (2, 1));
        assert!(d[0].pods.oldest_created.is_some());
    }

    #[test]
    fn pods_name_their_node_and_honour_the_filter() {
        let p = pods(&state(), &Filter::default());
        assert_eq!(p.len(), 3);
        assert!(p.iter().all(|p| p.node == "node-1"));
        let one = Filter {
            namespace: None,
            name: Some("api-2".into()),
        };
        let p = pods(&state(), &one);
        assert_eq!((p.len(), p[0].status.as_str()), (1, "Exited"));
    }

    #[test]
    fn daemonsets_count_their_pods_and_nodes() {
        let d = daemonsets(&state(), &Filter::default());
        assert_eq!(
            (d[0].desired, d[0].pods.total, d[0].pods.running),
            (1, 1, 1)
        );
        assert_eq!(d[0].node_selector, "");
    }

    #[test]
    fn a_named_daemonset_lists_its_pods() {
        let named = Filter {
            namespace: Some("web".into()),
            name: Some("agent".into()),
        };
        let d = daemonsets(&state(), &named);
        assert_eq!((d.len(), d[0].pods.total, d[0].pods.running), (1, 1, 1));
    }

    #[test]
    fn node_selector_renders_the_template_map() {
        let m: serde_yaml::Value = serde_yaml::from_str(
            "spec:\n  selector: {}\n  template:\n    spec:\n      nodeSelector: {zone: b, disk: ssd}\n",
        )
        .unwrap();
        assert_eq!(node_selector(Some(&m)), "disk=ssd,zone=b");
        assert_eq!(node_selector(None), "");
    }

    #[test]
    fn workload_pods_match_by_kind_label_name_and_namespace() {
        let mut state = state();
        let si = state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        let pods = si.pods.as_mut().unwrap();
        pods.push(pod(
            "backup-1",
            &[(SkateLabels::Cronjob, "backup")],
            PodmanPodStatus::Exited,
        ));
        // same Deployment name in another namespace
        let mut other = pod(
            "api-9",
            &[(SkateLabels::Deployment, "api")],
            PodmanPodStatus::Running,
        );
        other
            .labels
            .insert(SkateLabels::Namespace.to_string(), "team".to_string());
        pods.push(other);
        let names = |kind: &str, name: &str| {
            let mut n: Vec<String> = workload_pods(&state, kind, "web", name)
                .into_iter()
                .map(|p| p.name)
                .collect();
            n.sort();
            n
        };
        assert_eq!(names("deployment", "api"), vec!["api-1", "api-2"]);
        assert_eq!(names("daemonset", "agent"), vec!["agent-1"]);
        assert_eq!(names("cronjob", "backup"), vec!["backup-1"]);
        assert!(names("deployment", "agent").is_empty());
        assert!(names("service", "api").is_empty());
        assert_eq!(
            workload_pods(&state, "deployment", "team", "api")[0].name,
            "api-9"
        );
    }

    #[test]
    fn cronjob_summary_reads_suspend() {
        let item = |suspend: &str| {
            ObjectListItem {
            resource_type: ResourceType::CronJob,
            name: crate::util::NamespacedName::new("backup", "web"),
            manifest_hash: String::new(),
            manifest: Some(
                serde_yaml::from_str(&format!(
                    "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: backup}}\nspec:\n  schedule: '0 * * * *'\n  {}\n  jobTemplate: {{}}\n",
                    suspend
                ))
                .unwrap(),
            ),
            generation: 1,
            updated_at: chrono::Local::now(),
            created_at: chrono::Local::now(),
        }
        };
        assert!(CronJobSummary::from(&item("suspend: true")).suspend);
        assert!(!CronJobSummary::from(&item("suspend: false")).suspend);
        assert!(!CronJobSummary::from(&item("")).suspend);
    }
}
