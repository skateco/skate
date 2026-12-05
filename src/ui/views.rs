//! What each tab of `skate ui` shows, built from the snapshot's cluster state (openspec
//! change `web-ui-list-views`, design D2, D5). Rows reuse the `skate get` list items, so a
//! tab's columns are the ones `skate get` prints.
use crate::api::{self, Filter};
use crate::get::configmap::ConfigMapListItem;
use crate::get::cronjob::CronListItem;
use crate::get::daemonset::DaemonsetListItem;
use crate::get::deployment::DeploymentListItem;
use crate::get::ingress::IngressListItem;
use crate::get::pod::PodListItem;
use crate::get::pvc::PvcListItem;
use crate::get::secret::SecretListItem;
use crate::get::service::ServiceListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use serde::Serialize;
use std::collections::BTreeSet;
use tabled::Tabled;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Nodes,
    Workloads,
    Networking,
    Storage,
    Config,
}

impl Tab {
    pub(crate) const ALL: [Tab; 5] = [
        Tab::Nodes,
        Tab::Workloads,
        Tab::Networking,
        Tab::Storage,
        Tab::Config,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Tab::Nodes => "nodes",
            Tab::Workloads => "workloads",
            Tab::Networking => "networking",
            Tab::Storage => "storage",
            Tab::Config => "config",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Tab::Nodes => "Nodes",
            Tab::Workloads => "Workloads",
            Tab::Networking => "Networking",
            Tab::Storage => "Storage",
            Tab::Config => "Config",
        }
    }

    pub(crate) fn parse(id: &str) -> Option<Tab> {
        Tab::ALL.into_iter().find(|t| t.id() == id)
    }
}

/// One table in a tab: a kind's rows, or a message when it has none.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Section {
    pub title: &'static str,
    pub headers: Vec<String>,
    pub rows: Vec<Row>,
    pub empty: String,
}

#[derive(Debug, Serialize, PartialEq, PartialOrd, Eq, Ord)]
pub(crate) struct Row {
    pub cells: Vec<Cell>,
}

#[derive(Debug, Serialize, PartialEq, PartialOrd, Eq, Ord)]
pub(crate) struct Cell {
    pub text: String,
    /// Where the cell links to: an object's detail page, on its name.
    pub href: Option<String>,
}

/// A kind with a detail page (openspec change `web-ui-detail-logs`, design D1). Secrets
/// have none: their list row already shows all the UI may show of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Deployment,
    DaemonSet,
    CronJob,
    Pod,
    Service,
    Ingress,
    Pvc,
    ConfigMap,
}

impl Kind {
    const ALL: [Kind; 8] = [
        Kind::Deployment,
        Kind::DaemonSet,
        Kind::CronJob,
        Kind::Pod,
        Kind::Service,
        Kind::Ingress,
        Kind::Pvc,
        Kind::ConfigMap,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Kind::Deployment => "deployment",
            Kind::DaemonSet => "daemonset",
            Kind::CronJob => "cronjob",
            Kind::Pod => "pod",
            Kind::Service => "service",
            Kind::Ingress => "ingress",
            Kind::Pvc => "pvc",
            Kind::ConfigMap => "configmap",
        }
    }

    pub(crate) fn parse(id: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.id() == id)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Deployment => "Deployment",
            Kind::DaemonSet => "DaemonSet",
            Kind::CronJob => "CronJob",
            Kind::Pod => "Pod",
            Kind::Service => "Service",
            Kind::Ingress => "Ingress",
            Kind::Pvc => "PersistentVolumeClaim",
            Kind::ConfigMap => "ConfigMap",
        }
    }

    /// The tab whose list shows this kind.
    pub(crate) fn tab(self) -> Tab {
        match self {
            Kind::Deployment | Kind::DaemonSet | Kind::CronJob | Kind::Pod => Tab::Workloads,
            Kind::Service | Kind::Ingress => Tab::Networking,
            Kind::Pvc => Tab::Storage,
            Kind::ConfigMap => Tab::Config,
        }
    }

    /// Whether `skate logs` streams this kind's logs.
    pub(crate) fn has_logs(self) -> bool {
        matches!(
            self,
            Kind::Pod | Kind::Deployment | Kind::DaemonSet | Kind::CronJob
        )
    }

    pub(crate) fn resource_type(self) -> ResourceType {
        match self {
            Kind::Deployment => ResourceType::Deployment,
            Kind::DaemonSet => ResourceType::DaemonSet,
            Kind::CronJob => ResourceType::CronJob,
            Kind::Pod => ResourceType::Pod,
            Kind::Service => ResourceType::Service,
            Kind::Ingress => ResourceType::Ingress,
            Kind::Pvc => ResourceType::PersistentVolumeClaim,
            Kind::ConfigMap => ResourceType::ConfigMap,
        }
    }
}

/// The detail page of `name` in `namespace`.
pub(crate) fn detail_path(kind: Kind, namespace: &str, name: &str) -> String {
    format!(
        "{}/{}/{}",
        kind.id(),
        query_value(namespace),
        query_value(name)
    )
}

/// A column a tab adds after a kind's `skate get` columns: its header, and its value for
/// each summary.
type ExtraColumn<S> = (&'static str, fn(&S) -> String);

/// A section of `items`, each shown as the `skate get` row `T` makes of it, plus an
/// `extra` column computed from the summary when given. With `link`, each row's name (its
/// second column, after the namespace) links to its detail page.
fn section<S, T: From<S> + Tabled>(
    title: &'static str,
    items: Vec<S>,
    filter: &Filter,
    extra: Option<ExtraColumn<S>>,
    link: Option<Kind>,
) -> Section {
    let mut headers: Vec<String> = T::headers().into_iter().map(|h| h.to_string()).collect();
    if let Some((h, _)) = extra {
        headers.push(h.to_string());
    }
    let mut rows: Vec<Row> = items
        .into_iter()
        .map(|s| {
            let more = extra.map(|(_, f)| f(&s));
            let mut texts: Vec<String> = T::from(s)
                .fields()
                .into_iter()
                .map(|f| f.to_string())
                .collect();
            texts.extend(more);
            let href = match (link, texts.first(), texts.get(1)) {
                (Some(kind), Some(ns), Some(name)) => {
                    Some(format!("/view/{}", detail_path(kind, ns, name)))
                }
                _ => None,
            };
            Row {
                cells: texts
                    .into_iter()
                    .enumerate()
                    .map(|(i, text)| Cell {
                        text,
                        href: if i == 1 { href.clone() } else { None },
                    })
                    .collect(),
            }
        })
        .collect();
    // namespace, then name: the first two columns of every kind
    rows.sort();
    let empty = match filter.namespace() {
        "" => format!("No {title}."),
        ns => format!("No {title} in {ns}."),
    };
    Section {
        title,
        headers,
        rows,
        empty,
    }
}

fn pods_section(title: &'static str, pods: Vec<api::PodSummary>, filter: &Filter) -> Section {
    section::<_, PodListItem>(
        title,
        pods,
        filter,
        Some(("NODE", |p| p.node.clone())),
        Some(Kind::Pod),
    )
}

/// The `skate get` table of `kind` for `filter`.
fn kind_section(kind: Kind, state: &ClusterState, filter: &Filter) -> Section {
    let link = Some(kind);
    match kind {
        Kind::Deployment => section::<_, DeploymentListItem>(
            "Deployments",
            api::deployments(state, filter),
            filter,
            None,
            link,
        ),
        Kind::DaemonSet => section::<_, DaemonsetListItem>(
            "DaemonSets",
            api::daemonsets(state, filter),
            filter,
            None,
            link,
        ),
        Kind::CronJob => {
            section::<_, CronListItem>("CronJobs", api::cronjobs(state, filter), filter, None, link)
        }
        Kind::Pod => pods_section("Pods", api::pods(state, filter), filter),
        Kind::Service => section::<_, ServiceListItem>(
            "Services",
            api::services(state, filter),
            filter,
            None,
            link,
        ),
        Kind::Ingress => section::<_, IngressListItem>(
            "Ingresses",
            api::ingresses(state, filter),
            filter,
            None,
            link,
        ),
        Kind::Pvc => section::<_, PvcListItem>(
            "PersistentVolumeClaims",
            api::pvcs(state, filter),
            filter,
            None,
            link,
        ),
        Kind::ConfigMap => section::<_, ConfigMapListItem>(
            "ConfigMaps",
            api::configmaps(state, filter),
            filter,
            None,
            link,
        ),
    }
}

/// The tables `tab` shows for `filter`. The nodes tab has its own view and returns none.
pub(crate) fn sections(tab: Tab, state: &ClusterState, filter: &Filter) -> Vec<Section> {
    let kinds: &[Kind] = match tab {
        Tab::Nodes => &[],
        Tab::Workloads => &[Kind::Deployment, Kind::DaemonSet, Kind::CronJob, Kind::Pod],
        Tab::Networking => &[Kind::Service, Kind::Ingress],
        Tab::Storage => &[Kind::Pvc],
        Tab::Config => &[Kind::ConfigMap],
    };
    let mut sections: Vec<Section> = kinds
        .iter()
        .map(|k| kind_section(*k, state, filter))
        .collect();
    if tab == Tab::Config {
        sections.push(section::<_, SecretListItem>(
            "Secrets",
            api::secrets(state, filter),
            filter,
            Some(("KEYS", |s| s.keys.join(", "))),
            None,
        ));
    }
    sections
}

/// One header and value of an object's row.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Field {
    pub name: String,
    pub value: String,
}

/// What a detail page shows of one object (design D1, D2).
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Detail {
    /// Its row, as `skate get` columns; empty when the object isn't in the snapshot.
    pub fields: Vec<Field>,
    /// Why it isn't shown, when it isn't in the snapshot.
    pub missing: String,
    /// The pods behind a workload, or the pods mounting a PVC.
    pub pods: Option<Section>,
    /// Its manifest as applied, as YAML; empty with `manifest_error` set when unavailable.
    pub manifest: String,
    pub manifest_error: String,
}

/// The detail of `kind` `name` in `namespace` from `state`.
pub(crate) fn detail(kind: Kind, state: &ClusterState, namespace: &str, name: &str) -> Detail {
    let filter = Filter {
        namespace: Some(namespace.to_string()),
        name: Some(name.to_string()),
    };
    let table = kind_section(kind, state, &filter);
    // the filter matches ids too; the page is for the object with this name
    let row = table
        .rows
        .into_iter()
        .find(|r| r.cells.get(1).map(|c| c.text.as_str()) == Some(name));
    let Some(row) = row else {
        return Detail {
            fields: vec![],
            missing: format!("{} {namespace}/{name} doesn't exist.", kind.label()),
            pods: None,
            manifest: String::new(),
            manifest_error: String::new(),
        };
    };
    let fields = table
        .headers
        .into_iter()
        .zip(row.cells)
        .map(|(name, cell)| Field {
            name,
            value: cell.text,
        })
        .collect();
    let in_ns = Filter {
        namespace: Some(namespace.to_string()),
        name: None,
    };
    let pods = match kind {
        Kind::Deployment | Kind::DaemonSet | Kind::CronJob => Some(pods_section(
            "Pods",
            api::workload_pods(state, kind.id(), namespace, name),
            &in_ns,
        )),
        Kind::Pvc => api::describe_pvc(state, namespace, name).map(|d| Section {
            title: "Mounted by",
            headers: vec!["POD".to_string(), "NODE".to_string()],
            rows: d
                .pods
                .into_iter()
                .map(|(pod, node)| Row {
                    cells: vec![
                        Cell {
                            text: pod,
                            href: None,
                        },
                        Cell {
                            text: node,
                            href: None,
                        },
                    ],
                })
                .collect(),
            empty: "No pods mount it.".to_string(),
        }),
        _ => None,
    };
    let (manifest, manifest_error) = match applied_manifest(kind, state, namespace, name) {
        Ok(m) => (m, String::new()),
        Err(e) => (String::new(), e),
    };
    Detail {
        fields,
        missing: String::new(),
        pods,
        manifest,
        manifest_error,
    }
}

/// `name`'s manifest as the user applied it, as YAML, or why it isn't available.
fn applied_manifest(
    kind: Kind,
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Result<String, String> {
    let manifest = match kind {
        Kind::Pod => {
            let pod = state
                .nodes
                .iter()
                .filter_map(|n| n.system_info()?.pods.as_ref())
                .flatten()
                .find(|p| p.namespace() == namespace && p.name() == name)
                .ok_or("the pod isn't running")?;
            let neat = api::pod_source::neat_pod(state, pod)
                .map_err(|e| format!("its original manifest is unavailable: {e}"))?;
            serde_yaml::to_value(neat).map_err(|e| e.to_string())?
        }
        _ => {
            let stored = state
                .catalogue(None, &[kind.resource_type()], Some(namespace), Some(name))
                .into_iter()
                .find(|c| c.object.name.name == name)
                .and_then(|c| c.object.manifest.clone())
                .ok_or("no stored manifest")?;
            api::manifest::try_export_manifest(&stored)?
        }
    };
    serde_yaml::to_string(&manifest).map_err(|e| e.to_string())
}

/// The JSON items of `kind` for `filter`: its `api` summaries, which carry no manifests
/// and no secret values. `None` for an unknown kind.
pub(crate) fn items_json(
    kind: &str,
    state: &ClusterState,
    filter: &Filter,
) -> Option<serde_json::Value> {
    let v = match kind {
        "nodes" => serde_json::to_value(api::node_summaries(state)),
        "pods" => serde_json::to_value(api::pods(state, filter)),
        "deployments" => serde_json::to_value(api::deployments(state, filter)),
        "daemonsets" => serde_json::to_value(api::daemonsets(state, filter)),
        "cronjobs" => serde_json::to_value(api::cronjobs(state, filter)),
        "services" => serde_json::to_value(api::services(state, filter)),
        "ingresses" => serde_json::to_value(api::ingresses(state, filter)),
        "pvcs" => serde_json::to_value(api::pvcs(state, filter)),
        "secrets" => serde_json::to_value(api::secrets(state, filter)),
        "configmaps" => serde_json::to_value(api::configmaps(state, filter)),
        _ => return None,
    };
    Some(v.unwrap_or(serde_json::Value::Null))
}

/// Every namespace with an object or a pod in `state`, sorted, `skate` included so it can
/// be chosen explicitly.
pub(crate) fn namespaces(state: &ClusterState) -> Vec<String> {
    let mut all = BTreeSet::new();
    for si in state.nodes.iter().filter_map(|n| n.system_info()) {
        all.extend(si.resources.iter().map(|r| r.name.namespace.clone()));
        all.extend(si.pods.iter().flatten().map(|p| p.namespace()));
    }
    all.into_iter().filter(|ns| !ns.is_empty()).collect()
}

/// `s` percent-encoded for a URL query value.
pub(crate) fn query_value(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The query string for `tab` and `namespace`, as the page's URL carries them.
pub(crate) fn view_query(tab: Tab, namespace: &str) -> String {
    match namespace {
        "" => format!("tab={}", tab.id()),
        ns => format!("tab={}&namespace={}", tab.id(), query_value(ns)),
    }
}
