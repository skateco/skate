//! Shared representation and wire contract for cluster-scoped Namespace records.
use crate::admission::policy::{Grants, Policy};
use crate::object_list_item::ObjectListItem;
use anyhow::{Result, ensure};
use k8s_openapi::api::core::v1::Namespace;
use serde::{Deserialize, Serialize};

pub const GRANTS: &str = "admission.skate.io/grants";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
    pub name: String,
    /// None means insert only. All other writes compare both generation and content.
    pub expected: Option<(i64, String)>,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Apply(Namespace),
    MarkDeleting,
    Finalize,
}

pub fn grants(ns: &Namespace) -> Result<Option<Grants>> {
    let Some(raw) = ns.metadata.annotations.as_ref().and_then(|a| a.get(GRANTS)) else {
        return Ok(None);
    };
    let name = ns.metadata.name.as_deref().unwrap_or_default();
    ensure!(
        !matches!(name, "skate" | "defaults"),
        "reserved namespace {name} cannot have grants"
    );
    // Parse as a mapping first. A serde struct also accepts positional sequences.
    // An empty document is null in YAML, but serde_yaml reads it as an empty mapping.
    ensure!(
        !raw.trim().is_empty(),
        "{GRANTS} must be a single mapping with unique keys"
    );
    let map: serde_yaml::Mapping = serde_yaml::from_str(raw)
        .map_err(|_| anyhow::anyhow!("{GRANTS} must be a single mapping with unique keys"))?;
    let grants: Grants = serde_yaml::from_value(serde_yaml::Value::Mapping(map))
        .map_err(|_| anyhow::anyhow!("invalid fields in {GRANTS}"))?;
    let mut policy = Policy::defaults_only("Namespace");
    policy.namespaces.insert(name.to_owned(), grants.clone());
    policy.validate()?;
    Ok(Some(grants))
}

pub fn validate(ns: &Namespace) -> Result<()> {
    crate::validation::dns1123_label(
        "metadata.name",
        ns.metadata.name.as_deref().unwrap_or_default(),
    )?;
    ensure!(
        ns.metadata.namespace.is_none(),
        "Namespace is cluster-scoped, omit metadata.namespace"
    );
    for map in [&ns.metadata.labels, &ns.metadata.annotations]
        .into_iter()
        .flatten()
    {
        ensure!(
            !map.keys()
                .any(|k| k.starts_with("skate.io/") || k == "io.skate"),
            "reserved Namespace metadata"
        );
    }
    grants(ns)?;
    Ok(())
}

/// Compare the typed grants, not their YAML spelling. Generation is checked separately.
pub fn revision(ns: &Namespace) -> String {
    let mut normalized = ns.clone();
    normalized.metadata.generation = None;
    if let Some(a) = normalized.metadata.annotations.as_mut() {
        for key in [
            "skate.io/pending",
            "skate.io/protected",
            "skate.io/deleting",
        ] {
            a.remove(key);
        }
        if let Ok(Some(g)) = grants(ns) {
            a.insert(GRANTS.into(), serde_json::to_string(&g).unwrap());
        }
        if a.is_empty() {
            normalized.metadata.annotations = None;
        }
    }
    crate::admin_session::sha256_hex(&serde_json::to_vec(&normalized).unwrap())
}

fn annotation<'a>(item: &'a ObjectListItem, key: &str) -> Option<&'a str> {
    item.manifest
        .as_ref()?
        .get("metadata")?
        .get("annotations")?
        .get(key)?
        .as_str()
}
pub fn protected(item: &ObjectListItem) -> bool {
    item.name.name == "skate"
        || annotation(item, "skate.io/protected") == Some("true")
        || annotation(item, GRANTS).is_some()
}
pub fn deleting(item: &ObjectListItem) -> bool {
    annotation(item, "skate.io/deleting") == Some("true")
}
pub fn pending(item: &ObjectListItem) -> bool {
    annotation(item, "skate.io/pending") == Some("true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supported_resources::SupportedResources;

    #[test]
    fn examples_round_trip_as_cluster_scoped_manifests() {
        let docs = crate::apply::read_manifests(vec!["examples/namespaces.yaml".into()]).unwrap();
        assert_eq!(docs.len(), 2);
        for (i, doc) in docs.into_iter().enumerate() {
            let fixed = doc.fixup().unwrap();
            assert_eq!(fixed.name().namespace, "");
            let raw = crate::api::manifest::to_manifest(&fixed).unwrap();
            let export = crate::api::manifest::try_export_manifest(&raw).unwrap();
            let SupportedResources::Namespace(ns) = SupportedResources::try_from(&export).unwrap()
            else {
                panic!()
            };
            assert_eq!(grants(&ns).unwrap().is_some(), i == 1);
            assert!(ns.metadata.namespace.is_none());
            if i == 1 {
                let mut other = ns.clone();
                other.metadata.annotations.as_mut().unwrap().insert(
                    GRANTS.into(),
                    "{hostPath: [{readOnly: true, prefix: /proc}], hostPID: true}".into(),
                );
                assert_eq!(revision(&ns), revision(&other));
            }
        }
    }

    #[test]
    fn rejects_bad_names_scope_and_grants() {
        let mut ns = Namespace::default();
        for bad in ["", "a.b", "Upper", "-bad"] {
            ns.metadata.name = Some(bad.into());
            assert!(validate(&ns).is_err());
        }
        ns.metadata.name = Some("web".into());
        ns.metadata.namespace = Some("default".into());
        assert!(validate(&ns).is_err());
        ns.metadata.namespace = None;
        for bad in [
            "",
            "null",
            "[]",
            "hostPID: null",
            "unknown: true",
            "hostPID: true\nhostPID: false",
            "hostPath: [{prefix: relative}]",
            "{}\n---\n{}",
        ] {
            ns.metadata.annotations = Some([(GRANTS.to_owned(), bad.to_owned())].into());
            assert!(validate(&ns).is_err(), "{bad}");
        }
        for reserved in ["skate", "defaults"] {
            ns.metadata.name = Some(reserved.into());
            ns.metadata.annotations = Some([(GRANTS.to_owned(), "{}".into())].into());
            assert!(validate(&ns).is_err());
        }
    }
}

pub fn same_copy(a: &ObjectListItem, b: &ObjectListItem) -> bool {
    a.generation == b.generation
        && a.manifest_hash == b.manifest_hash
        && protected(a) == protected(b)
        && pending(a) == pending(b)
        && deleting(a) == deleting(b)
}

/// No timestamp tie-breaking is safe when restoring or editing policy.
pub fn verify_inventory(
    state: &crate::state::state::ClusterState,
    only: Option<&str>,
) -> Result<()> {
    use crate::skatelet::database::resource::ResourceType;
    let mut copies = std::collections::BTreeMap::new();
    for node in &state.nodes {
        let info = node
            .system_info()
            .ok_or_else(|| anyhow::anyhow!("missing node {}", node.node_name))?;
        for row in &info.resources {
            if row.resource_type != ResourceType::Namespace
                || only.is_some_and(|name| name != row.name.name)
            {
                continue;
            }
            let name = &row.name.name;
            ensure!(
                !pending(row) && !deleting(row),
                "Namespace {name} pending or deleting on {}",
                node.node_name
            );
            let (first, nodes) = copies.entry(name).or_insert((row, Vec::new()));
            ensure!(
                same_copy(first, row),
                "Namespace {name} differs on {nodes:?} and {}",
                node.node_name
            );
            nodes.push(&node.node_name);
        }
    }
    for (name, (_, nodes)) in copies {
        ensure!(
            nodes.len() == state.nodes.len(),
            "Namespace {name} is present only on {nodes:?}"
        );
    }
    Ok(())
}
