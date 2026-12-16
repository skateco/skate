//! `skate ui`: a local web UI for the active cluster (openspec change `add-web-ui-shell`).
//!
//! The server binds to 127.0.0.1, gates every request on a per-run token (design D4) and
//! serves pages rendered from the last cluster snapshot, which a poller beside it refreshes
//! on an interval (design D2).
mod actions;
mod parts;
mod views;

use crate::api::{self, Filter, NodeSummary};
use crate::config::Config;
use crate::errors::SkateError;
use crate::refresh::RefreshDeps;
use crate::skate::ConfigFileArgs;
use crate::skatelet::system::NodeDetails;
use crate::state::state::ClusterState;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::get;
use chrono::{DateTime, Local};
use clap::Args;
use futures::Stream;
use futures::future::BoxFuture;
use handlebars::Handlebars;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, LockResult, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::{Notify, Semaphore, watch};
use views::{Group, Kind, Listing};

const PAGE_TEMPLATE: &str = include_str!("ui/templates/page.hbs");
const STATUS_TEMPLATE: &str = include_str!("ui/templates/status.hbs");
const NODES_TEMPLATE: &str = include_str!("ui/templates/nodes.hbs");
const SECTIONS_TEMPLATE: &str = include_str!("ui/templates/sections.hbs");
const OVERVIEW_TEMPLATE: &str = include_str!("ui/templates/overview.hbs");
const SECTION_TEMPLATE: &str = include_str!("ui/templates/section.hbs");
const LIST_TOOLS_TEMPLATE: &str = include_str!("ui/templates/list-tools.hbs");
const DETAIL_TEMPLATE: &str = include_str!("ui/templates/detail.hbs");
const NODE_TEMPLATE: &str = include_str!("ui/templates/node.hbs");
const ACTION_TEMPLATE: &str = include_str!("ui/templates/action.hbs");
const HTMX_JS: &str = include_str!("ui/static/htmx.min.js");
const SSE_JS: &str = include_str!("ui/static/sse.min.js");
const UI_JS: &str = include_str!("ui/static/ui.js");
const MORPH_JS: &str = include_str!("ui/static/idiomorph-ext.min.js");
const SKATE_CSS: &str = include_str!("ui/static/skate.css");

#[derive(Debug, Clone, Args)]
pub struct UiArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(
        long,
        default_value_t = 0,
        long_help = "Port to serve the UI on, on 127.0.0.1. 0 picks a free port."
    )]
    pub port: u16,
    #[arg(
        long,
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(1..),
        long_help = "Seconds between refreshes of the cluster state. Each refresh connects to every node over SSH."
    )]
    pub refresh_interval: u64,
    #[arg(long, long_help = "Open the UI in the default browser.")]
    pub open: bool,
}

/// What `skate ui` needs: the refresh's SSH access, shareable with log streams' tasks.
pub trait UiDeps: RefreshDeps + Clone + Send + Sync + 'static {}

pub struct Ui<D: UiDeps> {
    pub deps: D,
}

impl<D: UiDeps> Ui<D> {
    pub async fn ui(&self, args: UiArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config
            .active_cluster(args.config.context.clone())?
            .name
            .clone();

        let listener =
            tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, args.port)))
                .await?;
        let port = listener.local_addr()?.port();
        let mut app = AppState::new(new_token(), port, cluster.clone());
        app.clusters = Arc::new(config.clusters.iter().map(|c| c.name.clone()).collect());
        app.log_source = Arc::new(SshLogSource {
            deps: self.deps.clone(),
            config: Arc::new(Config::load(Some(args.config.skateconfig.clone()))?),
        });
        app.actions = Arc::new(actions::SshActionRunner {
            deps: self.deps.clone(),
            config: Arc::new(Config::load(Some(args.config.skateconfig.clone()))?),
        });
        let url = format!("http://127.0.0.1:{port}/?token={}", app.token);

        println!("Serving the skate UI for cluster {cluster} at:\n\n    {url}\n");
        println!("Anyone with this link can see the cluster. Press Ctrl-C to stop.");
        if args.open {
            open_browser(&url);
        }

        // Event streams never end by themselves, so tell them to before draining (design D4).
        let shutdown = app.shutdown.clone();
        let server =
            axum::serve(listener, router(app.clone())).with_graceful_shutdown(async move {
                let _ = tokio::signal::ctrl_c().await;
                shutdown.send_replace(true);
            });
        let poll = poll_forever(
            &self.deps,
            &config,
            app.active.subscribe(),
            &app.refresh_now,
            Duration::from_secs(args.refresh_interval),
            &app.snapshot,
        );

        // The poller never returns, so this ends when the server does (design D2).
        tokio::select! {
            r = server => r?,
            _ = poll => {}
        }
        Ok(())
    }
}

/// The last refresh of the cluster, as pages show it.
#[derive(Debug, Default, Clone)]
pub(crate) struct Snapshot {
    /// The cluster this snapshot is of (openspec change `web-ui-cluster-switcher`, D2).
    pub cluster: String,
    /// The refreshed cluster; `None` before the first successful refresh.
    pub state: Option<Arc<ClusterState>>,
    /// When `state` was refreshed.
    pub taken_at: Option<DateTime<Local>>,
    /// Why the latest refresh failed, if it did. `state` then holds the previous one.
    pub error: Option<String>,
    /// Nodes that didn't connect on the latest successful refresh.
    pub connect_errors: Option<String>,
    /// Each node's figures that only the UI shows, from the same refresh as `state`
    /// (openspec change `web-ui-node-detail`, design D1).
    pub node_details: Arc<HashMap<String, NodeDetails>>,
    pub unpinned: Vec<String>,
}

/// The current snapshot, and a counter of refreshes that event streams watch (design D3).
pub(crate) struct Snapshots {
    current: RwLock<Snapshot>,
    refreshed: watch::Sender<u64>,
}

impl Default for Snapshots {
    fn default() -> Self {
        Snapshots {
            current: Default::default(),
            refreshed: watch::channel(0).0,
        }
    }
}

impl Snapshots {
    /// An empty snapshot of `cluster`, waiting for its first refresh.
    pub(crate) fn new(cluster: &str) -> Self {
        let s = Snapshots::default();
        s.write().expect("snapshot lock poisoned").cluster = cluster.to_string();
        s
    }

    pub(crate) fn read(&self) -> LockResult<RwLockReadGuard<'_, Snapshot>> {
        self.current.read()
    }

    pub(crate) fn write(&self) -> LockResult<RwLockWriteGuard<'_, Snapshot>> {
        self.current.write()
    }

    fn get(&self) -> Snapshot {
        self.read().expect("snapshot lock poisoned").clone()
    }

    /// Tells event streams the snapshot changed.
    fn notify(&self) {
        self.refreshed.send_modify(|n| *n += 1);
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.refreshed.subscribe()
    }
}

type SharedSnapshot = Arc<Snapshots>;

/// Refreshes the active cluster every `interval`, at once when `active` switches to
/// another (design D2 of `web-ui-cluster-switcher`), and at once after an action
/// (`refresh_now`, design D5 of `web-ui-actions`).
async fn poll_forever<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    mut active: watch::Receiver<String>,
    refresh_now: &Notify,
    interval: Duration,
    snapshot: &SharedSnapshot,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            switched = active.changed() => {
                if switched.is_err() {
                    // the app is gone; nothing will switch again
                    std::future::pending::<()>().await;
                }
                ticker.reset();
            }
            _ = refresh_now.notified() => ticker.reset(),
        }
        let cluster = active.borrow_and_update().clone();
        poll_once(deps, config, &cluster, snapshot).await;
    }
}

/// Refreshes `cluster` once, records the result in `snapshot` and notifies event streams,
/// failed refreshes included, so pages show the error. A result for a cluster the snapshot
/// no longer shows, because of a switch while refreshing, is dropped.
pub(crate) async fn poll_once<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    cluster: &str,
    snapshot: &SharedSnapshot,
) {
    let everything = crate::skatelet::protocol::InfoScope::everything();
    let result =
        api::refreshed_with_details(deps, config, Some(cluster.to_string()), &everything).await;
    {
        let mut snap = snapshot.write().expect("snapshot lock poisoned");
        if snap.cluster != cluster {
            return;
        }
        snap.unpinned = unpinned_nodes(config, cluster);
        match result {
            Ok(api::Refreshed {
                state: Some(state),
                connect_errors,
                node_details,
            }) => {
                snap.state = Some(Arc::new(state));
                snap.node_details = Arc::new(node_details);
                snap.taken_at = Some(Local::now());
                snap.error = None;
                snap.connect_errors = connect_errors;
            }
            Ok(api::Refreshed {
                state: None,
                connect_errors,
                ..
            }) => {
                snap.error = Some(match connect_errors {
                    Some(e) => format!("no node connected:\n{e}"),
                    None => "no node connected".to_string(),
                });
            }
            Err(e) => snap.error = Some(e.to_string()),
        }
    }
    snapshot.notify();
}

fn unpinned_nodes(config: &Config, cluster: &str) -> Vec<String> {
    config
        .clusters
        .iter()
        .find(|c| c.name == cluster)
        .map(|c| {
            c.nodes
                .iter()
                .filter(|n| n.host_key.is_none())
                .map(|n| n.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone)]
pub(crate) struct AppState {
    token: Arc<String>,
    port: u16,
    /// Every cluster in the config, as the header offers them.
    clusters: Arc<Vec<String>>,
    /// The cluster the UI shows; the poller follows it (design D2).
    active: Arc<watch::Sender<String>>,
    templates: Arc<Handlebars<'static>>,
    pub snapshot: SharedSnapshot,
    /// Set on Ctrl-C, ending every event stream (design D4).
    shutdown: Arc<watch::Sender<bool>>,
    /// Streams logs from the nodes (design D3).
    log_source: Arc<dyn LogSource>,
    /// Permits for concurrent log streams (design D3).
    log_streams: Arc<Semaphore>,
    /// Carries out actions (design D4 of `web-ui-actions`).
    actions: Arc<dyn actions::ActionRunner>,
    /// Held while an action runs, so only one runs at a time.
    action_lock: Arc<tokio::sync::Mutex<()>>,
    /// Wakes the poller for a refresh at once.
    refresh_now: Arc<Notify>,
}

impl AppState {
    pub(crate) fn new(token: String, port: u16, cluster: String) -> Self {
        let mut hb = Handlebars::new();
        hb.set_strict_mode(true);
        for (name, template) in [
            ("page", PAGE_TEMPLATE),
            ("nodes", NODES_TEMPLATE),
            ("sections", SECTIONS_TEMPLATE),
            ("overview", OVERVIEW_TEMPLATE),
            ("detail", DETAIL_TEMPLATE),
            ("node", NODE_TEMPLATE),
            ("action", ACTION_TEMPLATE),
        ] {
            hb.register_template_string(name, template)
                .unwrap_or_else(|e| panic!("{name} template should parse: {e}"));
        }
        hb.register_partial("status", STATUS_TEMPLATE)
            .expect("status partial should parse");
        hb.register_partial("section", SECTION_TEMPLATE)
            .expect("section partial should parse");
        hb.register_partial("list-tools", LIST_TOOLS_TEMPLATE)
            .expect("list-tools partial should parse");
        AppState {
            token: Arc::new(token),
            port,
            clusters: Arc::new(vec![cluster.clone()]),
            active: Arc::new(watch::channel(cluster.clone()).0),
            templates: Arc::new(hb),
            snapshot: Arc::new(Snapshots::new(&cluster)),
            shutdown: Arc::new(watch::channel(false).0),
            log_source: Arc::new(NoLogSource),
            log_streams: Arc::new(Semaphore::new(MAX_LOG_STREAMS)),
            actions: Arc::new(actions::NoActionRunner),
            action_lock: Default::default(),
            refresh_now: Default::default(),
        }
    }

    /// Switches the UI to `cluster`: drops the old cluster's snapshot, tells open pages, and
    /// has the poller refresh `cluster` at once (design D2). `false` for a cluster that
    /// isn't in the config.
    fn switch(&self, cluster: &str) -> bool {
        if !self.clusters.iter().any(|c| c == cluster) {
            return false;
        }
        if *self.active.borrow() == cluster {
            return true;
        }
        *self.snapshot.write().expect("snapshot lock poisoned") = Snapshot {
            cluster: cluster.to_string(),
            ..Default::default()
        };
        self.snapshot.notify();
        self.active.send_replace(cluster.to_string());
        true
    }

    fn cookie_name(&self) -> String {
        // Cookies aren't scoped by port, so two UIs on one machine need different names.
        format!("skate_ui_{}", self.port)
    }

    /// `listing`'s body for `filter` from the current snapshot.
    fn fragment(
        &self,
        listing: Listing,
        filter: &Filter,
    ) -> Result<String, handlebars::RenderError> {
        let snap = self.snapshot.get();
        let status = StatusView::from(&snap);
        match listing {
            Listing::Overview => self.templates.render(
                "overview",
                &OverviewPageView {
                    status,
                    overview: overview_of(&snap, filter)
                        .map(|o| views::overview_view(&o, filter.namespace())),
                },
            ),
            Listing::Nodes => self.templates.render(
                "nodes",
                &NodesView {
                    status,
                    nodes: snap
                        .state
                        .as_deref()
                        .map(api::node_summaries)
                        .unwrap_or_default()
                        .iter()
                        .map(|n| NodeRow {
                            // a node's page keeps the picker's namespace
                            href: views::node_url(&n.name, filter.namespace()),
                            ..NodeRow::from(n)
                        })
                        .collect(),
                },
            ),
            _ => self.templates.render(
                "sections",
                &SectionsView {
                    status,
                    sections: snap
                        .state
                        .as_deref()
                        .and_then(|s| {
                            let usage = api::pod_usage(s, &snap.node_details);
                            views::listing_section(listing, s, filter, &usage)
                        })
                        .into_iter()
                        .collect(),
                },
            ),
        }
    }

    /// `listing`'s page, filtered to `filter`'s namespace.
    fn page(&self, listing: Listing, filter: &Filter) -> Result<String, handlebars::RenderError> {
        self.page_with(listing, filter, String::new())
    }

    /// `listing`'s page, with `panel` in its action panel.
    fn page_with(
        &self,
        listing: Listing,
        filter: &Filter,
        panel: String,
    ) -> Result<String, handlebars::RenderError> {
        let namespace = filter.namespace();
        let fragment_url = listing.fragment_url(namespace);
        let body = self.fragment(listing, filter)?;
        self.layout(Layout {
            listing,
            namespace,
            fragment_url,
            body,
            logs_url: String::new(),
            panel,
        })
    }

    /// The refreshing part of `kind` `name`'s detail page (design D1), its links keeping the
    /// picker's `selected` namespace.
    fn detail_fragment(
        &self,
        kind: Kind,
        namespace: &str,
        name: &str,
        selected: &str,
    ) -> Result<String, handlebars::RenderError> {
        let snap = self.snapshot.get();
        let detail = snap.state.as_deref().map(|s| {
            views::detail(
                kind,
                s,
                namespace,
                name,
                &api::pod_usage(s, &snap.node_details),
                selected,
            )
        });
        self.templates.render(
            "detail",
            &DetailView {
                status: StatusView::from(&snap),
                actions: object_actions(kind, namespace, name),
                detail,
            },
        )
    }

    /// The refreshing part of node `name`'s page, its links keeping the picker's
    /// `selected` namespace.
    fn node_fragment(&self, name: &str, selected: &str) -> Result<String, handlebars::RenderError> {
        let snap = self.snapshot.get();
        let detail = snap
            .state
            .as_deref()
            .and_then(|s| api::node_detail(s, &snap.node_details, name));
        let missing = match (&snap.state, &detail) {
            (Some(_), None) => format!("Node {name} doesn't exist."),
            _ => String::new(),
        };
        self.templates.render(
            "node",
            &NodeView {
                status: StatusView::from(&snap),
                missing,
                actions: detail
                    .as_ref()
                    .map(|d| node_actions(name, d.summary.cordoned))
                    .unwrap_or_default(),
                node: detail.as_ref().zip(snap.state.as_deref()).map(|(d, s)| {
                    views::node_page(d, &api::pod_usage(s, &snap.node_details), selected)
                }),
            },
        )
    }

    /// Node `name`'s page, under the Nodes page, with the picker on `selected` and `panel`
    /// in its action panel.
    fn node_page(
        &self,
        name: &str,
        selected: &str,
        panel: String,
    ) -> Result<String, handlebars::RenderError> {
        self.layout(Layout {
            listing: Listing::Nodes,
            namespace: selected,
            fragment_url: format!(
                "{}{}",
                views::node_fragment_path(name),
                views::namespace_query(selected)
            ),
            body: self.node_fragment(name, selected)?,
            logs_url: String::new(),
            panel,
        })
    }

    /// The detail page of `kind` `name` in `namespace`, under its kind's list page, with
    /// the picker on `selected`: opening an object doesn't change it.
    fn detail_page(
        &self,
        kind: Kind,
        namespace: &str,
        name: &str,
        selected: &str,
    ) -> Result<String, handlebars::RenderError> {
        self.detail_page_with(kind, namespace, name, selected, String::new())
    }

    /// The detail page of `kind` `name`, with `panel` in its action panel.
    fn detail_page_with(
        &self,
        kind: Kind,
        namespace: &str,
        name: &str,
        selected: &str,
        panel: String,
    ) -> Result<String, handlebars::RenderError> {
        let path = views::detail_path(kind, namespace, name);
        let logs_url = match kind.has_logs() {
            true => format!("/logs/{path}"),
            false => String::new(),
        };
        self.layout(Layout {
            listing: kind.listing(),
            namespace: selected,
            fragment_url: format!("/fragments/view/{path}{}", views::namespace_query(selected)),
            body: self.detail_fragment(kind, namespace, name, selected)?,
            logs_url,
            panel,
        })
    }

    /// A page: the header with `namespace` chosen, the sidebar with `listing` current, the
    /// action panel, and `body` in the container that re-fetches `fragment_url` after each
    /// refresh.
    fn layout(&self, l: Layout) -> Result<String, handlebars::RenderError> {
        let namespace = l.namespace.to_string();
        let snap = self.snapshot.get();
        let mut namespaces = snap
            .state
            .as_deref()
            .map(views::namespaces)
            .unwrap_or_default();
        // keep a chosen namespace selectable while it has nothing in it
        if !namespace.is_empty() && !namespaces.contains(&namespace) {
            namespaces.push(namespace.clone());
            namespaces.sort();
        }
        self.templates.render(
            "page",
            &PageView {
                clusters: self
                    .clusters
                    .iter()
                    .map(|c| NamespaceOption {
                        selected: *c == snap.cluster,
                        name: c.clone(),
                    })
                    .collect(),
                cluster: snap.cluster,
                listing: l.listing.id(),
                listing_path: l.listing.path(),
                sidebar: Group::ALL
                    .into_iter()
                    .map(|g| NavGroup {
                        label: g.label(),
                        links: g
                            .listings()
                            .map(|listing| NavLink {
                                label: listing.label(),
                                href: listing.url(&namespace),
                                current: listing == l.listing,
                            })
                            .collect(),
                    })
                    .collect(),
                namespaces: namespaces
                    .into_iter()
                    .map(|n| NamespaceOption {
                        selected: n == namespace,
                        name: n,
                    })
                    .collect(),
                panel: l.panel,
                fragment_url: l.fragment_url,
                body: l.body,
                logs_url: l.logs_url,
            },
        )
    }
}

/// What [`AppState::layout`] puts on a page.
struct Layout<'a> {
    /// The list page the page is, or is under: current in the sidebar.
    listing: Listing,
    namespace: &'a str,
    fragment_url: String,
    body: String,
    logs_url: String,
    /// The action panel's content, already escaped by its own template.
    panel: String,
}

/// The actions `kind` offers on `name` in `namespace`.
fn object_actions(kind: Kind, namespace: &str, name: &str) -> Vec<ActionLink> {
    actions::verbs(kind)
        .iter()
        .map(|&verb| {
            let pending = actions::Pending {
                target: actions::Target::Object {
                    kind,
                    namespace: namespace.to_string(),
                    name: name.to_string(),
                },
                verb,
            };
            ActionLink {
                url: pending.path(),
                label: verb.label(),
                destructive: verb.destructive(),
            }
        })
        .collect()
}

/// A button that opens an action's confirm step.
#[derive(Serialize)]
struct ActionLink {
    url: String,
    label: &'static str,
    destructive: bool,
}

fn html(rendered: Result<String, handlebars::RenderError>) -> Response {
    match rendered {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            log::error!("failed to render the UI: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to render the page",
            )
                .into_response()
        }
    }
}

/// The namespace a page or fragment shows, from its query string, and the former `tab`
/// that `/` redirects from.
#[derive(Debug, Default, Deserialize)]
struct ViewParams {
    tab: Option<String>,
    namespace: Option<String>,
}

impl ViewParams {
    fn filter(&self) -> Filter {
        Filter {
            namespace: self.namespace.clone().filter(|n| !n.is_empty()),
            name: None,
        }
    }
}

/// What the templates render. Strings are formatted here so the templates hold no logic.
#[derive(Serialize)]
struct PageView {
    /// The cluster the page's data is of.
    cluster: String,
    /// Every cluster in the config, for the switcher.
    clusters: Vec<NamespaceOption>,
    /// The current list page's id, which a cluster switch returns to.
    listing: &'static str,
    /// The current list page's path, which the namespace filter loads.
    listing_path: String,
    sidebar: Vec<NavGroup>,
    namespaces: Vec<NamespaceOption>,
    /// The action panel's content, already escaped by its own template.
    panel: String,
    fragment_url: String,
    /// The page's rendered fragment, already escaped by its own template.
    body: String,
    /// Where a detail page streams its object's logs from; empty without logs.
    logs_url: String,
}

/// A sidebar group and its list pages.
#[derive(Serialize)]
struct NavGroup {
    label: &'static str,
    links: Vec<NavLink>,
}

#[derive(Serialize)]
struct NavLink {
    label: &'static str,
    href: String,
    current: bool,
}

#[derive(Serialize)]
struct NamespaceOption {
    name: String,
    selected: bool,
}

#[derive(Serialize)]
struct StatusView {
    cluster: String,
    taken_at: String,
    error: String,
    connect_errors: String,
}

impl From<&Snapshot> for StatusView {
    fn from(snap: &Snapshot) -> Self {
        StatusView {
            cluster: snap.cluster.clone(),
            taken_at: snap
                .taken_at
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default(),
            error: snap.error.clone().unwrap_or_default(),
            connect_errors: snap.connect_errors.clone().unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
struct OverviewPageView {
    #[serde(flatten)]
    status: StatusView,
    /// `None` before the first refresh.
    overview: Option<views::OverviewView>,
}

/// The overview of `snap`'s cluster for `filter`, `None` before the first refresh
/// (openspec change `web-ui-overview`, design D2).
fn overview_of(snap: &Snapshot, filter: &Filter) -> Option<api::Overview> {
    let state = snap.state.as_deref()?;
    let refresh = api::RefreshOutcome {
        error: snap.error.as_deref(),
        connect_errors: snap.connect_errors.as_deref(),
        unpinned: &snap.unpinned,
    };
    Some(api::overview(state, filter, refresh))
}

#[derive(Serialize)]
struct NodesView {
    #[serde(flatten)]
    status: StatusView,
    nodes: Vec<NodeRow>,
}

#[derive(Serialize)]
struct DetailView {
    #[serde(flatten)]
    status: StatusView,
    /// The object's actions, in its card (openspec change `web-ui-detail-cards`, D1).
    actions: Vec<ActionLink>,
    /// `None` before the first refresh.
    #[serde(flatten)]
    detail: Option<views::Detail>,
}

#[derive(Serialize)]
struct SectionsView {
    #[serde(flatten)]
    status: StatusView,
    sections: Vec<views::Section>,
}

#[derive(Serialize)]
struct NodeRow {
    name: String,
    status: String,
    /// How the status reads, as a chip tone (design D6).
    tone: &'static str,
    message: String,
    cordoned: bool,
    pods: usize,
    cpu: String,
    memory: String,
    disk: String,
    skatelet: String,
    /// Its page.
    href: String,
    /// Cordon (or Uncordon if it's cordoned), then Drain.
    actions: Vec<ActionLink>,
}

const MISSING: &str = "–";

fn gib(mib: u64) -> String {
    format!("{:.1} GiB", mib as f64 / 1024.0)
}

impl From<&NodeSummary> for NodeRow {
    fn from(n: &NodeSummary) -> Self {
        NodeRow {
            name: n.name.clone(),
            status: n.status.clone(),
            tone: views::status_tone(&n.status),
            message: n.message.clone(),
            cordoned: n.cordoned,
            pods: n.pods,
            cpu: match (n.cpu_usage_percent, n.cpus) {
                (Some(u), Some(c)) => format!("{u:.0}% of {c} CPUs"),
                _ => MISSING.to_string(),
            },
            memory: match (n.memory_used_mib, n.memory_total_mib) {
                (Some(u), Some(t)) => format!("{} of {}", gib(u), gib(t)),
                _ => MISSING.to_string(),
            },
            disk: match (n.disk_available_mib, n.disk_total_mib) {
                (Some(a), Some(t)) => format!("{} free of {}", gib(a), gib(t)),
                _ => MISSING.to_string(),
            },
            skatelet: n.skatelet_version.clone().unwrap_or(MISSING.to_string()),
            href: views::node_path(&n.name),
            actions: node_actions(&n.name, n.cordoned),
        }
    }
}

/// Cordon node `name` (or Uncordon it if it's `cordoned`), and Drain it.
fn node_actions(name: &str, cordoned: bool) -> Vec<ActionLink> {
    let cordon = match cordoned {
        true => actions::Verb::Uncordon,
        false => actions::Verb::Cordon,
    };
    [cordon, actions::Verb::Drain]
        .into_iter()
        .map(|verb| {
            let pending = actions::Pending {
                target: actions::Target::Node(name.to_string()),
                verb,
            };
            ActionLink {
                url: pending.path(),
                label: verb.label(),
                destructive: false,
            }
        })
        .collect()
}

/// A node's page (openspec change `web-ui-node-detail`, design D5).
#[derive(Serialize)]
struct NodeView {
    #[serde(flatten)]
    status: StatusView,
    /// Why there's no node to show, once the cluster has been read; empty otherwise.
    missing: String,
    node: Option<views::NodePage>,
    actions: Vec<ActionLink>,
}

/// A kind's list as JSON: its `api` summaries as `items`, with the snapshot's time.
#[derive(Serialize)]
struct ListJson {
    cluster: String,
    taken_at: Option<String>,
    error: Option<String>,
    connect_errors: Option<String>,
    items: serde_json::Value,
}

/// The overview as JSON, with the snapshot's time; `overview` is `null` before the first
/// refresh.
#[derive(Serialize)]
struct OverviewJson {
    cluster: String,
    taken_at: Option<String>,
    error: Option<String>,
    connect_errors: Option<String>,
    overview: Option<api::Overview>,
}

/// Log streams the server runs at once; each holds SSH sessions to every node.
const MAX_LOG_STREAMS: usize = 8;

/// Lines a log view starts with unless it asks for another number.
const DEFAULT_LOG_TAIL: u32 = 100;

/// Where `/logs` gets its streams (design D3): the nodes in `skate ui`, a script in tests.
pub(crate) trait LogSource: Send + Sync {
    /// Streams `request` from every node, sending output on `tx`, and returns each node's
    /// result once all its streams end.
    fn stream(
        &self,
        cluster: String,
        request: api::LogRequest,
        tx: api::LogSender,
    ) -> BoxFuture<'static, Vec<(String, Result<(), String>)>>;
}

/// No log source: every stream ends at once with an error.
struct NoLogSource;

impl LogSource for NoLogSource {
    fn stream(
        &self,
        _: String,
        _: api::LogRequest,
        _: api::LogSender,
    ) -> BoxFuture<'static, Vec<(String, Result<(), String>)>> {
        Box::pin(async { vec![(String::new(), Err("logs aren't available".to_string()))] })
    }
}

/// Streams logs over the deploy path of a cluster in the config, as `skate logs -f` does.
struct SshLogSource<D> {
    deps: D,
    config: Arc<Config>,
}

impl<D: UiDeps> LogSource for SshLogSource<D> {
    fn stream(
        &self,
        cluster: String,
        request: api::LogRequest,
        tx: api::LogSender,
    ) -> BoxFuture<'static, Vec<(String, Result<(), String>)>> {
        let (deps, config) = (self.deps.clone(), self.config.clone());
        Box::pin(async move {
            let cluster = match config.active_cluster(Some(cluster)) {
                Ok(c) => c,
                Err(e) => return vec![(String::new(), Err(e.to_string()))],
            };
            let mgr: Box<dyn crate::deps::SshManager> = deps.get();
            let (conns, errors) = mgr.cluster_connect(cluster).await;
            let errors = errors.map(|e| e.to_string());
            let Some(conns) = conns else {
                let why = errors.unwrap_or_else(|| "no node connected".to_string());
                return vec![(String::new(), Err(why))];
            };
            let mut results = api::logs(&conns, &request, tx).await;
            if let Some(e) = errors {
                results.push((String::new(), Err(e)));
            }
            results
        })
    }
}

/// Ends a log stream's task, and frees its permit, when its response is dropped: when
/// the page closes or navigates away (design D3).
struct LogStreamGuard {
    task: tokio::task::AbortHandle,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for LogStreamGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Default, Deserialize)]
struct LogParams {
    tail: Option<u32>,
}

/// How a log stream ended: each node that failed and why.
#[derive(Serialize)]
struct LogEnd {
    errors: Vec<LogError>,
}

#[derive(Serialize)]
struct LogError {
    node: String,
    error: String,
}

/// Streams `kind` `name`'s logs as `log` events, then an `end` event if every node's
/// stream ends (design D3).
async fn logs(
    State(app): State<AppState>,
    Path((kind, namespace, name)): Path<(String, String, String)>,
    Query(params): Query<LogParams>,
) -> Response {
    let Some(kind) = Kind::parse(&kind).filter(|k| k.has_logs()) else {
        return (StatusCode::NOT_FOUND, "no logs for this kind").into_response();
    };
    let tail = match params.tail.unwrap_or(DEFAULT_LOG_TAIL) {
        0 => -1,
        n @ 1..=10_000 => n as i32,
        _ => {
            return (StatusCode::BAD_REQUEST, "tail must be 0 (all) to 10000").into_response();
        }
    };
    let Ok(permit) = app.log_streams.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "too many log streams are open; close one and try again",
        )
            .into_response();
    };
    let request = api::LogRequest {
        kind: kind.id().to_string(),
        name,
        namespace,
        follow: true,
        tail,
    };
    let (tx, rx) = unbounded_channel();
    // the stream stays on the cluster it starts on, whatever switches later (design D4)
    let cluster = app.active.borrow().clone();
    let task = tokio::spawn(app.log_source.stream(cluster, request, tx));
    let guard = LogStreamGuard {
        task: task.abort_handle(),
        _permit: permit,
    };
    let state = (rx, Some(task), app.shutdown.subscribe(), guard);
    let stream = futures::stream::unfold(
        state,
        |(mut rx, mut task, mut shutdown, guard)| async move {
            if *shutdown.borrow() {
                return None;
            }
            let event = tokio::select! {
                chunk = rx.recv() => match chunk {
                    Some(chunk) => Event::default().event("log").json_data(chunk).ok()?,
                    // every node's stream ended: report how, once
                    None => {
                        let results = task.take()?.await.unwrap_or_default();
                        let end = LogEnd {
                            errors: results
                                .into_iter()
                                .filter_map(|(node, r)| Some(LogError { node, error: r.err()? }))
                                .collect(),
                        };
                        Event::default().event("end").json_data(end).ok()?
                    }
                },
                _ = shutdown.changed() => return None,
            };
            Some((Ok::<_, Infallible>(event), (rx, task, shutdown, guard)))
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

pub(crate) fn router(app: AppState) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/{group}/{listing}", get(page))
        .route("/fragments/{listing}", get(fragment))
        .route("/view/{kind}/{namespace}/{name}", get(detail_page))
        .route("/cluster/nodes/{name}", get(node_page))
        .route("/fragments/nodes/{name}", get(node_fragment))
        .route(
            "/fragments/view/{kind}/{namespace}/{name}",
            get(detail_fragment),
        )
        .route("/api/overview", get(overview_json))
        .route("/api/{kind}", get(list_json))
        .route("/events", get(events))
        .route("/cluster", axum::routing::post(switch_cluster))
        .route("/logs/{kind}/{namespace}/{name}", get(logs))
        .route(
            "/actions/node/{name}/{verb}",
            get(actions::confirm_node).post(actions::run_node),
        )
        .route(
            "/actions/{kind}/{namespace}/{name}/{verb}",
            get(actions::confirm_object).post(actions::run_object),
        )
        .route("/static/htmx.min.js", get(htmx_js))
        .route("/static/sse.min.js", get(sse_js))
        .route("/static/ui.js", get(ui_js))
        .route("/static/idiomorph-ext.min.js", get(morph_js))
        .route("/static/skate.css", get(skate_css))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// Shows the overview at `/` (openspec change `web-ui-overview`, design D1), and sends a
/// former `/?tab=` URL permanently to its tab's first kind, keeping the namespace.
async fn root(State(app): State<AppState>, Query(params): Query<ViewParams>) -> Response {
    let filter = params.filter();
    let namespace = filter.namespace().to_string();
    match params.tab.as_deref() {
        None | Some("") => html(app.page(Listing::Overview, &filter)),
        Some(tab) => match Listing::from_tab(tab) {
            Some(listing) => Redirect::permanent(&listing.url(&namespace)).into_response(),
            None => (StatusCode::NOT_FOUND, "no such tab").into_response(),
        },
    }
}

async fn page(
    State(app): State<AppState>,
    Path((group, listing)): Path<(String, String)>,
    Query(params): Query<ViewParams>,
) -> Response {
    match Listing::parse(&group, &listing) {
        Some(listing) => html(app.page(listing, &params.filter())),
        None => (StatusCode::NOT_FOUND, "no such page").into_response(),
    }
}

async fn fragment(
    State(app): State<AppState>,
    Path(listing): Path<String>,
    Query(params): Query<ViewParams>,
) -> Response {
    match Listing::parse_id(&listing) {
        Some(listing) => html(app.fragment(listing, &params.filter())),
        None => (StatusCode::NOT_FOUND, "no such page").into_response(),
    }
}

async fn node_page(
    State(app): State<AppState>,
    Path(name): Path<String>,
    Query(params): Query<ViewParams>,
) -> Response {
    html(app.node_page(&name, params.filter().namespace(), String::new()))
}

async fn node_fragment(
    State(app): State<AppState>,
    Path(name): Path<String>,
    Query(params): Query<ViewParams>,
) -> Response {
    html(app.node_fragment(&name, params.filter().namespace()))
}

async fn detail_page(
    State(app): State<AppState>,
    Path((kind, namespace, name)): Path<(String, String, String)>,
    Query(params): Query<ViewParams>,
) -> Response {
    match Kind::parse(&kind) {
        Some(kind) => html(app.detail_page(kind, &namespace, &name, params.filter().namespace())),
        None => (StatusCode::NOT_FOUND, "no detail page for this kind").into_response(),
    }
}

async fn detail_fragment(
    State(app): State<AppState>,
    Path((kind, namespace, name)): Path<(String, String, String)>,
    Query(params): Query<ViewParams>,
) -> Response {
    match Kind::parse(&kind) {
        Some(kind) => {
            html(app.detail_fragment(kind, &namespace, &name, params.filter().namespace()))
        }
        None => (StatusCode::NOT_FOUND, "no detail page for this kind").into_response(),
    }
}

async fn overview_json(State(app): State<AppState>, Query(params): Query<ViewParams>) -> Response {
    let snap = app.snapshot.get();
    Json(OverviewJson {
        overview: overview_of(&snap, &params.filter()),
        cluster: snap.cluster.clone(),
        taken_at: snap.taken_at.map(|t| t.to_rfc3339()),
        error: snap.error,
        connect_errors: snap.connect_errors,
    })
    .into_response()
}

async fn list_json(
    State(app): State<AppState>,
    Path(kind): Path<String>,
    Query(params): Query<ViewParams>,
) -> Response {
    let snap = app.snapshot.get();
    let empty = ClusterState::default();
    let state = snap.state.as_deref().unwrap_or(&empty);
    let usage = api::pod_usage(state, &snap.node_details);
    let Some(items) = views::items_json(&kind, state, &params.filter(), &usage) else {
        return (StatusCode::NOT_FOUND, "no such kind").into_response();
    };
    Json(ListJson {
        cluster: snap.cluster.clone(),
        taken_at: snap.taken_at.map(|t| t.to_rfc3339()),
        error: snap.error,
        connect_errors: snap.connect_errors,
        items,
    })
    .into_response()
}

/// The cluster to switch to, and the list page to show after.
#[derive(Debug, Deserialize)]
struct SwitchForm {
    name: String,
    listing: Option<String>,
}

/// Switches the UI to another cluster in the config, then shows `listing` of it
/// (openspec change `web-ui-cluster-switcher`, design D3).
async fn switch_cluster(
    State(app): State<AppState>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<SwitchForm>,
) -> Response {
    if !app.switch(&form.name) {
        return (StatusCode::NOT_FOUND, "no such cluster in the config").into_response();
    }
    // the namespace belongs to the old cluster, so only the list page carries over
    let location = form
        .listing
        .as_deref()
        .and_then(Listing::parse_id)
        .unwrap_or(Listing::Overview)
        .path();
    match headers.contains_key("hx-request") {
        true => (StatusCode::OK, [("HX-Redirect", location)]).into_response(),
        false => Redirect::to(&location).into_response(),
    }
}

/// Sends `event: snapshot` after each refresh until the UI shuts down (design D3, D4).
async fn events(State(app): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let streams = (app.snapshot.subscribe(), app.shutdown.subscribe());
    let stream = futures::stream::unfold(streams, |(mut refreshed, mut shutdown)| async move {
        if *shutdown.borrow() {
            return None;
        }
        tokio::select! {
            changed = refreshed.changed() => {
                changed.ok()?;
                let n = *refreshed.borrow_and_update();
                // an event with no data isn't dispatched, so carry the refresh count
                let event = Event::default().event("snapshot").data(n.to_string());
                Some((Ok(event), (refreshed, shutdown)))
            }
            _ = shutdown.changed() => None,
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn htmx_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX_JS,
    )
}

async fn sse_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        SSE_JS,
    )
}

async fn morph_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        MORPH_JS,
    )
}

async fn ui_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        UI_JS,
    )
}

async fn skate_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        SKATE_CSS,
    )
}

/// Enforces design D4 on every request and adds the security headers to every response.
async fn guard(State(app): State<AppState>, req: Request, next: Next) -> Response {
    let mut res = match check(&app, &req) {
        Check::Pass => next.run(req).await,
        Check::SetCookie => {
            let cookie = format!(
                "{}={}; HttpOnly; SameSite=Strict; Path=/",
                app.cookie_name(),
                app.token
            );
            let mut res = Redirect::to("/").into_response();
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                res.headers_mut().insert(header::SET_COOKIE, v);
            }
            res
        }
        Check::Reject(status, why) => (status, why).into_response(),
    };
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; frame-ancestors 'none'"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

enum Check {
    Pass,
    SetCookie,
    Reject(StatusCode, &'static str),
}

fn check(app: &AppState, req: &Request) -> Check {
    let headers = req.headers();
    let allowed_hosts = [
        format!("127.0.0.1:{}", app.port),
        format!("localhost:{}", app.port),
    ];
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match (hosts.next(), hosts.next()) {
        (Some(h), None) => h.to_str().unwrap_or(""),
        _ => "",
    };
    if !allowed_hosts.iter().any(|h| h == host) {
        return Check::Reject(StatusCode::FORBIDDEN, "unexpected host");
    }

    if req.method() != Method::GET && req.method() != Method::HEAD {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !allowed_hosts
            .iter()
            .any(|h| origin == format!("http://{h}"))
        {
            return Check::Reject(StatusCode::FORBIDDEN, "unexpected origin");
        }
    }

    if req.uri().path() == "/"
        && let Some(t) = query_token(req.uri().query().unwrap_or(""))
    {
        return match same(t, &app.token) {
            true => Check::SetCookie,
            false => Check::Reject(StatusCode::UNAUTHORIZED, "invalid token"),
        };
    }

    match cookie(headers, &app.cookie_name()) {
        Some(t) if same(t, &app.token) => Check::Pass,
        _ => Check::Reject(
            StatusCode::UNAUTHORIZED,
            "open the link `skate ui` printed to use the UI",
        ),
    }
}

fn query_token(query: &str) -> Option<&str> {
    query.split('&').find_map(|kv| kv.strip_prefix("token="))
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}

/// Compares in time independent of where the inputs differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// 244 random bits from two UUIDv4s, as 64 hex characters.
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(opener).arg(url).spawn() {
        eprintln!("couldn't open a browser with {opener}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skatelet::system::DiskInfo;
    use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
    use crate::state::state::NodeStatus;
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::util::SkateLabels;
    use axum::body::{Body, to_bytes};
    use futures::StreamExt;
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    const PORT: u16 = 7375;
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A running pod `name` in `namespace`, with `labels` beside its name and namespace.
    fn pod(
        name: &str,
        namespace: &str,
        status: PodmanPodStatus,
        labels: &[(SkateLabels, &str)],
    ) -> PodmanPodInfo {
        let mut l = BTreeMap::from([
            (SkateLabels::Name.to_string(), name.to_string()),
            (SkateLabels::Namespace.to_string(), namespace.to_string()),
        ]);
        l.extend(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        PodmanPodInfo {
            id: format!("id-{name}"),
            name: format!("{name}.{namespace}"),
            status,
            created: Local::now(),
            labels: l,
            containers: None,
        }
    }

    /// One cordoned node `n1<script>` running Deployment `api` (two pods) in `web`, with a
    /// Service, an Ingress, a PVC, a ConfigMap and a Secret there, and skate's own DNS pod.
    fn state() -> ClusterState {
        let mut n = node_state("n1<script>");
        let hi = n.host_info.as_mut().unwrap();
        hi.skatelet_version = Some("1.2.0".to_string());
        let si = hi.system_info.as_mut().unwrap();
        si.cordoned = true;
        si.num_cpus = 4;
        si.cpu_usage = 12.4;
        si.used_memory_mib = 1024;
        si.total_memory_mib = 4096;
        si.root_disk = Some(DiskInfo {
            available_space_mib: 30 * 1024,
            total_space_mib: 40 * 1024,
            disk_kind: "ssd".to_string(),
        });
        si.resources = [
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers: [{name: app, image: busybox}]\n",
            "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  ports: [{port: 80}]\n",
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules: [{host: example.com}]\n",
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: skate-local\n",
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {LOG_LEVEL: debug}\n",
            "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: hunter2}\n",
        ]
        .iter()
        .map(|y| stored_record(y, |_| {}))
        .collect();
        si.pods = Some(vec![
            pod(
                "api-1",
                "web",
                PodmanPodStatus::Running,
                &[(SkateLabels::Deployment, "api")],
            ),
            pod(
                "api-2",
                "web",
                PodmanPodStatus::Exited,
                &[(SkateLabels::Deployment, "api")],
            ),
            pod("coredns", "skate", PodmanPodStatus::Running, &[]),
        ]);
        ClusterState {
            cluster_name: "prod".to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![n],
        }
    }

    fn app() -> AppState {
        let app = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        {
            let mut s = app.snapshot.write().unwrap();
            s.taken_at = Some(Local::now());
            s.state = Some(Arc::new(state()));
        }
        app
    }

    async fn get_ok(app: &AppState, path: &str) -> String {
        let r = authed(Method::GET, path).body(Body::empty()).unwrap();
        let (status, _, body) = send(app, r).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    fn req(method: Method, path: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, format!("127.0.0.1:{PORT}"))
    }

    fn authed(method: Method, path: &str) -> axum::http::request::Builder {
        req(method, path).header(header::COOKIE, format!("other=1; skate_ui_{PORT}={TOKEN}"))
    }

    async fn send(app: &AppState, r: Request) -> (StatusCode, HeaderMap, String) {
        let res = router(app.clone()).oneshot(r).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).to_string())
    }

    #[tokio::test]
    async fn token_is_exchanged_for_a_cookie() {
        let r = req(Method::GET, &format!("/?token={TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = send(&app(), r).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers[header::LOCATION], "/");
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert_eq!(
            cookie,
            format!("skate_ui_{PORT}={TOKEN}; HttpOnly; SameSite=Strict; Path=/")
        );
    }

    #[tokio::test]
    async fn wrong_token_is_rejected() {
        let r = req(Method::GET, "/?token=nope")
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = send(&app(), r).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn requests_without_the_cookie_get_401_and_no_data() {
        for path in [
            "/",
            "/api/nodes",
            "/api/pods",
            "/fragments/nodes",
            "/fragments/workloads",
            "/events",
            "/logs/pod/web/api-1",
            "/view/deployment/web/api",
            "/static/skate.css",
        ] {
            let r = req(Method::GET, path).body(Body::empty()).unwrap();
            let (status, _, body) = send(&app(), r).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(!body.contains("n1"), "{path}: {body}");
        }
        let r = req(Method::GET, "/api/nodes")
            .header(header::COOKIE, format!("skate_ui_{PORT}=wrong"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_cookie_for_another_port_is_rejected() {
        let r = req(Method::GET, "/api/nodes")
            .header(header::COOKIE, format!("skate_ui_9999={TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn foreign_host_is_rejected_even_with_the_cookie() {
        for host in [
            format!("evil.example:{PORT}"),
            "127.0.0.1:1".to_string(),
            String::new(),
        ] {
            let r = Request::builder()
                .uri(format!("/?token={TOKEN}"))
                .header(header::HOST, host.clone())
                .header(header::COOKIE, format!("skate_ui_{PORT}={TOKEN}"))
                .body(Body::empty())
                .unwrap();
            let (status, headers, _) = send(&app(), r).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{host}");
            assert!(headers.get(header::SET_COOKIE).is_none());
        }
        // A second Host header can't smuggle a foreign one past the check.
        let r = authed(Method::GET, "/api/nodes")
            .header(header::HOST, "evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::FORBIDDEN);
        let r = Request::builder()
            .uri("/api/nodes")
            .header(header::HOST, format!("localhost:{PORT}"))
            .header(header::COOKIE, format!("skate_ui_{PORT}={TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn writes_need_a_matching_origin() {
        let r = authed(Method::POST, "/api/nodes")
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::FORBIDDEN);
        let r = authed(Method::POST, "/api/nodes")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::FORBIDDEN);
        // A same-origin write passes the guard; there is no POST route yet.
        let r = authed(Method::POST, "/api/nodes")
            .header(header::ORIGIN, format!("http://127.0.0.1:{PORT}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app(), r).await.0, StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn responses_carry_the_security_headers() {
        for r in [
            authed(Method::GET, "/").body(Body::empty()).unwrap(),
            req(Method::GET, "/").body(Body::empty()).unwrap(),
        ] {
            let (_, h, _) = send(&app(), r).await;
            assert_eq!(
                h[header::CONTENT_SECURITY_POLICY],
                "default-src 'self'; frame-ancestors 'none'"
            );
            assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
            assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(h[header::CACHE_CONTROL], "no-store");
        }
    }

    #[tokio::test]
    async fn page_renders_the_shell_and_escapes_node_names() {
        let body = get_ok(&app(), "/cluster/nodes").await;
        assert!(body.contains("<title>skate · prod</title>"), "{body}");
        assert!(body.contains(r#"src="/static/htmx.min.js""#));
        assert!(body.contains(r#"src="/static/sse.min.js""#));
        assert!(body.contains(r#"src="/static/idiomorph-ext.min.js""#));
        assert!(body.contains(r#"hx-boost="true" hx-ext="sse, morph" sse-connect="/events""#));
        // refreshes morph the page rather than replace it, so a link being clicked survives
        assert!(body.contains(
            r#"hx-get="/fragments/nodes" hx-trigger="sse:snapshot" hx-swap="morph:innerHTML""#
        ));
        assert!(!body.contains("every 5s"), "no more polling");
        assert!(body.contains("n1&lt;script&gt;"), "{body}");
        assert!(!body.contains("n1<script>"));
        // a sidebar link per list page, Nodes current, under its group
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/cluster/nodes" aria-current="page">Nodes</a>"#
            ),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/workloads/deployments">Deployments</a>"#
            )
        );
        assert_eq!(body.matches(r#"aria-current="page""#).count(), 1, "{body}");
        assert!(body.contains(r#"<summary class="sidebar__heading">Workloads</summary>"#));
        // every namespace in the snapshot is an option, none chosen
        assert!(body.contains(r#"<option value="">All</option>"#));
        assert!(body.contains(r#"<option value="skate">skate</option>"#));
        assert!(body.contains(r#"<option value="web">web</option>"#));
    }

    #[tokio::test]
    async fn page_keeps_the_namespace_in_its_links_and_forms() {
        let body = get_ok(&app(), "/workloads/deployments?namespace=web").await;
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/workloads/deployments?namespace&#x3D;web" aria-current="page">"#
            ),
            "{body}"
        );
        assert!(body.contains(
            r#"<a class="sidebar__link" href="/config/configmaps?namespace&#x3D;web">ConfigMaps</a>"#
        ));
        assert!(body.contains(r#"<input type="hidden" name="listing" value="deployments">"#));
        assert!(body.contains(
            r#"action="/workloads/deployments" method="get" hx-get="/workloads/deployments""#
        ));
        assert!(body.contains(r#"<option value="web" selected>web</option>"#));
        assert!(
            body.contains(r#"hx-get="/fragments/deployments?namespace&#x3D;web""#),
            "{body}"
        );
        // the page's table is inline, and only its own kind
        assert!(
            body.contains(r#"<h2 class="card__title">Deployments</h2>"#),
            "{body}"
        );
        assert!(
            !body.contains(r#"<h2 class="card__title">Pods</h2>"#),
            "{body}"
        );
        // a chosen namespace with nothing in it stays selectable
        let body = get_ok(&app(), "/storage/pvcs?namespace=empty").await;
        assert!(body.contains(r#"<option value="empty" selected>empty</option>"#));
        assert!(
            body.contains("No PersistentVolumeClaims in empty."),
            "{body}"
        );
    }

    /// [`app`] with usage for `api-1`'s one container, and none for `api-2` (openspec change
    /// `pod-usage`).
    fn app_with_usage() -> AppState {
        use crate::skatelet::system::podman::PodmanContainerInfo;
        use crate::skatelet::system::usage::ContainerUsage;
        let mut st = state();
        let si = st.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap();
        for p in si.pods.as_mut().unwrap() {
            p.containers = Some(vec![PodmanContainerInfo {
                id: format!("c-{}", p.name()),
                names: format!("{}-app", p.name),
                status: "running".to_string(),
                restart_count: None,
                runtime: None,
            }]);
        }
        let app = app();
        {
            let mut s = app.snapshot.write().unwrap();
            s.state = Some(Arc::new(st));
            s.node_details = Arc::new(HashMap::from([(
                "n1<script>".to_string(),
                crate::skatelet::system::NodeDetails {
                    containers: vec![ContainerUsage {
                        id: "c-api-1".to_string(),
                        cpu_cores: 0.25,
                        memory_bytes: 64 << 20,
                        memory_limit_bytes: Some(256 << 20),
                    }],
                    ..Default::default()
                },
            )]));
        }
        app
    }

    #[tokio::test]
    async fn pods_show_their_usage_or_that_it_is_unknown() {
        let app = app_with_usage();
        let body = get_ok(&app, "/fragments/pods?namespace=web").await;
        assert!(
            body.contains("<th>NODE</th><th>CPU</th><th>MEMORY</th>"),
            "{body}"
        );
        assert!(
            body.contains("<td>n1&lt;script&gt;</td><td>0.25</td><td>64 MiB</td>"),
            "{body}"
        );
        // api-2's container isn't in the node's usage
        assert!(
            body.contains("<td>n1&lt;script&gt;</td><td>–</td><td>–</td>"),
            "{body}"
        );

        let body = get_ok(&app, "/fragments/view/pod/web/api-1").await;
        assert!(
            body.contains(r#"<dt class="kv__key">CPU</dt><dd class="kv__value">0.25 cores</dd>"#),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<dt class="kv__key">MEMORY</dt><dd class="kv__value">64 MiB of 256 MiB</dd>"#
            ),
            "{body}"
        );

        // the Deployment's total counts only what's known, and says so
        let body = get_ok(&app, "/fragments/view/deployment/web/api").await;
        assert!(
            body.contains(
                r#"<p class="card__body table__note">Total: 0.25 cores, 64 MiB (1 pod&#x27;s usage unknown)</p>"#
            ),
            "{body}"
        );

        let v: serde_json::Value =
            serde_json::from_str(&get_ok(&app, "/api/pods?namespace=web").await).unwrap();
        let items = v["items"].as_array().unwrap();
        let api1 = items.iter().find(|p| p["name"] == "api-1").unwrap();
        assert_eq!(api1["usage"]["cpu_cores"], 0.25);
        assert_eq!(api1["usage"]["memory_limit_bytes"], 256 << 20);
        assert_eq!(api1["usage"]["containers"][0]["name"], "app");
        let api2 = items.iter().find(|p| p["name"] == "api-2").unwrap();
        assert!(api2["usage"].is_null());

        // without any details, every pod's usage is unknown
        let body = get_ok(&super::tests::app(), "/fragments/pods?namespace=web").await;
        assert!(!body.contains("<td>0.25</td>"), "{body}");
        assert_eq!(body.matches("<td>–</td><td>–</td>").count(), 2, "{body}");
    }

    #[test]
    fn usage_figures_use_one_unit_so_they_sort() {
        assert_eq!(views::cores(0.25), "0.25");
        assert_eq!(views::cores(2.0), "2.00");
        assert_eq!(views::mib(64 << 20), "64 MiB");
        assert_eq!(views::mib(3 << 30), "3072 MiB");
    }

    #[tokio::test]
    async fn opening_an_object_keeps_the_selected_namespace() {
        // from the Pods page filtered to `skate`, a link to a `web` object keeps `skate`
        let list = get_ok(&app(), "/workloads/deployments?namespace=web").await;
        assert!(
            list.contains(r#"<a class="table__link" href="/view/deployment/web/api?namespace&#x3D;web">api</a>"#),
            "{list}"
        );
        let body = get_ok(&app(), "/view/deployment/web/api?namespace=skate").await;
        assert!(
            body.contains(r#"<option value="skate" selected>skate</option>"#),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/workloads/deployments?namespace&#x3D;skate" aria-current="page">"#
            ),
            "{body}"
        );
        // its refresh and its links to pods keep it too
        assert!(
            body.contains(r#"hx-get="/fragments/view/deployment/web/api?namespace&#x3D;skate""#),
            "{body}"
        );
        assert!(
            body.contains(r#"href="/view/pod/web/api-1?namespace&#x3D;skate""#),
            "{body}"
        );
        // and so do node pages, from the Nodes table
        let nodes = get_ok(&app(), "/cluster/nodes?namespace=web").await;
        assert!(
            nodes.contains(r#"href="/cluster/nodes/n1%3Cscript%3E?namespace&#x3D;web""#),
            "{nodes}"
        );
        let node = get_ok(&app(), "/cluster/nodes/n1%3Cscript%3E?namespace=web").await;
        assert!(
            node.contains(r#"<option value="web" selected>web</option>"#),
            "{node}"
        );
        assert!(
            node.contains(r#"href="/view/pod/web/api-1?namespace&#x3D;web""#),
            "{node}"
        );
    }

    #[tokio::test]
    async fn deployment_detail_shows_its_row_pods_and_applied_manifest() {
        let body = get_ok(&app(), "/view/deployment/web/api").await;
        // the card names the object and holds its actions (openspec change
        // `web-ui-detail-cards`, D1)
        assert!(
            body.contains(
                r#"<p class="object__kind">Deployment</p>
<h1 class="object__name">api</h1>"#
            ),
            "{body}"
        );
        for verb in ["restart", "delete"] {
            let url = format!("/actions/deployment/web/api/{verb}");
            assert!(
                body.contains(&format!(
                    r##"href="{url}" hx-get="{url}" hx-target="#action-panel""##
                )),
                "{verb}: {body}"
            );
        }
        assert_eq!(body.matches("<h1").count(), 1, "{body}");
        // no action is open, so neither is the dialog
        assert!(
            body.contains(r#"<dialog class="dialog" id="action-dialog">"#),
            "{body}"
        );
        // opening an object leaves the picker as it was: here, every namespace
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/workloads/deployments" aria-current="page">"#
            ),
            "{body}"
        );
        assert!(!body.contains(r#"<option value="web" selected>"#), "{body}");
        assert!(
            body.contains(
                r#"hx-get="/fragments/view/deployment/web/api" hx-trigger="sse:snapshot" hx-swap="morph:innerHTML""#
            ),
            "{body}"
        );
        for want in [
            r#"<dt class="kv__key">NAMESPACE</dt><dd class="kv__value">web</dd>"#,
            r#"<dt class="kv__key">READY</dt><dd class="kv__value"><span class="chip chip--warn">1/2</span></dd>"#,
            r#"<h2 class="card__title">Containers</h2>"#,
            "<td>app</td><td>busybox</td><td></td>",
            r#"<h2 class="card__title">Pods</h2>"#,
            r#"<a class="table__link" href="/view/pod/web/api-1">api-1</a>"#,
            r#"<a class="table__link" href="/view/pod/web/api-2">api-2</a>"#,
            r#"<details class="card manifest-card" id="manifest" data-keep-open>"#,
            r#"<summary class="card__title manifest-card__summary">Manifest</summary>"#,
            "kind: Deployment",
            "name: api",
        ] {
            assert!(body.contains(want), "missing {want}: {body}");
        }
        // as applied: without what `skate apply` added
        assert!(!body.contains("skate.io/"), "{body}");
        // the same part refreshes on its own
        let fragment = get_ok(&app(), "/fragments/view/deployment/web/api").await;
        assert!(!fragment.contains("<html"));
        assert!(fragment.contains("kind: Deployment"), "{fragment}");
    }

    #[tokio::test]
    async fn pages_load_the_script_and_carry_the_offline_badge() {
        let body = get_ok(&app(), "/cluster/nodes").await;
        assert!(
            body.contains(r#"<script src="/static/ui.js" defer></script>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<span class="app-bar__offline" role="status">"#),
            "{body}"
        );
        assert!(
            !body.contains("data-logs"),
            "no logs on a list page: {body}"
        );
    }

    #[tokio::test]
    async fn pod_and_workload_pages_have_a_log_view_outside_the_refreshing_part() {
        for (path, logs) in [
            ("/view/pod/web/api-1", "/logs/pod/web/api-1"),
            ("/view/deployment/web/api", "/logs/deployment/web/api"),
        ] {
            let body = get_ok(&app(), path).await;
            let view = body
                .find(&format!(
                    r#"<section class="logs card" data-logs="{logs}" hidden>"#
                ))
                .unwrap_or_else(|| panic!("{path}: {body}"));
            // after the container that snapshots replace, so a refresh never cuts a stream
            let part = body.find(r#"<div id="view""#).unwrap();
            let part_end = part + body[part..].find("\n</div>\n").unwrap();
            assert!(view > part_end, "{path}: {body}");
            for control in ["data-tail", "data-pause", "data-download", "data-output"] {
                assert!(body.contains(control), "{path}: missing {control}");
            }
            // nothing streams until the user asks
            assert!(
                body.contains(r#"<button type="button" class="button button--small" data-toggle aria-expanded="false" aria-controls="log-panel">Show logs</button>"#),
                "{path}: {body}"
            );
            assert!(
                body.contains(r#"<div class="logs__panel" id="log-panel" data-panel hidden>"#),
                "{path}"
            );
        }
        for path in ["/view/service/web/api", "/view/pvc/web/db-data"] {
            assert!(!get_ok(&app(), path).await.contains("data-logs"), "{path}");
        }
    }

    #[tokio::test]
    async fn other_kinds_have_detail_pages() {
        for (path, want) in [
            ("/view/service/web/api", "kind: Service"),
            ("/view/ingress/web/api", "example.com"),
            ("/view/configmap/web/app-config", "LOG_LEVEL: debug"),
            ("/view/pvc/web/db-data", "No pods mount it."),
            // no stored source for the fixture's pods, so no original manifest
            (
                "/view/pod/web/api-1",
                "its original manifest is unavailable",
            ),
        ] {
            let body = get_ok(&app(), path).await;
            assert!(body.contains(want), "{path}: missing {want}: {body}");
        }
    }

    #[tokio::test]
    async fn detail_pages_show_their_kind_s_parts() {
        for (path, wants) in [
            (
                "/view/service/web/api",
                vec![
                    r#"<h2 class="card__title">Ports</h2>"#,
                    "<td></td><td>80</td><td>80</td><td>TCP</td>",
                ],
            ),
            (
                "/view/ingress/web/api",
                vec![
                    r#"<h2 class="card__title">Rules</h2>"#,
                    "<td>example.com</td><td></td><td></td>",
                ],
            ),
            (
                "/view/configmap/web/app-config",
                vec![r#"<h2 class="card__title">Keys</h2>"#, "<td>LOG_LEVEL</td>"],
            ),
        ] {
            let body = get_ok(&app(), path).await;
            for want in wants {
                assert!(body.contains(want), "{path}: missing {want}: {body}");
            }
        }
        // a ConfigMap's value is only in its manifest, which starts closed
        let body = get_ok(&app(), "/view/configmap/web/app-config").await;
        assert_eq!(body.matches("debug").count(), 1, "{body}");
        let manifest = body.find(r#"<details class="card manifest-card""#).unwrap();
        assert!(body.find("debug").unwrap() > manifest, "{body}");
        assert!(!body.contains("data-keep-open open"), "{body}");
        // a PVC has no parts of its own beyond its pods
        let body = get_ok(&app(), "/view/pvc/web/db-data").await;
        assert!(body.contains(r#"<h2 class="card__title">Mounted by</h2>"#));
        assert_eq!(
            body.matches(r#"<h2 class="card__title">"#).count(),
            1,
            "{body}"
        );
    }

    #[tokio::test]
    async fn list_tables_can_be_searched_and_sorted_but_detail_tables_cannot() {
        for listing in Listing::ALL.into_iter().filter(|l| *l != Listing::Overview) {
            let body = get_ok(&app(), &listing.path()).await;
            if !body.contains("<table") {
                // the fixture has none of this kind
                assert!(!body.contains("data-list"), "{listing:?}: {body}");
                continue;
            }
            assert!(
                body.contains(r#"<table class="table" data-list>"#),
                "{listing:?}: {body}"
            );
            assert!(
                body.contains(r#"<div class="list-tools" data-list-tools hidden>"#),
                "{listing:?}: {body}"
            );
        }
        // an empty list has nothing to search
        let body = get_ok(&app(), "/storage/pvcs?namespace=empty").await;
        assert!(!body.contains("data-list"), "{body}");
        let body = get_ok(&app(), "/view/deployment/web/api").await;
        assert!(!body.contains("data-list"), "{body}");
    }

    #[tokio::test]
    async fn node_names_link_to_their_page() {
        let body = get_ok(&app(), "/cluster/nodes").await;
        assert!(
            body.contains(
                r#"<td class="table__name"><a class="table__link" href="/cluster/nodes/n1%3Cscript%3E">n1&lt;script&gt;</a>"#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_node_page_shows_its_card_facts_and_pods() {
        let app = app();
        app.snapshot.write().unwrap().node_details = Arc::new(HashMap::from([(
            "n1<script>".to_string(),
            crate::skatelet::system::NodeDetails {
                load_average: crate::skatelet::system::LoadAverage {
                    one: 0.42,
                    five: 0.38,
                    fifteen: 0.3,
                },
                uptime_secs: 3 * 86400 + 4 * 3600,
                kernel_version: Some("6.8.0-51-generic".to_string()),
                containers: vec![],
            },
        )]));
        let body = get_ok(&app, "/cluster/nodes/n1%3Cscript%3E").await;
        for want in [
            r#"<p class="object__kind">Node</p>
<h1 class="object__name">n1&lt;script&gt;</h1>"#,
            // cordoned, so Uncordon
            r#"href="/actions/node/n1%3Cscript%3E/uncordon""#,
            r#"<span class="chip chip--good">Healthy</span> <span class="chip chip--warn">cordoned</span>"#,
            r#"<dt class="kv__key">KERNEL</dt><dd class="kv__value">6.8.0-51-generic</dd>"#,
            r#"<dt class="kv__key">LOAD AVERAGE</dt><dd class="kv__value">0.42 0.38 0.30</dd>"#,
            r#"<dt class="kv__key">UPTIME</dt><dd class="kv__value">3d 4h</dd>"#,
            r#"<dt class="kv__key">CPU</dt><dd class="kv__value">Intel, 4 CPUs</dd>"#,
            r#"<dt class="kv__key">MEMORY</dt><dd class="kv__value">1.0 GiB of 4.0 GiB</dd>"#,
            r#"<dt class="kv__key">ROOT DISK</dt><dd class="kv__value">10.0 GiB of 40.0 GiB, SSD</dd>"#,
            r#"<dt class="kv__key">PODMAN</dt><dd class="kv__value">3.6.0</dd>"#,
            r#"<h2 class="card__title">Pods</h2>"#,
            r#"<a class="table__link" href="/view/pod/web/api-1">api-1</a>"#,
            // a node's page lists skate's own pods too
            r#"<a class="table__link" href="/view/pod/skate/coredns">coredns</a>"#,
            r#"hx-get="/fragments/nodes/n1%3Cscript%3E""#,
            r#"<a class="sidebar__link" href="/cluster/nodes" aria-current="page">Nodes</a>"#,
        ] {
            assert!(body.contains(want), "missing {want}: {body}");
        }
        assert!(!body.contains("Upgrade this node"), "{body}");
        assert!(!body.contains("n1<script>"), "escaped: {body}");
    }

    #[tokio::test]
    async fn a_node_without_details_asks_for_a_skatelet_upgrade() {
        let body = get_ok(&app(), "/fragments/nodes/n1%3Cscript%3E").await;
        assert!(!body.contains("<html"), "{body}");
        assert!(
            body.contains("Upgrade this node's skatelet to see load, uptime and kernel."),
            "{body}"
        );
        assert!(
            body.contains(r#"<dt class="kv__key">UPTIME</dt><dd class="kv__value">–</dd>"#),
            "{body}"
        );
        // no swap
        assert!(
            body.contains(r#"<dt class="kv__key">SWAP</dt><dd class="kv__value">None</dd>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn an_unknown_node_says_so() {
        let body = get_ok(&app(), "/cluster/nodes/gone").await;
        assert!(body.contains("Node gone doesn&#x27;t exist."), "{body}");
        assert!(!body.contains("object__name"), "{body}");
        // before the first refresh it waits rather than saying so
        let empty = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        let body = get_ok(&empty, "/fragments/nodes/gone").await;
        assert!(body.contains("Waiting for the first refresh"), "{body}");
        assert!(!body.contains("doesn"), "{body}");
    }

    #[tokio::test]
    async fn a_missing_object_says_so() {
        let body = get_ok(&app(), "/view/deployment/web/gone").await;
        assert!(
            body.contains("Deployment web/gone doesn&#x27;t exist."),
            "{body}"
        );
        assert!(!body.contains(r#"<h2 class="card__title">Manifest</h2>"#));
    }

    #[tokio::test]
    async fn secrets_and_unknown_kinds_have_no_detail_page() {
        for path in [
            "/view/secret/web/db",
            "/fragments/view/secret/web/db",
            "/view/nope/web/x",
        ] {
            let r = authed(Method::GET, path).body(Body::empty()).unwrap();
            let (status, _, body) = send(&app(), r).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(
                !body.contains("hunter2") && !body.contains("password"),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn list_names_link_to_detail_pages_except_secrets() {
        for (fragment, want) in [
            (
                "deployments",
                r#"<a class="table__link" href="/view/deployment/web/api">api</a>"#,
            ),
            (
                "pods",
                r#"<a class="table__link" href="/view/pod/web/api-1">api-1</a>"#,
            ),
            (
                "services",
                r#"<a class="table__link" href="/view/service/web/api">api</a>"#,
            ),
            (
                "ingresses",
                r#"<a class="table__link" href="/view/ingress/web/api">api</a>"#,
            ),
            (
                "pvcs",
                r#"<a class="table__link" href="/view/pvc/web/db-data">db-data</a>"#,
            ),
            (
                "configmaps",
                r#"<a class="table__link" href="/view/configmap/web/app-config">app-config</a>"#,
            ),
        ] {
            let body = get_ok(&app(), &format!("/fragments/{fragment}")).await;
            assert!(body.contains(want), "{fragment}: missing {want}: {body}");
        }
        let body = get_ok(&app(), "/fragments/secrets").await;
        assert!(
            body.contains("<td>db</td>"),
            "secret names aren't links: {body}"
        );
        assert!(!body.contains("/view/secret/"), "{body}");
    }

    /// Records each request and sends `chunks`, then returns `results`, or with `hold`
    /// streams until it is aborted, which sets `dropped`.
    #[derive(Clone, Default)]
    struct ScriptedLogs {
        chunks: Vec<api::LogChunk>,
        results: Vec<(String, Result<(), String>)>,
        hold: bool,
        requests: Arc<std::sync::Mutex<Vec<api::LogRequest>>>,
        clusters: Arc<std::sync::Mutex<Vec<String>>>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl LogSource for ScriptedLogs {
        fn stream(
            &self,
            cluster: String,
            request: api::LogRequest,
            tx: api::LogSender,
        ) -> BoxFuture<'static, Vec<(String, Result<(), String>)>> {
            let me = self.clone();
            me.clusters.lock().unwrap().push(cluster);
            Box::pin(async move {
                struct OnDrop(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for OnDrop {
                    fn drop(&mut self) {
                        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let _on_drop = OnDrop(me.dropped.clone());
                me.requests.lock().unwrap().push(request);
                for c in me.chunks {
                    let _ = tx.send(c);
                }
                if me.hold {
                    std::future::pending::<()>().await;
                }
                me.results
            })
        }
    }

    fn app_with_logs(logs: &ScriptedLogs) -> AppState {
        let mut app = app();
        app.log_source = Arc::new(logs.clone());
        app
    }

    #[tokio::test]
    async fn logs_stream_each_chunk_then_how_the_nodes_ended() {
        let chunk = |node: &str, stream, text: &str| api::LogChunk {
            node: node.into(),
            stream,
            text: text.into(),
        };
        let logs = ScriptedLogs {
            chunks: vec![
                chunk("n1", api::LogStream::Stdout, "a\n"),
                chunk("n2", api::LogStream::Stderr, "warn\n"),
            ],
            results: vec![
                ("n1".into(), Ok(())),
                ("n2".into(), Err("no such pod".into())),
            ],
            ..Default::default()
        };
        let r = authed(Method::GET, "/logs/pod/web/api-1")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app_with_logs(&logs), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "text/event-stream");
        let first = body
            .find(
                r#"event: log
data: {"node":"n1","stream":"Stdout","text":"a\n"}"#,
            )
            .expect(&body);
        let second = body
            .find(
                r#"event: log
data: {"node":"n2","stream":"Stderr","text":"warn\n"}"#,
            )
            .expect(&body);
        let end = body
            .find(
                r#"event: end
data: {"errors":[{"node":"n2","error":"no such pod"}]}"#,
            )
            .expect(&body);
        assert!(first < second && second < end, "{body}");
        assert_eq!(
            logs.requests.lock().unwrap().clone(),
            vec![api::LogRequest {
                kind: "pod".into(),
                name: "api-1".into(),
                namespace: "web".into(),
                follow: true,
                tail: 100,
            }]
        );
    }

    #[tokio::test]
    async fn logs_take_a_tail_and_only_kinds_with_logs() {
        let logs = ScriptedLogs::default();
        let app = app_with_logs(&logs);
        for (path, want) in [
            ("/logs/deployment/web/api?tail=0", Some(-1)),
            ("/logs/cronjob/web/backup?tail=500", Some(500)),
            ("/logs/daemonset/web/agent?tail=10000", Some(10_000)),
        ] {
            let _ = get_ok(&app, path).await;
            assert_eq!(
                logs.requests.lock().unwrap().last().map(|r| r.tail),
                want,
                "{path}"
            );
        }
        for (path, status) in [
            ("/logs/pod/web/api-1?tail=10001", StatusCode::BAD_REQUEST),
            ("/logs/pod/web/api-1?tail=lots", StatusCode::BAD_REQUEST),
            ("/logs/service/web/api", StatusCode::NOT_FOUND),
            ("/logs/secret/web/db", StatusCode::NOT_FOUND),
            ("/logs/configmap/web/app-config", StatusCode::NOT_FOUND),
        ] {
            let r = authed(Method::GET, path).body(Body::empty()).unwrap();
            assert_eq!(send(&app, r).await.0, status, "{path}");
        }
    }

    #[tokio::test]
    async fn log_streams_are_limited_and_end_when_dropped() {
        let logs = ScriptedLogs {
            hold: true,
            ..Default::default()
        };
        let app = app_with_logs(&logs);
        let open = |app: &AppState| {
            let r = authed(Method::GET, "/logs/pod/web/api-1")
                .body(Body::empty())
                .unwrap();
            router(app.clone()).oneshot(r)
        };
        let mut streams = vec![];
        for _ in 0..MAX_LOG_STREAMS {
            let res = open(&app).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            streams.push(res);
        }
        let res = open(&app).await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);

        // let every stream's task start
        for _ in 0..100 {
            if logs.requests.lock().unwrap().len() == MAX_LOG_STREAMS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(logs.requests.lock().unwrap().len(), MAX_LOG_STREAMS);

        // leaving a page drops its stream: the task ends and its permit frees
        assert!(!logs.dropped.load(std::sync::atomic::Ordering::SeqCst));
        drop(streams.pop());
        let mut ended = false;
        for _ in 0..100 {
            if logs.dropped.load(std::sync::atomic::Ordering::SeqCst) {
                ended = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ended, "the stream's task wasn't aborted");
        assert_eq!(open(&app).await.unwrap().status(), StatusCode::OK);
    }

    /// An app showing `prod`, which can switch to `lab`.
    fn switchable() -> AppState {
        let mut app = app();
        app.clusters = Arc::new(vec!["prod".to_string(), "lab".to_string()]);
        app
    }

    fn switch_request(origin: Option<&str>, htmx: bool, form: &str) -> Request {
        let mut r = authed(Method::POST, "/cluster")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(o) = origin {
            r = r.header(header::ORIGIN, o);
        }
        if htmx {
            r = r.header("HX-Request", "true");
        }
        r.body(Body::from(form.to_string())).unwrap()
    }

    #[tokio::test]
    async fn the_header_offers_every_cluster_and_names_the_shown_one() {
        let body = get_ok(&switchable(), "/cluster/nodes").await;
        assert!(body.contains("<title>skate · prod</title>"), "{body}");
        assert!(body.contains(r#"<form class="app-bar__cluster" action="/cluster" method="post" hx-post="/cluster" hx-trigger="change">"#), "{body}");
        assert!(
            body.contains(r#"<option value="prod" selected>prod</option>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<option value="lab">lab</option>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn switching_shows_the_new_cluster_everywhere() {
        let app = switchable();
        let origin = format!("http://127.0.0.1:{PORT}");
        let r = switch_request(Some(&origin), true, "name=lab&listing=pods");
        let (status, h, _) = send(&app, r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["HX-Redirect"], "/workloads/pods");

        let body = get_ok(&app, "/workloads/pods").await;
        assert!(body.contains("<title>skate · lab</title>"), "{body}");
        assert!(
            body.contains(r#"<option value="lab" selected>lab</option>"#),
            "{body}"
        );
        assert!(
            body.contains("Waiting for the first refresh of lab"),
            "{body}"
        );
        assert!(
            !body.contains("api-1"),
            "no data of the old cluster: {body}"
        );
        let v: serde_json::Value = serde_json::from_str(&get_ok(&app, "/api/pods").await).unwrap();
        assert_eq!(v["cluster"], "lab");
        assert_eq!(v["items"], serde_json::json!([]));

        // a plain form post is redirected, and switching back works
        let r = switch_request(Some(&origin), false, "name=prod");
        let (status, h, _) = send(&app, r).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(h[header::LOCATION], "/");
        assert_eq!(app.snapshot.get().cluster, "prod");
    }

    #[tokio::test]
    async fn bad_switches_change_nothing() {
        let app = switchable();
        let origin = format!("http://127.0.0.1:{PORT}");
        let r = switch_request(Some(&origin), true, "name=nope");
        assert_eq!(send(&app, r).await.0, StatusCode::NOT_FOUND);
        let r = switch_request(Some("http://evil.example"), true, "name=lab");
        assert_eq!(send(&app, r).await.0, StatusCode::FORBIDDEN);
        let r = switch_request(None, true, "name=lab");
        assert_eq!(send(&app, r).await.0, StatusCode::FORBIDDEN);
        let r = req(Method::POST, "/cluster")
            .header(header::ORIGIN, &origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("name=lab"))
            .unwrap();
        assert_eq!(send(&app, r).await.0, StatusCode::UNAUTHORIZED);
        let s = app.snapshot.get();
        assert_eq!(s.cluster, "prod");
        assert!(s.state.is_some(), "prod's data is still shown");
    }

    #[tokio::test]
    async fn a_log_stream_stays_on_the_cluster_it_started_on() {
        let logs = ScriptedLogs {
            hold: true,
            ..Default::default()
        };
        let mut app = switchable();
        app.log_source = Arc::new(logs.clone());
        let open = |app: &AppState| {
            let r = authed(Method::GET, "/logs/pod/web/api-1")
                .body(Body::empty())
                .unwrap();
            router(app.clone()).oneshot(r)
        };
        let before = open(&app).await.unwrap();
        assert!(app.switch("lab"));
        let after = open(&app).await.unwrap();
        for _ in 0..100 {
            if logs.clusters.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*logs.clusters.lock().unwrap(), vec!["prod", "lab"]);
        assert!(!logs.dropped.load(std::sync::atomic::Ordering::SeqCst));
        drop((before, after));
    }

    #[tokio::test]
    async fn unknown_pages_and_kinds_are_404() {
        for path in [
            "/?tab=nope",
            "/workloads/nope",
            "/network/deployments",
            "/fragments/nope",
            "/fragments/workloads",
            "/api/nope",
        ] {
            let r = authed(Method::GET, path).body(Body::empty()).unwrap();
            assert_eq!(send(&app(), r).await.0, StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn former_tab_urls_redirect_to_list_pages() {
        for (path, status, location) in [
            (
                "/?tab=nodes",
                StatusCode::PERMANENT_REDIRECT,
                "/cluster/nodes",
            ),
            (
                "/?tab=workloads&namespace=web",
                StatusCode::PERMANENT_REDIRECT,
                "/workloads/deployments?namespace=web",
            ),
            (
                "/?tab=networking&namespace=web",
                StatusCode::PERMANENT_REDIRECT,
                "/network/services?namespace=web",
            ),
            (
                "/?tab=storage",
                StatusCode::PERMANENT_REDIRECT,
                "/storage/pvcs",
            ),
            (
                "/?tab=config",
                StatusCode::PERMANENT_REDIRECT,
                "/config/configmaps",
            ),
        ] {
            let r = authed(Method::GET, path).body(Body::empty()).unwrap();
            let (got, h, _) = send(&app(), r).await;
            assert_eq!(got, status, "{path}");
            assert_eq!(h[header::LOCATION], location, "{path}");
        }
    }

    #[tokio::test]
    async fn every_list_page_shows_only_its_own_kind() {
        for listing in Listing::ALL {
            let body = get_ok(&app(), &listing.path()).await;
            let current = format!(
                r#"<a class="sidebar__link" href="{}" aria-current="page">{}</a>"#,
                listing.path(),
                listing.label()
            );
            assert!(body.contains(&current), "{listing:?}: {body}");
            let headings = body.matches(r#"<h2 class="card__title">"#).count();
            match listing {
                // the nodes page is one table with no heading of its own
                Listing::Nodes => assert_eq!(headings, 0, "{body}"),
                // usage, three counts and the needs-attention list
                Listing::Overview => assert_eq!(headings, 5, "{body}"),
                _ => assert_eq!(headings, 1, "{listing:?}: {body}"),
            }
        }
    }

    #[tokio::test]
    async fn workload_pages_list_deployments_and_pods_with_their_node() {
        let body = get_ok(&app(), "/fragments/deployments").await;
        assert!(!body.contains("<html"), "a fragment, not a page");
        for want in [
            r#"<h2 class="card__title">Deployments</h2>"#,
            "<th>READY</th>",
            // a status-like cell is a chip with its tone (design D6)
            r#"<a class="table__link" href="/view/deployment/web/api">api</a></td><td><span class="chip chip--warn">1/2</span></td>"#,
            "Updated ",
        ] {
            assert!(body.contains(want), "missing {want}: {body}");
        }
        let body = get_ok(&app(), "/fragments/pods").await;
        for want in [
            r#"<h2 class="card__title">Pods</h2>"#,
            "<th>NODE</th>",
            r#"<a class="table__link" href="/view/pod/web/api-1">api-1</a></td>"#,
            r#"<td><span class="chip chip--neutral">Exited</span></td>"#,
            "<td>n1&lt;script&gt;</td>",
        ] {
            assert!(body.contains(want), "missing {want}: {body}");
        }
        assert!(
            get_ok(&app(), "/fragments/daemonsets")
                .await
                .contains("No DaemonSets.")
        );
        assert!(
            get_ok(&app(), "/fragments/statefulsets")
                .await
                .contains("No StatefulSets.")
        );
        assert!(
            get_ok(&app(), "/fragments/cronjobs")
                .await
                .contains("No CronJobs.")
        );
        // skate's own pods only with the skate namespace chosen
        assert!(!body.contains("coredns"), "{body}");
        let body = get_ok(&app(), "/fragments/pods?namespace=skate").await;
        assert!(body.contains(r#">coredns</a></td>"#), "{body}");
        assert!(!body.contains("api-1"), "{body}");
    }

    #[tokio::test]
    async fn network_storage_and_config_pages_list_their_kinds() {
        let body = get_ok(&app(), "/fragments/services?namespace=web").await;
        assert!(
            body.contains(r#"<h2 class="card__title">Services</h2>"#)
                && !body.contains(r#"<h2 class="card__title">Ingresses</h2>"#)
        );
        let body = get_ok(&app(), "/fragments/ingresses?namespace=web").await;
        assert!(body.contains("<td>example.com</td>"), "{body}");
        let body = get_ok(&app(), "/fragments/pvcs").await;
        assert!(
            body.contains(r#">db-data</a></td><td>skate-local</td>"#),
            "{body}"
        );
        let body = get_ok(&app(), "/fragments/configmaps").await;
        assert!(body.contains(r#">app-config</a></td>"#), "{body}");
        let body = get_ok(&app(), "/config/secrets").await;
        assert!(body.contains("<th>KEYS</th>"), "{body}");
        assert!(body.contains("<td>password</td>"), "{body}");
        assert!(!body.contains("hunter2"), "no secret values: {body}");
    }

    #[tokio::test]
    async fn nodes_fragment_shows_the_snapshot() {
        let r = authed(Method::GET, "/fragments/nodes")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("<html"), "a fragment, not a page");
        for want in [
            "n1&lt;script&gt;",
            "cordoned",
            "chip chip--good",
            "12% of 4 CPUs",
            "1.0 GiB of 4.0 GiB",
            "30.0 GiB free of 40.0 GiB",
            "1.2.0",
            "Updated ",
        ] {
            assert!(body.contains(want), "missing {want}: {body}");
        }
    }

    #[tokio::test]
    async fn nodes_fragment_before_the_first_refresh_and_after_an_error() {
        let app = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        let r = authed(Method::GET, "/fragments/nodes")
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = send(&app, r).await;
        assert!(body.contains("Waiting for the first refresh"), "{body}");
        let body = get_ok(&app, "/fragments/deployments").await;
        assert!(body.contains("Waiting for the first refresh"), "{body}");
        assert!(
            !body.contains("<h2"),
            "no empty tables before a refresh: {body}"
        );

        app.snapshot.write().unwrap().error = Some("ssh <timeout>".to_string());
        let r = authed(Method::GET, "/fragments/nodes")
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = send(&app, r).await;
        assert!(
            body.contains("The last refresh failed: ssh &lt;timeout&gt;"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_root_is_the_overview() {
        let body = get_ok(&app(), "/").await;
        assert!(
            body.contains(r#"<a class="sidebar__link" href="/" aria-current="page">Overview</a>"#),
            "{body}"
        );
        assert!(body.contains(r#"hx-get="/fragments/overview""#), "{body}");
        // one healthy, cordoned node using 1 of 4 GiB, 10 of 40 GiB of disk and 12% CPU
        assert!(body.contains(r#"<meter class="gauge__meter" min="0" max="100" value="12""#));
        assert!(body.contains("12% of 4 CPUs"), "{body}");
        assert!(body.contains("1.0 GiB of 4.0 GiB"), "{body}");
        assert!(body.contains("10.0 GiB of 40.0 GiB"), "{body}");
        assert!(body.contains("From 1 of 1 nodes"), "{body}");
        assert!(body.contains(r#"<a class="stat__link" href="/cluster/nodes">Nodes</a>"#));
        assert!(body.contains(r#"<span class="chip chip--warn">Cordoned</span>"#));
        // skate's DNS pod is left out without a namespace, as on the Pods page
        assert!(body.contains(r#"<a class="stat__link" href="/workloads/pods">Pods</a>"#));
        assert!(
            body.contains(r#"<a class="stat__part-link" href="/workloads/deployments">Deployments</a> <span class="stat__count">1</span>"#),
            "{body}"
        );
        // the Deployment's exited pod needs attention, and links to its page
        assert!(
            body.contains(r#"<a class="attention__title" href="/view/pod/web/api-2">Pod web/api-2</a> <span class="attention__detail">Exited</span>"#),
            "{body}"
        );
        assert!(!body.contains("Nothing needs attention"), "{body}");
        // the sidebar marks no other page
        assert_eq!(body.matches(r#"aria-current="page""#).count(), 1, "{body}");
    }

    #[tokio::test]
    async fn the_overview_follows_the_namespace_but_nodes_do_not() {
        let body = get_ok(&app(), "/?namespace=skate").await;
        assert!(
            body.contains(r#"hx-get="/fragments/overview?namespace&#x3D;skate""#),
            "{body}"
        );
        assert!(body.contains(
            r#"<a class="stat__link" href="/workloads/pods?namespace&#x3D;skate">Pods</a>"#
        ));
        assert!(body.contains("Nothing needs attention"), "{body}");
        assert!(body.contains("From 1 of 1 nodes"), "{body}");
        assert!(
            body.contains(
                r#"<a class="sidebar__link" href="/workloads/pods?namespace&#x3D;skate">Pods</a>"#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_overview_before_the_first_refresh_and_with_problems() {
        let app = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        let body = get_ok(&app, "/fragments/overview").await;
        assert!(body.contains("Waiting for the first refresh"), "{body}");
        assert!(!body.contains("gauge"), "no zeros before a refresh: {body}");

        let mut n2 = node_state("n2");
        n2.status = NodeStatus::Unhealthy;
        n2.message = Some("no <system> info".to_string());
        n2.host_info = None;
        let mut st = state();
        st.nodes.push(n2);
        {
            let mut s = app.snapshot.write().unwrap();
            s.taken_at = Some(Local::now());
            s.state = Some(Arc::new(st));
            s.error = Some("ssh timeout".to_string());
        }
        let body = get_ok(&app, "/fragments/overview").await;
        assert!(body.contains("From 1 of 2 nodes"), "{body}");
        assert!(
            body.contains(r#"<span class="attention__title">The last refresh failed</span> <span class="attention__detail">ssh timeout</span>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<a class="attention__title" href="/cluster/nodes">Node n2 is unhealthy</a> <span class="attention__detail">no &lt;system&gt; info</span>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_overview_is_json_filtered_by_namespace() {
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let v = json(get_ok(&app(), "/api/overview?namespace=web").await);
        assert_eq!(v["cluster"], "prod");
        assert!(v["taken_at"].is_string());
        let o = &v["overview"];
        assert_eq!(o["usage"]["memory_total_mib"], 4096);
        assert_eq!(o["nodes"]["cordoned"], 1);
        assert_eq!(o["pods"]["total"], 2);
        assert_eq!(o["workloads"]["deployments"], 1);
        assert_eq!(o["attention"][0]["kind"], "pod");
        assert_eq!(o["attention"][0]["name"], "api-2");
        let v = json(get_ok(&app(), "/api/overview?namespace=skate").await);
        assert_eq!(v["overview"]["pods"]["total"], 1);
        assert_eq!(v["overview"]["workloads"]["deployments"], 0);

        let empty = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        let v = json(get_ok(&empty, "/api/overview").await);
        assert!(v["overview"].is_null());

        let r = req(Method::GET, "/api/overview")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!body.contains("api-2"));
    }

    #[tokio::test]
    async fn api_nodes_returns_the_snapshot_as_json() {
        let r = authed(Method::GET, "/api/nodes")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["cluster"], "prod");
        assert_eq!(v["items"][0]["name"], "n1<script>");
        assert_eq!(v["items"][0]["pods"], 3);
        assert_eq!(v["items"][0]["cordoned"], true);
        assert!(v["taken_at"].is_string());
        assert!(v["error"].is_null());
    }

    #[tokio::test]
    async fn every_kind_is_json_filtered_by_namespace() {
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let v = json(get_ok(&app(), "/api/pods?namespace=web").await);
        let names: Vec<&str> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"api-1") && names.contains(&"api-2"), "{v}");
        assert_eq!(v["items"][0]["node"], "n1<script>");
        assert!(v["taken_at"].is_string());
        for kind in [
            "deployments",
            "daemonsets",
            "cronjobs",
            "services",
            "ingresses",
            "pvcs",
            "configmaps",
        ] {
            let v = json(get_ok(&app(), &format!("/api/{kind}")).await);
            assert!(v["items"].is_array(), "{kind}: {v}");
            assert!(v["items"][0].get("manifest").is_none(), "{kind}: {v}");
        }
        let body = get_ok(&app(), "/api/secrets").await;
        assert!(!body.contains("hunter2"), "{body}");
        assert_eq!(json(body)["items"][0]["keys"][0], "password");
    }

    #[tokio::test]
    async fn events_announce_each_refresh_and_end_on_shutdown() {
        let app = app();
        let r = authed(Method::GET, "/events").body(Body::empty()).unwrap();
        let res = router(app.clone()).oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
        let mut body = res.into_body().into_data_stream();

        app.snapshot.notify();
        let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("an event after a refresh")
            .unwrap()
            .unwrap();
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("event: snapshot\ndata: 1\n"), "{text}");

        app.shutdown.send_replace(true);
        let end = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("the stream ends on shutdown");
        assert!(end.is_none(), "{end:?}");
    }

    #[tokio::test]
    async fn static_files_are_served_with_their_types() {
        let r = authed(Method::GET, "/static/htmx.min.js")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert!(body.starts_with("var htmx="));
        let r = authed(Method::GET, "/static/skate.css")
            .body(Body::empty())
            .unwrap();
        let (_, h, _) = send(&app(), r).await;
        assert_eq!(h[header::CONTENT_TYPE], "text/css; charset=utf-8");
        let r = authed(Method::GET, "/static/sse.min.js")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert!(body.contains("sse-connect"), "the SSE extension");
        let r = authed(Method::GET, "/static/ui.js")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert!(body.contains("class LogView"), "the compiled TypeScript");
        let r = authed(Method::GET, "/static/idiomorph-ext.min.js")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert!(
            body.contains(r#"defineExtension("morph""#),
            "the morph extension"
        );
    }

    mod poll {
        use super::*;
        use crate::config::{Cluster, Node};
        use crate::deps::{SshManager, With};
        use crate::node_client::{NodeClientErrors, NodeClients};
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        use async_trait::async_trait;

        /// Connects over the deploy path to one mock node, or to none. With `failing_node`,
        /// also connects to `node-2`, whose system info fails.
        struct Ssh {
            connect: bool,
            failing_node: bool,
        }

        #[async_trait]
        impl SshManager for Ssh {
            async fn node_connect(
                &self,
                _: &Cluster,
                _: &Node,
            ) -> Result<Box<dyn crate::node_client::NodeClient>, crate::node_client::NodeClientError>
            {
                panic!("node_connect used")
            }
            async fn cluster_connect(
                &self,
                _: &Cluster,
            ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
                if !self.connect {
                    return (None, None);
                }
                let mut clients: Vec<Box<dyn crate::node_client::NodeClient>> =
                    vec![Box::new(MockNodeClient::new("node-1"))];
                if self.failing_node {
                    clients.push(Box::new(
                        MockNodeClient::new("node-2").failing_system_info("podman timed out"),
                    ));
                }
                (Some(NodeClients { clients }), None)
            }
            async fn cluster_connect_admin(
                &self,
                _: &Cluster,
            ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
                panic!("the UI must not use the admin path")
            }
        }

        struct Deps {
            connect: bool,
            failing_node: bool,
        }
        impl Deps {
            fn connecting(connect: bool) -> Self {
                Deps {
                    connect,
                    failing_node: false,
                }
            }
        }
        impl With<dyn SshManager> for Deps {
            fn get(&self) -> Box<dyn SshManager> {
                Box::new(Ssh {
                    connect: self.connect,
                    failing_node: self.failing_node,
                })
            }
        }
        impl RefreshDeps for Deps {}

        const CLUSTER: &str = "ui-poll-test";

        fn config() -> Config {
            Config {
                current_context: Some("ui-poll-test".to_string()),
                clusters: vec![
                    Cluster {
                        name: "ui-poll-test".to_string(),
                        nodes: vec![
                            Node {
                                name: "node-1".to_string(),
                                host: "127.0.0.1".to_string(),
                                subnet_cidr: "20.1.0.0/16".to_string(),
                                ..Default::default()
                            },
                            Node {
                                name: "node-2".to_string(),
                                host: "127.0.0.2".to_string(),
                                subnet_cidr: "20.2.0.0/16".to_string(),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    },
                    Cluster {
                        name: "ui-poll-b".to_string(),
                        nodes: vec![Node {
                            name: "b-1".to_string(),
                            host: "127.0.0.3".to_string(),
                            subnet_cidr: "20.3.0.0/16".to_string(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ],
            }
        }

        fn names(s: &Snapshot) -> Vec<String> {
            api::node_summaries(s.state.as_deref().unwrap())
                .into_iter()
                .map(|n| n.name)
                .collect()
        }

        #[tokio::test]
        async fn a_refresh_of_a_cluster_no_longer_shown_is_dropped() {
            let snap: SharedSnapshot = Arc::new(Snapshots::new("ui-poll-b"));
            let events = snap.subscribe();
            poll_once(&Deps::connecting(true), &config(), CLUSTER, &snap).await;
            let s = snap.get();
            assert_eq!(s.cluster, "ui-poll-b");
            assert!(s.state.is_none() && s.taken_at.is_none());
            assert!(!events.has_changed().unwrap());
        }

        #[tokio::test]
        async fn the_poller_refreshes_a_switched_to_cluster_at_once() {
            let mut app = AppState::new(TOKEN.to_string(), PORT, CLUSTER.to_string());
            app.clusters = Arc::new(vec![CLUSTER.to_string(), "ui-poll-b".to_string()]);
            let deps = Deps::connecting(true);
            let config = config();
            let mut events = app.snapshot.subscribe();
            // an hour between ticks: only the first tick and the switch refresh
            let poller = poll_forever(
                &deps,
                &config,
                app.active.subscribe(),
                &app.refresh_now,
                Duration::from_secs(3600),
                &app.snapshot,
            );
            let scenario = async {
                while app.snapshot.get().state.is_none() {
                    events.changed().await.unwrap();
                }
                assert_eq!(names(&app.snapshot.get()), vec!["node-1", "node-2"]);

                assert!(app.switch("ui-poll-b"));
                // switching drops the old cluster's data and tells pages at once
                let s = app.snapshot.get();
                assert_eq!((s.cluster.as_str(), s.state.is_none()), ("ui-poll-b", true));
                events.changed().await.unwrap();
                while app.snapshot.get().state.is_none() {
                    events.changed().await.unwrap();
                }
                assert_eq!(names(&app.snapshot.get()), vec!["b-1"]);
                assert!(!app.switch("nope"));
                assert_eq!(app.snapshot.get().cluster, "ui-poll-b");
            };
            tokio::select! {
                _ = poller => unreachable!("the poller never returns"),
                done = tokio::time::timeout(Duration::from_secs(10), scenario) => {
                    done.expect("the poller didn't refresh the switched-to cluster in time");
                }
            }
            assert_eq!(app.snapshot.get().cluster, "ui-poll-b");
        }

        #[tokio::test]
        async fn the_poller_refreshes_at_once_when_woken() {
            let app = AppState::new(TOKEN.to_string(), PORT, CLUSTER.to_string());
            let (deps, config) = (Deps::connecting(true), config());
            let mut events = app.snapshot.subscribe();
            // an hour between ticks: only the first tick and the wake-up refresh
            let poller = poll_forever(
                &deps,
                &config,
                app.active.subscribe(),
                &app.refresh_now,
                Duration::from_secs(3600),
                &app.snapshot,
            );
            let scenario = async {
                events.changed().await.unwrap();
                let first = app.snapshot.get().taken_at;
                app.refresh_now.notify_one();
                events.changed().await.unwrap();
                assert!(app.snapshot.get().taken_at > first);
            };
            tokio::select! {
                _ = poller => unreachable!("the poller never returns"),
                done = tokio::time::timeout(Duration::from_secs(10), scenario) => {
                    done.expect("woken poller didn't refresh")
                }
            }
        }

        #[tokio::test]
        async fn every_refresh_notifies_event_streams() {
            let snap: SharedSnapshot = Arc::new(Snapshots::new(CLUSTER));
            let mut events = snap.subscribe();
            poll_once(&Deps::connecting(true), &config(), CLUSTER, &snap).await;
            assert!(events.has_changed().unwrap());
            events.mark_unchanged();
            // a failed refresh too, so pages show its error
            poll_once(&Deps::connecting(false), &config(), CLUSTER, &snap).await;
            assert!(events.has_changed().unwrap());
        }

        #[tokio::test]
        async fn a_refresh_lists_the_nodes_without_a_pinned_host_key() {
            let mut config = config();
            config.clusters[0].nodes[1].host_key = Some("ssh-ed25519 AAAA".to_string());
            let snap: SharedSnapshot = Arc::new(Snapshots::new(CLUSTER));
            poll_once(&Deps::connecting(true), &config, CLUSTER, &snap).await;
            assert_eq!(snap.read().unwrap().unpinned, vec!["node-1".to_string()]);
            poll_once(&Deps::connecting(false), &config, CLUSTER, &snap).await;
            assert_eq!(snap.read().unwrap().unpinned, vec!["node-1".to_string()]);
        }

        #[tokio::test]
        async fn a_refresh_fills_the_snapshot() {
            let snap: SharedSnapshot = Arc::new(Snapshots::new(CLUSTER));
            poll_once(&Deps::connecting(true), &config(), CLUSTER, &snap).await;
            let s = snap.read().unwrap().clone();
            assert!(s.taken_at.is_some());
            assert_eq!(s.error, None);
            assert_eq!(names(&s), vec!["node-1", "node-2"]);
        }

        #[tokio::test]
        async fn a_node_that_fails_is_marked_unhealthy_and_the_rest_still_refresh() {
            let snap: SharedSnapshot = Arc::new(Snapshots::new(CLUSTER));
            let deps = Deps {
                connect: true,
                failing_node: true,
            };
            poll_once(&deps, &config(), CLUSTER, &snap).await;
            let s = snap.read().unwrap().clone();
            assert_eq!(s.error, None);
            assert!(s.taken_at.is_some());
            let nodes = api::node_summaries(s.state.as_deref().unwrap());
            let node = |name: &str| nodes.iter().find(|n| n.name == name).unwrap().clone();
            // The mock reports no system info, so node-1 is judged on that, not on node-2's error.
            assert!(!node("node-1").message.contains("podman timed out"));
            let failed = node("node-2");
            assert_eq!(failed.status, "Unhealthy");
            assert!(
                failed.message.contains("podman timed out"),
                "{}",
                failed.message
            );
            assert_eq!(failed.cpus, None);
            assert_eq!(failed.skatelet_version, None);
        }

        #[tokio::test]
        async fn a_failed_refresh_keeps_the_last_snapshot() {
            let snap: SharedSnapshot = Arc::new(Snapshots::new(CLUSTER));
            poll_once(&Deps::connecting(true), &config(), CLUSTER, &snap).await;
            let before = snap.read().unwrap().clone();
            poll_once(&Deps::connecting(false), &config(), CLUSTER, &snap).await;
            let after = snap.read().unwrap().clone();
            assert_eq!(after.error.as_deref(), Some("no node connected"));
            assert!(Arc::ptr_eq(
                after.state.as_ref().unwrap(),
                before.state.as_ref().unwrap()
            ));
            assert_eq!(after.taken_at, before.taken_at);

            poll_once(&Deps::connecting(true), &config(), CLUSTER, &snap).await;
            assert_eq!(snap.read().unwrap().error, None);
        }
    }

    #[test]
    fn tokens_are_64_hex_characters_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn cli_parses_ui_flags() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            ui: UiArgs,
        }
        let c = Cli::try_parse_from(["ui", "--port", "7375", "--refresh-interval", "5", "--open"])
            .unwrap();
        assert_eq!(c.ui.port, 7375);
        assert_eq!(c.ui.refresh_interval, 5);
        assert!(c.ui.open);
        let c = Cli::try_parse_from(["ui"]).unwrap();
        assert_eq!((c.ui.port, c.ui.refresh_interval, c.ui.open), (0, 5, false));
        assert!(Cli::try_parse_from(["ui", "--refresh-interval", "0"]).is_err());
    }

    /// Router tests of everyday actions (openspec change `web-ui-actions`).
    mod action_routes {
        use super::*;
        use crate::skatelet::database::resource::ResourceType;
        use actions::{Action, ActionResult, ActionRunner, Preview};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Records each action, answers with `result`, and with `hold`, waits for it first.
        #[derive(Clone)]
        struct Scripted {
            calls: Arc<Mutex<Vec<(String, Action)>>>,
            result: ActionResult,
            hold: Option<Arc<Notify>>,
            finished: Arc<AtomicBool>,
            /// What a drain's confirm step is shown, and the (cluster, node) of each ask.
            preview: Preview,
            previewed: Arc<Mutex<Vec<(String, String)>>>,
        }

        impl Scripted {
            fn answering(result: ActionResult) -> Self {
                Scripted {
                    calls: Default::default(),
                    result,
                    hold: None,
                    finished: Default::default(),
                    preview: Ok(vec![]),
                    previewed: Default::default(),
                }
            }

            fn previewing(mut self, preview: Preview) -> Self {
                self.preview = preview;
                self
            }

            fn calls(&self) -> Vec<(String, Action)> {
                self.calls.lock().unwrap().clone()
            }
        }

        impl ActionRunner for Scripted {
            fn run(&self, cluster: String, action: Action) -> BoxFuture<'static, ActionResult> {
                self.calls.lock().unwrap().push((cluster, action));
                let (result, hold, finished) = (
                    self.result.clone(),
                    self.hold.clone(),
                    self.finished.clone(),
                );
                Box::pin(async move {
                    if let Some(h) = hold {
                        h.notified().await;
                    }
                    finished.store(true, Ordering::SeqCst);
                    result
                })
            }

            fn preview_drain(&self, cluster: String, node: String) -> BoxFuture<'static, Preview> {
                self.previewed.lock().unwrap().push((cluster, node));
                let preview = self.preview.clone();
                Box::pin(async move { preview })
            }
        }

        fn with_runner(runner: &Scripted) -> AppState {
            let mut app = switchable();
            app.actions = Arc::new(runner.clone());
            app
        }

        fn post(path: &str, origin: Option<&str>, htmx: bool, form: &str) -> Request {
            let mut r = authed(Method::POST, path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            if htmx {
                r = r.header("HX-Request", "true");
            }
            r.body(Body::from(form.to_string())).unwrap()
        }

        fn same_origin() -> Option<&'static str> {
            Some(Box::leak(
                format!("http://127.0.0.1:{PORT}").into_boxed_str(),
            ))
        }

        async fn htmx_get(app: &AppState, path: &str) -> (StatusCode, String) {
            let r = authed(Method::GET, path)
                .header("HX-Request", "true")
                .body(Body::empty())
                .unwrap();
            let (status, _, body) = send(app, r).await;
            (status, body)
        }

        #[tokio::test]
        async fn the_confirm_step_names_the_action_object_and_cluster() {
            let app = with_runner(&Scripted::answering(Ok(None)));
            let (status, body) = htmx_get(&app, "/actions/deployment/web/api/restart").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                body.contains("Restart Deployment web/api on prod?"),
                "{body}"
            );
            assert!(
                body.contains(r#"<input type="hidden" name="cluster" value="prod">"#),
                "{body}"
            );
            assert!(!body.contains(r#"name="confirm""#), "{body}");
            assert!(
                !body.contains("<html"),
                "an htmx request gets the panel alone"
            );

            let (_, body) = htmx_get(&app, "/actions/configmap/web/app-config/delete").await;
            assert!(
                body.contains("Delete ConfigMap web/app-config on prod?"),
                "{body}"
            );
            assert!(
                body.contains("Type <code>app-config</code> to confirm"),
                "{body}"
            );
            assert!(body.contains(r#"name="confirm""#), "{body}");
        }

        #[tokio::test]
        async fn without_javascript_the_confirm_step_is_on_its_page() {
            let app = with_runner(&Scripted::answering(Ok(None)));
            let body = get_ok(&app, "/actions/deployment/web/api/restart").await;
            assert!(body.contains("<title>skate · prod</title>"), "{body}");
            assert!(
                body.contains(r#"<h1 class="object__name">api</h1>"#),
                "{body}"
            );
            // the dialog is open in the page, as there's no script to make it modal
            assert!(
                body.contains(r#"<dialog class="dialog" id="action-dialog" open>"#),
                "{body}"
            );
            assert!(
                body.contains("Restart Deployment web/api on prod?"),
                "{body}"
            );
            let body = get_ok(&app, "/actions/node/n1%3Cscript%3E/uncordon").await;
            assert!(
                body.contains("Uncordon node n1&lt;script&gt; on prod?"),
                "{body}"
            );
        }

        #[tokio::test]
        async fn only_the_spec_s_actions_exist() {
            let app = with_runner(&Scripted::answering(Ok(None)));
            for path in [
                "/actions/pod/web/api-1.web/delete",
                "/actions/pod/web/api-1.web/restart",
                "/actions/deployment/web/api/run",
                "/actions/cronjob/web/nightly/restart",
                "/actions/service/web/api/restart",
                "/actions/secret/web/db/delete",
                "/actions/node/n1/delete",
                "/actions/node/n1/restart",
                "/actions/deployment/web/api/scale",
            ] {
                let (status, _) = htmx_get(&app, path).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
                let (status, _, _) = send(
                    &app,
                    post(path, same_origin(), true, "cluster=prod&confirm=api"),
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND, "POST {path}");
            }
        }

        #[tokio::test]
        async fn each_action_reaches_the_runner_with_its_cluster_and_object() {
            let runner = Scripted::answering(Ok(None));
            let app = with_runner(&runner);
            for (path, form) in [
                ("/actions/node/n1%3Cscript%3E/cordon", "cluster=prod"),
                ("/actions/node/n1/uncordon", "cluster=prod"),
                ("/actions/deployment/web/api/restart", "cluster=prod"),
                ("/actions/daemonset/web/agent/restart", "cluster=prod"),
                ("/actions/cronjob/web/nightly/run", "cluster=prod"),
                (
                    "/actions/pvc/web/db-data/delete",
                    "cluster=prod&confirm=db-data",
                ),
            ] {
                let (status, _, body) = send(&app, post(path, same_origin(), true, form)).await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
            }
            let calls = runner.calls();
            assert!(calls.iter().all(|(c, _)| c == "prod"), "{calls:?}");
            let actions: Vec<Action> = calls.into_iter().map(|(_, a)| a).collect();
            assert_eq!(
                actions[..4],
                [
                    Action::Cordon {
                        node: "n1<script>".into(),
                        cordon: true
                    },
                    Action::Cordon {
                        node: "n1".into(),
                        cordon: false
                    },
                    Action::Restart {
                        kind: ResourceType::Deployment,
                        namespace: "web".into(),
                        name: "api".into()
                    },
                    Action::Restart {
                        kind: ResourceType::DaemonSet,
                        namespace: "web".into(),
                        name: "agent".into()
                    },
                ]
            );
            match &actions[4] {
                Action::RunNow {
                    namespace,
                    name,
                    job,
                } => {
                    assert_eq!((namespace.as_str(), name.as_str()), ("web", "nightly"));
                    assert!(job.starts_with("nightly-manual-"), "{job}");
                }
                a => panic!("{a:?}"),
            }
            assert_eq!(
                actions[5],
                Action::Delete {
                    kind: ResourceType::PersistentVolumeClaim,
                    namespace: "web".into(),
                    name: "db-data".into()
                }
            );
        }

        #[tokio::test]
        async fn the_outcome_reports_success_or_each_node_s_error() {
            let runner = Scripted::answering(Ok(Some("slop".into())));
            let app = with_runner(&runner);
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/cronjob/web/nightly/run",
                    same_origin(),
                    true,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                body.contains("Started a run of CronJob web/nightly on prod, node slop."),
                "{body}"
            );

            let runner = Scripted::answering(Err(vec![
                "n2: podman exploded".into(),
                "n3 couldn't be reached; the object may remain there".into(),
            ]));
            let app = with_runner(&runner);
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/deployment/web/api/delete",
                    same_origin(),
                    true,
                    "cluster=prod&confirm=api",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert!(
                body.contains("Delete Deployment web/api on prod failed:"),
                "{body}"
            );
            assert!(body.contains("<li>n2: podman exploded</li>"), "{body}");
            assert!(body.contains("n3 couldn&#x27;t be reached"), "{body}");
        }

        #[tokio::test]
        async fn a_delete_links_back_to_its_list() {
            let app = with_runner(&Scripted::answering(Ok(None)));
            let (_, _, body) = send(
                &app,
                post(
                    "/actions/configmap/web/app-config/delete",
                    same_origin(),
                    true,
                    "cluster=prod&confirm=app-config",
                ),
            )
            .await;
            assert!(
                body.contains("Deleted ConfigMap web/app-config from prod."),
                "{body}"
            );
            assert!(
                body.contains(
                    r#"<a class="button" href="/config/configmaps?namespace&#x3D;web" data-dialog-close>Back to ConfigMaps</a>"#
                ),
                "{body}"
            );
        }

        #[tokio::test]
        async fn a_delete_needs_the_name_typed() {
            let runner = Scripted::answering(Ok(None));
            let app = with_runner(&runner);
            for form in ["cluster=prod&confirm=ap", "cluster=prod"] {
                let (status, _, body) = send(
                    &app,
                    post(
                        "/actions/configmap/web/app-config/delete",
                        same_origin(),
                        true,
                        form,
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{form}");
                assert!(body.contains("Type app-config exactly"), "{body}");
                assert!(body.contains(r#"name="confirm""#), "asks again: {body}");
            }
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn an_action_shown_for_another_cluster_is_refused() {
            let runner = Scripted::answering(Ok(None));
            let app = with_runner(&runner);
            assert!(app.switch("lab"));
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/deployment/web/api/restart",
                    same_origin(),
                    true,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.contains("The UI switched to lab"), "{body}");
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn actions_need_the_cookie_and_the_same_origin() {
            let runner = Scripted::answering(Ok(None));
            let app = with_runner(&runner);
            let path = "/actions/deployment/web/api/restart";
            let (status, _, _) = send(
                &app,
                post(path, Some("http://evil.example"), true, "cluster=prod"),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let (status, _, _) = send(&app, post(path, None, true, "cluster=prod")).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let r = req(Method::POST, path)
                .header(header::ORIGIN, format!("http://127.0.0.1:{PORT}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("cluster=prod"))
                .unwrap();
            let (status, _, _) = send(&app, r).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn one_action_at_a_time_and_a_closed_page_doesn_t_cancel_it() {
            let mut runner = Scripted::answering(Ok(None));
            let hold = Arc::new(Notify::new());
            runner.hold = Some(hold.clone());
            let app = with_runner(&runner);
            let path = "/actions/deployment/web/api/restart";
            let first = tokio::spawn(send_owned(
                app.clone(),
                post(path, same_origin(), true, "cluster=prod"),
            ));
            for _ in 0..1000 {
                if !runner.calls().is_empty() || first.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(!first.is_finished(), "{:?}", first.await);
            assert_eq!(runner.calls().len(), 1);
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/cronjob/web/nightly/run",
                    same_origin(),
                    true,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.contains("Another action is running"), "{body}");

            // the page goes away while the restart runs
            first.abort();
            let _ = first.await;
            assert!(!runner.finished.load(Ordering::SeqCst));
            hold.notify_one();
            // the restart still finishes, and wakes the poller
            tokio::time::timeout(Duration::from_secs(5), app.refresh_now.notified())
                .await
                .expect("a finished action wakes the poller");
            assert!(runner.finished.load(Ordering::SeqCst));
            // and the next action may run
            hold.notify_one();
            let (status, _, _) = send(
                &app,
                post(
                    "/actions/cronjob/web/nightly/run",
                    same_origin(),
                    true,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        async fn send_owned(app: AppState, r: Request) -> (StatusCode, HeaderMap, String) {
            send(&app, r).await
        }

        #[tokio::test]
        async fn without_javascript_the_outcome_is_on_its_page() {
            let app = with_runner(&Scripted::answering(Ok(None)));
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/node/n1%3Cscript%3E/uncordon",
                    same_origin(),
                    false,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("<title>skate · prod</title>"), "{body}");
            assert!(
                body.contains("Uncordoned node n1&lt;script&gt; on prod."),
                "{body}"
            );
        }

        #[tokio::test]
        async fn detail_pages_offer_their_kind_s_actions() {
            let app = app();
            let body = get_ok(&app, "/view/deployment/web/api").await;
            assert!(
                body.contains(r##"<a class="button" href="/actions/deployment/web/api/restart" hx-get="/actions/deployment/web/api/restart" hx-target="#action-panel" hx-push-url="false">Restart</a>"##),
                "{body}"
            );
            assert!(
                body.contains(
                    r#"<a class="button button--danger" href="/actions/deployment/web/api/delete""#
                ),
                "{body}"
            );
            let body = get_ok(&app, "/view/service/web/api").await;
            assert!(!body.contains("/restart"), "{body}");
            assert!(body.contains("/actions/service/web/api/delete"), "{body}");
            let body = get_ok(&app, "/view/pod/web/api-1.web").await;
            assert!(!body.contains(r#"<nav class="actions""#), "{body}");
            assert!(
                body.contains(r#"<div id="action-panel" aria-live="polite"></div>"#),
                "{body}"
            );
        }

        #[tokio::test]
        async fn node_rows_offer_cordon_or_uncordon() {
            let body = get_ok(&app(), "/fragments/nodes").await;
            assert!(
                body.contains(r#"href="/actions/node/n1%3Cscript%3E/uncordon""#),
                "the fixture's node is cordoned: {body}"
            );
            assert!(body.contains(">Uncordon</a>"), "{body}");
            assert!(!body.contains(">Cordon</a>"), "{body}");
        }

        // --- drain (openspec change `drain-nodes`) ---------------------------------

        #[tokio::test]
        async fn nodes_offer_drain_beside_cordon() {
            let link = r##"<a class="button button--small" href="/actions/node/n1%3Cscript%3E/drain" hx-get="/actions/node/n1%3Cscript%3E/drain" hx-target="#action-panel" hx-push-url="false">Drain</a>"##;
            let body = get_ok(&app(), "/fragments/nodes").await;
            assert!(body.contains(link), "{body}");
            let body = get_ok(&app(), "/cluster/nodes/n1%3Cscript%3E").await;
            assert!(
                body.contains(r#"href="/actions/node/n1%3Cscript%3E/drain""#),
                "{body}"
            );
            assert!(body.contains(">Uncordon</a>"), "{body}");
        }

        #[tokio::test]
        async fn the_drain_confirm_step_shows_the_plan_and_a_force_option() {
            let runner = Scripted::answering(Ok(None)).previewing(Ok(vec![
                "⇄ pod web/app moves: PersistentVolumeClaim web/data (1.0 MiB) from n1<script> to n2, about 1s".into(),
                "✖ pod web/pg stays on n1<script>: its PersistentVolumeClaim web/pgdata lives there".into(),
            ]));
            let app = with_runner(&runner);
            let (status, body) = htmx_get(&app, "/actions/node/n1%3Cscript%3E/drain").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                body.contains("Drain node n1&lt;script&gt; on prod?"),
                "{body}"
            );
            assert!(
                body.contains("<li>⇄ pod web/app moves: PersistentVolumeClaim web/data (1.0 MiB) from n1&lt;script&gt; to n2, about 1s</li>"),
                "{body}"
            );
            assert!(
                body.contains("<li>✖ pod web/pg stays on n1&lt;script&gt;: its PersistentVolumeClaim web/pgdata lives there</li>"),
                "{body}"
            );
            assert!(
                body.contains(r#"<input type="checkbox" name="force" value="on">"#),
                "{body}"
            );
            assert_eq!(
                runner.previewed.lock().unwrap().clone(),
                [("prod".to_string(), "n1<script>".to_string())]
            );
            // other actions plan nothing and offer no force
            let (_, body) = htmx_get(&app, "/actions/node/n1/cordon").await;
            assert!(!body.contains(r#"name="force""#), "{body}");
            assert_eq!(runner.previewed.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_drain_that_cant_be_planned_says_why() {
            let runner = Scripted::answering(Ok(None))
                .previewing(Err(vec!["node n1 is unreachable".into()]));
            let (_, body) = htmx_get(&with_runner(&runner), "/actions/node/n1/drain").await;
            assert!(body.contains("The drain couldn't be planned:"), "{body}");
            assert!(body.contains("<li>node n1 is unreachable</li>"), "{body}");
        }

        #[tokio::test]
        async fn a_confirmed_drain_reaches_the_runner_with_its_force_option() {
            let runner = Scripted::answering(Ok(None));
            let app = with_runner(&runner);
            for form in ["cluster=prod", "cluster=prod&force=on"] {
                let (status, _, body) = send(
                    &app,
                    post(
                        "/actions/node/n1%3Cscript%3E/drain",
                        same_origin(),
                        true,
                        form,
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert!(
                    body.contains("Drained node n1&lt;script&gt; on prod."),
                    "{body}"
                );
            }
            let actions: Vec<_> = runner.calls().into_iter().collect();
            assert_eq!(
                actions,
                [
                    (
                        "prod".to_string(),
                        Action::Drain {
                            node: "n1<script>".into(),
                            force: false
                        }
                    ),
                    (
                        "prod".to_string(),
                        Action::Drain {
                            node: "n1<script>".into(),
                            force: true
                        }
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn a_drain_s_outcome_lists_pinned_pods_and_what_force_stopped() {
            let pinned = "pod web/pg stays on n1: its PersistentVolumeClaim web/pgdata lives there";
            let app = with_runner(&Scripted::answering(Err(vec![pinned.into()])));
            let (status, _, body) = send(
                &app,
                post(
                    "/actions/node/n1/drain",
                    same_origin(),
                    true,
                    "cluster=prod",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert!(body.contains("Drain node n1 on prod failed:"), "{body}");
            assert!(body.contains(&format!("<li>{pinned}</li>")), "{body}");

            let app = with_runner(&Scripted::answering(Ok(Some("pod web/pg".into()))));
            let (_, _, body) = send(
                &app,
                post(
                    "/actions/node/n1/drain",
                    same_origin(),
                    true,
                    "cluster=prod&force=on",
                ),
            )
            .await;
            assert!(
                body.contains("Drained node n1 on prod. Stopped: pod web/pg."),
                "{body}"
            );
        }

        #[test]
        fn a_run_s_job_name_fits_a_dns_label() {
            assert_eq!(
                actions::job_name("nightly", 1733400000),
                "nightly-manual-1733400000"
            );
            let long = "a".repeat(70);
            let name = actions::job_name(&long, 1733400000);
            assert_eq!(name.len(), 63);
            assert!(name.ends_with("-manual-1733400000"));
            let dashed = format!("{}-b", "a".repeat(44));
            assert!(!actions::job_name(&dashed, 1733400000).contains("--"));
        }
    }
}
