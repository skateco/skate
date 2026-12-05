//! Typed views of Secrets and ConfigMaps. Summaries name keys, never values.
use super::{Filter, catalogued};
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use chrono::{DateTime, Local};
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SecretSummary {
    pub namespace: String,
    pub name: String,
    /// The Secret's keys: those of `stringData` when it has any, else of `data`.
    pub keys: Vec<String>,
    pub created_at: DateTime<Local>,
    /// The stored manifest, as the deploy path returns it (values redacted).
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for SecretSummary {
    fn from(item: &ObjectListItem) -> Self {
        let manifest = item.manifest.clone().unwrap_or_default();
        let keys = match item.manifest {
            Some(ref m) => {
                let secret = serde_yaml::from_value::<Secret>(m.clone()).unwrap_or_default();
                match (secret.string_data, secret.data) {
                    (Some(d), _) => d.into_keys().collect(),
                    (None, Some(d)) => d.into_keys().collect(),
                    (None, None) => vec![],
                }
            }
            None => vec![],
        };
        SecretSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            keys,
            created_at: item.created_at,
            manifest,
        }
    }
}

/// The Secrets in `state` that `filter` selects.
pub(crate) fn secrets(state: &ClusterState, filter: &Filter) -> Vec<SecretSummary> {
    catalogued(state, ResourceType::Secret, filter)
        .into_iter()
        .map(SecretSummary::from)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ConfigMapSummary {
    pub namespace: String,
    pub name: String,
    /// The keys of `data`.
    pub keys: Vec<String>,
    pub created_at: DateTime<Local>,
    /// The stored manifest.
    #[serde(skip)]
    pub manifest: serde_yaml::Value,
}

impl From<&ObjectListItem> for ConfigMapSummary {
    fn from(item: &ObjectListItem) -> Self {
        let keys = item
            .manifest
            .as_ref()
            .and_then(|m| serde_yaml::from_value::<ConfigMap>(m.clone()).ok())
            .and_then(|c| c.data)
            .map(|d| d.into_keys().collect())
            .unwrap_or_default();
        ConfigMapSummary {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            keys,
            created_at: item.created_at,
            manifest: item.manifest.clone().unwrap_or_default(),
        }
    }
}

/// The ConfigMaps in `state` that `filter` selects.
pub(crate) fn configmaps(state: &ClusterState, filter: &Filter) -> Vec<ConfigMapSummary> {
    catalogued(state, ResourceType::ConfigMap, filter)
        .into_iter()
        .map(ConfigMapSummary::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::stored_record;

    #[test]
    fn secret_summaries_name_keys_and_never_values() {
        for yaml in [
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: hunter2}\n",
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\ndata: {password: aHVudGVyMg==}\n",
        ] {
            let s = SecretSummary::from(&stored_record(yaml, |_| {}));
            assert_eq!(s.keys, vec!["password"]);
            let json = serde_json::to_string(&s).unwrap();
            assert!(json.contains("password"), "{json}");
            assert!(
                !json.contains("hunter2") && !json.contains("aHVudGVyMg"),
                "{json}"
            );
        }
    }

    #[test]
    fn configmap_summaries_name_their_data_keys() {
        let item = stored_record(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: conf, namespace: web}\ndata: {A: a, B: b}\n",
            |_| {},
        );
        let s = ConfigMapSummary::from(&item);
        assert_eq!(s.keys, vec!["A", "B"]);
        assert!(!serde_json::to_string(&s).unwrap().contains("\"a\""));
    }
}
