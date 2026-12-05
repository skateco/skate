use crate::api::IngressSummary;
use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use crate::util::age;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct IngressListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub class: String,
    #[serde(skip)]
    pub hosts: String,
    #[serde(skip)]
    pub address: String,
    #[serde(skip)]
    pub ports: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl From<IngressSummary> for IngressListItem {
    fn from(s: IngressSummary) -> Self {
        IngressListItem {
            namespace: s.namespace,
            name: s.name,
            class: "external".to_string(),
            hosts: s.hosts.join(","),
            address: String::new(),
            ports: "80,443".to_string(),
            age: age(s.created_at),
            manifest: s.manifest,
        }
    }
}

impl From<ObjectListItem> for IngressListItem {
    fn from(item: ObjectListItem) -> Self {
        IngressSummary::from(&item).into()
    }
}

impl NameFilters for IngressListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}
