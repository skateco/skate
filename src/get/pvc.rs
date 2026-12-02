use crate::get::lister::{NameFilters, export_manifest};
use crate::object_list_item::ObjectListItem;
use crate::storage::{
    describe_stale_copies, pvc_class, pvc_home_node, pvc_implicit, pvc_size, pvc_uid_base,
};
use crate::util::age;
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use serde::Serialize;
use tabled::Tabled;

/// A row of `skate get pvc`.
#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct PvcListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub class: String,
    #[serde(skip)]
    #[tabled(rename = "HOME NODE")]
    pub home_node: String,
    #[serde(skip)]
    #[tabled(rename = "UID BASE")]
    pub uid_base: String,
    #[serde(skip)]
    pub size: String,
    #[serde(skip)]
    pub implicit: bool,
    /// Copies a move left on other nodes, with their age (openspec
    /// `add-movable-storage-class`).
    #[serde(skip)]
    #[tabled(rename = "STALE COPIES")]
    pub stale_copies: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl From<ObjectListItem> for PvcListItem {
    fn from(item: ObjectListItem) -> Self {
        let pvc = item
            .manifest
            .clone()
            .and_then(|m| serde_yaml::from_value::<PersistentVolumeClaim>(m).ok())
            .unwrap_or_default();
        let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
        PvcListItem {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            class: or_dash(pvc_class(&pvc).map(str::to_string)),
            home_node: or_dash(pvc_home_node(&pvc).map(str::to_string)),
            uid_base: or_dash(pvc_uid_base(&pvc).map(|b| b.to_string())),
            size: or_dash(pvc_size(&pvc)),
            implicit: pvc_implicit(&pvc),
            stale_copies: match describe_stale_copies(&pvc) {
                c if c.is_empty() => "-".to_string(),
                c => c.join(", "),
            },
            age: age(item.created_at),
            manifest: item
                .manifest
                .as_ref()
                .map(export_manifest)
                .unwrap_or_default(),
        }
    }
}

impl NameFilters for PvcListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::get::GetObjectArgs;
    use crate::get::lister::{Lister, ResourceLister};
    use crate::skatelet::database::resource::ResourceType;
    use crate::state::state::{ClusterState, NodeStatus};
    use crate::supported_resources::SupportedResources;
    use crate::test_helpers::objects::node_state;
    use crate::util::hash_k8s_resource;

    fn record(name: &str, home: Option<&str>, implicit: bool) -> ObjectListItem {
        let home = home
            .map(|h| format!(", skate.io/home-node: {h}"))
            .unwrap_or_default();
        let labels = if implicit {
            "\n  labels: {skate.io/implicit: \"true\"}"
        } else {
            ""
        };
        let yaml = format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: {name}\n  namespace: web{labels}\n  annotations: {{skate.io/uid-base: \"102400000\"{home}}}\nspec:\n  storageClassName: skate-local\n  resources: {{requests: {{storage: 1Gi}}}}\n"
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let mut r = SupportedResources::try_from(&v).unwrap().fixup().unwrap();
        if let SupportedResources::PersistentVolumeClaim(p) = &mut r {
            hash_k8s_resource(p);
        }
        ObjectListItem::try_from(&r).unwrap()
    }

    #[test]
    fn row_shows_class_home_uid_base_size_and_implicit() {
        let row = PvcListItem::from(record("db-data", Some("slop"), false));
        assert_eq!(
            (
                row.namespace.as_str(),
                row.name.as_str(),
                row.class.as_str(),
                row.home_node.as_str(),
                row.uid_base.as_str(),
                row.size.as_str(),
                row.implicit
            ),
            (
                "web",
                "db-data",
                "skate-local",
                "slop",
                "102400000",
                "1Gi",
                false
            )
        );
        assert_eq!(row.stale_copies, "-");
        let row = PvcListItem::from(record("data", None, true));
        assert_eq!(row.home_node, "-");
        assert!(row.implicit);
        let table = tabled::Table::new(vec![row]).to_string();
        assert!(
            table.contains("HOME NODE") && table.contains("UID BASE"),
            "{table}"
        );
    }

    #[test]
    fn row_shows_stale_copies_with_node_and_age() {
        let mut item = record("db-data", Some("slim"), false);
        let mut pvc: PersistentVolumeClaim =
            serde_yaml::from_value(item.manifest.clone().unwrap()).unwrap();
        let since = (chrono::Utc::now() - chrono::Duration::hours(3))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        crate::storage::set_stale_copies(
            &mut pvc,
            &std::collections::BTreeMap::from([("slop".to_string(), since)]),
        );
        item.manifest = Some(serde_yaml::to_value(&pvc).unwrap());
        let row = PvcListItem::from(item);
        assert_eq!(row.stale_copies, "slop (3h)");
        let table = tabled::Table::new(vec![row]).to_string();
        assert!(table.contains("STALE COPIES"), "{table}");
    }

    #[test]
    fn pvc_is_listed_from_a_reachable_node_while_its_home_node_is_down() {
        let mut slop = node_state("slop");
        slop.host_info = None;
        slop.status = NodeStatus::Unknown;
        let mut slim = node_state("slim");
        slim.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push(record("db-data", Some("slop"), false));
        let state = ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![slop, slim],
        };
        let args = GetObjectArgs {
            config: crate::skate::ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: Some("web".into()),
            all_namespaces: false,
            id: None,
            output: None,
        };
        let rows: Vec<PvcListItem> = ResourceLister::<PvcListItem>::new().list(
            ResourceType::PersistentVolumeClaim,
            &args,
            &state,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "db-data");
        assert_eq!(rows[0].home_node, "slop");
    }
}
