//! What each tab of `skate ui` shows, built from the snapshot's cluster state (openspec
//! change `web-ui-list-views`, design D2, D5). Rows reuse the `skate get` list items, so a
//! tab's columns are the ones `skate get` prints.
use super::parts;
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
use crate::get::statefulset::StatefulSetListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use serde::Serialize;
use std::collections::BTreeSet;
use tabled::Tabled;

/// A sidebar group of list pages (openspec change `web-ui-layout`, design D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Cluster,
    Workloads,
    Network,
    Storage,
    Config,
}

impl Group {
    pub(crate) const ALL: [Group; 5] = [
        Group::Cluster,
        Group::Workloads,
        Group::Network,
        Group::Storage,
        Group::Config,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Group::Cluster => "cluster",
            Group::Workloads => "workloads",
            Group::Network => "network",
            Group::Storage => "storage",
            Group::Config => "config",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Group::Cluster => "Cluster",
            Group::Workloads => "Workloads",
            Group::Network => "Network",
            Group::Storage => "Storage",
            Group::Config => "Config",
        }
    }

    /// The list pages in this group, in sidebar order.
    pub(crate) fn listings(self) -> impl Iterator<Item = Listing> {
        Listing::ALL.into_iter().filter(move |l| l.group() == self)
    }
}

/// A list page: one kind's table, at `/{group}/{id}` (design D1). Unlike [`Kind`] it
/// covers Nodes and Secrets, which have lists but no detail pages. The overview is one
/// too, at `/` (openspec change `web-ui-overview`, design D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listing {
    Overview,
    Nodes,
    Deployments,
    StatefulSets,
    DaemonSets,
    CronJobs,
    Pods,
    Services,
    Ingresses,
    Pvcs,
    ConfigMaps,
    Secrets,
}

impl Listing {
    /// Every list page, in sidebar order.
    pub(crate) const ALL: [Listing; 12] = [
        Listing::Overview,
        Listing::Nodes,
        Listing::Deployments,
        Listing::StatefulSets,
        Listing::DaemonSets,
        Listing::CronJobs,
        Listing::Pods,
        Listing::Services,
        Listing::Ingresses,
        Listing::Pvcs,
        Listing::ConfigMaps,
        Listing::Secrets,
    ];

    /// Its id in page and fragment paths, the same as in `/api/{id}`.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Listing::Overview => "overview",
            Listing::Nodes => "nodes",
            Listing::Deployments => "deployments",
            Listing::StatefulSets => "statefulsets",
            Listing::DaemonSets => "daemonsets",
            Listing::CronJobs => "cronjobs",
            Listing::Pods => "pods",
            Listing::Services => "services",
            Listing::Ingresses => "ingresses",
            Listing::Pvcs => "pvcs",
            Listing::ConfigMaps => "configmaps",
            Listing::Secrets => "secrets",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Listing::Overview => "Overview",
            Listing::Nodes => "Nodes",
            Listing::Deployments => "Deployments",
            Listing::StatefulSets => "StatefulSets",
            Listing::DaemonSets => "DaemonSets",
            Listing::CronJobs => "CronJobs",
            Listing::Pods => "Pods",
            Listing::Services => "Services",
            Listing::Ingresses => "Ingresses",
            Listing::Pvcs => "PVCs",
            Listing::ConfigMaps => "ConfigMaps",
            Listing::Secrets => "Secrets",
        }
    }

    pub(crate) fn group(self) -> Group {
        match self {
            Listing::Overview | Listing::Nodes => Group::Cluster,
            Listing::Deployments
            | Listing::StatefulSets
            | Listing::DaemonSets
            | Listing::CronJobs
            | Listing::Pods => Group::Workloads,
            Listing::Services | Listing::Ingresses => Group::Network,
            Listing::Pvcs => Group::Storage,
            Listing::ConfigMaps | Listing::Secrets => Group::Config,
        }
    }

    /// The page's path, without a query.
    pub(crate) fn path(self) -> String {
        match self {
            Listing::Overview => "/".to_string(),
            _ => format!("/{}/{}", self.group().id(), self.id()),
        }
    }

    /// The page's URL with `namespace` chosen.
    pub(crate) fn url(self, namespace: &str) -> String {
        format!("{}{}", self.path(), namespace_query(namespace))
    }

    /// The URL of the page's refreshing part with `namespace` chosen.
    pub(crate) fn fragment_url(self, namespace: &str) -> String {
        format!("/fragments/{}{}", self.id(), namespace_query(namespace))
    }

    /// The page at `/{group}/{id}`. The overview is only at `/`.
    pub(crate) fn parse(group: &str, id: &str) -> Option<Listing> {
        Listing::parse_id(id).filter(|l| *l != Listing::Overview && l.group().id() == group)
    }

    pub(crate) fn parse_id(id: &str) -> Option<Listing> {
        Listing::ALL.into_iter().find(|l| l.id() == id)
    }

    /// Where a former `/?tab={tab}` URL now goes: the tab's first kind.
    pub(crate) fn from_tab(tab: &str) -> Option<Listing> {
        match tab {
            "nodes" => Some(Listing::Nodes),
            "workloads" => Some(Listing::Deployments),
            "networking" => Some(Listing::Services),
            "storage" => Some(Listing::Pvcs),
            "config" => Some(Listing::ConfigMaps),
            _ => None,
        }
    }
}

/// `?namespace=…` for a chosen namespace, or nothing for all.
pub(crate) fn namespace_query(namespace: &str) -> String {
    match namespace {
        "" => String::new(),
        ns => format!("?namespace={}", query_value(ns)),
    }
}

/// One kind's table: its rows, or a message when it has none.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Section {
    pub title: &'static str,
    pub headers: Vec<String>,
    pub rows: Vec<Row>,
    pub empty: String,
    /// A line under the table, such as a workload's total usage; empty for none.
    pub note: String,
    /// Whether it's a list page's table, which can be searched and sorted (openspec change
    /// `web-ui-detail-cards`, design D4).
    pub list: bool,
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
    /// How a status cell reads at a glance, shown as a chip: `good`, `bad`, `warn` or
    /// `neutral` (openspec change `web-ui-layout`, design D6). `None` for other cells.
    pub tone: Option<&'static str>,
}

/// The tone of a `STATUS` or `READY` cell, from the same text `skate get` prints.
pub(crate) fn tone(header: &str, text: &str) -> Option<&'static str> {
    match header {
        "STATUS" => Some(status_tone(text)),
        // `ready/desired`, as Deployments and pods show it
        "READY" => {
            let (ready, desired) = text.split_once('/')?;
            let (ready, desired) = (ready.parse::<u32>().ok()?, desired.parse::<u32>().ok()?);
            Some(match ready == desired {
                true if desired > 0 => "good",
                true => "neutral",
                false => "warn",
            })
        }
        _ => None,
    }
}

/// The tone of a pod, PVC or node status.
pub(crate) fn status_tone(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "running" | "ready" | "healthy" | "bound" | "succeeded" | "completed" => "good",
        "failed" | "error" | "unhealthy" | "crashloopbackoff" | "lost" | "dead" => "bad",
        "pending" | "created" | "creating" | "degraded" | "unknown" | "stopping" => "warn",
        _ => "neutral",
    }
}

/// A kind with a detail page (openspec change `web-ui-detail-logs`, design D1). Secrets
/// have none: their list row already shows all the UI may show of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Deployment,
    StatefulSet,
    DaemonSet,
    CronJob,
    Pod,
    Service,
    Ingress,
    Pvc,
    ConfigMap,
}

impl Kind {
    pub(crate) const ALL: [Kind; 9] = [
        Kind::Deployment,
        Kind::StatefulSet,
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
            Kind::StatefulSet => "statefulset",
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
            Kind::StatefulSet => "StatefulSet",
            Kind::DaemonSet => "DaemonSet",
            Kind::CronJob => "CronJob",
            Kind::Pod => "Pod",
            Kind::Service => "Service",
            Kind::Ingress => "Ingress",
            Kind::Pvc => "PersistentVolumeClaim",
            Kind::ConfigMap => "ConfigMap",
        }
    }

    /// The list page that shows this kind.
    pub(crate) fn listing(self) -> Listing {
        match self {
            Kind::Deployment => Listing::Deployments,
            Kind::StatefulSet => Listing::StatefulSets,
            Kind::DaemonSet => Listing::DaemonSets,
            Kind::CronJob => Listing::CronJobs,
            Kind::Pod => Listing::Pods,
            Kind::Service => Listing::Services,
            Kind::Ingress => Listing::Ingresses,
            Kind::Pvc => Listing::Pvcs,
            Kind::ConfigMap => Listing::ConfigMaps,
        }
    }

    /// Whether `skate logs` streams this kind's logs.
    pub(crate) fn has_logs(self) -> bool {
        matches!(
            self,
            Kind::Pod | Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet | Kind::CronJob
        )
    }

    pub(crate) fn resource_type(self) -> ResourceType {
        match self {
            Kind::Deployment => ResourceType::Deployment,
            Kind::StatefulSet => ResourceType::StatefulSet,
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

/// A section of `items`, each shown as the `skate get` row `T` makes of it, plus the
/// `extra` columns computed from the summary. With `link`, each row's name (its second
/// column, after the namespace) links to its detail page.
fn section<S, T: From<S> + Tabled>(
    title: &'static str,
    items: Vec<S>,
    filter: &Filter,
    extra: &[ExtraColumn<S>],
    link: Option<Kind>,
) -> Section {
    let mut headers: Vec<String> = T::headers().into_iter().map(|h| h.to_string()).collect();
    headers.extend(extra.iter().map(|(h, _)| h.to_string()));
    let mut rows: Vec<Row> = items
        .into_iter()
        .map(|s| {
            let more: Vec<String> = extra.iter().map(|(_, f)| f(&s)).collect();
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
                        tone: headers.get(i).and_then(|h| tone(h, &text)),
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
        note: String::new(),
        list: false,
    }
}

/// `section` with every link keeping the namespace picker's `selected` namespace, so
/// opening an object doesn't change what the picker shows.
pub(crate) fn keep_namespace(mut section: Section, selected: &str) -> Section {
    let query = namespace_query(selected);
    for cell in section.rows.iter_mut().flat_map(|r| r.cells.iter_mut()) {
        if let Some(href) = cell.href.as_mut() {
            href.push_str(&query);
        }
    }
    section
}

/// Every pod's usage from the latest refresh, by node, namespace and name (openspec
/// change `pod-usage`, design D5).
pub(crate) type Usage = std::collections::HashMap<api::PodKey, api::PodUsage>;

/// Cores to two decimals, eg `0.25`: one unit, so the column sorts by value.
pub(crate) fn cores(c: f64) -> String {
    format!("{c:.2}")
}

/// Memory always in MiB, eg `64 MiB`: one unit, so the column sorts by value.
pub(crate) fn mib(bytes: u64) -> String {
    format!(
        "{} MiB",
        (bytes as f64 / (1u64 << 20) as f64).round() as u64
    )
}

fn pods_section(
    title: &'static str,
    pods: Vec<api::PodSummary>,
    filter: &Filter,
    usage: &Usage,
) -> Section {
    section::<_, PodListItem>(
        title,
        api::with_usage(pods, usage),
        filter,
        &[
            ("NODE", |p| p.node.clone()),
            ("CPU", |p| {
                p.usage
                    .as_ref()
                    .map_or(UNKNOWN.to_string(), |u| cores(u.cpu_cores))
            }),
            ("MEMORY", |p| {
                p.usage
                    .as_ref()
                    .map_or(UNKNOWN.to_string(), |u| mib(u.memory_bytes))
            }),
        ],
        Some(Kind::Pod),
    )
}

/// The total a workload's pods use, eg `Total: 0.75 cores, 192 MiB`, noting pods whose
/// usage is unknown; empty without pods.
fn usage_total(pods: &[api::PodSummary], usage: &Usage) -> String {
    let known: Vec<&api::PodUsage> = pods
        .iter()
        .filter_map(|p| usage.get(&(p.node.clone(), p.namespace.clone(), p.name.clone())))
        .collect();
    if pods.is_empty() {
        return String::new();
    }
    let total = format!(
        "Total: {} cores, {}",
        cores(known.iter().map(|u| u.cpu_cores).sum()),
        mib(known.iter().map(|u| u.memory_bytes).sum())
    );
    match pods.len() - known.len() {
        0 => total,
        1 => format!("{total} (1 pod's usage unknown)"),
        n => format!("{total} ({n} pods' usage unknown)"),
    }
}

/// The `skate get` table of `kind` for `filter`.
fn kind_section(kind: Kind, state: &ClusterState, filter: &Filter, usage: &Usage) -> Section {
    let link = Some(kind);
    match kind {
        Kind::Deployment => section::<_, DeploymentListItem>(
            "Deployments",
            api::deployments(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::StatefulSet => section::<_, StatefulSetListItem>(
            "StatefulSets",
            api::statefulsets(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::DaemonSet => section::<_, DaemonsetListItem>(
            "DaemonSets",
            api::daemonsets(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::CronJob => {
            section::<_, CronListItem>("CronJobs", api::cronjobs(state, filter), filter, &[], link)
        }
        Kind::Pod => pods_section("Pods", api::pods(state, filter), filter, usage),
        Kind::Service => section::<_, ServiceListItem>(
            "Services",
            api::services(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::Ingress => section::<_, IngressListItem>(
            "Ingresses",
            api::ingresses(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::Pvc => section::<_, PvcListItem>(
            "PersistentVolumeClaims",
            api::pvcs(state, filter),
            filter,
            &[],
            link,
        ),
        Kind::ConfigMap => section::<_, ConfigMapListItem>(
            "ConfigMaps",
            api::configmaps(state, filter),
            filter,
            &[],
            link,
        ),
    }
}

/// The table `listing` shows for `filter`. Nodes have their own view and get none.
pub(crate) fn listing_section(
    listing: Listing,
    state: &ClusterState,
    filter: &Filter,
    usage: &Usage,
) -> Option<Section> {
    let kind = match listing {
        Listing::Overview | Listing::Nodes => return None,
        Listing::Secrets => {
            return Some(Section {
                list: true,
                ..section::<_, SecretListItem>(
                    "Secrets",
                    api::secrets(state, filter),
                    filter,
                    &[("KEYS", |s| s.keys.join(", "))],
                    None,
                )
            });
        }
        Listing::Deployments => Kind::Deployment,
        Listing::StatefulSets => Kind::StatefulSet,
        Listing::DaemonSets => Kind::DaemonSet,
        Listing::CronJobs => Kind::CronJob,
        Listing::Pods => Kind::Pod,
        Listing::Services => Kind::Service,
        Listing::Ingresses => Kind::Ingress,
        Listing::Pvcs => Kind::Pvc,
        Listing::ConfigMaps => Kind::ConfigMap,
    };
    Some(keep_namespace(
        Section {
            list: true,
            ..kind_section(kind, state, filter, usage)
        },
        filter.namespace(),
    ))
}

/// One header and value of an object's row.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Field {
    pub name: String,
    pub value: String,
    /// A status field's tone, shown as a chip.
    pub tone: Option<&'static str>,
}

/// What a detail page shows of one object (design D1, D2).
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Detail {
    /// Its kind, as the card names it, eg `Deployment`.
    pub kind: &'static str,
    pub namespace: String,
    pub name: String,
    /// Its row, as `skate get` columns but the name, which titles the card; empty when the
    /// object isn't in the snapshot (openspec change `web-ui-detail-cards`, design D1).
    pub fields: Vec<Field>,
    /// Its labels as `key=value`, without skate's own.
    pub labels: Vec<String>,
    /// The parts of its kind read from its manifest (design D2).
    pub sections: Vec<Section>,
    /// Why it isn't shown, when it isn't in the snapshot.
    pub missing: String,
    /// The pods behind a workload, or the pods mounting a PVC.
    pub pods: Option<Section>,
    /// Its manifest as applied, as YAML; empty with `manifest_error` set when unavailable.
    pub manifest: String,
    pub manifest_error: String,
}

/// The detail of `kind` `name` in `namespace` from `state`.
pub(crate) fn detail(
    kind: Kind,
    state: &ClusterState,
    namespace: &str,
    name: &str,
    usage: &Usage,
    selected: &str,
) -> Detail {
    let filter = Filter {
        namespace: Some(namespace.to_string()),
        name: Some(name.to_string()),
    };
    let table = kind_section(kind, state, &filter, usage);
    // the filter matches ids too; the page is for the object with this name
    let row = table
        .rows
        .into_iter()
        .find(|r| r.cells.get(1).map(|c| c.text.as_str()) == Some(name));
    let Some(row) = row else {
        return Detail {
            kind: kind.label(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            fields: vec![],
            labels: vec![],
            sections: vec![],
            missing: format!("{} {namespace}/{name} doesn't exist.", kind.label()),
            pods: None,
            manifest: String::new(),
            manifest_error: String::new(),
        };
    };
    let manifest = applied_manifest(kind, state, namespace, name);
    let mut fields: Vec<Field> = table
        .headers
        .into_iter()
        .zip(row.cells)
        .filter(|(header, _)| header != "NAME")
        .map(|(name, cell)| Field {
            name,
            value: cell.text,
            tone: cell.tone,
        })
        .collect();
    if kind == Kind::Pod {
        // usage: by namespace and name, as the page doesn't name the node
        let u = usage
            .iter()
            .find(|((_, ns, n), _)| ns == namespace && n == name)
            .map(|(_, u)| u);
        fields.push(Field {
            name: "CPU".to_string(),
            value: u.map_or(UNKNOWN.to_string(), |u| {
                format!("{} cores", cores(u.cpu_cores))
            }),
            tone: None,
        });
        fields.push(Field {
            name: "MEMORY".to_string(),
            value: u.map_or(UNKNOWN.to_string(), |u| match u.memory_limit_bytes {
                Some(limit) => format!("{} of {}", mib(u.memory_bytes), mib(limit)),
                None => mib(u.memory_bytes),
            }),
            tone: None,
        });
    }
    if let (Kind::Service, Ok(m)) = (kind, &manifest) {
        let selector = parts::service_selector(m);
        if !selector.is_empty() {
            fields.push(Field {
                name: "SELECTOR".to_string(),
                value: selector,
                tone: None,
            });
        }
    }
    let in_ns = Filter {
        namespace: Some(namespace.to_string()),
        name: None,
    };
    let pods = match kind {
        Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet | Kind::CronJob => {
            let pods = api::workload_pods(state, kind.id(), namespace, name);
            let note = usage_total(&pods, usage);
            Some(keep_namespace(
                Section {
                    note,
                    ..pods_section("Pods", pods, &in_ns, usage)
                },
                selected,
            ))
        }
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
                            tone: None,
                        },
                        Cell {
                            text: node,
                            href: None,
                            tone: None,
                        },
                    ],
                })
                .collect(),
            empty: "No pods mount it.".to_string(),
            note: String::new(),
            list: false,
        }),
        _ => None,
    };
    let (labels, sections) = match &manifest {
        Ok(m) => (parts::labels(m), parts::sections(kind, m)),
        Err(_) => (vec![], vec![]),
    };
    let (manifest, manifest_error) =
        match manifest.and_then(|m| serde_yaml::to_string(&m).map_err(|e| e.to_string())) {
            Ok(m) => (m, String::new()),
            Err(e) => (String::new(), e),
        };
    Detail {
        kind: kind.label(),
        namespace: namespace.to_string(),
        name: name.to_string(),
        fields,
        labels,
        sections,
        missing: String::new(),
        pods,
        manifest,
        manifest_error,
    }
}

/// `name`'s manifest as the user applied it, or why it isn't available.
fn applied_manifest(
    kind: Kind,
    state: &ClusterState,
    namespace: &str,
    name: &str,
) -> Result<serde_yaml::Value, String> {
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
                .quiet_catalogue(&[kind.resource_type()], Some(namespace), Some(name))
                .into_iter()
                .find(|c| c.object.name.name == name)
                .and_then(|c| c.object.manifest.clone())
                .ok_or("no stored manifest")?;
            api::manifest::try_export_manifest(&stored)?
        }
    };
    Ok(manifest)
}

/// The JSON items of `kind` for `filter`: its `api` summaries, which carry no manifests
/// and no secret values. `None` for an unknown kind.
pub(crate) fn items_json(
    kind: &str,
    state: &ClusterState,
    filter: &Filter,
    usage: &Usage,
) -> Option<serde_json::Value> {
    let v = match kind {
        "nodes" => serde_json::to_value(api::node_summaries(state)),
        "pods" => serde_json::to_value(api::with_usage(api::pods(state, filter), usage)),
        "deployments" => serde_json::to_value(api::deployments(state, filter)),
        "statefulsets" => serde_json::to_value(api::statefulsets(state, filter)),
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

/// The overview's figures as the template shows them (openspec change `web-ui-overview`,
/// design D2, D3). The JSON keeps the raw [`api::Overview`].
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct OverviewView {
    /// CPU, memory and disk; empty when no node reported its figures.
    pub gauges: Vec<Gauge>,
    /// Which nodes the gauges cover, eg `From 2 of 3 nodes`.
    pub coverage: String,
    pub stats: Vec<Stat>,
    pub attention: Vec<AttentionItem>,
    /// `And 4 more.` when the list was cut short, else empty.
    pub attention_more: String,
}

/// A usage gauge: a percentage with its tone and the figures behind it.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Gauge {
    pub label: &'static str,
    /// Rounded, from 0 to 100, for the `<meter>`.
    pub percent: u32,
    /// eg `4.0 of 16.0 GiB`.
    pub detail: String,
    pub tone: &'static str,
}

/// A count with its breakdown, linking to the page that lists it.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Stat {
    pub title: &'static str,
    pub href: String,
    pub total: usize,
    pub parts: Vec<StatPart>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct StatPart {
    pub label: String,
    pub count: usize,
    pub href: Option<String>,
    pub tone: Option<&'static str>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct AttentionItem {
    pub title: String,
    pub detail: String,
    pub href: Option<String>,
    pub tone: &'static str,
}

/// How full a gauge reads: `good` under 70%, `warn` from 70% and `bad` from 90%.
pub(crate) fn gauge_tone(percent: f64) -> &'static str {
    match percent {
        p if p >= 90.0 => "bad",
        p if p >= 70.0 => "warn",
        _ => "good",
    }
}

fn gauge(label: &'static str, percent: f64, detail: String) -> Gauge {
    Gauge {
        label,
        percent: percent.round().clamp(0.0, 100.0) as u32,
        detail,
        tone: gauge_tone(percent),
    }
}

fn gib(mib: u64) -> String {
    format!("{:.1} GiB", mib as f64 / 1024.0)
}

fn percent_of(used: u64, total: u64) -> f64 {
    used as f64 * 100.0 / total as f64
}

/// `overview` as the page shows it, with links keeping `namespace`.
pub(crate) fn overview_view(o: &api::Overview, namespace: &str) -> OverviewView {
    let u = &o.usage;
    let mut gauges = vec![];
    if u.reporting > 0 {
        gauges.push(gauge(
            "CPU",
            u.cpu_percent as f64,
            format!("{:.0}% of {} CPUs", u.cpu_percent, u.cpus),
        ));
        if u.memory_total_mib > 0 {
            gauges.push(gauge(
                "Memory",
                percent_of(u.memory_used_mib, u.memory_total_mib),
                format!("{} of {}", gib(u.memory_used_mib), gib(u.memory_total_mib)),
            ));
        }
        if u.disk_total_mib > 0 {
            gauges.push(gauge(
                "Disk",
                percent_of(u.disk_used_mib, u.disk_total_mib),
                format!("{} of {}", gib(u.disk_used_mib), gib(u.disk_total_mib)),
            ));
        }
    }
    let coverage = match u.reporting {
        0 => "No node reported its usage.".to_string(),
        r => format!("From {r} of {} nodes", u.nodes),
    };

    let part =
        |label: &str, count: usize, href: Option<String>, tone: Option<&'static str>| StatPart {
            label: label.to_string(),
            count,
            href,
            tone,
        };
    let n = &o.nodes;
    let nodes = Stat {
        title: "Nodes",
        href: Listing::Nodes.url(namespace),
        total: n.total,
        parts: [
            part("Healthy", n.healthy, None, Some("good")),
            part("Unhealthy", n.unhealthy, None, Some("bad")),
            part("Cordoned", n.cordoned, None, Some("warn")),
        ]
        .into_iter()
        .filter(|p| p.count > 0)
        .collect(),
    };
    let pods = Stat {
        title: "Pods",
        href: Listing::Pods.url(namespace),
        total: o.pods.total,
        parts: o
            .pods
            .by_status
            .iter()
            .map(|c| part(&c.status, c.count, None, Some(status_tone(&c.status))))
            .collect(),
    };
    let w = &o.workloads;
    let workloads = Stat {
        title: "Workloads",
        href: Listing::Deployments.url(namespace),
        total: w.deployments + w.statefulsets + w.daemonsets + w.cronjobs,
        parts: [
            (Listing::Deployments, w.deployments),
            (Listing::StatefulSets, w.statefulsets),
            (Listing::DaemonSets, w.daemonsets),
            (Listing::CronJobs, w.cronjobs),
        ]
        .into_iter()
        .map(|(l, count)| part(l.label(), count, Some(l.url(namespace)), None))
        .collect(),
    };

    // the attention items name their own pods' namespaces
    let selected = namespace;
    let attention = o
        .attention
        .iter()
        .map(|a| match a {
            api::Attention::RefreshError { message } => AttentionItem {
                title: "The last refresh failed".to_string(),
                detail: message.clone(),
                href: None,
                tone: "bad",
            },
            api::Attention::NotConnected { message } => AttentionItem {
                title: "Some nodes didn't connect".to_string(),
                detail: message.clone(),
                href: Some(Listing::Nodes.url(selected)),
                tone: "warn",
            },
            api::Attention::Node { name, message } => AttentionItem {
                title: format!("Node {name} is unhealthy"),
                detail: message.clone(),
                href: Some(Listing::Nodes.url(selected)),
                tone: "bad",
            },
            api::Attention::Copies {
                resource,
                namespace,
                name,
                message,
            } => AttentionItem {
                title: format!("{resource} {namespace}/{name} differs between nodes"),
                detail: format!("{message}. Apply it again to make the nodes agree"),
                href: Kind::ALL
                    .into_iter()
                    .find(|k| k.resource_type().to_string() == *resource)
                    .map(|k| {
                        format!(
                            "/view/{}{}",
                            detail_path(k, namespace, name),
                            namespace_query(selected)
                        )
                    }),
                tone: "warn",
            },
            api::Attention::Deleted {
                resource,
                namespace,
                name,
                message,
            } => AttentionItem {
                title: format!("{resource} {namespace}/{name} was deleted but is still on a node"),
                detail: message.clone(),
                href: None,
                tone: "warn",
            },
            api::Attention::Unpinned { nodes } => AttentionItem {
                title: format!("SSH host keys aren't pinned for {}", nodes.join(", ")),
                detail: "Run skate cluster pin-host-keys, then restart skate ui".to_string(),
                href: Some(Listing::Nodes.url(selected)),
                tone: "warn",
            },
            api::Attention::Pod {
                namespace,
                name,
                status,
            } => AttentionItem {
                title: format!("Pod {namespace}/{name}"),
                detail: status.clone(),
                href: Some(format!(
                    "/view/{}{}",
                    detail_path(Kind::Pod, namespace, name),
                    namespace_query(selected)
                )),
                tone: match status_tone(status) {
                    "bad" => "bad",
                    _ => "warn",
                },
            },
        })
        .collect();
    let attention_more = match o.attention_omitted {
        0 => String::new(),
        more => format!("And {more} more."),
    };

    OverviewView {
        gauges,
        coverage,
        stats: vec![nodes, pods, workloads],
        attention,
        attention_more,
    }
}

/// Node `name`'s page with the picker's `selected` namespace kept.
pub(crate) fn node_url(name: &str, selected: &str) -> String {
    format!("{}{}", node_path(name), namespace_query(selected))
}

/// The path of node `name`'s page (openspec change `web-ui-node-detail`, design D5).
pub(crate) fn node_path(name: &str) -> String {
    format!("/cluster/nodes/{}", query_value(name))
}

/// The URL of the refreshing part of node `name`'s page.
pub(crate) fn node_fragment_path(name: &str) -> String {
    format!("/fragments/nodes/{}", query_value(name))
}

/// A node's page, formatted for its template (design D5).
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct NodePage {
    pub name: String,
    pub status: String,
    pub tone: &'static str,
    pub message: String,
    pub cordoned: bool,
    pub facts: Vec<Field>,
    /// Its skatelet doesn't report load, uptime or kernel.
    pub outdated: bool,
    pub pods: Section,
}

const UNKNOWN: &str = "–";

fn or_unknown(v: Option<String>) -> String {
    v.filter(|v| !v.is_empty())
        .unwrap_or_else(|| UNKNOWN.to_string())
}

fn used_of(used: Option<u64>, total: Option<u64>) -> Option<String> {
    Some(format!("{} of {}", gib(used?), gib(total?)))
}

/// An uptime in its two largest units, eg `3d 4h`, `4h 12m` or `12m`.
pub(crate) fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, h) => format!("{h}h {m}m"),
        (d, h) => format!("{d}d {h}h"),
    }
}

pub(crate) fn node_page(d: &api::NodeDetail, usage: &Usage, selected: &str) -> NodePage {
    let n = &d.summary;
    let field = |name: &str, value: String| Field {
        name: name.to_string(),
        value,
        tone: None,
    };
    let cpu = match (&d.cpu_model, n.cpus, d.cpu_mhz) {
        (model, Some(cpus), mhz) => {
            let clock = mhz.map(|m| format!(" at {:.1} GHz", m as f64 / 1000.0));
            let count = format!("{cpus} CPUs{}", clock.unwrap_or_default());
            Some(match model {
                Some(m) => format!("{m}, {count}"),
                None => count,
            })
        }
        (Some(m), None, _) => Some(m.clone()),
        _ => None,
    };
    let disk = n.disk_total_mib.and_then(|total| {
        let used = used_of(
            n.disk_available_mib.map(|a| total.saturating_sub(a)),
            Some(total),
        )?;
        Some(match d.disk_kind.as_deref() {
            Some("ssd") => format!("{used}, SSD"),
            Some("hdd") => format!("{used}, HDD"),
            _ => used,
        })
    });
    let facts = vec![
        field("OS", or_unknown(d.os_name.clone())),
        field("ARCHITECTURE", or_unknown(d.arch.clone())),
        field("KERNEL", or_unknown(d.kernel_version.clone())),
        field("HOSTNAME", or_unknown(d.hostname.clone())),
        field("INTERNAL IP", or_unknown(d.internal_ip.clone())),
        field("CPU", or_unknown(cpu)),
        field(
            "CPU USAGE",
            or_unknown(n.cpu_usage_percent.map(|u| format!("{u:.0}%"))),
        ),
        field(
            "MEMORY",
            or_unknown(used_of(n.memory_used_mib, n.memory_total_mib)),
        ),
        field(
            "SWAP",
            or_unknown(match d.swap_total_mib {
                Some(0) => Some("None".to_string()),
                total => used_of(d.swap_used_mib, total),
            }),
        ),
        field("ROOT DISK", or_unknown(disk)),
        field(
            "LOAD AVERAGE",
            or_unknown(
                d.load_average
                    .as_ref()
                    .map(|l| format!("{:.2} {:.2} {:.2}", l.one, l.five, l.fifteen)),
            ),
        ),
        field("UPTIME", or_unknown(d.uptime_secs.map(uptime))),
        field("SKATELET", or_unknown(n.skatelet_version.clone())),
        field("PODMAN", or_unknown(d.podman_version.clone())),
        field("OVS", or_unknown(d.ovs_version.clone())),
    ];
    let mut pods = keep_namespace(
        pods_section("Pods", d.pods.clone(), &Filter::default(), usage),
        selected,
    );
    pods.empty = "No pods run on this node.".to_string();
    NodePage {
        name: n.name.clone(),
        status: n.status.clone(),
        tone: status_tone(&n.status),
        message: n.message.clone(),
        cordoned: n.cordoned,
        facts,
        outdated: d.skatelet_outdated,
        pods,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_ready_cells_get_a_tone() {
        assert_eq!(tone("STATUS", "Running"), Some("good"));
        assert_eq!(tone("STATUS", "Bound"), Some("good"));
        assert_eq!(tone("STATUS", "Failed"), Some("bad"));
        assert_eq!(tone("STATUS", "Pending"), Some("warn"));
        assert_eq!(tone("STATUS", "Exited"), Some("neutral"));
        assert_eq!(tone("READY", "2/2"), Some("good"));
        assert_eq!(tone("READY", "1/2"), Some("warn"));
        assert_eq!(tone("READY", "0/0"), Some("neutral"));
        assert_eq!(tone("READY", "3"), None);
        assert_eq!(tone("AGE", "Running"), None);
        assert_eq!(status_tone("Unhealthy"), "bad");
    }

    #[test]
    fn the_sidebar_groups_list_pages_in_the_spec_s_order() {
        let sidebar: Vec<(&str, Vec<&str>)> = Group::ALL
            .into_iter()
            .map(|g| (g.label(), g.listings().map(Listing::label).collect()))
            .collect();
        assert_eq!(
            sidebar,
            vec![
                ("Cluster", vec!["Overview", "Nodes"]),
                (
                    "Workloads",
                    vec![
                        "Deployments",
                        "StatefulSets",
                        "DaemonSets",
                        "CronJobs",
                        "Pods"
                    ]
                ),
                ("Network", vec!["Services", "Ingresses"]),
                ("Storage", vec!["PVCs"]),
                ("Config", vec!["ConfigMaps", "Secrets"]),
            ]
        );
    }

    #[test]
    fn list_pages_have_their_group_s_path_and_round_trip() {
        assert_eq!(Listing::Pvcs.path(), "/storage/pvcs");
        assert_eq!(Listing::Pods.url("a b"), "/workloads/pods?namespace=a%20b");
        assert_eq!(
            Listing::Secrets.fragment_url("web"),
            "/fragments/secrets?namespace=web"
        );
        for l in Listing::ALL.into_iter().filter(|l| *l != Listing::Overview) {
            assert_eq!(Listing::parse(l.group().id(), l.id()), Some(l));
            assert_eq!(Listing::parse_id(l.id()), Some(l));
        }
        // a page only exists under its own group
        assert_eq!(Listing::parse("network", "pods"), None);
    }

    #[test]
    fn the_overview_is_at_the_root_only() {
        assert_eq!(Listing::Overview.path(), "/");
        assert_eq!(Listing::Overview.url(""), "/");
        assert_eq!(Listing::Overview.url("web"), "/?namespace=web");
        assert_eq!(
            Listing::Overview.fragment_url("web"),
            "/fragments/overview?namespace=web"
        );
        assert_eq!(Listing::parse_id("overview"), Some(Listing::Overview));
        assert_eq!(Listing::parse("cluster", "overview"), None);
    }

    #[test]
    fn each_kind_is_listed_on_its_own_page() {
        let listed: Vec<&str> = Kind::ALL.into_iter().map(|k| k.listing().id()).collect();
        assert_eq!(
            listed,
            vec![
                "deployments",
                "statefulsets",
                "daemonsets",
                "cronjobs",
                "pods",
                "services",
                "ingresses",
                "pvcs",
                "configmaps"
            ]
        );
    }

    #[test]
    fn gauges_turn_warn_at_70_and_bad_at_90_percent() {
        assert_eq!(gauge_tone(0.0), "good");
        assert_eq!(gauge_tone(69.9), "good");
        assert_eq!(gauge_tone(70.0), "warn");
        assert_eq!(gauge_tone(89.9), "warn");
        assert_eq!(gauge_tone(90.0), "bad");
        assert_eq!(gauge_tone(100.0), "bad");
    }

    #[test]
    fn the_overview_view_formats_gauges_counts_and_links() {
        let o = api::Overview {
            usage: api::overview::Usage {
                reporting: 2,
                nodes: 3,
                cpus: 8,
                cpu_percent: 20.4,
                memory_used_mib: 4096,
                memory_total_mib: 16384,
                disk_used_mib: 0,
                disk_total_mib: 0,
            },
            nodes: api::overview::NodeCounts {
                total: 3,
                healthy: 2,
                unhealthy: 1,
                cordoned: 0,
            },
            pods: api::overview::PodCounts {
                total: 2,
                by_status: vec![api::overview::StatusCount {
                    status: "Error".to_string(),
                    count: 2,
                }],
            },
            workloads: api::overview::WorkloadCounts {
                deployments: 1,
                statefulsets: 0,
                daemonsets: 0,
                cronjobs: 2,
            },
            attention: vec![
                api::Attention::Node {
                    name: "n3".to_string(),
                    message: "unreachable".to_string(),
                },
                api::Attention::Pod {
                    namespace: "web".to_string(),
                    name: "api 1".to_string(),
                    status: "Degraded".to_string(),
                },
            ],
            attention_omitted: 4,
        };
        let v = overview_view(&o, "web");
        assert_eq!(
            v.gauges,
            vec![
                Gauge {
                    label: "CPU",
                    percent: 20,
                    detail: "20% of 8 CPUs".to_string(),
                    tone: "good"
                },
                Gauge {
                    label: "Memory",
                    percent: 25,
                    detail: "4.0 GiB of 16.0 GiB".to_string(),
                    tone: "good"
                },
            ]
        );
        assert_eq!(v.coverage, "From 2 of 3 nodes");
        let nodes = &v.stats[0];
        // every link keeps the picker's namespace
        assert_eq!(
            (nodes.total, nodes.href.as_str()),
            (3, "/cluster/nodes?namespace=web")
        );
        let labels: Vec<&str> = nodes.parts.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["Healthy", "Unhealthy"]);
        assert_eq!(v.stats[1].href, "/workloads/pods?namespace=web");
        assert_eq!(v.stats[1].parts[0].tone, Some("bad"));
        assert_eq!(v.stats[2].total, 3);
        assert_eq!(
            v.stats[2].parts[3].href.as_deref(),
            Some("/workloads/cronjobs?namespace=web")
        );
        assert_eq!(v.attention[0].title, "Node n3 is unhealthy");
        assert_eq!(
            v.attention[0].href.as_deref(),
            Some("/cluster/nodes?namespace=web")
        );
        assert_eq!(v.attention[1].title, "Pod web/api 1");
        assert_eq!(
            v.attention[1].href.as_deref(),
            Some("/view/pod/web/api%201?namespace=web")
        );
        assert_eq!(v.attention[1].tone, "warn");
        assert_eq!(v.attention_more, "And 4 more.");
    }

    #[test]
    fn diverged_copies_and_unpinned_keys_link_to_their_pages() {
        let o = api::Overview {
            attention: vec![
                api::Attention::Copies {
                    resource: "deployment".to_string(),
                    namespace: "web".to_string(),
                    name: "api".to_string(),
                    message: "api.web on n2 has different content".to_string(),
                },
                api::Attention::Copies {
                    resource: "secret".to_string(),
                    namespace: "web".to_string(),
                    name: "creds".to_string(),
                    message: "creds.web on n2 has different content".to_string(),
                },
                api::Attention::Unpinned {
                    nodes: vec!["n1".to_string(), "n2".to_string()],
                },
            ],
            ..Default::default()
        };
        let v = overview_view(&o, "web");
        assert_eq!(
            v.attention[0].title,
            "deployment web/api differs between nodes"
        );
        assert_eq!(
            v.attention[0].href.as_deref(),
            Some("/view/deployment/web/api?namespace=web")
        );
        assert_eq!(v.attention[1].href, None);
        assert_eq!(
            v.attention[2].title,
            "SSH host keys aren't pinned for n1, n2"
        );
        assert_eq!(
            v.attention[2].href.as_deref(),
            Some("/cluster/nodes?namespace=web")
        );
        assert!(v.attention.iter().all(|a| a.tone == "warn"));
    }

    #[test]
    fn no_reporting_nodes_means_no_gauges() {
        let v = overview_view(&api::Overview::default(), "");
        assert!(v.gauges.is_empty());
        assert_eq!(v.coverage, "No node reported its usage.");
        assert_eq!(v.attention_more, "");
    }

    #[test]
    fn uptimes_show_their_two_largest_units() {
        assert_eq!(uptime(59), "0m");
        assert_eq!(uptime(12 * 60), "12m");
        assert_eq!(uptime(4 * 3600 + 12 * 60), "4h 12m");
        assert_eq!(uptime(3 * 86400 + 4 * 3600 + 59), "3d 4h");
    }

    #[test]
    fn node_paths_escape_the_name() {
        assert_eq!(node_path("n1"), "/cluster/nodes/n1");
        assert_eq!(node_path("a b/c"), "/cluster/nodes/a%20b%2Fc");
    }
}
