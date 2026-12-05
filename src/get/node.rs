use crate::api::NodeSummary;
use crate::get::GetObjectArgs;
use crate::get::lister::{Lister, NameFilters};
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use k8s_openapi::api::core::v1::Node;
use serde::Serialize;
use tabled::Tabled;

pub(crate) struct NodeLister {}

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct NodeListItem {
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub pods: String,
    #[serde(skip)]
    pub status: String,
    #[serde(skip)]
    pub message: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl NameFilters for NodeListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        "".to_string()
    }
}

impl Lister<NodeListItem> for NodeLister {
    fn list(
        &self,
        _: ResourceType,
        filters: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<NodeListItem> {
        state
            .nodes
            .iter()
            .filter(|n| filters.id.is_none() || filters.id.clone().unwrap() == n.node_name)
            .map(|n| {
                let summary = NodeSummary::from(n);
                let k8s_node: Node = n.into();
                NodeListItem {
                    name: summary.name,
                    pods: summary.pods.to_string(),
                    status: summary.status,
                    message: summary.message,
                    manifest: serde_yaml::to_value(k8s_node).unwrap_or(serde_yaml::Value::Null),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skate::ConfigFileArgs;
    use crate::state::state::NodeStatus;
    use crate::test_helpers::objects::{WithPod, node_state};
    use k8s_openapi::api::core::v1::Pod;
    use tabled::Table;
    use tabled::settings::Style;

    #[test]
    fn node_table_columns_are_unchanged() {
        let mut cordoned = node_state("n2").with_pod(&Pod::default());
        cordoned.status = NodeStatus::Unhealthy;
        cordoned.message = Some("Node is cordoned".to_string());
        let state = ClusterState {
            cluster_name: "test".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node_state("n1"), cordoned],
        };
        let args = GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: None,
            all_namespaces: false,
            neat: false,
            id: None,
            output: None,
        };
        let items = NodeLister {}.list(ResourceType::Node, &args, &state);
        let mut table = Table::new(&items);
        table.with(Style::empty());
        let lines: Vec<String> = table
            .to_string()
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            lines,
            vec![
                "NAME PODS STATUS MESSAGE",
                "n1 0 Healthy",
                "n2 1 Unhealthy Node is cordoned",
            ]
        );
    }
}
