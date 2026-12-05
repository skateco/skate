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
