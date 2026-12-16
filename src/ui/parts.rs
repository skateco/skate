//! The parts of an object a detail page shows below its card, read from its applied
//! manifest (openspec change `web-ui-detail-cards`, design D2). Reading is lenient: a
//! missing or oddly shaped field leaves its part out rather than failing the page.
use super::views::{Cell, Kind, Row, Section};
use serde_yaml::Value;

/// The sections `kind`'s manifest has, in page order. Empty sections are left out.
pub(crate) fn sections(kind: Kind, manifest: &Value) -> Vec<Section> {
    let sections = match kind {
        Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet | Kind::CronJob | Kind::Pod => {
            match pod_spec(kind, manifest) {
                Some(spec) => vec![containers(spec), volumes(spec)],
                None => vec![],
            }
        }
        Kind::Service => vec![service_ports(manifest)],
        Kind::Ingress => vec![ingress_rules(manifest)],
        Kind::ConfigMap => vec![configmap_keys(manifest)],
        Kind::Pvc => vec![],
    };
    sections
        .into_iter()
        .filter(|s| !s.rows.is_empty())
        .collect()
}

/// `key=value` for each label, sorted by key, leaving out skate's own `skate.io/` labels.
pub(crate) fn labels(manifest: &Value) -> Vec<String> {
    pairs(path(manifest, &["metadata", "labels"]))
        .into_iter()
        .filter(|(k, _)| !k.starts_with("skate.io/"))
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}

/// A Service's selector as `key=value, …`, empty without one.
pub(crate) fn service_selector(manifest: &Value) -> String {
    pairs(path(manifest, &["spec", "selector"]))
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The pod spec a manifest of `kind` holds.
fn pod_spec(kind: Kind, manifest: &Value) -> Option<&Value> {
    let at: &[&str] = match kind {
        Kind::Pod => &["spec"],
        Kind::CronJob => &["spec", "jobTemplate", "spec", "template", "spec"],
        _ => &["spec", "template", "spec"],
    };
    path(manifest, at)
}

fn containers(spec: &Value) -> Section {
    let rows = list(spec.get("containers"))
        .map(|c| {
            let ports = list(c.get("ports"))
                .filter_map(|p| {
                    let port = text(p.get("containerPort"));
                    (!port.is_empty()).then(|| {
                        let protocol = text(p.get("protocol"));
                        format!(
                            "{port}/{}",
                            if protocol.is_empty() {
                                "TCP"
                            } else {
                                &protocol
                            }
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join(", ");
            row([text(c.get("name")), text(c.get("image")), ports])
        })
        .collect();
    table("Containers", &["NAME", "IMAGE", "PORTS"], rows)
}

/// The volume sources skate's manifests use, with the field naming each one's target.
const VOLUME_SOURCES: [(&str, &str); 5] = [
    ("configMap", "name"),
    ("secret", "secretName"),
    ("persistentVolumeClaim", "claimName"),
    ("hostPath", "path"),
    ("emptyDir", ""),
];

fn volumes(spec: &Value) -> Section {
    let rows = list(spec.get("volumes"))
        .map(|v| {
            let source = VOLUME_SOURCES
                .iter()
                .find_map(|(kind, field)| {
                    let s = v.get(*kind)?;
                    let target = text(s.get(*field));
                    Some(match target.is_empty() {
                        true => kind.to_string(),
                        false => format!("{kind} {target}"),
                    })
                })
                .unwrap_or_default();
            row([text(v.get("name")), source])
        })
        .collect();
    table("Volumes", &["NAME", "SOURCE"], rows)
}

fn service_ports(manifest: &Value) -> Section {
    let rows = list(path(manifest, &["spec", "ports"]))
        .map(|p| {
            let port = text(p.get("port"));
            let target = match text(p.get("targetPort")) {
                t if t.is_empty() => port.clone(),
                t => t,
            };
            let protocol = match text(p.get("protocol")) {
                t if t.is_empty() => "TCP".to_string(),
                t => t,
            };
            row([text(p.get("name")), port, target, protocol])
        })
        .collect();
    table("Ports", &["NAME", "PORT", "TARGET", "PROTOCOL"], rows)
}

fn ingress_rules(manifest: &Value) -> Section {
    let mut rows = vec![];
    for rule in list(path(manifest, &["spec", "rules"])) {
        let host = text(rule.get("host"));
        let paths: Vec<&Value> = list(path(rule, &["http", "paths"])).collect();
        if paths.is_empty() {
            rows.push(row([host.clone(), String::new(), String::new()]));
        }
        for p in paths {
            let service = path(p, &["backend", "service"]);
            let port = service.and_then(|s| s.get("port"));
            let port = match text(port.and_then(|p| p.get("number"))) {
                n if n.is_empty() => text(port.and_then(|p| p.get("name"))),
                n => n,
            };
            let backend = match (text(service.and_then(|s| s.get("name"))), port) {
                (name, _) if name.is_empty() => String::new(),
                (name, port) if port.is_empty() => name,
                (name, port) => format!("{name}:{port}"),
            };
            let at = match text(p.get("path")) {
                t if t.is_empty() => "/".to_string(),
                t => t,
            };
            rows.push(row([host.clone(), at, backend]));
        }
    }
    table("Rules", &["HOST", "PATH", "BACKEND"], rows)
}

/// A ConfigMap's key names, from `data` and `binaryData`. Never its values.
fn configmap_keys(manifest: &Value) -> Section {
    let mut keys: Vec<String> = ["data", "binaryData"]
        .iter()
        .flat_map(|f| pairs(manifest.get(*f)).into_iter().map(|(k, _)| k))
        .collect();
    keys.sort();
    let rows = keys.into_iter().map(|k| row([k])).collect();
    table("Keys", &["KEY"], rows)
}

fn table(title: &'static str, headers: &[&str], rows: Vec<Row>) -> Section {
    Section {
        title,
        headers: headers.iter().map(|h| h.to_string()).collect(),
        rows,
        empty: String::new(),
        note: String::new(),
        list: false,
    }
}

fn row<const N: usize>(texts: [String; N]) -> Row {
    Row {
        cells: texts
            .into_iter()
            .map(|text| Cell {
                text,
                href: None,
                tone: None,
            })
            .collect(),
    }
}

fn path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(v, |v, k| v.get(*k))
}

/// The items of a sequence, none for anything else.
fn list(v: Option<&Value>) -> impl Iterator<Item = &Value> {
    v.and_then(Value::as_sequence).into_iter().flatten()
}

/// A scalar as text, empty for anything else.
fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// A mapping's string keys and scalar values, sorted by key.
fn pairs(v: Option<&Value>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = v
        .and_then(Value::as_mapping)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.as_str()?.to_string(), text(Some(v)))))
        .collect();
    pairs.sort();
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(s: &str) -> Value {
        serde_yaml::from_str(s).unwrap()
    }

    fn texts(s: &Section) -> Vec<Vec<&str>> {
        s.rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn a_deployment_shows_its_containers_and_volumes() {
        let m = yaml(
            r#"
metadata:
  labels: {app: api, skate.io/name: api, tier: web}
spec:
  template:
    spec:
      containers:
        - name: app
          image: nginx:1.27
          ports: [{containerPort: 80}, {containerPort: 53, protocol: UDP}]
        - name: sidecar
          image: busybox
      volumes:
        - {name: config, configMap: {name: app-config}}
        - {name: data, persistentVolumeClaim: {claimName: db-data}}
        - {name: scratch, emptyDir: {}}
"#,
        );
        let s = sections(Kind::Deployment, &m);
        let titles: Vec<&str> = s.iter().map(|s| s.title).collect();
        assert_eq!(titles, ["Containers", "Volumes"]);
        assert_eq!(s[0].headers, ["NAME", "IMAGE", "PORTS"]);
        assert_eq!(
            texts(&s[0]),
            [
                vec!["app", "nginx:1.27", "80/TCP, 53/UDP"],
                vec!["sidecar", "busybox", ""]
            ]
        );
        assert_eq!(
            texts(&s[1]),
            [
                vec!["config", "configMap app-config"],
                vec!["data", "persistentVolumeClaim db-data"],
                vec!["scratch", "emptyDir"]
            ]
        );
        assert_eq!(labels(&m), ["app=api", "tier=web"]);
    }

    #[test]
    fn cronjobs_and_pods_find_their_pod_spec() {
        let cron = yaml(
            "spec: {jobTemplate: {spec: {template: {spec: {containers: [{name: job, image: alpine}]}}}}}",
        );
        assert_eq!(
            texts(&sections(Kind::CronJob, &cron)[0]),
            [vec!["job", "alpine", ""]]
        );
        let pod = yaml("spec: {containers: [{name: app, image: nginx}]}");
        assert_eq!(
            texts(&sections(Kind::Pod, &pod)[0]),
            [vec!["app", "nginx", ""]]
        );
    }

    #[test]
    fn a_service_shows_its_ports_and_selector() {
        let m = yaml(
            "spec: {selector: {app: api, tier: web}, ports: [{name: http, port: 80, targetPort: 8080}, {port: 53, protocol: UDP}]}",
        );
        let s = sections(Kind::Service, &m);
        assert_eq!(s[0].title, "Ports");
        assert_eq!(
            texts(&s[0]),
            [
                vec!["http", "80", "8080", "TCP"],
                vec!["", "53", "53", "UDP"]
            ]
        );
        assert_eq!(service_selector(&m), "app=api, tier=web");
    }

    #[test]
    fn an_ingress_shows_its_rules() {
        let m = yaml(
            r#"
spec:
  rules:
    - host: example.com
      http:
        paths:
          - {path: /api, backend: {service: {name: api, port: {number: 80}}}}
          - {backend: {service: {name: web, port: {name: http}}}}
    - host: bare.example.com
"#,
        );
        assert_eq!(
            texts(&sections(Kind::Ingress, &m)[0]),
            [
                vec!["example.com", "/api", "api:80"],
                vec!["example.com", "/", "web:http"],
                vec!["bare.example.com", "", ""]
            ]
        );
    }

    #[test]
    fn a_configmap_lists_its_keys_and_never_its_values() {
        let m = yaml("data: {LOG_LEVEL: debug, A: secret-ish}\nbinaryData: {blob: aGk=}");
        let s = sections(Kind::ConfigMap, &m);
        assert_eq!(texts(&s[0]), [vec!["A"], vec!["LOG_LEVEL"], vec!["blob"]]);
        let all: String = texts(&s[0]).concat().concat();
        assert!(!all.contains("debug") && !all.contains("secret-ish") && !all.contains("aGk="));
    }

    #[test]
    fn missing_or_odd_fields_leave_parts_out() {
        for kind in Kind::ALL {
            assert!(sections(kind, &yaml("{}")).is_empty(), "{kind:?}");
            assert!(
                sections(kind, &yaml("spec: [1, 2]\ndata: 3")).is_empty(),
                "{kind:?}"
            );
        }
        assert!(labels(&yaml("metadata: {labels: [a]}")).is_empty());
        assert_eq!(service_selector(&yaml("spec: {}")), "");
    }
}
