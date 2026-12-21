//! Everyday actions: cordon, restart, run now and delete (openspec change
//! `web-ui-actions`). A `GET` shows the confirm step and a `POST` runs the action, on the
//! cluster the confirm step named, one action at a time, in a task a closed page can't
//! cancel.
use super::views::{self, Kind, Listing};
use super::{AppState, UiDeps, html};
use crate::api;
use crate::config::Config;
use crate::refresh::Refresh;
use crate::scheduler::DefaultScheduler;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What an action does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Cordon,
    Uncordon,
    Drain,
    Restart,
    Run,
    Delete,
}

impl Verb {
    const ALL: [Verb; 6] = [
        Verb::Cordon,
        Verb::Uncordon,
        Verb::Drain,
        Verb::Restart,
        Verb::Run,
        Verb::Delete,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Verb::Cordon => "cordon",
            Verb::Uncordon => "uncordon",
            Verb::Drain => "drain",
            Verb::Restart => "restart",
            Verb::Run => "run",
            Verb::Delete => "delete",
        }
    }

    fn parse(id: &str) -> Option<Verb> {
        Verb::ALL.into_iter().find(|v| v.id() == id)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Verb::Cordon => "Cordon",
            Verb::Uncordon => "Uncordon",
            Verb::Drain => "Drain",
            Verb::Restart => "Restart",
            Verb::Run => "Run now",
            Verb::Delete => "Delete",
        }
    }

    pub(crate) fn destructive(self) -> bool {
        self == Verb::Delete
    }
}

/// The actions the UI offers on `kind` (spec: Everyday actions).
pub(crate) fn verbs(kind: Kind) -> &'static [Verb] {
    match kind {
        Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet => &[Verb::Restart, Verb::Delete],
        Kind::CronJob => &[Verb::Run, Verb::Delete],
        Kind::Service | Kind::Ingress | Kind::ConfigMap | Kind::Pvc => &[Verb::Delete],
        Kind::Pod => &[],
    }
}

/// What an action acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Node(String),
    Object {
        kind: Kind,
        namespace: String,
        name: String,
    },
}

/// An action the user may confirm: an allowed verb on a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pending {
    pub target: Target,
    pub verb: Verb,
}

impl Pending {
    fn node(name: String, verb: &str) -> Option<Pending> {
        let verb = Verb::parse(verb)
            .filter(|v| matches!(v, Verb::Cordon | Verb::Uncordon | Verb::Drain))?;
        Some(Pending {
            target: Target::Node(name),
            verb,
        })
    }

    fn object(kind: &str, namespace: String, name: String, verb: &str) -> Option<Pending> {
        let kind = Kind::parse(kind)?;
        let verb = Verb::parse(verb).filter(|v| verbs(kind).contains(v))?;
        Some(Pending {
            target: Target::Object {
                kind,
                namespace,
                name,
            },
            verb,
        })
    }

    /// The name a delete must be confirmed with.
    fn name(&self) -> &str {
        match &self.target {
            Target::Node(name) => name,
            Target::Object { name, .. } => name,
        }
    }

    /// The target as people read it: "node slim", "Deployment shop/web".
    fn what(&self) -> String {
        match &self.target {
            Target::Node(name) => format!("node {name}"),
            Target::Object {
                kind,
                namespace,
                name,
            } => format!("{} {namespace}/{name}", kind.label()),
        }
    }

    pub(crate) fn path(&self) -> String {
        match &self.target {
            Target::Node(name) => {
                format!(
                    "/actions/node/{}/{}",
                    views::query_value(name),
                    self.verb.id()
                )
            }
            Target::Object {
                kind,
                namespace,
                name,
            } => format!(
                "/actions/{}/{}",
                views::detail_path(*kind, namespace, name),
                self.verb.id()
            ),
        }
    }

    /// The page the action is taken from.
    fn back(&self) -> (String, &'static str) {
        match &self.target {
            Target::Node(_) => (Listing::Nodes.path(), "Back to nodes"),
            Target::Object {
                kind,
                namespace,
                name,
            } => (
                format!("/view/{}", views::detail_path(*kind, namespace, name)),
                "Back",
            ),
        }
    }

    /// After a delete, the list the object was in.
    fn list(&self) -> Option<(String, String)> {
        match (&self.target, self.verb) {
            (
                Target::Object {
                    kind, namespace, ..
                },
                Verb::Delete,
            ) => Some((
                kind.listing().url(namespace),
                format!("Back to {}", kind.listing().label()),
            )),
            _ => None,
        }
    }

    /// The action to run; `force` is the drain confirm step's force option.
    fn action(&self, now: i64, force: bool) -> Action {
        match (&self.target, self.verb) {
            (Target::Node(node), Verb::Drain) => Action::Drain {
                node: node.clone(),
                force,
            },
            (Target::Node(node), verb) => Action::Cordon {
                node: node.clone(),
                cordon: verb == Verb::Cordon,
            },
            (
                Target::Object {
                    kind,
                    namespace,
                    name,
                },
                verb,
            ) => {
                let (kind, namespace, name) =
                    (kind.resource_type(), namespace.clone(), name.clone());
                match verb {
                    Verb::Restart => Action::Restart {
                        kind,
                        namespace,
                        name,
                    },
                    Verb::Run => Action::RunNow {
                        job: job_name(&name, now),
                        namespace,
                        name,
                    },
                    _ => Action::Delete {
                        kind,
                        namespace,
                        name,
                    },
                }
            }
        }
    }

    /// What a successful action says, with `detail` from the runner.
    fn done(&self, cluster: &str, detail: Option<String>) -> String {
        let what = self.what();
        match self.verb {
            Verb::Cordon => format!("Cordoned {what} on {cluster}."),
            Verb::Uncordon => format!("Uncordoned {what} on {cluster}."),
            Verb::Drain => match detail {
                Some(stopped) => format!("Drained {what} on {cluster}. Stopped: {stopped}."),
                None => format!("Drained {what} on {cluster}."),
            },
            Verb::Restart => format!("Restarted {what} on {cluster}."),
            Verb::Run => match detail {
                Some(node) => format!("Started a run of {what} on {cluster}, node {node}."),
                None => format!("Started a run of {what} on {cluster}."),
            },
            Verb::Delete => format!("Deleted {what} from {cluster}."),
        }
    }
}

/// A job name for a manual run of CronJob `cronjob`: `<cronjob>-manual-<unix seconds>`,
/// cut to a DNS-1123 label's 63 characters by shortening the CronJob's part. The skatelet
/// only validates it; the run's pod is named after the CronJob.
pub(crate) fn job_name(cronjob: &str, now: i64) -> String {
    let suffix = format!("-manual-{now}");
    let keep = 63usize.saturating_sub(suffix.len());
    let head: String = cronjob.chars().take(keep).collect();
    format!("{}{suffix}", head.trim_end_matches('-'))
}

/// An action as the runner carries it out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Cordon {
        node: String,
        cordon: bool,
    },
    /// Cordon `node` and reschedule what runs on it, as `skate drain` does.
    Drain {
        node: String,
        force: bool,
    },
    Restart {
        kind: ResourceType,
        namespace: String,
        name: String,
    },
    RunNow {
        namespace: String,
        name: String,
        job: String,
    },
    Delete {
        kind: ResourceType,
        namespace: String,
        name: String,
    },
}

/// How an action went: a detail to report (the node a run started on), or one error per
/// line, naming the node where there is one.
pub(crate) type ActionResult = Result<Option<String>, Vec<String>>;

/// Carries out actions (design D4): on the nodes in `skate ui`, a script in tests.
pub(crate) trait ActionRunner: Send + Sync {
    fn run(&self, cluster: String, action: Action) -> BoxFuture<'static, ActionResult>;

    /// What draining `node` would do, as lines for its confirm step, or why it can't be
    /// planned.
    fn preview_drain(&self, _cluster: String, _node: String) -> BoxFuture<'static, Preview> {
        Box::pin(async { Ok(vec![]) })
    }
}

/// A drain's plan as lines, or why it couldn't be planned.
pub(crate) type Preview = Result<Vec<String>, Vec<String>>;

/// No runner: every action fails.
pub(crate) struct NoActionRunner;

impl ActionRunner for NoActionRunner {
    fn run(&self, _: String, _: Action) -> BoxFuture<'static, ActionResult> {
        Box::pin(async { Err(vec!["actions aren't available".to_string()]) })
    }
}

/// Runs actions over SSH on a cluster in the config, through the same `api` functions as
/// the CLI.
pub(crate) struct SshActionRunner<D> {
    pub deps: D,
    pub config: Arc<Config>,
}

impl<D: UiDeps> ActionRunner for SshActionRunner<D> {
    fn run(&self, cluster: String, action: Action) -> BoxFuture<'static, ActionResult> {
        let (deps, config) = (self.deps.clone(), self.config.clone());
        // The scheduler a restart goes through isn't `Send`, so the action runs on a
        // blocking thread of its own, driven by the server's runtime.
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current()
                    .block_on(run_over_ssh(&deps, &config, &cluster, action))
            })
            .await
            .unwrap_or_else(|e| Err(one(format!("the action stopped: {e}"))))
        })
    }

    fn preview_drain(&self, cluster: String, node: String) -> BoxFuture<'static, Preview> {
        let (deps, config) = (self.deps.clone(), self.config.clone());
        // planning goes through the scheduler too, which isn't `Send`
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current()
                    .block_on(preview_over_ssh(&deps, &config, &cluster, &node))
            })
            .await
            .unwrap_or_else(|e| Err(one(format!("planning stopped: {e}"))))
        })
    }
}

/// Plans draining `node` of `cluster` without changing anything.
async fn preview_over_ssh<D: UiDeps>(
    deps: &D,
    config: &Config,
    cluster: &str,
    node: &str,
) -> Preview {
    let cluster = config
        .active_cluster(Some(cluster.to_string()))
        .map_err(one)?;
    let ssh: Box<dyn crate::deps::SshManager> = deps.get();
    let (conns, _) = ssh.cluster_connect(cluster).await;
    let conns = conns.ok_or_else(|| one("no node connected"))?;
    let state =
        Refresh::<D>::refreshed_state(&cluster.name, &conns, config, &api::drain::drain_scope())
            .await
            .map_err(one)?;
    let plan = api::drain::plan_drain(&DefaultScheduler::new(), &conns, &state, node)
        .await
        .map_err(one)?;
    Ok(plan.lines(false))
}

fn one(e: impl ToString) -> Vec<String> {
    vec![e.to_string()]
}

async fn run_over_ssh<D: UiDeps>(
    deps: &D,
    config: &Config,
    cluster: &str,
    action: Action,
) -> ActionResult {
    let cluster = config
        .active_cluster(Some(cluster.to_string()))
        .map_err(one)?;
    let ssh: Box<dyn crate::deps::SshManager> = deps.get();
    if let Action::Cordon { node, cordon } = &action {
        api::cordon(&*ssh, cluster, node, *cordon)
            .await
            .map_err(one)?;
        return Ok(None);
    }
    let (conns, errors) = ssh.cluster_connect(cluster).await;
    let unreachable: Vec<String> = errors
        .map(|e| e.errors.into_iter().map(|e| e.node_name).collect())
        .unwrap_or_default();
    let conns = conns.ok_or_else(|| one("no node connected"))?;
    let lease = crate::write_lease::WriteLease::acquire(&conns, "skate ui")
        .await
        .map_err(one)?;
    let watch = lease.watch();
    let held = || watch.check().map_err(one);
    let conns = &conns;
    let state = |scope: InfoScope| async move {
        Refresh::<D>::refreshed_state(&cluster.name, conns, config, &scope).await
    };
    match action {
        Action::Cordon { .. } => unreachable!("handled above"),
        Action::Restart {
            kind,
            namespace,
            name,
        } => {
            let mut state = state(InfoScope::placing(std::slice::from_ref(&kind)))
                .await
                .map_err(one)?;
            let targets =
                api::restart_targets(&state, &kind, &namespace, Some(&name)).map_err(one)?;
            held()?;
            api::restart(
                &conns,
                &mut state,
                &kind,
                &targets,
                false,
                Some(watch.clone()),
            )
            .await
            .map_err(one)?;
            Ok(None)
        }
        Action::Drain { node, force } => {
            let state = state(api::drain::drain_scope()).await.map_err(one)?;
            let scheduler = DefaultScheduler::new().watching(Some(watch.clone()));
            let plan = api::drain::plan_drain(&scheduler, conns, &state, &node)
                .await
                .map_err(one)?;
            held()?;
            let outcome = api::drain::drain(&scheduler, conns, plan, force)
                .await
                .map_err(one)?;
            if !outcome.errors.is_empty() {
                return Err(outcome.errors.iter().map(|e| e.to_string()).collect());
            }
            Ok((!outcome.stopped.is_empty()).then(|| outcome.stopped.join(", ")))
        }
        Action::RunNow {
            namespace,
            name,
            job,
        } => {
            let state = state(InfoScope::of(&[ResourceType::CronJob]))
                .await
                .map_err(one)?;
            held()?;
            let node = api::run_cronjob(&conns, &state, &namespace, &name, &job, false)
                .await
                .map_err(one)?;
            Ok(Some(node))
        }
        Action::Delete {
            kind,
            namespace,
            name,
        } => {
            let outcome = match kind {
                ResourceType::PersistentVolumeClaim => {
                    let state = state(InfoScope::removing(&[ResourceType::PersistentVolumeClaim]))
                        .await
                        .map_err(one)?;
                    held()?;
                    api::delete_pvc(&conns, &state, &namespace, &name, !unreachable.is_empty())
                        .await
                }
                _ => {
                    held()?;
                    api::delete(&conns, &kind, &namespace, &name, !unreachable.is_empty()).await
                }
            }
            .map_err(one)?;
            let mut errors: Vec<String> = outcome
                .nodes
                .into_iter()
                .filter_map(|n| Some(format!("{}: {}", n.node, n.result.err()?)))
                .collect();
            errors.extend(
                unreachable
                    .into_iter()
                    .map(|n| format!("{n} couldn't be reached; the object may remain there")),
            );
            match errors.is_empty() {
                true => Ok(None),
                false => Err(errors),
            }
        }
    }
}

/// The confirm step, or an action's outcome, as the action panel shows it.
#[derive(Serialize, Default)]
struct ActionView {
    title: String,
    post_url: String,
    cluster: String,
    /// The name a delete must be typed as; empty for other actions.
    confirm_name: String,
    destructive: bool,
    button: String,
    back_url: String,
    back_label: String,
    /// Why the last attempt was refused, shown above the confirm step.
    refused: String,
    /// A drain's plan, and why it couldn't be planned (spec: Drain confirm shows the plan).
    plan: Vec<String>,
    plan_errors: Vec<String>,
    /// Offer a drain's force option.
    force_option: bool,
    outcome: Option<OutcomeView>,
}

#[derive(Serialize)]
struct OutcomeView {
    ok: bool,
    message: String,
    errors: Vec<String>,
    link_url: String,
    link_label: String,
}

impl AppState {
    fn confirm_view(
        &self,
        pending: &Pending,
        refused: String,
        preview: Option<Preview>,
    ) -> ActionView {
        let cluster = self.snapshot.get().cluster;
        let (back_url, back_label) = pending.back();
        ActionView {
            title: format!("{} {} on {cluster}?", pending.verb.label(), pending.what()),
            post_url: pending.path(),
            confirm_name: match pending.verb {
                Verb::Delete => pending.name().to_string(),
                _ => String::new(),
            },
            destructive: pending.verb.destructive(),
            button: pending.verb.label().to_string(),
            back_url,
            back_label: back_label.to_string(),
            refused,
            cluster,
            force_option: pending.verb == Verb::Drain,
            plan: preview.clone().and_then(Result::ok).unwrap_or_default(),
            plan_errors: preview.and_then(Result::err).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// `pending`'s confirm step, planning a drain first.
    async fn confirm(&self, pending: &Pending, refused: String) -> ActionView {
        let preview = match (&pending.target, pending.verb) {
            (Target::Node(node), Verb::Drain) => {
                let cluster = self.snapshot.get().cluster;
                Some(self.actions.preview_drain(cluster, node.clone()).await)
            }
            _ => None,
        };
        self.confirm_view(pending, refused, preview)
    }

    fn outcome_view(&self, pending: &Pending, cluster: &str, result: ActionResult) -> ActionView {
        let (back_url, back_label) = pending.back();
        let (link_url, link_label) = match (&result, pending.list()) {
            (Ok(_), Some((url, label))) => (url, label),
            _ => (back_url, back_label.to_string()),
        };
        let outcome = match result {
            Ok(detail) => OutcomeView {
                ok: true,
                message: pending.done(cluster, detail),
                errors: vec![],
                link_url,
                link_label,
            },
            Err(errors) => OutcomeView {
                ok: false,
                message: format!(
                    "{} {} on {cluster} failed:",
                    pending.verb.label(),
                    pending.what()
                ),
                errors,
                link_url,
                link_label,
            },
        };
        ActionView {
            title: String::new(),
            outcome: Some(outcome),
            ..Default::default()
        }
    }

    /// `view` in the action panel: alone for htmx, otherwise on the page it was taken from,
    /// so the confirm step works without JavaScript (design D1).
    fn respond(
        &self,
        headers: &HeaderMap,
        status: StatusCode,
        pending: &Pending,
        view: &ActionView,
    ) -> Response {
        let panel = match self.templates.render("action", view) {
            Ok(p) => p,
            Err(e) => return html(Err(e)),
        };
        if headers.contains_key("hx-request") {
            return (status, Html(panel)).into_response();
        }
        let page = match &pending.target {
            Target::Node(_) => self.page_with(Listing::Nodes, &Default::default(), panel),
            Target::Object {
                kind,
                namespace,
                name,
            } => self.detail_page_with(*kind, namespace, name, "", panel),
        };
        match page {
            Ok(page) => (status, Html(page)).into_response(),
            Err(e) => html(Err(e)),
        }
    }
}

/// What a confirm form posts: the cluster it was shown for, and a delete's typed name.
#[derive(Debug, Deserialize)]
pub(crate) struct ActionForm {
    cluster: String,
    #[serde(default)]
    confirm: String,
    /// A drain's force option: present when ticked.
    #[serde(default)]
    force: Option<String>,
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "no such action").into_response()
}

pub(crate) async fn confirm_node(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path((name, verb)): Path<(String, String)>,
) -> Response {
    match Pending::node(name, &verb) {
        Some(p) => {
            let view = app.confirm(&p, String::new()).await;
            app.respond(&headers, StatusCode::OK, &p, &view)
        }
        None => not_found(),
    }
}

pub(crate) async fn confirm_object(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path((kind, namespace, name, verb)): Path<(String, String, String, String)>,
) -> Response {
    match Pending::object(&kind, namespace, name, &verb) {
        Some(p) => app.respond(
            &headers,
            StatusCode::OK,
            &p,
            &app.confirm_view(&p, String::new(), None),
        ),
        None => not_found(),
    }
}

pub(crate) async fn run_node(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path((name, verb)): Path<(String, String)>,
    axum::Form(form): axum::Form<ActionForm>,
) -> Response {
    match Pending::node(name, &verb) {
        Some(p) => run(app, headers, p, form).await,
        None => not_found(),
    }
}

pub(crate) async fn run_object(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path((kind, namespace, name, verb)): Path<(String, String, String, String)>,
    axum::Form(form): axum::Form<ActionForm>,
) -> Response {
    match Pending::object(&kind, namespace, name, &verb) {
        Some(p) => run(app, headers, p, form).await,
        None => not_found(),
    }
}

/// Checks the confirm step (design D2, D3), then runs the action in its own task, one at a
/// time, and wakes the poller when it ends (design D4, D5).
async fn run(app: AppState, headers: HeaderMap, pending: Pending, form: ActionForm) -> Response {
    let refuse = |status: StatusCode, why: String| {
        app.respond(
            &headers,
            status,
            &pending,
            &app.confirm_view(&pending, why, None),
        )
    };
    let active = app.active.borrow().clone();
    if form.cluster != active {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "The UI switched to {active} after this was shown for {}. Nothing was changed; confirm again to act on {active}.",
                form.cluster
            ),
        );
    }
    if pending.verb == Verb::Delete && form.confirm != pending.name() {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!(
                "Type {} exactly to delete it. Nothing was deleted.",
                pending.name()
            ),
        );
    }
    let Ok(lock) = app.action_lock.clone().try_lock_owned() else {
        return refuse(
            StatusCode::CONFLICT,
            "Another action is running. Nothing was changed; try again when it ends.".to_string(),
        );
    };
    let action = pending.action(chrono::Utc::now().timestamp(), form.force.is_some());
    let (runner, wake, cluster) = (app.actions.clone(), app.refresh_now.clone(), form.cluster);
    let task_cluster = cluster.clone();
    // a dropped request drops this handler, not the task (design D4)
    let task = tokio::spawn(async move {
        let _lock = lock;
        let result = runner.run(task_cluster, action).await;
        wake.notify_one();
        result
    });
    let result = task
        .await
        .unwrap_or_else(|e| Err(vec![format!("the action stopped: {e}")]));
    let status = match result {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::BAD_GATEWAY,
    };
    let view = app.outcome_view(&pending, &cluster, result);
    app.respond(&headers, status, &pending, &view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cluster, Node};
    use crate::deps::{SshManager, With};
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
    use crate::test_helpers::ssh_mocks::MockNodeClient;

    /// Connects to `0` as the cluster's only node, so its calls can be read.
    #[derive(Clone)]
    struct Recording(MockNodeClient);

    #[async_trait::async_trait]
    impl SshManager for Recording {
        async fn node_connect(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            Ok(Box::new(self.0.clone()))
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            let clients = vec![Box::new(self.0.clone()) as Box<dyn NodeClient>];
            (Some(NodeClients { clients }), None)
        }
    }

    impl With<dyn SshManager> for Recording {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(self.clone())
        }
    }
    impl crate::refresh::RefreshDeps for Recording {}
    impl super::super::UiDeps for Recording {}

    fn config() -> Config {
        Config {
            current_context: Some("test".to_string()),
            clusters: vec![Cluster {
                name: "test".to_string(),
                nodes: vec![Node {
                    name: "node-1".to_string(),
                    host: "127.0.0.1".to_string(),
                    subnet_cidr: "20.1.0.0/16".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    /// The scopes `action` refreshed with, as the mock node recorded them.
    async fn scopes_of(action: Action) -> Vec<String> {
        let client = MockNodeClient::new("node-1");
        // what happens after the refresh doesn't matter here
        let _ = run_over_ssh(&Recording(client.clone()), &config(), "test", action).await;
        client
            .calls()
            .into_iter()
            .filter_map(|(op, arg)| match op.as_str() {
                "get_node_system_info" => Some(arg),
                // actions never ask for details (openspec change `pod-usage`, design D3)
                "get_node_details" => Some("details".to_string()),
                _ => None,
            })
            .collect()
    }

    fn scope(kinds: &str, pods: bool, host: bool) -> String {
        format!(
            "Redacted(InfoScope {{ kinds: {kinds}, pods: {pods}, host: {host}, pod_names: None }})"
        )
    }

    #[tokio::test]
    async fn a_lost_lease_stops_an_action_before_it_changes_anything() {
        let (ns, name) = ("web".to_string(), "api".to_string());
        for action in [
            Action::Delete {
                kind: ResourceType::Service,
                namespace: ns.clone(),
                name: name.clone(),
            },
            Action::Delete {
                kind: ResourceType::PersistentVolumeClaim,
                namespace: ns.clone(),
                name: name.clone(),
            },
            Action::RunNow {
                namespace: ns.clone(),
                name: name.clone(),
                job: "api-now".to_string(),
            },
        ] {
            let client = MockNodeClient::new("node-1").with_lease_lost();
            let errors = run_over_ssh(
                &Recording(client.clone()),
                &config(),
                "test",
                action.clone(),
            )
            .await
            .expect_err("a lost lease must fail the action");
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("lost the cluster write lease")),
                "{action:?}: {errors:?}"
            );
            let writes: Vec<String> = client
                .calls()
                .into_iter()
                .map(|(op, _)| op)
                .filter(|op| {
                    !matches!(
                        op.as_str(),
                        "take_write_lease" | "get_node_system_info" | "get_node_details"
                    )
                })
                .collect();
            assert!(writes.is_empty(), "{action:?} wrote {writes:?}");
        }
    }

    #[tokio::test]
    async fn generic_delete_cannot_remove_ingress_classes() {
        let client = MockNodeClient::new("node-1");
        for name in ["internal", "external", "vpn"] {
            assert!(
                run_over_ssh(
                    &Recording(client.clone()),
                    &config(),
                    "test",
                    Action::Delete {
                        kind: ResourceType::IngressClass,
                        namespace: "skate".into(),
                        name: name.into()
                    }
                )
                .await
                .is_err()
            );
        }
        assert!(!client.calls().iter().any(|(op, _)| op.contains("remove")));
    }

    #[tokio::test]
    async fn each_action_asks_only_for_what_it_uses() {
        let (ns, name) = ("web".to_string(), "api".to_string());
        assert_eq!(
            scopes_of(Action::Restart {
                kind: ResourceType::DaemonSet,
                namespace: ns.clone(),
                name: name.clone(),
            })
            .await,
            vec![scope(
                "Some([DaemonSet, PersistentVolumeClaim, StorageClass])",
                true,
                true
            )]
        );
        assert_eq!(
            scopes_of(Action::RunNow {
                namespace: ns.clone(),
                name: name.clone(),
                job: "api-now".to_string(),
            })
            .await,
            vec![scope("Some([CronJob])", false, false)]
        );
        assert_eq!(
            scopes_of(Action::Delete {
                kind: ResourceType::PersistentVolumeClaim,
                namespace: ns.clone(),
                name: name.clone(),
            })
            .await,
            vec![scope("Some([PersistentVolumeClaim, CronJob])", true, false)]
        );
        assert_eq!(
            scopes_of(Action::Drain {
                node: "node-1".to_string(),
                force: false,
            })
            .await,
            vec![scope(
                "Some([Deployment, StatefulSet, DaemonSet, CronJob, Pod, PersistentVolumeClaim, StorageClass])",
                true,
                true
            )]
        );
        // other deletes and cordons need no refresh at all
        assert!(
            scopes_of(Action::Delete {
                kind: ResourceType::Service,
                namespace: ns,
                name,
            })
            .await
            .is_empty()
        );
    }

    /// Task 2.3: the UI refresh reads Namespaces only over the deploy path, never the
    /// admin inventory, so its snapshot holds no grants; and the UI has no Namespace
    /// page that could render a record.
    #[tokio::test]
    async fn the_ui_refresh_never_reads_namespace_grants() {
        use crate::get::namespace::tests::{assert_no_grants, granted, redacted};
        let mut host = crate::test_helpers::objects::node_state("node-1")
            .host_info
            .unwrap();
        host.system_info.as_mut().unwrap().resources = vec![redacted()];
        let client = MockNodeClient::new("node-1")
            .with_host_info(host)
            .with_namespaces(vec![granted()]);
        let snapshot = std::sync::Arc::new(crate::ui::Snapshots::new("test"));
        crate::ui::poll_once(&Recording(client.clone()), &config(), "test", &snapshot).await;

        let snap = snapshot.read().unwrap();
        let state = snap.state.as_ref().expect("the refresh failed");
        let json = serde_json::to_string(state.as_ref()).unwrap();
        assert!(json.contains("monitoring"), "{json}");
        assert_no_grants(&json);
        for (op, arg) in client.calls() {
            match op.as_str() {
                "get_node_system_info" => assert!(arg.starts_with("Redacted"), "{arg}"),
                "get_node_details" => {}
                _ => panic!("the UI refresh called {op} {arg}"),
            }
        }
        assert!(
            Kind::ALL
                .iter()
                .all(|k| k.resource_type() != ResourceType::Namespace)
        );
    }
}
