use anyhow::{Context, ensure};
use ipnet::IpNet;
use k8s_openapi::api::networking::v1::Ingress;
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/etc/skate/ingress.json";
pub const ANNOTATION: &str = "nginx.ingress.kubernetes.io/whitelist-source-range";

#[derive(Clone, Debug, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressAccess {
    #[serde(
        rename = "defaultAllowSourceRanges",
        default = "private_ranges",
        deserialize_with = "deserialize_ranges"
    )]
    pub ranges: Vec<String>,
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

impl Default for IngressAccess {
    fn default() -> Self {
        Self {
            ranges: private_ranges(),
        }
    }
}

fn deserialize_ranges<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let values = Vec::<String>::deserialize(d)?;
    parse(
        values.iter().map(String::as_str),
        "ingress.defaultAllowSourceRanges",
    )
    .map_err(serde::de::Error::custom)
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
    pub fn resolve(&self, ingress: &Ingress) -> anyhow::Result<Vec<String>> {
        match ingress
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(ANNOTATION))
        {
            Some(value) => parse(value.split(','), ANNOTATION),
            None => parse(
                self.ranges.iter().map(String::as_str),
                "ingress.defaultAllowSourceRanges",
            ),
        }
    }

    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| {
            format!(
                "read {}, run skate upgrade node to install ingress policy",
                path.display()
            )
        })?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ingress_defaults_and_overrides() {
        let mut route = Ingress::default();
        let private = IngressAccess::default();
        assert_eq!(private.resolve(&route).unwrap().len(), 6);
        let public: IngressAccess =
            serde_yaml::from_str("defaultAllowSourceRanges: ['0.0.0.0/0','::/0']").unwrap();
        assert_eq!(public.resolve(&route).unwrap(), ["0.0.0.0/0", "::/0"]);
        for (value, expected) in [
            (" 10.1.1.2/24,10.1.1.0/24 ", vec!["10.1.1.0/24"]),
            ("::/0, 0.0.0.0/0", vec!["0.0.0.0/0", "::/0"]),
        ] {
            route.metadata.annotations = Some([(ANNOTATION.into(), value.into())].into());
            assert_eq!(public.resolve(&route).unwrap(), expected);
            assert_eq!(private.resolve(&route).unwrap(), expected);
        }
        for bad in [
            "",
            " ",
            "10.0.0.0/8,",
            "0.0.0.0/0,::/129",
            "1.2.3.4",
            "10.0.0.0/8;",
        ] {
            route.metadata.annotations = Some([(ANNOTATION.into(), bad.into())].into());
            assert!(public.resolve(&route).is_err());
        }
        for bad in ["null", "[]", "['']", "['::/0','10.0.0.0/33']"] {
            assert!(
                serde_yaml::from_str::<IngressAccess>(&format!("defaultAllowSourceRanges: {bad}"))
                    .is_err()
            );
        }
    }
}
