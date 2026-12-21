// Validation of manifest-derived names before they reach scheduling, systemd unit
// templating or path construction.
//
// Skate builds fully qualified names as `<name>.<namespace>` and splits them on `.`,
// so namespaces and resource names must be DNS-1123 labels. Generated pod names and
// `metadata.name` (which skate rewrites to `<name>.<namespace>`) are DNS-1123 subdomains.

use crate::supported_resources::SupportedResources;
use crate::util::{NamespacedName, SkateLabels, get_skate_label_value};
use anyhow::anyhow;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

const DNS1123_LABEL_MAX_LEN: usize = 63;
const DNS1123_SUBDOMAIN_MAX_LEN: usize = 253;

fn is_label(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= DNS1123_LABEL_MAX_LEN
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
}

fn is_subdomain(value: &str) -> bool {
    !value.is_empty() && value.len() <= DNS1123_SUBDOMAIN_MAX_LEN && value.split('.').all(is_label)
}

/// Fails unless `value` is a DNS-1123 label: 1-63 chars of `[a-z0-9-]`, starting and
/// ending with an alphanumeric. The error names `field`.
pub fn dns1123_label(field: &str, value: &str) -> Result<(), anyhow::Error> {
    if is_label(value) {
        return Ok(());
    }
    Err(anyhow!(
        "invalid {}: {:?} must be a DNS-1123 label (at most {} lowercase alphanumeric characters or '-', starting and ending with an alphanumeric character)",
        field,
        value,
        DNS1123_LABEL_MAX_LEN
    ))
}

/// Fails unless `value` is a DNS-1123 subdomain: at most 253 chars of DNS-1123 labels
/// separated by `.`. The error names `field`.
pub fn dns1123_subdomain(field: &str, value: &str) -> Result<(), anyhow::Error> {
    if is_subdomain(value) {
        return Ok(());
    }
    Err(anyhow!(
        "invalid {}: {:?} must be a DNS-1123 subdomain (at most {} characters of lowercase alphanumeric labels separated by '.')",
        field,
        value,
        DNS1123_SUBDOMAIN_MAX_LEN
    ))
}

/// Validates a separately supplied namespace and resource name (both DNS-1123 labels).
pub fn validate_namespaced_name(name: &str, namespace: &str) -> Result<(), anyhow::Error> {
    dns1123_label("namespace", namespace)?;
    dns1123_label("name", name)
}

/// Parses and validates a fully qualified `<name>.<namespace>` string.
pub fn parse_fqn(field: &str, fqn: &str) -> Result<NamespacedName, anyhow::Error> {
    let (name, namespace) = fqn.split_once('.').ok_or_else(|| {
        anyhow!(
            "invalid {}: {:?} must be of the form <name>.<namespace>",
            field,
            fqn
        )
    })?;
    dns1123_label(&format!("{} namespace", field), namespace)?;
    dns1123_label(&format!("{} name", field), name)?;
    Ok(NamespacedName::new(name, namespace))
}

fn resource_metadata(resource: &SupportedResources) -> &ObjectMeta {
    match resource {
        SupportedResources::Pod(r) => &r.metadata,
        SupportedResources::Deployment(r) => &r.metadata,
        SupportedResources::DaemonSet(r) => &r.metadata,
        SupportedResources::StatefulSet(r) => &r.metadata,
        SupportedResources::Ingress(r) => &r.metadata,
        SupportedResources::CronJob(r) => &r.metadata,
        SupportedResources::Secret(r) => &r.metadata,
        SupportedResources::ConfigMap(r) => &r.metadata,
        SupportedResources::Service(r) => &r.metadata,
        SupportedResources::ClusterIssuer(r) => &r.metadata,
        SupportedResources::Namespace(r) => &r.metadata,
        SupportedResources::PersistentVolumeClaim(r) => &r.metadata,
        SupportedResources::IngressClass(r) => &r.metadata,
        SupportedResources::StorageClass(r) => &r.metadata,
    }
}

/// Validates the names of a resource that has been through `SupportedResources::fixup`.
/// Used by the node on every incoming resource, and by the client before connecting.
pub fn validate_resource_names(resource: &SupportedResources) -> Result<(), anyhow::Error> {
    if let SupportedResources::Namespace(ns) = resource {
        return crate::namespaces::validate(ns);
    }
    let meta = resource_metadata(resource);

    if let Some(ns) = &meta.namespace {
        dns1123_label("metadata.namespace", ns)?;
    }
    if let Some(name) = &meta.name {
        dns1123_subdomain("metadata.name", name)?;
    }

    let ns_label = SkateLabels::Namespace.to_string();
    let ns = get_skate_label_value(&meta.labels, &SkateLabels::Namespace)
        .ok_or_else(|| anyhow!("missing metadata.labels[{:?}]", ns_label))?;
    dns1123_label(&format!("metadata.labels[{:?}]", ns_label), &ns)?;

    let name_label = SkateLabels::Name.to_string();
    let name = get_skate_label_value(&meta.labels, &SkateLabels::Name)
        .ok_or_else(|| anyhow!("missing metadata.labels[{:?}]", name_label))?;
    if matches!(resource, SupportedResources::IngressClass(_)) {
        anyhow::ensure!(
            ns == "skate"
                && meta.namespace.as_deref() == Some("skate")
                && meta.name.as_deref() == Some(&name),
            "IngressClass must use the admin namespace and matching name"
        );
    }
    let field = format!("metadata.labels[{:?}]", name_label);
    match resource {
        // pod names are generated by the scheduler (eg dpl-<deployment>-<replica>) and never
        // end up in unit files or `<name>.<namespace>` splitting
        SupportedResources::Pod(_) => dns1123_subdomain(&field, &name)?,
        // ConfigMap names are looked up whole, by (name, namespace), as in Kubernetes
        SupportedResources::ConfigMap(_) => dns1123_subdomain(&field, &name)?,
        _ => dns1123_label(&field, &name)?,
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::batch::v1::CronJob;
    use k8s_openapi::api::core::v1::{Pod, Service};
    use std::collections::BTreeMap;

    fn meta(name: &str, ns: &str) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(ns.to_string()),
            labels: Some(BTreeMap::from([
                (SkateLabels::Name.to_string(), name.to_string()),
                (SkateLabels::Namespace.to_string(), ns.to_string()),
            ])),
            ..Default::default()
        }
    }

    fn cronjob(name: &str, ns: &str) -> SupportedResources {
        SupportedResources::CronJob(CronJob {
            metadata: meta(name, ns),
            ..Default::default()
        })
    }

    fn service(name: &str, ns: &str) -> SupportedResources {
        SupportedResources::Service(Service {
            metadata: meta(name, ns),
            ..Default::default()
        })
    }

    const INVALID: &[(&str, &str)] = &[
        ("newline", "foo\nExecStartPre=/bin/sh"),
        ("trailing newline", "foo\n"),
        ("slash", "foo/bar"),
        ("dot-dot path", ".."),
        ("uppercase", "Foo"),
        ("space", "foo bar"),
        ("tab", "foo\tbar"),
        ("leading dash", "-foo"),
        ("trailing dash", "foo-"),
        ("empty", ""),
        ("nul", "foo\0"),
        ("percent specifier", "foo%n"),
    ];

    #[test]
    fn label_accepts_valid() {
        for v in [
            "a",
            "foo",
            "foo-bar",
            "f00",
            "0foo",
            "a".repeat(63).as_str(),
        ] {
            assert!(dns1123_label("name", v).is_ok(), "{:?} should be valid", v);
        }
    }

    #[test]
    fn label_rejects_invalid() {
        for (case, v) in INVALID {
            assert!(
                dns1123_label("name", v).is_err(),
                "{} should be invalid",
                case
            );
        }
        assert!(dns1123_label("name", "a.b").is_err());
    }

    #[test]
    fn label_rejects_over_length() {
        let err = dns1123_label("name", &"a".repeat(64)).unwrap_err();
        assert!(err.to_string().contains("invalid name"));
    }

    #[test]
    fn subdomain_accepts_valid_and_rejects_invalid() {
        assert!(dns1123_subdomain("metadata.name", "foo.bar").is_ok());
        assert!(dns1123_subdomain("metadata.name", "dpl-foo-0.default").is_ok());
        assert!(dns1123_subdomain("metadata.name", "foo..bar").is_err());
        assert!(dns1123_subdomain("metadata.name", ".foo").is_err());
        assert!(dns1123_subdomain("metadata.name", &"a.".repeat(127)).is_err());
        for (case, v) in INVALID {
            if *v == ".." {
                continue;
            }
            assert!(
                dns1123_subdomain("metadata.name", v).is_err(),
                "{} should be invalid",
                case
            );
        }
    }

    #[test]
    fn error_names_field_and_escapes_value() {
        let err = dns1123_label("metadata.name", "foo\nbar").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("metadata.name"), "{}", msg);
        assert!(!msg.contains('\n'), "{}", msg);
    }

    #[test]
    fn resource_names_valid() {
        assert!(validate_resource_names(&cronjob("backup", "default")).is_ok());
        assert!(validate_resource_names(&service("web", "prod")).is_ok());
    }

    #[test]
    fn resource_names_rejects_invalid_name() {
        for (case, v) in INVALID {
            assert!(
                validate_resource_names(&cronjob(v, "default")).is_err(),
                "cronjob name {} should be invalid",
                case
            );
            assert!(
                validate_resource_names(&service(v, "default")).is_err(),
                "service name {} should be invalid",
                case
            );
        }
        let long = "a".repeat(64);
        let err = validate_resource_names(&service(&long, "default")).unwrap_err();
        assert!(err.to_string().contains("metadata.name"), "{}", err);
        // dots break <name>.<namespace> splitting
        assert!(validate_resource_names(&service("a.b", "default")).is_err());
    }

    #[test]
    fn resource_names_rejects_invalid_namespace() {
        for (case, v) in INVALID {
            assert!(
                validate_resource_names(&cronjob("backup", v)).is_err(),
                "namespace {} should be invalid",
                case
            );
        }
        let err = validate_resource_names(&cronjob("backup", "Default")).unwrap_err();
        assert!(err.to_string().contains("metadata.namespace"), "{}", err);
        assert!(validate_resource_names(&cronjob("backup", &"a".repeat(64))).is_err());
    }

    #[test]
    fn resource_names_rejects_label_mismatching_metadata() {
        // labels are what the node uses for unit and path names, so they're checked too
        let mut m = meta("backup", "default");
        m.labels.as_mut().unwrap().insert(
            SkateLabels::Name.to_string(),
            "x\nExecStartPre=/bin/sh".to_string(),
        );
        let r = SupportedResources::CronJob(CronJob {
            metadata: m,
            ..Default::default()
        });
        let err = validate_resource_names(&r).unwrap_err();
        assert!(err.to_string().contains("skate.io/name"), "{}", err);
    }

    #[test]
    fn resource_names_requires_skate_labels() {
        let r = SupportedResources::Service(Service {
            metadata: ObjectMeta {
                name: Some("web".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(validate_resource_names(&r).is_err());
    }

    #[test]
    fn pod_name_label_may_be_subdomain() {
        // pod names may be dotted, eg a pod applied as `agent.lan`
        let mut m = meta("dms-agent-node1.lan.default", "default");
        m.labels.as_mut().unwrap().insert(
            SkateLabels::Name.to_string(),
            "dms-agent-node1.lan".to_string(),
        );
        let r = SupportedResources::Pod(Pod {
            metadata: m,
            ..Default::default()
        });
        assert!(validate_resource_names(&r).is_ok());
    }

    #[test]
    fn parse_fqn_validates() {
        let n = parse_fqn("service", "web.default").unwrap();
        assert_eq!(n.name, "web");
        assert_eq!(n.namespace, "default");
        assert!(parse_fqn("service", "web").is_err());
        assert!(parse_fqn("service", "a.b.default").is_err());
        assert!(parse_fqn("service", "web.default/../../etc").is_err());
        assert!(parse_fqn("service", "web\n.default").is_err());
        assert!(parse_fqn("service", "Web.default").is_err());
    }
}
