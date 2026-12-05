//! Typed views of PersistentVolumeClaims.
use super::{Filter, catalogued};
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::storage::{
    pvc_class, pvc_home_node, pvc_implicit, pvc_size, pvc_stale_copies, pvc_uid_base,
};
use chrono::{DateTime, Local};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PvcSummary {
    pub namespace: String,
    pub name: String,
    pub storage_class: Option<String>,
    /// The node that holds the claim's volumes.
    pub home_node: Option<String>,
    pub uid_base: Option<u64>,
    /// The requested size, as written in the manifest, eg `1Gi`.
    pub size: Option<String>,
    /// Created by skate for a pod's volume rather than applied.
    pub implicit: bool,
    /// Copies a move left on other nodes: node name to the RFC 3339 time each went stale.
    pub stale_copies: BTreeMap<String, String>,
    pub created_at: DateTime<Local>,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for PvcSummary {
    fn from(item: &ObjectListItem) -> Self {
        let pvc = item
            .manifest
            .clone()
            .and_then(|m| serde_yaml::from_value::<PersistentVolumeClaim>(m).ok())
            .unwrap_or_default();
        PvcSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            storage_class: pvc_class(&pvc).map(str::to_string),
            home_node: pvc_home_node(&pvc).map(str::to_string),
            uid_base: pvc_uid_base(&pvc),
            size: pvc_size(&pvc),
            implicit: pvc_implicit(&pvc),
            stale_copies: pvc_stale_copies(&pvc),
            created_at: item.created_at,
            manifest: item.manifest.clone().unwrap_or_default(),
        }
    }
}

/// The PVCs in `state` that `filter` selects.
pub(crate) fn pvcs(state: &ClusterState, filter: &Filter) -> Vec<PvcSummary> {
    catalogued(state, ResourceType::PersistentVolumeClaim, filter)
        .into_iter()
        .map(PvcSummary::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{HOME_NODE_ANNOTATION, UID_BASE_ANNOTATION};
    use crate::test_helpers::objects::stored_record;

    #[test]
    fn summary_reads_the_claims_storage_state() {
        let item = stored_record(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: fast\n  resources: {requests: {storage: 1Gi}}\n",
            |m| {
                let a = m.annotations.get_or_insert_default();
                a.insert(UID_BASE_ANNOTATION.to_string(), "102400000".to_string());
                a.insert(HOME_NODE_ANNOTATION.to_string(), "node-1".to_string());
            },
        );
        let s = PvcSummary::from(&item);
        assert_eq!(s.storage_class.as_deref(), Some("fast"));
        assert_eq!(s.home_node.as_deref(), Some("node-1"));
        assert_eq!(s.uid_base, Some(102_400_000));
        assert_eq!(s.size.as_deref(), Some("1Gi"));
        assert!(!s.implicit);
        assert!(s.stale_copies.is_empty());
    }
}
