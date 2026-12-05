use crate::api::{self, DaemonSetSummary};
use crate::get::GetObjectArgs;
use crate::get::lister::{Lister, NameFilters};
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::util::age;
use chrono::Local;
use serde::Serialize;
use tabled::Tabled;

pub(crate) struct DaemonsetLister {}

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct DaemonsetListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub desired: String,
    #[serde(skip)]
    pub current: String,
    #[serde(skip)]
    pub ready: String,
    #[serde(skip)]
    pub up_to_date: String,
    #[serde(skip)]
    pub available: String,
    #[serde(skip)]
    pub node_selector: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl NameFilters for DaemonsetListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}

impl From<DaemonSetSummary> for DaemonsetListItem {
    fn from(d: DaemonSetSummary) -> Self {
        DaemonsetListItem {
            namespace: d.namespace,
            name: d.name,
            // TODO - not true, depends on selectors I'd guess
            desired: d.desired.to_string(),
            current: d.pods.total.to_string(),
            ready: d.pods.running.to_string(),
            // TODO
            up_to_date: "".to_string(),
            // TODO
            available: "".to_string(),
            node_selector: d.node_selector,
            age: age(d.pods.oldest_created.unwrap_or_else(Local::now)),
            manifest: d.manifest,
        }
    }
}

impl Lister<DaemonsetListItem> for DaemonsetLister {
    fn list(
        &self,
        _: ResourceType,
        args: &GetObjectArgs,
        state: &ClusterState,
    ) -> Vec<DaemonsetListItem> {
        api::daemonsets(state, &api::Filter::from(args))
            .into_iter()
            .map(DaemonsetListItem::from)
            .collect()
    }
}
