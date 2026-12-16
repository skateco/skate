use crate::api::StatefulSetSummary;
use crate::get::lister::NameFilters;
use crate::util::age;
use chrono::Local;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct StatefulSetListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    /// Ready pods out of the desired replicas, as kubectl prints it.
    #[serde(skip)]
    pub ready: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl NameFilters for StatefulSetListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}

impl From<StatefulSetSummary> for StatefulSetListItem {
    fn from(s: StatefulSetSummary) -> Self {
        StatefulSetListItem {
            namespace: s.namespace,
            name: s.name,
            ready: format!("{}/{}", s.ready, s.desired),
            age: age(s.pods.oldest_created.unwrap_or_else(Local::now)),
            manifest: s.manifest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::system::podman::{
        ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodInfo, PodmanPodStatus,
    };
    use crate::state::state::ClusterState;
    use crate::test_helpers::objects::{node_state, statefulset_yaml, stored_record};

    fn pod(n: u32, health: &str) -> PodmanPodInfo {
        let name = format!("sts-db-{n}.web");
        PodmanPodInfo {
            id: name.clone(),
            name: name.clone(),
            status: PodmanPodStatus::Running,
            created: Local::now(),
            labels: [
                ("skate.io/statefulset", "db"),
                ("skate.io/namespace", "web"),
                ("skate.io/name", "db"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            containers: Some(vec![PodmanContainerInfo {
                id: format!("c{n}"),
                names: format!("{name}-app"),
                status: "running".into(),
                restart_count: None,
                runtime: Some(ContainerRuntimeSpec {
                    health: Some(health.into()),
                    ..Default::default()
                }),
            }]),
        }
    }

    #[test]
    fn a_row_counts_ready_pods_against_the_desired_replicas() {
        let mut node = node_state("node-1");
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources
            .push(stored_record(&statefulset_yaml("db", "web", 3, ""), |_| {}));
        si.pods = Some(vec![pod(0, "healthy"), pod(1, "starting")]);
        let state = ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        };
        let rows: Vec<StatefulSetListItem> =
            crate::api::statefulsets(&state, &crate::api::Filter::default())
                .into_iter()
                .map(StatefulSetListItem::from)
                .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].namespace.as_str(),
                rows[0].name.as_str(),
                rows[0].ready.as_str()
            ),
            ("web", "db", "1/3")
        );
    }
}
