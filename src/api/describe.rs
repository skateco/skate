//! Single objects in full, for `skate describe` and the UI's detail views (openspec change
//! `web-ui-api-describe-logs`, design D3).
use crate::scheduler::{DefaultScheduler, pvc_label};
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::{ClusterState, NodeState};
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim};

/// The node named `name`.
pub(crate) fn describe_node(state: &ClusterState, name: &str) -> Option<NodeState> {
    state.nodes.iter().find(|n| n.node_name == name).cloned()
}

/// A PVC and the pods that mount it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PvcDescription {
    pub pvc: PersistentVolumeClaim,
    /// Each pod mounting it, as `(pod, node)`.
    pub pods: Vec<(String, String)>,
}

/// The PVC `name` in `namespace`, with the pods that mount it.
pub(crate) fn describe_pvc(
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Option<PvcDescription> {
    let pvc = DefaultScheduler::pvc_record(state, namespace, name)?;
    let label = pvc_label(name);
    let pods = state
        .filter_pods(&|p| p.namespace() == namespace && p.labels.contains_key(&label))
        .into_iter()
        .map(|(p, n)| (p.name, n.node_name.clone()))
        .collect();
    Some(PvcDescription { pvc, pods })
}

/// A StatefulSet with its pods.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatefulSetDescription {
    pub summary: super::StatefulSetSummary,
    /// `podManagementPolicy`, `OrderedReady` when unset.
    pub pod_management: String,
    /// `updateStrategy.type`, `RollingUpdate` when unset, with its partition.
    pub update_strategy: String,
    /// The names of its claim templates.
    pub claim_templates: Vec<String>,
    /// Each pod, as `(pod, node, ready)`, in ordinal order.
    pub pods: Vec<(String, String, bool)>,
}

/// The StatefulSet `name` in `namespace`, with its pods.
pub(crate) fn describe_statefulset(
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Option<StatefulSetDescription> {
    let filter = super::Filter {
        namespace: Some(namespace.to_string()),
        name: Some(name.to_string()),
    };
    let summary = super::statefulsets(state, &filter)
        .into_iter()
        .find(|s| s.name == name && s.namespace == namespace)?;
    let sts: k8s_openapi::api::apps::v1::StatefulSet =
        serde_yaml::from_value(summary.manifest.clone()).ok()?;
    let spec = sts.spec.unwrap_or_default();
    let strategy = spec.update_strategy.unwrap_or_default();
    let mut update_strategy = strategy.type_.unwrap_or("RollingUpdate".to_string());
    if let Some(p) = strategy.rolling_update.and_then(|r| r.partition) {
        update_strategy = format!("{update_strategy} (partition {p})");
    }
    let mut pods: Vec<(i32, String, String, bool)> = state
        .locate_statefulset_pods(name, namespace)
        .into_iter()
        .map(|(p, n)| {
            let ordinal = p
                .labels
                .get(&crate::util::SkateLabels::Replica.to_string())
                .and_then(|r| r.parse().ok())
                .unwrap_or(i32::MAX);
            let ready = crate::scheduler::pod_ready(&p);
            (ordinal, p.name, n.node_name.clone(), ready)
        })
        .collect();
    pods.sort();
    Some(StatefulSetDescription {
        summary,
        pod_management: spec
            .pod_management_policy
            .unwrap_or("OrderedReady".to_string()),
        update_strategy,
        claim_templates: spec
            .volume_claim_templates
            .iter()
            .flatten()
            .filter_map(|t| t.metadata.name.clone())
            .collect(),
        pods: pods.into_iter().map(|(_, p, n, r)| (p, n, r)).collect(),
    })
}

/// The ConfigMap `name` in `namespace`.
pub(crate) fn describe_configmap(
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Option<ConfigMap> {
    state
        .catalogue(
            None,
            &[ResourceType::ConfigMap],
            Some(namespace),
            Some(name),
        )
        .first()
        .and_then(|i| i.object.manifest.clone())
        .and_then(|m| serde_yaml::from_value(m).ok())
}
