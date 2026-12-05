use crate::api::{self, DeploymentSummary};
use crate::get::GetObjectArgs;
use crate::get::lister::{Lister, NameFilters};
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::util::age;
use chrono::Local;
use serde::Serialize;
use tabled::Tabled;

pub(crate) struct DeploymentLister {}

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct DeploymentListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub ready: String,
    #[serde(skip)]
    pub up_to_date: String,
    #[serde(skip)]
    pub available: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl NameFilters for DeploymentListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}

impl From<DeploymentSummary> for DeploymentListItem {
    fn from(d: DeploymentSummary) -> Self {
        DeploymentListItem {
            namespace: d.namespace,
            name: d.name,
            ready: format!("{}/{}", d.pods.running, d.pods.total),
            up_to_date: d.pods.total.to_string(),
            available: d.pods.running.to_string(),
            age: age(d.pods.oldest_created.unwrap_or_else(Local::now)),
            manifest: d.manifest,
        }
    }
}

impl Lister<DeploymentListItem> for DeploymentLister {
    fn list(
        &self,
        _: ResourceType,
        args: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<DeploymentListItem> {
        api::deployments(state, &api::Filter::from(args))
            .into_iter()
            .map(DeploymentListItem::from)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skate::ConfigFileArgs;
    use crate::test_helpers::objects::{node_state, stored_record};

    #[test]
    fn yaml_output_shows_the_deployment_as_applied() {
        let applied: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web, labels: {app: api}}\nspec:\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers:\n      - name: app\n        image: busybox\n        env:\n        - name: PW\n          valueFrom: {secretKeyRef: {name: db, key: password}}\n        envFrom:\n        - secretRef: {name: app-env}\n",
        )
        .unwrap();
        let mut node = node_state("node-1");
        let si = node
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        si.resources.push(stored_record(
            &serde_yaml::to_string(&applied).unwrap(),
            |_| {},
        ));
        let state = ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        };
        let args = GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: Some("web".into()),
            all_namespaces: false,
            neat: false,
            id: Some("api".into()),
            output: None,
        };
        let rows = DeploymentLister {}.list(ResourceType::Deployment, &args, &state);
        assert_eq!(rows.len(), 1);
        // the table columns still read the stored record
        assert_eq!(
            (rows[0].namespace.as_str(), rows[0].name.as_str()),
            ("web", "api")
        );
        // without --neat the row serializes as the stored record
        let raw = serde_yaml::to_string(&rows[0]).unwrap();
        assert!(raw.contains("skate.io/"), "{raw}");
        assert!(
            raw.contains("db.web") && raw.contains("app-env.web"),
            "{raw}"
        );
        // with --neat, as the user applied it
        let yaml = serde_yaml::to_string(&crate::get::lister::export_manifest(
            &serde_yaml::to_value(&rows[0]).unwrap(),
        ))
        .unwrap();
        assert!(!yaml.contains("skate.io/"), "{yaml}");
        assert!(
            !yaml.contains("db.web") && !yaml.contains("app-env.web"),
            "{yaml}"
        );
        assert!(
            yaml.contains("name: db\n") && yaml.contains("name: app-env\n"),
            "{yaml}"
        );
        assert!(yaml.contains("app: api"), "{yaml}");
        let exported: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(exported, applied_as_serialized(&applied));
    }

    /// `applied` as k8s-openapi serializes it, so the comparison ignores key order and
    /// defaulted fields.
    fn applied_as_serialized(applied: &serde_yaml::Value) -> serde_yaml::Value {
        let d: k8s_openapi::api::apps::v1::Deployment =
            serde_yaml::from_value(applied.clone()).unwrap();
        serde_yaml::to_value(d).unwrap()
    }
}
