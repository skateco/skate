use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use crate::util::age;
use k8s_openapi::api::core::v1::ConfigMap;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ConfigMapListItem {
    #[serde(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub data: usize,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: serde_yaml::Value,
}

impl From<ObjectListItem> for ConfigMapListItem {
    fn from(item: ObjectListItem) -> Self {
        let data = item
            .manifest
            .as_ref()
            .and_then(|m| serde_yaml::from_value::<ConfigMap>(m.clone()).ok())
            .and_then(|c| c.data)
            .map(|d| d.len())
            .unwrap_or_default();
        ConfigMapListItem {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            data,
            age: age(item.created_at),
            manifest: item.manifest.unwrap_or_default(),
        }
    }
}

impl NameFilters for ConfigMapListItem {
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

    #[test]
    fn counts_data_keys() {
        let manifest: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: conf, namespace: web}\ndata: {A: a, B: b}\n",
        )
        .unwrap();
        let item = ConfigMapListItem::from(ObjectListItem {
            name: "conf.web".into(),
            manifest: Some(manifest),
            ..Default::default()
        });
        assert_eq!(item.data, 2);
        assert_eq!(
            (item.name.as_str(), item.namespace.as_str()),
            ("conf", "web")
        );
    }
}
