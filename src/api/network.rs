//! Typed views of Services and Ingresses.
use super::{Filter, catalogued};
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use chrono::{DateTime, Local};
use k8s_openapi::api::core::v1::Service;
use k8s_openapi::api::networking::v1::Ingress;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ServiceSummary {
    pub namespace: String,
    pub name: String,
    /// The ports the Service exposes.
    pub ports: Vec<i32>,
    pub created_at: DateTime<Local>,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for ServiceSummary {
    fn from(item: &ObjectListItem) -> Self {
        let manifest = item.manifest.clone().unwrap_or_default();
        let service: Service = serde_yaml::from_value(manifest.clone()).unwrap_or_default();
        ServiceSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            ports: service
                .spec
                .unwrap_or_default()
                .ports
                .unwrap_or_default()
                .iter()
                .map(|p| p.port)
                .collect(),
            created_at: item.created_at,
            manifest,
        }
    }
}

/// The Services in `state` that `filter` selects.
pub(crate) fn services(state: &ClusterState, filter: &Filter) -> Vec<ServiceSummary> {
    catalogued(state, ResourceType::Service, filter)
        .into_iter()
        .map(ServiceSummary::from)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct IngressSummary {
    pub namespace: String,
    pub name: String,
    /// The host of each rule, empty for a rule without one.
    pub hosts: Vec<String>,
    pub created_at: DateTime<Local>,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for IngressSummary {
    fn from(item: &ObjectListItem) -> Self {
        let manifest = item.manifest.clone().unwrap_or_default();
        let ingress: Ingress = serde_yaml::from_value(manifest.clone()).unwrap_or_default();
        IngressSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            hosts: ingress
                .spec
                .unwrap_or_default()
                .rules
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.host.unwrap_or_default())
                .collect(),
            created_at: item.created_at,
            manifest,
        }
    }
}

/// The Ingresses in `state` that `filter` selects.
pub(crate) fn ingresses(state: &ClusterState, filter: &Filter) -> Vec<IngressSummary> {
    catalogued(state, ResourceType::Ingress, filter)
        .into_iter()
        .map(IngressSummary::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::{node_state, stored_record};

    fn state(records: &[&str]) -> ClusterState {
        let mut node = node_state("node-1");
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources = records.iter().map(|y| stored_record(y, |_| {})).collect();
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    #[test]
    fn services_carry_their_ports_and_honour_the_filter() {
        let s = state(&[
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  ports: [{port: 80}, {port: 443}]\n",
            "apiVersion: v1\nkind: Service\nmetadata: {name: dns, namespace: skate}\nspec:\n  ports: [{port: 53}]\n",
        ]);
        let all = services(&s, &Filter::default());
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].name.as_str(), &all[0].ports),
            ("api", &vec![80, 443])
        );
        let skate = Filter {
            namespace: Some("skate".into()),
            name: None,
        };
        assert_eq!(services(&s, &skate)[0].name, "dns");
    }

    #[test]
    fn ingresses_carry_their_hosts() {
        let s = state(&[
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules:\n  - host: a.example.com\n  - host: b.example.com\n",
        ]);
        let all = ingresses(&s, &Filter::default());
        assert_eq!(all[0].hosts, vec!["a.example.com", "b.example.com"]);
        let json = serde_json::to_value(&all[0]).unwrap();
        assert!(json.get("manifest").is_none(), "{json}");
    }
}
