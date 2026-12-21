use anyhow::{Context, ensure};
use ipnet::IpNet;
use k8s_openapi::api::networking::v1::{Ingress, IngressClass};
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/etc/skate/ingress.json";
pub const ANNOTATION: &str = "skate.io/allow-source-ranges";
pub const FEATURE: &str = "ingress-classes-v1";
pub const INTERNAL: &str = "internal";
pub const EXTERNAL: &str = "external";

pub fn selected(ingress: &Ingress) -> &str {
    ingress
        .spec
        .as_ref()
        .and_then(|s| s.ingress_class_name.as_deref())
        .unwrap_or(INTERNAL)
}

pub fn ranges(class: &IngressClass) -> anyhow::Result<Vec<String>> {
    ensure!(
        class.spec.as_ref().and_then(|s| s.controller.as_deref()) == Some("skate.io/ingress"),
        "IngressClass spec.controller must be skate.io/ingress"
    );
    let value = class
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION))
        .with_context(|| format!("IngressClass requires {ANNOTATION}"))?;
    parse(value.split(','), ANNOTATION)
}

pub fn deletable(name: &str) -> anyhow::Result<()> {
    ensure!(
        !matches!(name, INTERNAL | EXTERNAL),
        "IngressClass {name} is protected"
    );
    Ok(())
}

pub fn defaults() -> [IngressClass; 2] {
    [
        (INTERNAL, private_ranges().join(",")),
        (EXTERNAL, "0.0.0.0/0,::/0".into()),
    ]
    .map(|(name, value)| {
        let mut class = IngressClass::default();
        class.metadata.name = Some(name.into());
        class.metadata.annotations = Some([(ANNOTATION.into(), value)].into());
        class.spec = Some(k8s_openapi::api::networking::v1::IngressClassSpec {
            controller: Some("skate.io/ingress".into()),
            ..Default::default()
        });
        class
    })
}

#[derive(Default, Clone, Debug, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressAccess {
    #[serde(
        default,
        deserialize_with = "metrics",
        skip_serializing_if = "Option::is_none"
    )]
    pub metrics: Option<IngressMetrics>,
}

#[derive(Clone, Debug, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressMetrics {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "metrics_port")]
    pub port: u16,
    #[serde(default)]
    pub allow_source_ranges: Vec<String>,
}

fn metrics_port() -> u16 {
    9145
}

fn metrics<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<IngressMetrics>, D::Error> {
    use serde::de::Error;
    let Some(mut value) = Option::<IngressMetrics>::deserialize(d)? else {
        return Ok(None);
    };
    if !value.enabled {
        return Ok(Some(value));
    }
    if matches!(value.port, 0 | 80 | 443 | 8999) {
        return Err(D::Error::custom(
            "ingress.metrics.port must be nonzero and distinct from 80, 443 and 8999",
        ));
    }
    value.allow_source_ranges = parse(
        value.allow_source_ranges.iter().map(String::as_str),
        "ingress.metrics.allowSourceRanges",
    )
    .map_err(D::Error::custom)?;
    Ok(Some(value))
}

fn private_ranges() -> Vec<String> {
    [
        "10.0.0.0/8",
        "127.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "::1/128",
        "fc00::/7",
    ]
    .map(String::from)
    .to_vec()
}

fn parse<'a>(values: impl Iterator<Item = &'a str>, field: &str) -> anyhow::Result<Vec<String>> {
    let mut ranges = Vec::new();
    for value in values {
        let net = value
            .trim()
            .parse::<IpNet>()
            .with_context(|| format!("{field}: invalid CIDR {value:?}"))?;
        ranges.push(net.trunc().to_string());
    }
    ensure!(!ranges.is_empty(), "{field} cannot be empty");
    ranges.sort();
    ranges.dedup();
    Ok(ranges)
}

impl IngressAccess {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| {
            format!(
                "read {}, run skate upgrade node to install ingress policy",
                path.display()
            )
        })?;
        // An old settings file can outlive the binary until setup replaces it.
        let mut settings: serde_json::Value = serde_json::from_slice(&bytes)?;
        if let Some(obj) = settings.as_object_mut() {
            obj.remove("defaultAllowSourceRanges");
        }
        Ok(serde_json::from_value(settings)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metrics_example_and_node_settings() {
        let config = crate::config::Config::load(Some(format!(
            "{}/examples/prometheus/ingress-metrics.yaml",
            env!("CARGO_MANIFEST_DIR")
        )))
        .unwrap();
        let access = &config.clusters[0].ingress;
        assert_eq!(
            access.metrics.as_ref().unwrap().allow_source_ranges,
            ["192.168.1.42/32"]
        );
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let path = dir.path().join("ingress.json");
        std::fs::write(&path, serde_json::to_vec(access).unwrap()).unwrap();
        assert_eq!(&IngressAccess::load(&path).unwrap(), access);
        assert_eq!(
            serde_json::to_value(IngressAccess::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn metrics_require_explicit_access() {
        let read = |s: &str| serde_yaml::from_str::<IngressAccess>(&format!("metrics: {{ {s} }}"));
        assert_eq!(
            serde_yaml::from_str::<IngressAccess>("metrics: null")
                .unwrap()
                .metrics,
            None
        );
        let disabled = read("enabled: false, port: 9146").unwrap();
        assert_eq!(disabled.metrics.unwrap().port, 9146);
        let ranges = "allowSourceRanges: ['10.0.0.5/24', '10.0.0.0/24', '::1/128']";
        let m = read(&format!("enabled: true, {ranges}"))
            .unwrap()
            .metrics
            .unwrap();
        assert_eq!(m.port, 9145);
        assert_eq!(m.allow_source_ranges, ["10.0.0.0/24", "::1/128"]);
        for suffix in ["", ", allowSourceRanges: []", ", allowSourceRanges: [bad]"] {
            assert!(
                read(&format!("enabled: true{suffix}"))
                    .unwrap_err()
                    .to_string()
                    .contains("ingress.metrics.allowSourceRanges")
            );
        }
        for port in [0, 80, 443, 8999, 65536] {
            assert!(read(&format!("enabled: true, port: {port}, {ranges}")).is_err());
        }
    }

    #[test]
    fn recovery_manifests_match_initial_class_policies() {
        let classes = serde_yaml::Deserializer::from_str(include_str!(
            "../examples/ingress-classes-defaults.yaml"
        ))
        .map(|doc| IngressClass::deserialize(doc).unwrap())
        .collect::<Vec<_>>();
        assert_eq!(classes, defaults());
    }

    #[test]
    fn class_policy() {
        let [mut class, external] = defaults();
        assert_eq!(ranges(&class).unwrap(), private_ranges());
        assert_eq!(ranges(&external).unwrap(), ["0.0.0.0/0", "::/0"]);
        for name in [INTERNAL, EXTERNAL] {
            assert!(deletable(name).is_err());
        }
        assert!(deletable("vpn").is_ok());
        assert_eq!(selected(&Ingress::default()), INTERNAL);
        for bad in ["", " ", "10.0.0.0/8,", "::/129", "10.0.0.0"] {
            class.metadata.annotations = Some([(ANNOTATION.into(), bad.into())].into());
            assert!(ranges(&class).is_err());
        }
        class.metadata.annotations =
            Some([(ANNOTATION.into(), " 10.1.1.2/24,10.1.1.0/24,::1/128".into())].into());
        assert_eq!(ranges(&class).unwrap(), ["10.1.1.0/24", "::1/128"]);
        class.metadata.annotations = None;
        assert!(ranges(&class).is_err());
        class.spec = None;
        assert!(
            ranges(&class)
                .unwrap_err()
                .to_string()
                .contains("controller")
        );
    }
}
