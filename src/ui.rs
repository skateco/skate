//! `skate ui`: a local web UI for the active cluster (openspec change `add-web-ui-shell`).
//!
//! The server binds to 127.0.0.1, gates every request on a per-run token (design D4) and
//! serves pages rendered from the last cluster snapshot, which a poller beside it refreshes
//! on an interval (design D2).
use crate::api::{self, NodeSummary};
use crate::config::Config;
use crate::errors::SkateError;
use crate::refresh::RefreshDeps;
use crate::skate::ConfigFileArgs;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::get;
use chrono::{DateTime, Local};
use clap::Args;
use handlebars::Handlebars;
use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

const PAGE_TEMPLATE: &str = include_str!("ui/templates/page.hbs");
const NODES_TEMPLATE: &str = include_str!("ui/templates/nodes.hbs");
const HTMX_JS: &str = include_str!("ui/static/htmx.min.js");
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
        default_value_t = 15,
        value_parser = clap::value_parser!(u64).range(1..),
        long_help = "Seconds between refreshes of the cluster state. Each refresh connects to every node over SSH."
    )]
    pub refresh_interval: u64,
    #[arg(long, long_help = "Open the UI in the default browser.")]
    pub open: bool,
}

pub trait UiDeps: RefreshDeps {}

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
        let app = AppState::new(new_token(), port, cluster.clone());
        let url = format!("http://127.0.0.1:{port}/?token={}", app.token);

        println!("Serving the skate UI for cluster {cluster} at:\n\n    {url}\n");
        println!("Anyone with this link can see the cluster. Press Ctrl-C to stop.");
        if args.open {
            open_browser(&url);
        }

        let server = axum::serve(listener, router(app.clone())).with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        });
        let poll = poll_forever(
            &self.deps,
            &config,
            args.config.context.clone(),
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
    pub nodes: Vec<NodeSummary>,
    /// When `nodes` was refreshed; `None` before the first successful refresh.
    pub taken_at: Option<DateTime<Local>>,
    /// Why the latest refresh failed, if it did. `nodes` then holds the previous one.
    pub error: Option<String>,
    /// Nodes that didn't connect on the latest successful refresh.
    pub connect_errors: Option<String>,
}

type SharedSnapshot = Arc<RwLock<Snapshot>>;

async fn poll_forever<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
    interval: Duration,
    snapshot: &SharedSnapshot,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        poll_once(deps, config, context.clone(), snapshot).await;
    }
}

/// Refreshes the cluster once and records the result in `snapshot`.
pub(crate) async fn poll_once<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    context: Option<String>,
    snapshot: &SharedSnapshot,
) {
    let result = api::refreshed_state_per_node(deps, config, context).await;
    let mut snap = snapshot.write().expect("snapshot lock poisoned");
    match result {
        Ok(api::Refreshed {
            state: Some(state),
            connect_errors,
        }) => {
            snap.nodes = api::node_summaries(&state);
            snap.taken_at = Some(Local::now());
            snap.error = None;
            snap.connect_errors = connect_errors;
        }
        Ok(api::Refreshed {
            state: None,
            connect_errors,
        }) => {
            snap.error = Some(match connect_errors {
                Some(e) => format!("no node connected:\n{e}"),
                None => "no node connected".to_string(),
            });
        }
        Err(e) => snap.error = Some(e.to_string()),
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    token: Arc<String>,
    port: u16,
    cluster: Arc<String>,
    templates: Arc<Handlebars<'static>>,
    pub snapshot: SharedSnapshot,
}

impl AppState {
    pub(crate) fn new(token: String, port: u16, cluster: String) -> Self {
        let mut hb = Handlebars::new();
        hb.set_strict_mode(true);
        hb.register_template_string("page", PAGE_TEMPLATE)
            .expect("page template should parse");
        hb.register_template_string("nodes", NODES_TEMPLATE)
            .expect("nodes template should parse");
        hb.register_partial("nodes", NODES_TEMPLATE)
            .expect("nodes partial should parse");
        AppState {
            token: Arc::new(token),
            port,
            cluster: Arc::new(cluster),
            templates: Arc::new(hb),
            snapshot: Default::default(),
        }
    }

    fn cookie_name(&self) -> String {
        // Cookies aren't scoped by port, so two UIs on one machine need different names.
        format!("skate_ui_{}", self.port)
    }

    fn view(&self) -> NodesView {
        let snap = self
            .snapshot
            .read()
            .expect("snapshot lock poisoned")
            .clone();
        NodesView {
            cluster: self.cluster.to_string(),
            taken_at: snap
                .taken_at
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default(),
            error: snap.error.unwrap_or_default(),
            connect_errors: snap.connect_errors.unwrap_or_default(),
            nodes: snap.nodes.iter().map(NodeRow::from).collect(),
        }
    }

    fn render(&self, template: &str) -> Response {
        match self.templates.render(template, &self.view()) {
            Ok(html) => Html(html).into_response(),
            Err(e) => {
                log::error!("failed to render {template}: {e}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to render the page",
                )
                    .into_response()
            }
        }
    }
}

/// What the templates render. Strings are formatted here so the templates hold no logic.
#[derive(Serialize)]
struct NodesView {
    cluster: String,
    taken_at: String,
    error: String,
    connect_errors: String,
    nodes: Vec<NodeRow>,
}

#[derive(Serialize)]
struct NodeRow {
    name: String,
    status: String,
    status_class: String,
    message: String,
    cordoned: bool,
    pods: usize,
    cpu: String,
    memory: String,
    disk: String,
    skatelet: String,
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
            status_class: n.status.to_lowercase(),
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
        }
    }
}

#[derive(Serialize)]
struct NodesJson {
    cluster: String,
    taken_at: Option<String>,
    error: Option<String>,
    connect_errors: Option<String>,
    nodes: Vec<NodeSummary>,
}

pub(crate) fn router(app: AppState) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/fragments/nodes", get(nodes_fragment))
        .route("/api/nodes", get(nodes_json))
        .route("/static/htmx.min.js", get(htmx_js))
        .route("/static/skate.css", get(skate_css))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

async fn page(State(app): State<AppState>) -> Response {
    app.render("page")
}

async fn nodes_fragment(State(app): State<AppState>) -> Response {
    app.render("nodes")
}

async fn nodes_json(State(app): State<AppState>) -> Json<NodesJson> {
    let snap = app.snapshot.read().expect("snapshot lock poisoned").clone();
    Json(NodesJson {
        cluster: app.cluster.to_string(),
        taken_at: snap.taken_at.map(|t| t.to_rfc3339()),
        error: snap.error,
        connect_errors: snap.connect_errors,
        nodes: snap.nodes,
    })
}

async fn htmx_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX_JS,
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
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    const PORT: u16 = 7375;
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn app() -> AppState {
        let app = AppState::new(TOKEN.to_string(), PORT, "prod".to_string());
        {
            let mut s = app.snapshot.write().unwrap();
            s.taken_at = Some(Local::now());
            s.nodes = vec![NodeSummary {
                name: "n1<script>".to_string(),
                status: "Healthy".to_string(),
                message: String::new(),
                cordoned: true,
                pods: 3,
                cpus: Some(4),
                cpu_usage_percent: Some(12.4),
                memory_used_mib: Some(1024),
                memory_total_mib: Some(4096),
                disk_available_mib: Some(30 * 1024),
                disk_total_mib: Some(40 * 1024),
                skatelet_version: Some("1.2.0".to_string()),
            }];
        }
        app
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
        for path in ["/", "/api/nodes", "/fragments/nodes", "/static/skate.css"] {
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
        let r = authed(Method::GET, "/").body(Body::empty()).unwrap();
        let (status, _, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<title>skate · prod</title>"), "{body}");
        assert!(body.contains(r#"src="/static/htmx.min.js""#));
        assert!(body.contains(r#"hx-get="/fragments/nodes""#));
        assert!(body.contains("n1&lt;script&gt;"), "{body}");
        assert!(!body.contains("n1<script>"));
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
            "status-healthy",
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
    async fn api_nodes_returns_the_snapshot_as_json() {
        let r = authed(Method::GET, "/api/nodes")
            .body(Body::empty())
            .unwrap();
        let (status, h, body) = send(&app(), r).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["cluster"], "prod");
        assert_eq!(v["nodes"][0]["name"], "n1<script>");
        assert_eq!(v["nodes"][0]["pods"], 3);
        assert_eq!(v["nodes"][0]["cordoned"], true);
        assert!(v["taken_at"].is_string());
        assert!(v["error"].is_null());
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

        fn config() -> Config {
            Config {
                current_context: Some("ui-poll-test".to_string()),
                clusters: vec![Cluster {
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
                }],
            }
        }

        #[tokio::test]
        async fn a_refresh_fills_the_snapshot() {
            let snap: SharedSnapshot = Default::default();
            poll_once(&Deps::connecting(true), &config(), None, &snap).await;
            let s = snap.read().unwrap().clone();
            assert!(s.taken_at.is_some());
            assert_eq!(s.error, None);
            assert_eq!(
                s.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
                vec!["node-1", "node-2"]
            );
        }

        #[tokio::test]
        async fn a_node_that_fails_is_marked_unhealthy_and_the_rest_still_refresh() {
            let snap: SharedSnapshot = Default::default();
            let deps = Deps {
                connect: true,
                failing_node: true,
            };
            poll_once(&deps, &config(), None, &snap).await;
            let s = snap.read().unwrap().clone();
            assert_eq!(s.error, None);
            assert!(s.taken_at.is_some());
            let node = |name: &str| s.nodes.iter().find(|n| n.name == name).unwrap().clone();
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
            let snap: SharedSnapshot = Default::default();
            poll_once(&Deps::connecting(true), &config(), None, &snap).await;
            let before = snap.read().unwrap().clone();
            poll_once(&Deps::connecting(false), &config(), None, &snap).await;
            let after = snap.read().unwrap().clone();
            assert_eq!(after.error.as_deref(), Some("no node connected"));
            assert_eq!(after.nodes, before.nodes);
            assert_eq!(after.taken_at, before.taken_at);

            poll_once(&Deps::connecting(true), &config(), None, &snap).await;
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
        assert_eq!(
            (c.ui.port, c.ui.refresh_interval, c.ui.open),
            (0, 15, false)
        );
        assert!(Cli::try_parse_from(["ui", "--refresh-interval", "0"]).is_err());
    }
}
