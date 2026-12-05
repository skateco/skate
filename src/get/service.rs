use crate::api::ServiceSummary;
use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use crate::util::age;
use itertools::Itertools;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ServiceListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub cluster_ip: String,
    #[serde(skip)]
    pub external_ip: String,
    #[serde(skip)]
    pub ports: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl From<ServiceSummary> for ServiceListItem {
    fn from(s: ServiceSummary) -> Self {
        // TODO get the cluster ip
        ServiceListItem {
            namespace: s.namespace,
            name: s.name,
            cluster_ip: "-".to_string(),
            external_ip: "-".to_string(),
            ports: s.ports.iter().map(|p| p.to_string()).join(","),
            age: age(s.created_at),
            manifest: s.manifest,
        }
    }
}

impl From<ObjectListItem> for ServiceListItem {
    fn from(item: ObjectListItem) -> Self {
        ServiceSummary::from(&item).into()
    }
}

impl NameFilters for ServiceListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.to_string()
    }
}
