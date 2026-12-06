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
/// covers Nodes and Secrets, which have lists but no detail pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listing {
    Nodes,
    Deployments,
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
    pub(crate) const ALL: [Listing; 10] = [
        Listing::Nodes,
        Listing::Deployments,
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
            Listing::Nodes => "nodes",
            Listing::Deployments => "deployments",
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
            Listing::Nodes => "Nodes",
            Listing::Deployments => "Deployments",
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
            Listing::Nodes => Group::Cluster,
            Listing::Deployments | Listing::DaemonSets | Listing::CronJobs | Listing::Pods => {
                Group::Workloads
            }
            Listing::Services | Listing::Ingresses => Group::Network,
            Listing::Pvcs => Group::Storage,
            Listing::ConfigMaps | Listing::Secrets => Group::Config,
        }
    }

    /// The page's path, without a query.
    pub(crate) fn path(self) -> String {
        format!("/{}/{}", self.group().id(), self.id())
    }

    /// The page's URL with `namespace` chosen.
    pub(crate) fn url(self, namespace: &str) -> String {
        format!("{}{}", self.path(), namespace_query(namespace))
    }

    /// The URL of the page's refreshing part with `namespace` chosen.
    pub(crate) fn fragment_url(self, namespace: &str) -> String {
        format!("/fragments/{}{}", self.id(), namespace_query(namespace))
    }

    /// The page at `/{group}/{id}`.
    pub(crate) fn parse(group: &str, id: &str) -> Option<Listing> {
        Listing::parse_id(id).filter(|l| l.group().id() == group)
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

    /// The list page that shows this kind.
    pub(crate) fn listing(self) -> Listing {
        match self {
            Kind::Deployment => Listing::Deployments,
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

/// The table `listing` shows for `filter`. Nodes have their own view and get none.
pub(crate) fn listing_section(
    listing: Listing,
    state: &ClusterState,
    filter: &Filter,
) -> Option<Section> {
    let kind = match listing {
        Listing::Nodes => return None,
        Listing::Secrets => {
            return Some(section::<_, SecretListItem>(
                "Secrets",
                api::secrets(state, filter),
                filter,
                Some(("KEYS", |s| s.keys.join(", "))),
                None,
            ));
        }
        Listing::Deployments => Kind::Deployment,
        Listing::DaemonSets => Kind::DaemonSet,
        Listing::CronJobs => Kind::CronJob,
        Listing::Pods => Kind::Pod,
        Listing::Services => Kind::Service,
        Listing::Ingresses => Kind::Ingress,
        Listing::Pvcs => Kind::Pvc,
        Listing::ConfigMaps => Kind::ConfigMap,
    };
    Some(kind_section(kind, state, filter))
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
                ("Cluster", vec!["Nodes"]),
                (
                    "Workloads",
                    vec!["Deployments", "DaemonSets", "CronJobs", "Pods"]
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
        for l in Listing::ALL {
            assert_eq!(Listing::parse(l.group().id(), l.id()), Some(l));
            assert_eq!(Listing::parse_id(l.id()), Some(l));
        }
        // a page only exists under its own group
        assert_eq!(Listing::parse("network", "pods"), None);
    }

    #[test]
    fn each_kind_is_listed_on_its_own_page() {
        let listed: Vec<&str> = Kind::ALL.into_iter().map(|k| k.listing().id()).collect();
        assert_eq!(
            listed,
            vec![
                "deployments",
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
}
