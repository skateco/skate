use crate::get::lister::NameFilters;
use crate::object_list_item::ObjectListItem;
use crate::util::age;
use k8s_openapi::api::core::v1::Secret;
use serde::Serialize;
use tabled::Tabled;

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct SecretListItem {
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

impl From<ObjectListItem> for SecretListItem {
    fn from(item: ObjectListItem) -> Self {
        let data: usize = match item.manifest {
            Some(ref m) => {
                let secret = serde_yaml::from_value::<Secret>(m.clone()).unwrap_or_default();
                match secret.string_data {
                    Some(data) => data.len(),
                    None => match secret.data {
                        Some(data) => data.len(),
                        None => 0,
                    },
                }
            }
            None => 0,
        };

        SecretListItem {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            data,
            age: age(item.created_at),
            manifest: item.manifest.clone().unwrap_or_default(),
        }
    }
}
impl NameFilters for SecretListItem {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn namespace(&self) -> String {
        self.namespace.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_output_keeps_keys_and_shows_redacted_marker() {
        let value: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: sample\n  namespace: default\ndata:\n  token: c2VjcmV0\nstringData:\n  password: secret-value\n",
        )
        .unwrap();
        let crate::supported_resources::SupportedResources::Secret(manifest) =
            crate::supported_resources::SupportedResources::try_from(&value)
                .unwrap()
                .fixup()
                .unwrap()
        else {
            panic!("expected a secret")
        };
        assert_eq!(manifest.metadata.name.as_deref(), Some("sample.default"));
        let manifest = crate::skatelet::system::redact_secret_values(manifest, false);
        let item = ObjectListItem {
            name: "sample.default".into(),
            manifest: Some(serde_yaml::to_value(manifest).unwrap()),
            ..Default::default()
        };
        let list_item = SecretListItem::from(item);
        let output = serde_yaml::to_string(&list_item).unwrap();
        assert!(output.contains("token:"));
        assert!(output.contains("password:"));
        assert!(!output.contains("secret-value"));
        assert!(!output.contains("c2VjcmV0"));
        assert!(output.contains("token: <redacted>"));
        assert!(output.contains("password: <redacted>"));
        // without --neat: the stored record, named `sample.default`
        assert!(output.contains("name: sample.default"), "{output}");
        // with --neat: as applied, still redacted
        let neat = serde_yaml::to_string(&crate::get::lister::export_manifest(
            &serde_yaml::to_value(&list_item).unwrap(),
        ))
        .unwrap();
        assert!(neat.contains("name: sample\n"), "{neat}");
        assert!(!neat.contains("sample.default"), "{neat}");
        assert!(!neat.contains("skate.io/"), "{neat}");
        assert!(neat.contains("password: <redacted>"), "{neat}");
    }
}
