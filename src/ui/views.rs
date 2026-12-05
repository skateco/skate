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
    pub rows: Vec<Vec<String>>,
    pub empty: String,
}

/// A column a tab adds after a kind's `skate get` columns: its header, and its value for
/// each summary.
type ExtraColumn<S> = (&'static str, fn(&S) -> String);

/// A section of `items`, each shown as the `skate get` row `T` makes of it, plus an
/// `extra` column computed from the summary when given.
fn section<S, T: From<S> + Tabled>(
    title: &'static str,
    items: Vec<S>,
    filter: &Filter,
    extra: Option<ExtraColumn<S>>,
) -> Section {
    let mut headers: Vec<String> = T::headers().into_iter().map(|h| h.to_string()).collect();
    if let Some((h, _)) = extra {
        headers.push(h.to_string());
    }
    let mut rows: Vec<Vec<String>> = items
        .into_iter()
        .map(|s| {
            let more = extra.map(|(_, f)| f(&s));
            let mut row: Vec<String> = T::from(s)
                .fields()
                .into_iter()
                .map(|f| f.to_string())
                .collect();
            row.extend(more);
            row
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

/// The tables `tab` shows for `filter`. The nodes tab has its own view and returns none.
pub(crate) fn sections(tab: Tab, state: &ClusterState, filter: &Filter) -> Vec<Section> {
    match tab {
        Tab::Nodes => vec![],
        Tab::Workloads => vec![
            section::<_, DeploymentListItem>(
                "Deployments",
                api::deployments(state, filter),
                filter,
                None,
            ),
            section::<_, DaemonsetListItem>(
                "DaemonSets",
                api::daemonsets(state, filter),
                filter,
                None,
            ),
            section::<_, CronListItem>("CronJobs", api::cronjobs(state, filter), filter, None),
            section::<_, PodListItem>(
                "Pods",
                api::pods(state, filter),
                filter,
                Some(("NODE", |p| p.node.clone())),
            ),
        ],
        Tab::Networking => vec![
            section::<_, ServiceListItem>("Services", api::services(state, filter), filter, None),
            section::<_, IngressListItem>("Ingresses", api::ingresses(state, filter), filter, None),
        ],
        Tab::Storage => vec![section::<_, PvcListItem>(
            "PersistentVolumeClaims",
            api::pvcs(state, filter),
            filter,
            None,
        )],
        Tab::Config => vec![
            section::<_, ConfigMapListItem>(
                "ConfigMaps",
                api::configmaps(state, filter),
                filter,
                None,
            ),
            section::<_, SecretListItem>(
                "Secrets",
                api::secrets(state, filter),
                filter,
                Some(("KEYS", |s| s.keys.join(", "))),
            ),
        ],
    }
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
