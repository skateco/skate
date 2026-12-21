use super::*;
use crate::admission::Policy;
use crate::deps::{WithDB, WithPolicy};
use crate::skatelet::SystemInfo;
use crate::skatelet::database::resource::{Resource, ResourceType, upsert_resource};
use crate::skatelet::gateway_io::tests::SharedBuf;
use crate::skatelet::protocol::VERSION;
use crate::test_helpers::deps::{TestDeps, test_db};
use crate::test_helpers::tempdir::TempDir;
use sqlx::SqlitePool;
use std::error::Error;

impl DeleteDeps for TestDeps {}
impl SystemDeps for TestDeps {}
impl GatewayDeps for TestDeps {}

fn no_grants() -> Policy {
    Policy::defaults_only("/etc/skate/policy.yaml")
}

struct Harness {
    deps: TestDeps,
    config: GatewayConfig,
    _var: TempDir,
}

impl Harness {
    async fn new() -> Self {
        let var = TempDir::new();
        Harness {
            deps: TestDeps::new(Some(no_grants())).await,
            config: GatewayConfig {
                var_path: var.path().to_path_buf(),
                podman: "podman".to_string(),
                journalctl: "journalctl".to_string(),
                zstd: "zstd".to_string(),
                capture: Capture::None,
                connector: std::sync::Arc::new(volume_send::RusshConnector),
            },
            _var: var,
        }
    }

    async fn run(&self, request: &Request) -> Session {
        self.run_raw(&session_bytes("ci", request)).await
    }

    async fn run_raw(&self, bytes: &[u8]) -> Session {
        run_with(&self.deps, &self.config, bytes).await
    }
}

struct Session {
    success: bool,
    frames: Vec<Response>,
    audits: Vec<AuditRecord>,
}

impl Session {
    fn status_error(&self) -> String {
        match self.frames.last() {
            Some(Response::Status { error, .. }) => error.clone().unwrap_or_default(),
            other => panic!("last frame is not a status: {:?}", other),
        }
    }

    fn stdout(&self) -> String {
        self.frames
            .iter()
            .filter_map(|f| match f {
                Response::Stdout { data } => Some(data.as_str()),
                _ => None,
            })
            .collect()
    }

    fn stderr(&self) -> String {
        self.frames
            .iter()
            .filter_map(|f| match f {
                Response::Stderr { data } => Some(data.as_str()),
                _ => None,
            })
            .collect()
    }

    fn audit(&self) -> &AuditRecord {
        assert_eq!(self.audits.len(), 1, "{:?}", self.audits);
        &self.audits[0]
    }

    fn assert_ok(&self) {
        assert!(self.success, "{:?}", self.frames);
        assert_eq!(
            self.frames.last(),
            Some(&Response::Status {
                success: true,
                error: None
            })
        );
        assert_eq!(self.audit().outcome, Outcome::Ok);
        assert_eq!(self.audit().deployer, "ci");
    }

    /// Refused before any handler ran, with an audit record saying so.
    fn assert_rejected(&self, needle: &str) {
        assert!(!self.success);
        let error = self.status_error();
        assert!(error.contains(needle), "{:?} lacks {:?}", error, needle);
        match &self.audit().outcome {
            Outcome::Rejected(e) => assert_eq!(e, &error),
            other => panic!("expected rejected, got {:?}", other),
        }
    }
}

async fn run_with<D: GatewayDeps>(deps: &D, config: &GatewayConfig, bytes: &[u8]) -> Session {
    let buf = SharedBuf::default();
    let sink = FrameSink::new(buf.clone());
    let mut audits = vec![];
    let success = serve(deps, config, &mut &bytes[..], &sink, &mut |r| {
        audits.push(r)
    })
    .await;
    Session {
        success,
        frames: buf.frames(),
        audits,
    }
}

fn session_bytes(id: &str, request: &Request) -> Vec<u8> {
    let mut buf = vec![];
    protocol::write_frame(
        &mut buf,
        &Hello {
            version: VERSION,
            id: id.into(),
        },
    )
    .unwrap();
    protocol::write_frame(&mut buf, request).unwrap();
    buf
}

/// A resource as the client sends it: parsed from k8s yaml, fixed up, serialized.
fn client_doc(yaml: &str) -> String {
    serde_yaml::to_string(&fixed_up(yaml)).unwrap()
}

fn fixed_up(yaml: &str) -> SupportedResources {
    let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    SupportedResources::try_from(&v).unwrap().fixup().unwrap()
}

/// The old generic manifest path must not mutate Namespace records.
fn namespace_doc(name: &str) -> String {
    let ns = SupportedResources::Namespace(k8s_openapi::api::core::v1::Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            ..Default::default()
        },
        ..Default::default()
    });
    serde_yaml::to_string(&ns.fixup().unwrap()).unwrap()
}

fn pod(name: &str, namespace: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {}\n  namespace: {}\nspec:\n  containers:\n  - name: c\n    image: busybox\n",
        name, namespace
    )
}

fn apply(manifest: String) -> Request {
    Request::Apply {
        manifest,
        prune: false,
        expect: None,
    }
}

fn delete_named(kind: &str, name: &str, namespace: &str) -> Request {
    Request::Delete {
        manifest: None,
        kind: Some(kind.into()),
        name: Some(name.into()),
        namespace: Some(namespace.into()),
        tombstone: None,
    }
}

fn create_job(namespace: &str) -> Request {
    Request::CreateJob {
        namespace: namespace.into(),
        from: "cronjob/backup".into(),
        name: "backup".into(),
        wait: false,
    }
}

// ---- 6.2: per-operation dispatch ----

#[tokio::test]
async fn apply_plays_admitted_pod_and_audits() {
    let h = Harness::new().await;
    let s = h.run(&apply(client_doc(&pod("app", "web")))).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "apply");
    assert_eq!(s.audit().targets, vec!["pod/web/app"]);
    let calls = h.deps.exec.podman_calls();
    assert_eq!(calls.len(), 1, "{:?}", calls);
    assert!(calls[0].starts_with("podman play kube "), "{:?}", calls);
}

#[tokio::test]
async fn apply_applies_every_document() {
    let h = Harness::new().await;
    let manifest = format!(
        "{}---\n{}",
        client_doc(&pod("a", "web")),
        client_doc(&pod("b", "web"))
    );
    let s = h.run(&apply(manifest)).await;
    s.assert_ok();
    assert_eq!(s.audit().targets, vec!["pod/web/a", "pod/web/b"]);
    assert_eq!(h.deps.exec.podman_calls().len(), 2);
}

#[tokio::test]
async fn apply_admission_rejection_is_reported_and_audited() {
    let h = Harness::new().await;
    let yaml = pod("app", "web").replace(
        "image: busybox\n",
        "image: busybox\n    securityContext:\n      privileged: true\n",
    );
    let s = h.run(&apply(client_doc(&yaml))).await;
    assert!(!s.success);
    assert!(
        s.status_error().contains("privileged"),
        "{}",
        s.status_error()
    );
    let audit = s.audit();
    assert_eq!(audit.deployer, "ci");
    assert_eq!(audit.operation, "apply");
    assert_eq!(audit.targets, vec!["pod/web/app"]);
    assert!(matches!(&audit.outcome, Outcome::Failed(e) if e.contains("privileged")));
    assert!(h.deps.exec.calls().is_empty());
}

#[tokio::test]
async fn apply_rejects_invalid_names_before_any_handler() {
    let h = Harness::new().await;
    let mut r = fixed_up(&pod("app", "web"));
    if let SupportedResources::Pod(p) = &mut r {
        p.metadata
            .labels
            .as_mut()
            .unwrap()
            .insert("skate.io/name".into(), "Bad\nExecStart=/bin/sh".into());
    }
    // the second, valid document must not be applied either
    let manifest = format!(
        "{}---\n{}",
        client_doc(&pod("ok", "web")),
        serde_yaml::to_string(&r).unwrap()
    );
    let s = h.run(&apply(manifest)).await;
    s.assert_rejected("DNS-1123");
    assert!(h.deps.exec.calls().is_empty());
}

#[tokio::test]
async fn apply_rejects_garbage_and_empty_manifests() {
    let h = Harness::new().await;
    h.run(&apply("{not: [valid".into()))
        .await
        .assert_rejected("invalid manifest");
    h.run(&apply("".into()))
        .await
        .assert_rejected("no resources");
}

#[tokio::test]
async fn delete_by_kind_and_name_runs_handler() {
    let h = Harness::new().await;
    let s = h.run(&delete_named("secret", "creds", "web")).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "delete");
    assert_eq!(s.audit().targets, vec!["secret/web/creds"]);
    assert_eq!(h.deps.exec.calls(), vec!["podman secret rm creds.web"]);
}

#[tokio::test]
async fn delete_by_manifest_runs_handler() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::Delete {
            manifest: Some(client_doc(&pod("app", "web"))),
            kind: None,
            name: None,
            namespace: None,
            tombstone: None,
        })
        .await;
    s.assert_ok();
    assert_eq!(s.audit().targets, vec!["pod/web/app"]);
    assert!(
        h.deps
            .exec
            .podman_calls()
            .iter()
            .any(|c| c.contains("app.web")),
        "{:?}",
        h.deps.exec.calls()
    );
}

#[tokio::test]
async fn delete_rejects_bad_shapes_and_names() {
    let h = Harness::new().await;
    h.run(&delete_named("pod", "app", "web"))
        .await
        .assert_rejected("unsupported kind");
    h.run(&delete_named("secret", "../etc", "web"))
        .await
        .assert_rejected("invalid name");
    h.run(&Request::Delete {
        manifest: Some(client_doc(&pod("app", "web"))),
        kind: Some("secret".into()),
        name: None,
        namespace: None,
        tombstone: None,
    })
    .await
    .assert_rejected("either a manifest or");
    assert!(h.deps.exec.calls().is_empty());
}

async fn store_configmap(db: &SqlitePool, name: &str, generation: i64) {
    upsert_resource(
        db,
        &Resource {
            name: name.to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::ConfigMap,
            manifest: serde_json::json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": name, "namespace": "web", "labels": {"skate.io/name": name, "skate.io/namespace": "web"}}}),
            generation,
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

fn tombstoned(kind: &str, name: &str, namespace: &str, tombstone: i64) -> Request {
    Request::Delete {
        manifest: None,
        kind: Some(kind.into()),
        name: Some(name.into()),
        namespace: Some(namespace.into()),
        tombstone: Some(tombstone),
    }
}

async fn tombstones(db: &SqlitePool) -> Vec<(String, i64, String)> {
    crate::skatelet::database::tombstone::list_tombstones(db)
        .await
        .unwrap()
        .into_iter()
        .map(|t| {
            (
                format!("{}/{}/{}", t.resource_type, t.namespace, t.name),
                t.generation,
                t.deleted_by,
            )
        })
        .collect()
}

#[tokio::test]
async fn user_delete_records_a_tombstone_above_the_copy() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "cfg", 4).await;
    h.run(&tombstoned("configmap", "cfg", "web", 1))
        .await
        .assert_ok();
    assert_eq!(
        tombstones(&h.deps.db).await,
        vec![("configmap/web/cfg".to_string(), 5, "ci".to_string())]
    );
}

#[tokio::test]
async fn tombstone_keeps_the_generation_it_was_asked_for() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "cfg", 2).await;
    h.run(&tombstoned("configmap", "cfg", "web", 7))
        .await
        .assert_ok();
    assert_eq!(tombstones(&h.deps.db).await[0].1, 7);
}

#[tokio::test]
async fn scheduler_delete_records_no_tombstone() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "cfg", 4).await;
    h.run(&delete_named("configmap", "cfg", "web"))
        .await
        .assert_ok();
    assert!(tombstones(&h.deps.db).await.is_empty());
}

#[tokio::test]
async fn namespace_tombstone_cannot_start_cleanup() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "a", 2).await;
    h.run(&tombstoned("namespace", "web", "web", 1))
        .await
        .assert_rejected("tombstone");
    assert!(tombstones(&h.deps.db).await.is_empty());
    assert_eq!(list_resources(&h.deps.db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_tombstone_needs_a_named_delete() {
    let h = Harness::new().await;
    h.run(&Request::Delete {
        manifest: Some(client_doc(&pod("app", "web"))),
        kind: None,
        name: None,
        namespace: None,
        tombstone: Some(3),
    })
    .await
    .assert_rejected("a tombstone needs a delete by kind");
}

#[tokio::test]
async fn apply_clears_the_tombstone() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "app", 1).await;
    h.run(&tombstoned("configmap", "app", "web", 1))
        .await
        .assert_ok();
    crate::skatelet::database::tombstone::upsert_tombstone(
        &h.deps.db,
        &Tombstone {
            resource_type: ResourceType::Pod,
            namespace: "web".to_string(),
            name: "app".to_string(),
            generation: 3,
            deleted_at: chrono::Utc::now(),
            deleted_by: "ci".to_string(),
        },
    )
    .await
    .unwrap();
    h.run(&apply(client_doc(&pod("app", "web"))))
        .await
        .assert_ok();
    assert_eq!(
        tombstones(&h.deps.db)
            .await
            .into_iter()
            .map(|(k, _, _)| k)
            .collect::<Vec<_>>(),
        vec!["configmap/web/app".to_string()]
    );
}

#[tokio::test]
async fn forget_tombstones_removes_the_named_ones() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "a", 1).await;
    store_configmap(&h.deps.db, "b", 1).await;
    h.run(&tombstoned("configmap", "a", "web", 1))
        .await
        .assert_ok();
    h.run(&tombstoned("configmap", "b", "web", 1))
        .await
        .assert_ok();
    let s = h
        .run(&Request::ForgetTombstones {
            objects: vec![protocol::ObjectRef {
                kind: "configmap".into(),
                namespace: "web".into(),
                name: "a".into(),
            }],
        })
        .await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "forget-tombstones");
    assert_eq!(
        tombstones(&h.deps.db)
            .await
            .into_iter()
            .map(|(k, _, _)| k)
            .collect::<Vec<_>>(),
        vec!["configmap/web/b".to_string()]
    );
    h.run(&Request::ForgetTombstones {
        objects: vec![protocol::ObjectRef {
            kind: "bogus".into(),
            namespace: "web".into(),
            name: "a".into(),
        }],
    })
    .await
    .assert_rejected("unknown kind");
}

#[tokio::test]
async fn cordon_and_uncordon_toggle_the_marker() {
    let h = Harness::new().await;
    let marker = h.config.var_path.join("CORDON");
    let s = h.run(&Request::Cordon {}).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "cordon");
    assert!(marker.exists());
    let s = h.run(&Request::Uncordon {}).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "uncordon");
    assert!(!marker.exists());
}

async fn store_cronjob(db: &SqlitePool) {
    let yaml = "apiVersion: batch/v1\nkind: CronJob\nmetadata:\n  name: backup\n  namespace: web\nspec:\n  schedule: \"* * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers:\n          - name: c\n            image: busybox\n";
    let SupportedResources::CronJob(c) = fixed_up(yaml) else {
        panic!("not a cronjob")
    };
    upsert_resource(
        db,
        &Resource {
            name: "backup".to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::CronJob,
            manifest: serde_json::to_value(&c).unwrap(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn create_job_runs_stored_cronjob() {
    let h = Harness::new().await;
    store_cronjob(&h.deps.db).await;
    let s = h.run(&create_job("web")).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "create-job");
    assert_eq!(
        s.audit().targets,
        vec!["job/web/backup", "cronjob/web/backup"]
    );
    let calls = h.deps.exec.podman_calls();
    assert_eq!(calls.len(), 1, "{:?}", calls);
    assert!(calls[0].starts_with("podman kube play "), "{:?}", calls);
}

#[tokio::test]
async fn create_job_rejects_unsupported_from() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::CreateJob {
            namespace: "web".into(),
            from: "deployment/backup".into(),
            name: "backup".into(),
            wait: false,
        })
        .await;
    s.assert_rejected("only cronjob");
    assert!(h.deps.exec.calls().is_empty());
}

#[tokio::test]
async fn logs_pod_runs_fixed_argv_and_streams_output() {
    let mut h = Harness::new().await;
    // echo prints the argv it was given, so the output frame shows the exact command
    h.config.podman = "echo".into();
    let s = h
        .run(&Request::Logs {
            kind: "pod".into(),
            name: "dpl-app-1".into(),
            namespace: "web".into(),
            follow: true,
            tail: None,
        })
        .await;
    s.assert_ok();
    assert_eq!(
        s.stdout(),
        "pod logs --names --timestamps --follow -- dpl-app-1.web\n"
    );
    assert_eq!(s.audit().operation, "logs");
    assert_eq!(s.audit().targets, vec!["pod/web/dpl-app-1"]);
}

#[tokio::test]
async fn logs_cronjob_reads_its_unit_journal() {
    let mut h = Harness::new().await;
    h.config.journalctl = "echo".into();
    let s = h
        .run(&Request::Logs {
            kind: "cronjob".into(),
            name: "backup".into(),
            namespace: "web".into(),
            follow: false,
            tail: None,
        })
        .await;
    s.assert_ok();
    assert_eq!(
        s.stdout(),
        "--output short-iso-precise --quiet -u skate-cronjob-backup.web.service\n"
    );
}

#[tokio::test]
async fn logs_deployment_lists_pods_by_label_without_a_shell() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::Logs {
            kind: "deployment".into(),
            name: "app".into(),
            namespace: "web".into(),
            follow: false,
            tail: None,
        })
        .await;
    s.assert_ok();
    assert_eq!(
        h.deps.exec.calls(),
        vec![
            "podman pod ls --filter label=skate.io/deployment=app --filter label=skate.io/namespace=web -q"
        ]
    );
    assert!(s.stderr().contains("no pods found"), "{:?}", s.frames);
}

#[tokio::test]
async fn logs_statefulset_lists_pods_by_label() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::Logs {
            kind: "statefulset".into(),
            name: "db".into(),
            namespace: "web".into(),
            follow: false,
            tail: None,
        })
        .await;
    s.assert_ok();
    assert_eq!(
        h.deps.exec.calls(),
        vec![
            "podman pod ls --filter label=skate.io/statefulset=db --filter label=skate.io/namespace=web -q"
        ]
    );
}

#[tokio::test]
async fn logs_failure_is_reported() {
    let mut h = Harness::new().await;
    h.config.podman = "/nonexistent/podman".into();
    let s = h
        .run(&Request::Logs {
            kind: "pod".into(),
            name: "app".into(),
            namespace: "web".into(),
            follow: false,
            tail: None,
        })
        .await;
    assert!(!s.success);
    assert!(matches!(s.audit().outcome, Outcome::Failed(_)));
}

#[tokio::test]
async fn logs_rejects_bad_kind_and_injected_names() {
    let h = Harness::new().await;
    for (kind, name) in [
        ("node", "app"),
        ("pod", "app; rm -rf /"),
        ("cronjob", "a.b"),
    ] {
        let s = h
            .run(&Request::Logs {
                kind: kind.into(),
                name: name.into(),
                namespace: "web".into(),
                follow: false,
                tail: None,
            })
            .await;
        assert!(!s.success, "{} {}", kind, name);
        assert!(matches!(s.audit().outcome, Outcome::Rejected(_)));
    }
    assert!(h.deps.exec.calls().is_empty());
}

#[tokio::test]
async fn get_node_details_returns_load_uptime_and_kernel_without_commands() {
    let h = Harness::new().await;
    let s = h.run(&Request::GetNodeDetails {}).await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "get-node-details");
    let details: crate::skatelet::system::NodeDetails =
        serde_json::from_str(s.stdout().trim()).unwrap();
    assert!(details.uptime_secs > 0);
    assert!(details.load_average.one >= 0.0);
    // static sysinfo calls, and podman's container usage
    assert_eq!(
        h.deps.exec.calls(),
        ["sudo podman stats --no-stream --format json"]
    );
    // RecordingExec prints nothing, so no containers
    assert!(details.containers.is_empty());
}

#[tokio::test]
async fn node_details_report_container_usage_and_survive_podman_failing() {
    use crate::test_helpers::exec::RecordingExec;
    let mut h = Harness::new().await;
    h.deps.exec = RecordingExec::with_responses(&[
        r#"[{"id": "abc", "cpu_percent": "50%", "mem_usage": "10MB / 20MB"}]"#,
    ]);
    let s = h.run(&Request::GetNodeDetails {}).await;
    s.assert_ok();
    let details: crate::skatelet::system::NodeDetails =
        serde_json::from_str(s.stdout().trim()).unwrap();
    assert_eq!(details.containers.len(), 1);
    assert_eq!(details.containers[0].cpu_cores, 0.5);

    let mut h = Harness::new().await;
    h.deps.exec = RecordingExec::default().fail_on("sudo podman stats");
    let s = h.run(&Request::GetNodeDetails {}).await;
    s.assert_ok();
    let details: crate::skatelet::system::NodeDetails =
        serde_json::from_str(s.stdout().trim()).unwrap();
    assert!(details.containers.is_empty());
    assert!(details.uptime_secs > 0);
}

#[tokio::test]
async fn get_info_returns_system_info() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::GetInfo {
            scope: crate::skatelet::protocol::InfoScope::everything(),
        })
        .await;
    s.assert_ok();
    assert_eq!(s.audit().operation, "get-info");
    let info: SystemInfo = serde_json::from_str(s.stdout().trim()).unwrap();
    assert!(info.num_cpus > 0);
    let facts = s
        .frames
        .iter()
        .find_map(|f| match f {
            Response::Event { data } => data.get(protocol::HOST_FACTS_EVENT).cloned(),
            _ => None,
        })
        .expect("host facts event");
    let facts: HostFacts = serde_json::from_value(facts).unwrap();
    assert_eq!(facts.arch, std::env::consts::ARCH);
    assert!(!facts.skatelet_version.is_empty());
    // RecordingExec prints nothing, so the versions read as absent
    assert_eq!(facts.podman_version, None);
    let calls = h.deps.exec.calls();
    assert!(
        calls.contains(&"podman --version".to_string()),
        "{:?}",
        calls
    );
    assert!(
        calls.contains(&"ovs-vsctl --version".to_string()),
        "{:?}",
        calls
    );
}

/// The commands a `GetInfo` limited to `scope` runs, and the info it reports (openspec
/// change `scoped-refresh`, D2).
async fn scoped_info(
    scope: crate::skatelet::protocol::InfoScope,
) -> (Vec<String>, SystemInfo, HostFacts) {
    let h = Harness::new().await;
    let s = h.run(&Request::GetInfo { scope }).await;
    s.assert_ok();
    let info: SystemInfo = serde_json::from_str(s.stdout().trim()).unwrap();
    let facts = s
        .frames
        .iter()
        .find_map(|f| match f {
            Response::Event { data } => data.get(protocol::HOST_FACTS_EVENT).cloned(),
            _ => None,
        })
        .expect("host facts event");
    (
        h.deps.exec.calls(),
        info,
        serde_json::from_value(facts).unwrap(),
    )
}

fn ran(calls: &[String], prefix: &str) -> bool {
    calls.iter().any(|c| c.starts_with(prefix))
}

#[tokio::test]
async fn a_scoped_get_info_runs_only_what_it_asks_for() {
    use crate::skatelet::protocol::InfoScope;
    let (calls, info, facts) = scoped_info(InfoScope {
        kinds: Some(vec![]),
        pods: true,
        host: false,
        pod_names: None,
    })
    .await;
    assert!(ran(&calls, "sudo podman pod ps"), "{calls:?}");
    assert!(!ran(&calls, "podman secret"), "{calls:?}");
    assert!(!ran(&calls, "podman --version"), "{calls:?}");
    assert!(!ran(&calls, "which"), "no IP lookup: {calls:?}");
    assert_eq!(info.pods, Some(vec![]));
    assert_eq!((info.num_cpus, info.root_disk), (0, None));
    assert_eq!(facts.podman_version, None);

    let (calls, info, _) = scoped_info(InfoScope {
        kinds: Some(vec![ResourceType::Secret]),
        pods: false,
        host: false,
        pod_names: None,
    })
    .await;
    assert!(ran(&calls, "podman secret ls"), "{calls:?}");
    assert!(!ran(&calls, "sudo podman pod ps"), "{calls:?}");
    assert_eq!(info.pods, None);

    let (calls, info, _) = scoped_info(InfoScope {
        kinds: Some(vec![ResourceType::Deployment]),
        pods: false,
        host: true,
        pod_names: None,
    })
    .await;
    assert!(ran(&calls, "podman --version"), "{calls:?}");
    assert!(ran(&calls, "ovs-vsctl --version"), "{calls:?}");
    assert!(!ran(&calls, "podman secret"), "{calls:?}");
    assert!(!ran(&calls, "sudo podman pod ps"), "{calls:?}");
    assert!(info.num_cpus > 0);

    // everything: every part, as before
    let (calls, info, _) = scoped_info(InfoScope::everything()).await;
    for prefix in ["sudo podman pod ps", "podman secret ls", "podman --version"] {
        assert!(ran(&calls, prefix), "{prefix}: {calls:?}");
    }
    assert!(info.pods.is_some() && info.num_cpus > 0);
}

#[tokio::test]
async fn a_scoped_get_info_reports_only_the_kinds_it_asks_for() {
    use crate::skatelet::protocol::InfoScope;
    let deps = SecretStoreDeps {
        db: test_db().await,
    };
    let h = Harness::new().await;
    let scope = InfoScope::of(&[ResourceType::ConfigMap]);
    let s = run_with(
        &deps,
        &h.config,
        &session_bytes("ci", &Request::GetInfo { scope }),
    )
    .await;
    s.assert_ok();
    let info: SystemInfo = serde_json::from_str(s.stdout().trim()).unwrap();
    assert!(
        info.resources
            .iter()
            .all(|r| r.resource_type == ResourceType::ConfigMap),
        "{:?}",
        info.resources
            .iter()
            .map(|r| &r.resource_type)
            .collect::<Vec<_>>()
    );
}

#[test]
fn version_word_takes_the_last_word_of_the_first_line() {
    assert_eq!(
        version_word(Ok(
            "ovs-vsctl (Open vSwitch) 3.1.0\nDB Schema 8.3.1\n".into()
        )),
        Some("3.1.0".into())
    );
    assert_eq!(version_word(Ok("".into())), None);
    assert_eq!(version_word(Err("missing".into())), None);
}

/// Deps whose exec answers podman secret queries with a stored secret.
#[derive(Clone)]
struct SecretStoreDeps {
    db: SqlitePool,
}

struct SecretStoreExec;

const SECRET_DATA: &str = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: creds.web\n  namespace: web\n  labels:\n    skate.io/name: creds\n    skate.io/namespace: web\n    skate.io/hash: abc\nstringData:\n  password: hunter2\ndata:\n  token: c2VjcmV0\n";

impl ShellExec for SecretStoreExec {
    fn exec(
        &self,
        command: &str,
        args: &[&str],
        _: Option<String>,
    ) -> Result<String, Box<dyn Error>> {
        Ok(match (command, args) {
            ("podman", ["secret", "ls", ..]) => {
                "abc123 creds.web file 1 hour ago 1 hour ago".to_string()
            }
            ("podman", ["secret", "inspect", "--showsecret", ..]) => serde_json::json!([{
                "ID": "abc123",
                "CreatedAt": "2026-01-01T00:00:00Z",
                "UpdatedAt": "2026-01-01T00:00:00Z",
                "Spec": {"Name": "creds.web", "Driver": {"Name": "file", "Options": {}}, "Labels": {}},
                "SecretData": SECRET_DATA,
            }])
            .to_string(),
            _ => String::new(),
        })
    }
    fn exec_stdout(&self, _: &str, _: &[&str], _: Option<String>) -> Result<(), Box<dyn Error>> {
        Ok(())
    }
}

impl With<dyn ShellExec> for SecretStoreDeps {
    fn get(&self) -> Box<dyn ShellExec> {
        Box::new(SecretStoreExec)
    }
}
impl WithDB for SecretStoreDeps {
    fn get_db(&self) -> SqlitePool {
        self.db.clone()
    }
}
#[async_trait::async_trait]
impl WithPolicy for SecretStoreDeps {
    async fn get_policy(
        &self,
        _namespace: &str,
    ) -> anyhow::Result<crate::skatelet::namespaces::PolicyLease> {
        Ok(no_grants().into())
    }
}
impl ApplyDeps for SecretStoreDeps {}
impl DeleteDeps for SecretStoreDeps {}
impl SystemDeps for SecretStoreDeps {}
impl CreateDeps for SecretStoreDeps {}
impl GatewayDeps for SecretStoreDeps {}

#[tokio::test]
async fn get_info_never_returns_secret_values() {
    let deps = SecretStoreDeps {
        db: test_db().await,
    };
    let h = Harness::new().await;
    let s = run_with(
        &deps,
        &h.config,
        &session_bytes(
            "ci",
            &Request::GetInfo {
                scope: crate::skatelet::protocol::InfoScope::everything(),
            },
        ),
    )
    .await;
    s.assert_ok();
    let out = s.stdout();
    assert!(!out.contains("hunter2"), "{}", out);
    assert!(!out.contains("c2VjcmV0"), "{}", out);
    let info: SystemInfo = serde_json::from_str(out.trim()).unwrap();
    let secret = info
        .resources
        .iter()
        .find(|r| r.resource_type == ResourceType::Secret)
        .expect("secret listed");
    let manifest = serde_yaml::to_string(secret.manifest.as_ref().unwrap()).unwrap();
    // keys survive for listing, values don't
    assert!(manifest.contains("password"), "{}", manifest);
    assert!(manifest.contains("token"), "{}", manifest);
    assert_eq!(secret.manifest_hash, "abc");
}

// ---- 6.2: protocol-level rejection ----

#[tokio::test]
async fn unknown_operation_is_rejected_and_audited() {
    let h = Harness::new().await;
    let mut bytes = vec![];
    protocol::write_frame(
        &mut bytes,
        &Hello {
            version: VERSION,
            id: "ci".into(),
        },
    )
    .unwrap();
    // hand-crafted: an internal subcommand that is not on the allowlist
    protocol::write_frame(
        &mut bytes,
        &serde_json::json!({"operation": "set-peers", "out": "/etc/hosts"}),
    )
    .unwrap();
    let s = h.run_raw(&bytes).await;
    s.assert_rejected("unsupported request");
    assert_eq!(s.audit().operation, "set-peers");
    assert_eq!(s.audit().deployer, "ci");
    assert_eq!(s.frames.len(), 1, "{:?}", s.frames);
    assert!(h.deps.exec.calls().is_empty());
}

#[tokio::test]
async fn version_mismatch_fails_before_reading_a_request() {
    let h = Harness::new().await;
    let mut bytes = vec![];
    protocol::write_frame(
        &mut bytes,
        &Hello {
            version: VERSION + 1,
            id: "ci".into(),
        },
    )
    .unwrap();
    protocol::write_frame(&mut bytes, &Request::Cordon {}).unwrap();
    let s = h.run_raw(&bytes).await;
    s.assert_rejected("protocol version mismatch");
    assert_eq!(s.audit().operation, "hello");
    assert!(!h.config.var_path.join("CORDON").exists());
}

#[tokio::test]
async fn deployer_id_comes_from_the_hello() {
    let h = Harness::new().await;
    let s = h
        .run_raw(&session_bytes("build-bot", &Request::Cordon {}))
        .await;
    assert!(s.success);
    assert_eq!(s.audit().deployer, "build-bot");
}

// ---- 6.6: reserved `skate` namespace ----

fn assert_reserved(s: &Session, h: &Harness) {
    s.assert_rejected("namespace \"skate\" is reserved");
    assert!(h.deps.exec.calls().is_empty(), "{:?}", h.deps.exec.calls());
}

#[tokio::test]
async fn ingress_classes_cannot_be_written_through_deploy_credentials() {
    let h = Harness::new().await;
    let mut class = fixed_up(include_str!("../../../examples/ingress-class.yaml"));
    let doc = serde_yaml::to_string(&class).unwrap();
    assert_reserved(&h.run(&apply(doc.clone())).await, &h);
    assert_reserved(
        &h.run(&Request::Delete {
            manifest: Some(doc),
            kind: None,
            name: None,
            namespace: None,
            tombstone: None,
        })
        .await,
        &h,
    );
    let meta = class.metadata_mut();
    meta.namespace = Some("web".into());
    meta.labels
        .as_mut()
        .unwrap()
        .insert("skate.io/namespace".into(), "web".into());
    h.run(&apply(serde_yaml::to_string(&class).unwrap()))
        .await
        .assert_rejected("admin namespace");
}

#[tokio::test]
async fn apply_with_one_skate_document_is_rejected_and_nothing_applied() {
    let h = Harness::new().await;
    let manifest = format!(
        "{}---\n{}---\n{}",
        client_doc(&pod("a", "web")),
        client_doc(&pod("coredns", "skate")),
        client_doc(&pod("b", "web"))
    );
    let s = h.run(&apply(manifest)).await;
    assert_reserved(&s, &h);
    assert_eq!(s.audit().operation, "apply");
    assert!(s.audit().targets.contains(&"pod/skate/coredns".to_string()));
}

#[tokio::test]
async fn generic_namespace_apply_is_rejected() {
    let h = Harness::new().await;
    let doc = namespace_doc("web");
    let r = &parse_resources(&doc).unwrap()[0];
    assert_eq!(resource_namespaces(r), BTreeSet::from(["web".to_string()]));
    let s = h.run(&apply(doc)).await;
    s.assert_rejected("versioned Namespace");
    assert_eq!(s.audit().targets, vec!["namespace/web"]);
}

#[tokio::test]
async fn apply_doc_without_namespace_cannot_hide_a_skate_label() {
    let h = Harness::new().await;
    let mut r = fixed_up(&pod("app", "web"));
    if let SupportedResources::Pod(p) = &mut r {
        p.metadata.namespace = None;
        p.metadata
            .labels
            .as_mut()
            .unwrap()
            .insert("skate.io/namespace".into(), "skate".into());
    }
    let s = h.run(&apply(serde_yaml::to_string(&r).unwrap())).await;
    assert_reserved(&s, &h);
}

#[tokio::test]
async fn apply_namespace_named_skate_is_rejected() {
    let h = Harness::new().await;
    let doc = namespace_doc("skate");
    assert_reserved(&h.run(&apply(doc)).await, &h);
}

#[tokio::test]
async fn apply_deployment_whose_template_targets_skate_is_rejected() {
    let h = Harness::new().await;
    let mut r = fixed_up(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: app\n  namespace: web\nspec:\n  selector: {}\n  template:\n    spec:\n      containers:\n      - name: c\n        image: busybox\n",
    );
    if let SupportedResources::Deployment(d) = &mut r {
        let meta = d.spec.as_mut().unwrap().template.metadata.as_mut().unwrap();
        meta.namespace = Some("skate".into());
    }
    let s = h.run(&apply(serde_yaml::to_string(&r).unwrap())).await;
    assert_reserved(&s, &h);
}

#[tokio::test]
async fn apply_statefulset_whose_template_targets_skate_is_rejected() {
    let h = Harness::new().await;
    let mut r = fixed_up(&crate::test_helpers::objects::statefulset_yaml(
        "db", "web", 1, "",
    ));
    if let SupportedResources::StatefulSet(s) = &mut r {
        let meta = s.spec.as_mut().unwrap().template.metadata.as_mut().unwrap();
        meta.namespace = Some("skate".into());
    }
    let s = h.run(&apply(serde_yaml::to_string(&r).unwrap())).await;
    assert_reserved(&s, &h);
}

#[tokio::test]
async fn delete_into_skate_is_rejected() {
    let h = Harness::new().await;
    assert_reserved(
        &h.run(&delete_named("deployment", "coredns", "skate")).await,
        &h,
    );
    assert_reserved(
        &h.run(&delete_named("namespace", "skate", "default")).await,
        &h,
    );
    let s = h
        .run(&Request::Delete {
            manifest: Some(client_doc(&pod("coredns", "skate"))),
            kind: None,
            name: None,
            namespace: None,
            tombstone: None,
        })
        .await;
    assert_reserved(&s, &h);
    assert_eq!(s.audit().operation, "delete");
}

#[tokio::test]
async fn create_job_into_skate_is_rejected() {
    let h = Harness::new().await;
    let s = h.run(&create_job("skate")).await;
    assert_reserved(&s, &h);
    assert_eq!(s.audit().operation, "create-job");
    assert_eq!(s.audit().targets[0], "job/skate/backup");
}

#[test]
fn peer_credential_policy_allows_root_and_deploy_group_only() {
    assert!(peer_is_allowed(0, &[]));
    let name = std::ffi::CString::new("skate-deploy").unwrap();
    let group = unsafe { libc::getgrnam(name.as_ptr()) };
    if !group.is_null() {
        let gid = unsafe { (*group).gr_gid as u32 };
        assert!(peer_is_allowed(1000, &[gid]));
        assert!(!peer_is_allowed(1000, &[gid.wrapping_add(1)]));
    }
    assert!(!peer_is_allowed(1000, &[]));
}

#[test]
fn socket_activated_unit_files_contain_required_directives() {
    let socket = include_str!("../../resources/skate-gateway.socket");
    let service = include_str!("../../resources/skate-gateway@.service");
    for directive in [
        "ListenStream=/run/skate/gateway.sock",
        "Accept=yes",
        "SocketGroup=skate-deploy",
        "SocketMode=0660",
    ] {
        assert!(socket.contains(directive));
    }
    for directive in [
        "ExecStart=/usr/local/bin/skatelet gateway",
        "StandardInput=socket",
        "StandardOutput=socket",
    ] {
        assert!(service.contains(directive));
    }
    // containers started by the gateway inherit its sandbox, so it must have none
    for directive in [
        "NoNewPrivileges=",
        "PrivateTmp=",
        "ProtectSystem=",
        "ProtectHome=",
        "RestrictSUIDSGID=",
    ] {
        let set = service
            .lines()
            .any(|l| l.trim_start().starts_with(directive));
        assert!(!set, "{directive} must not be set");
    }
}

/// A socket connection that sends nothing gets a status frame naming the timeout and
/// an audit record, instead of holding the gateway open.
#[tokio::test]
async fn silent_socket_session_times_out_waiting_for_hello() {
    use std::os::unix::net::UnixStream;
    let h = Harness::new().await;
    let (_client, server) = UnixStream::pair().unwrap();
    assert!(
        set_receive_timeout(server.as_raw_fd(), std::time::Duration::from_millis(100)).unwrap()
    );
    let buf = SharedBuf::default();
    let sink = FrameSink::new(buf.clone());
    let mut audits = vec![];
    let start = std::time::Instant::now();
    let success = serve(
        &h.deps,
        &h.config,
        &mut BufReader::new(server),
        &sink,
        &mut |r| audits.push(r),
    )
    .await;
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    let s = Session {
        success,
        frames: buf.frames(),
        audits,
    };
    s.assert_rejected("no hello received before the timeout");
}

#[test]
fn receive_timeout_skips_non_sockets() {
    let f = File::open("/dev/null").unwrap();
    assert!(!set_receive_timeout(f.as_raw_fd(), SESSION_READ_TIMEOUT).unwrap());
}

// ---- volume-import (openspec add-movable-storage-class) ----

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// A gateway whose `podman` and `zstd` are stub scripts. `podman` logs its arguments and
/// saves what `volume import` reads; `zstd` checks the zstd magic and passes the rest on.
struct ImportHarness {
    h: Harness,
    dir: TempDir,
}

impl ImportHarness {
    async fn new(node_name: Option<&str>) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let mut h = Harness::new().await;
        let dir = TempDir::new();
        let log = dir.path().join("podman.log");
        let imported = dir.path().join("imported");
        let podman = dir.path().join("podman");
        std::fs::write(
            &podman,
            format!(
                "#!/bin/sh\necho \"$@\" >> {log}\nif [ \"$1 $2\" = \"volume exists\" ]; then [ -e {dir}/exists ]; exit $?; fi\nif [ \"$1 $2\" = \"volume import\" ]; then cat > {imported}; fi\n",
                log = log.display(),
                dir = dir.path().display(),
                imported = imported.display(),
            ),
        )
        .unwrap();
        let zstd = dir.path().join("zstd");
        std::fs::write(
            &zstd,
            "#!/bin/sh\nmagic=$(dd bs=1 count=4 2>/dev/null | od -An -tx1 | tr -d ' \\n')\nif [ \"$magic\" != \"28b52ffd\" ]; then cat > /dev/null; echo 'zstd: stdin: unsupported format' >&2; exit 1; fi\ncat\n",
        )
        .unwrap();
        for f in [&podman, &zstd] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        h.config.podman = podman.display().to_string();
        h.config.zstd = zstd.display().to_string();
        if let Some(n) = node_name {
            std::fs::write(h.config.var_path.join(NODE_NAME_FILE), format!("{n}\n")).unwrap();
        }
        ImportHarness { h, dir }
    }

    async fn record(&self, move_target: Option<&str>, home: &str) {
        let target = move_target
            .map(|t| format!(", skate.io/move-target: {t}"))
            .unwrap_or_default();
        let SupportedResources::PersistentVolumeClaim(p) = fixed_up(&format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: data\n  namespace: web\n  annotations: {{skate.io/uid-base: \"102400000\", skate.io/home-node: {home}{target}}}\nspec: {{storageClassName: skate-movable}}\n"
        )) else {
            unreachable!()
        };
        upsert_resource(
            &self.h.deps.get_db(),
            &Resource {
                name: "data".to_string(),
                namespace: "web".to_string(),
                resource_type: ResourceType::PersistentVolumeClaim,
                manifest: serde_json::to_value(&p).unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    async fn send(&self, volume: &str, payload: Option<&[u8]>) -> Session {
        let mut bytes = session_bytes(
            "ci",
            &Request::VolumeImport {
                namespace: "web".into(),
                claim: "data".into(),
                volume: volume.into(),
                compression: "zstd".into(),
            },
        );
        if let Some(p) = payload {
            protocol::copy_chunked(&mut &p[..], &mut bytes).unwrap();
        }
        self.h.run_raw(&bytes).await
    }

    fn podman_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("podman.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn imported(&self) -> Option<Vec<u8>> {
        std::fs::read(self.dir.path().join("imported")).ok()
    }
}

fn compressed(tar: &[u8]) -> Vec<u8> {
    [&ZSTD_MAGIC[..], tar].concat()
}

#[tokio::test]
async fn volume_import_writes_a_planned_move_into_a_new_volume() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(Some("slim"), "slop").await;
    // larger than one chunk
    let tar: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
    let s = t.send("skate-web_data", Some(&compressed(&tar))).await;
    s.assert_ok();
    assert_eq!(t.imported().as_deref(), Some(&tar[..]));
    assert_eq!(
        t.podman_calls(),
        [
            "volume exists skate-web_data",
            "volume create --label skate.io/namespace=web --label skate.io/claim=data --label skate.io/uid-base=102400000 skate-web_data",
            "volume import skate-web_data -",
        ]
    );
    assert_eq!(s.audit().operation, "volume-import");
    assert_eq!(
        s.audit().targets,
        ["persistentvolumeclaim/web/data", "volume/skate-web_data"]
    );
}

#[tokio::test]
async fn volume_import_replaces_a_stale_copy() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(Some("slim"), "slop").await;
    std::fs::write(t.dir.path().join("exists"), "").unwrap();
    t.send("skate-web_data", Some(&compressed(b"tar")))
        .await
        .assert_ok();
    assert_eq!(t.podman_calls()[1], "volume rm --force skate-web_data");
}

#[tokio::test]
async fn volume_import_refuses_a_move_planned_elsewhere() {
    let t = ImportHarness::new(Some("flim")).await;
    t.record(Some("slim"), "slop").await;
    let s = t.send("skate-web_data", Some(&compressed(b"tar"))).await;
    assert!(!s.success);
    assert!(
        s.status_error()
            .contains("no move of PersistentVolumeClaim web/data to node flim is planned"),
        "{}",
        s.status_error()
    );
    assert!(t.podman_calls().is_empty(), "{:?}", t.podman_calls());
}

#[tokio::test]
async fn volume_import_refuses_without_a_planned_move_or_node_name() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(None, "slop").await;
    let s = t.send("skate-web_data", Some(&compressed(b"tar"))).await;
    assert!(s.status_error().contains("no move"), "{}", s.status_error());

    // the home node's own volume is never replaced
    let t = ImportHarness::new(Some("slop")).await;
    t.record(Some("slop"), "slop").await;
    let s = t.send("skate-web_data", Some(&compressed(b"tar"))).await;
    assert!(
        s.status_error().contains("already lives on node slop"),
        "{}",
        s.status_error()
    );

    let t = ImportHarness::new(None).await;
    t.record(Some("slim"), "slop").await;
    let s = t.send("skate-web_data", Some(&compressed(b"tar"))).await;
    assert!(
        s.status_error().contains("doesn't know its name"),
        "{}",
        s.status_error()
    );
    assert!(t.podman_calls().is_empty());
}

#[tokio::test]
async fn volume_import_rejects_a_volume_of_another_claim() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(Some("slim"), "slop").await;
    for volume in [
        "skate-web_other",
        "skate-kube_data",
        "data",
        "skate-web_data_x",
    ] {
        let s = t.send(volume, Some(&compressed(b"tar"))).await;
        s.assert_rejected("is not a volume of PersistentVolumeClaim web/data");
    }
    assert!(t.podman_calls().is_empty());
}

#[tokio::test]
async fn volume_import_of_a_malformed_stream_removes_the_partial_volume() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(Some("slim"), "slop").await;
    let s = t.send("skate-web_data", Some(b"not zstd at all")).await;
    assert!(!s.success);
    assert!(s.status_error().contains("zstd"), "{}", s.status_error());
    assert!(s.stderr().contains("unsupported format"), "{}", s.stderr());
    assert_eq!(
        t.podman_calls().last().map(String::as_str),
        Some("volume rm --force skate-web_data")
    );
}

#[tokio::test]
async fn volume_import_of_a_truncated_stream_removes_the_partial_volume() {
    let t = ImportHarness::new(Some("slim")).await;
    t.record(Some("slim"), "slop").await;
    // a chunk, then the connection drops before the end chunk
    let mut bytes = session_bytes(
        "ci",
        &Request::VolumeImport {
            namespace: "web".into(),
            claim: "data".into(),
            volume: "skate-web_data".into(),
            compression: "zstd".into(),
        },
    );
    protocol::write_chunk(&mut bytes, &compressed(b"partial tar")).unwrap();
    let s = t.h.run_raw(&bytes).await;
    assert!(!s.success);
    assert!(
        s.status_error().contains("ended early"),
        "{}",
        s.status_error()
    );
    assert_eq!(
        t.podman_calls().last().map(String::as_str),
        Some("volume rm --force skate-web_data")
    );
}

// ---- volume-send (openspec add-movable-storage-class) ----

mod volume_send_tests {
    use super::volume_send::{RelaySigner, TargetConnector};
    use super::*;
    use crate::gateway_session::ExecTransport;
    use crate::skatelet::protocol::{SendTarget, SendVolume, SignReply};
    use crate::test_helpers::ssh_mocks::MockTransport;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use russh::keys::PublicKey;
    use russh::{CryptoVec, Signer};
    use std::sync::{Arc, Mutex};

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl deploy";
    const TO_SIGN: &[u8] = b"session id and userauth request";

    /// Stands in for SSH to the target: logs what it was asked, asks `signer` for
    /// `signs` signatures, and hands out `transport` as the logged-in connection.
    #[derive(Clone, Default)]
    struct MockConnector {
        transport: MockTransport,
        probe_error: Option<String>,
        signs: usize,
        log: Arc<Mutex<Vec<String>>>,
        signed: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    #[async_trait::async_trait]
    impl TargetConnector for MockConnector {
        async fn probe(&self, target: &SendTarget) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(format!("probe {}:{}", target.host, target.port));
            match &self.probe_error {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }
        async fn connect(
            &self,
            target: &SendTarget,
            keys: &[PublicKey],
            mut signer: RelaySigner,
        ) -> Result<Box<dyn ExecTransport>, String> {
            self.log.lock().unwrap().push(format!(
                "connect {}@{}:{} with {} key(s)",
                target.user,
                target.host,
                target.port,
                keys.len()
            ));
            for _ in 0..self.signs {
                let signed = signer
                    .auth_publickey_sign(&keys[0], None, CryptoVec::from_slice(TO_SIGN))
                    .await
                    .map_err(|e| e.to_string())?;
                self.signed.lock().unwrap().push(signed.to_vec());
            }
            Ok(Box::new(self.transport.clone()))
        }
    }

    struct SendHarness {
        h: Harness,
        dir: TempDir,
        connector: MockConnector,
    }

    impl SendHarness {
        /// Node `slop` holding PVC `web/data` whose home node is `home`. `podman volume
        /// export` writes `TAR-DATA` (or fails, if the `export-fails` file exists) and
        /// `zstd --compress` prefixes the zstd magic.
        async fn new(home: &str, connector: MockConnector) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let mut h = Harness::new().await;
            let dir = TempDir::new();
            let podman = dir.path().join("podman");
            std::fs::write(
                &podman,
                format!(
                    "#!/bin/sh\nif [ \"$1 $2\" = \"volume exists\" ]; then exit 0; fi\nif [ \"$1 $2\" = \"volume inspect\" ]; then echo {dir}/mnt; exit 0; fi\nif [ \"$1 $2\" = \"volume export\" ]; then if [ -e {dir}/export-fails ]; then echo 'no such volume' >&2; exit 125; fi; printf TAR-DATA; fi\n",
                    dir = dir.path().display()
                ),
            )
            .unwrap();
            let zstd = dir.path().join("zstd");
            std::fs::write(&zstd, "#!/bin/sh\nprintf '\\050\\265\\057\\375'\ncat\n").unwrap();
            // the volume's mountpoint holds 64 KiB
            std::fs::create_dir(dir.path().join("mnt")).unwrap();
            std::fs::write(dir.path().join("mnt/data"), vec![1u8; 64 * 1024]).unwrap();
            for f in [&podman, &zstd] {
                std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            h.config.podman = podman.display().to_string();
            h.config.zstd = zstd.display().to_string();
            h.config.connector = Arc::new(connector.clone());
            std::fs::write(h.config.var_path.join(NODE_NAME_FILE), "slop\n").unwrap();
            let SupportedResources::PersistentVolumeClaim(p) = fixed_up(&format!(
                "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: data\n  namespace: web\n  annotations: {{skate.io/uid-base: \"102400000\", skate.io/home-node: {home}}}\nspec: {{storageClassName: skate-movable}}\n"
            )) else {
                unreachable!()
            };
            upsert_resource(
                &h.deps.get_db(),
                &Resource {
                    name: "data".to_string(),
                    namespace: "web".to_string(),
                    resource_type: ResourceType::PersistentVolumeClaim,
                    manifest: serde_json::to_value(&p).unwrap(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            SendHarness { h, dir, connector }
        }

        /// Sends `web/data` to `slim`, with `reply` as the client's answer to a sign
        /// request.
        async fn send(&self, check_only: bool, reply: Option<SignReply>) -> Session {
            let mut bytes = session_bytes("ci", &send_request(check_only, "10.0.0.2", KEY));
            if let Some(r) = reply {
                protocol::write_frame(&mut bytes, &r).unwrap();
            }
            self.h.run_raw(&bytes).await
        }

        fn log(&self) -> Vec<String> {
            self.connector.log.lock().unwrap().clone()
        }
    }

    fn send_request(check_only: bool, host: &str, key: &str) -> Request {
        Request::VolumeSend {
            namespace: "web".into(),
            volumes: vec![SendVolume {
                claim: "data".into(),
                volume: "skate-web_data".into(),
            }],
            compression: "zstd".into(),
            target: SendTarget {
                node: "slim".into(),
                host: host.into(),
                port: 22,
                user: "skate-deploy".into(),
                host_key: None,
            },
            keys: vec![key.into()],
            check_only,
        }
    }

    fn signature(sig: &[u8]) -> Option<SignReply> {
        Some(SignReply {
            signature: Some(BASE64.encode(sig)),
            error: None,
        })
    }

    fn imported_ok() -> MockTransport {
        MockTransport::with_responses(&[
            Response::Stdout {
                data: "imported 12 bytes into volume skate-web_data\n".into(),
            },
            Response::Status {
                success: true,
                error: None,
            },
        ])
    }

    fn events(s: &Session) -> Vec<serde_json::Value> {
        s.frames
            .iter()
            .filter_map(|f| match f {
                Response::Event { data } => Some(data.clone()),
                _ => None,
            })
            .collect()
    }

    /// The chunks after the hello and request on a volume-import channel, and whether
    /// the stream ended with the empty chunk.
    fn import_stream(stdin: &[u8]) -> (Request, Vec<u8>, bool) {
        let mut r = stdin;
        let _: Hello = protocol::read_frame(&mut r).unwrap();
        let request: Request = protocol::read_frame(&mut r).unwrap();
        let mut data = vec![];
        let mut buf = vec![];
        loop {
            match protocol::read_chunk(&mut r, &mut buf) {
                Ok(true) => data.extend_from_slice(&buf),
                Ok(false) => return (request, data, true),
                Err(_) => return (request, data, false),
            }
        }
    }

    #[tokio::test]
    async fn sends_the_volume_to_the_target_after_one_relayed_signature() {
        let t = SendHarness::new(
            "slop",
            MockConnector {
                transport: imported_ok(),
                signs: 1,
                ..Default::default()
            },
        )
        .await;
        let s = t.send(false, signature(b"SIG")).await;
        s.assert_ok();
        assert_eq!(t.log(), ["connect skate-deploy@10.0.0.2:22 with 1 key(s)"]);

        // the sign request went to the client, naming the target
        let ev = events(&s);
        let req = &ev[0][protocol::SIGN_REQUEST_EVENT];
        assert_eq!(req["target"], "slim");
        assert_eq!(req["data"], BASE64.encode(TO_SIGN));
        assert!(req["key"].as_str().unwrap().starts_with("ssh-ed25519 "));
        // and its answer was appended as russh expects: length, then the blob
        assert_eq!(
            t.connector.signed.lock().unwrap()[0],
            [TO_SIGN, &3u32.to_be_bytes(), b"SIG"].concat()
        );

        let calls = t.connector.transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].command,
            "skatelet gateway-client --id skate-deploy"
        );
        assert!(calls[0].stdin_closed);
        let (request, data, complete) = import_stream(&calls[0].stdin);
        assert_eq!(
            request,
            Request::VolumeImport {
                namespace: "web".into(),
                claim: "data".into(),
                volume: "skate-web_data".into(),
                compression: "zstd".into(),
            }
        );
        assert_eq!(data, [&ZSTD_MAGIC[..], b"TAR-DATA"].concat());
        assert!(complete);
        assert_eq!(ev[1][protocol::VOLUME_SENT_EVENT], 12);
        assert!(
            s.stdout().contains("slim: imported 12 bytes"),
            "{}",
            s.stdout()
        );
        assert_eq!(s.audit().operation, "volume-send");
        assert_eq!(
            s.audit().targets,
            [
                "persistentvolumeclaim/web/data",
                "volume/skate-web_data",
                "node/slim"
            ]
        );
    }

    #[tokio::test]
    async fn refuses_a_volume_that_doesnt_live_here() {
        let t = SendHarness::new("slim", MockConnector::default()).await;
        let s = t.send(false, signature(b"SIG")).await;
        assert!(!s.success);
        assert!(
            s.status_error()
                .contains("PersistentVolumeClaim web/data lives on node slim, not on node slop"),
            "{}",
            s.status_error()
        );
        assert!(t.log().is_empty());
    }

    #[tokio::test]
    async fn check_only_probes_the_target_without_a_login() {
        let t = SendHarness::new("slop", MockConnector::default()).await;
        let s = t.send(true, None).await;
        s.assert_ok();
        assert_eq!(t.log(), ["probe 10.0.0.2:22"]);
        // and measures the volume at its mountpoint
        let size = events(&s)
            .iter()
            .find_map(|e| e.get(protocol::VOLUME_SIZE_EVENT)?.as_u64())
            .unwrap();
        assert!((64 * 1024..1024 * 1024).contains(&size), "{size}");

        let t = SendHarness::new(
            "slop",
            MockConnector {
                probe_error: Some("Connection refused".into()),
                ..Default::default()
            },
        )
        .await;
        let s = t.send(true, None).await;
        assert!(
            s.status_error()
                .contains("node slop can't reach node slim at 10.0.0.2:22: Connection refused"),
            "{}",
            s.status_error()
        );
    }

    #[tokio::test]
    async fn a_refused_signature_fails_the_login_and_sends_nothing() {
        let t = SendHarness::new(
            "slop",
            MockConnector {
                transport: imported_ok(),
                signs: 1,
                ..Default::default()
            },
        )
        .await;
        let s = t
            .send(
                false,
                Some(SignReply {
                    signature: None,
                    error: Some("a move gets one signature".into()),
                }),
            )
            .await;
        assert!(!s.success);
        let e = s.status_error();
        assert!(
            e.contains("node slop can't log in to node slim")
                && e.contains("the client refused to sign: a move gets one signature"),
            "{e}"
        );
        assert!(t.connector.transport.calls().is_empty());
    }

    #[tokio::test]
    async fn a_second_sign_request_is_refused_without_asking_the_client() {
        let t = SendHarness::new(
            "slop",
            MockConnector {
                transport: imported_ok(),
                signs: 2,
                ..Default::default()
            },
        )
        .await;
        let s = t.send(false, signature(b"SIG")).await;
        assert!(!s.success);
        assert!(
            s.status_error().contains("second signature"),
            "{}",
            s.status_error()
        );
        let asked = events(&s)
            .iter()
            .filter(|e| e.get(protocol::SIGN_REQUEST_EVENT).is_some())
            .count();
        assert_eq!(asked, 1);
    }

    #[tokio::test]
    async fn a_failed_export_never_sends_the_end_chunk() {
        let t = SendHarness::new(
            "slop",
            MockConnector {
                transport: imported_ok(),
                signs: 1,
                ..Default::default()
            },
        )
        .await;
        std::fs::write(t.dir.path().join("export-fails"), "").unwrap();
        let s = t.send(false, signature(b"SIG")).await;
        assert!(!s.success);
        let e = s.status_error();
        assert!(
            e.contains("sending volume skate-web_data to node slim failed")
                && e.contains("no such volume"),
            "{e}"
        );
        let calls = t.connector.transport.calls();
        let (_, _, complete) = import_stream(&calls[0].stdin);
        assert!(!complete, "the target must see a truncated stream");
    }

    #[tokio::test]
    async fn rejects_unsafe_targets_and_bad_keys() {
        let t = SendHarness::new("slop", MockConnector::default()).await;
        for (host, key, needle) in [
            ("-oProxyCommand=sh", KEY, "invalid target host"),
            ("a b", KEY, "invalid target host"),
            ("10.0.0.2", "not a key", "invalid public key"),
        ] {
            let bytes = session_bytes("ci", &send_request(false, host, key));
            t.h.run_raw(&bytes).await.assert_rejected(needle);
        }
        let mut req = send_request(false, "10.0.0.2", KEY);
        if let Request::VolumeSend { keys, volumes, .. } = &mut req {
            keys.clear();
            volumes[0].volume = "skate-web_other".into();
        }
        t.h.run_raw(&session_bytes("ci", &req))
            .await
            .assert_rejected("is not a volume of PersistentVolumeClaim web/data");
        assert!(t.log().is_empty());
    }

    #[test]
    fn du_output_sums_every_path() {
        assert_eq!(volume_send::parse_du_kib("12\t/a\n30\t/b\n"), Ok(42));
        assert_eq!(volume_send::parse_du_kib(""), Ok(0));
        assert!(volume_send::parse_du_kib("du: /c: No such file\n").is_err());
    }
}

// ---- gateway-session-reuse: several requests per session ----

/// A session's bytes: the hello, then each request.
fn multi_session_bytes(requests: &[Request]) -> Vec<u8> {
    let mut buf = session_bytes("ci", &requests[0]);
    for r in &requests[1..] {
        protocol::write_frame(&mut buf, r).unwrap();
    }
    buf
}

fn statuses(s: &Session) -> Vec<bool> {
    s.frames
        .iter()
        .filter_map(|f| match f {
            Response::Status { success, .. } => Some(*success),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_session_carries_several_requests() {
    let h = Harness::new().await;
    let bytes = multi_session_bytes(&[
        apply(client_doc(&pod("a", "web"))),
        apply(client_doc(&pod("b", "web"))),
    ]);
    let s = run_with(&h.deps, &h.config, &bytes).await;
    assert!(s.success);
    assert_eq!(statuses(&s), [true, true]);
    assert_eq!(s.audits.len(), 2);
    assert_eq!(s.audits[1].targets, vec!["pod/web/b"]);
    assert_eq!(h.deps.exec.podman_calls().len(), 2);
}

#[tokio::test]
async fn a_rejected_request_doesnt_end_the_session() {
    let h = Harness::new().await;
    let bytes = multi_session_bytes(&[
        apply(client_doc(&pod("a", "skate"))),
        apply(client_doc(&pod("b", "web"))),
    ]);
    let s = run_with(&h.deps, &h.config, &bytes).await;
    assert!(!s.success);
    assert_eq!(statuses(&s), [false, true]);
    assert!(matches!(s.audits[0].outcome, Outcome::Rejected(_)));
    assert_eq!(s.audits[1].outcome, Outcome::Ok);
}

#[tokio::test]
async fn a_session_ends_quietly_when_the_client_closes_its_input() {
    let h = Harness::new().await;
    let s = h.run(&apply(client_doc(&pod("a", "web")))).await;
    s.assert_ok();
    assert_eq!(statuses(&s), [true]);
    assert_eq!(s.audits.len(), 1);
}

#[tokio::test]
async fn a_logs_request_ends_the_session() {
    let h = Harness::new().await;
    let bytes = multi_session_bytes(&[
        Request::Logs {
            kind: "pod".into(),
            name: "app".into(),
            namespace: "web".into(),
            follow: false,
            tail: None,
        },
        apply(client_doc(&pod("b", "web"))),
    ]);
    let s = run_with(&h.deps, &h.config, &bytes).await;
    assert_eq!(statuses(&s).len(), 1);
    assert_eq!(s.audits.len(), 1);
    assert!(
        h.deps
            .exec
            .podman_calls()
            .iter()
            .all(|c| !c.contains("play kube"))
    );
}

#[tokio::test]
async fn a_version_3_client_is_told_both_versions() {
    let h = Harness::new().await;
    let mut bytes = vec![];
    protocol::write_frame(
        &mut bytes,
        &Hello {
            version: 3,
            id: "ci".into(),
        },
    )
    .unwrap();
    let s = run_with(&h.deps, &h.config, &bytes).await;
    s.assert_rejected("protocol version mismatch: client 3, gateway 5");
}

fn configmap_doc(value: &str, generation: i64) -> (String, String) {
    let mut cm = match fixed_up(&format!(
        "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: conf\n  namespace: web\ndata: {{A: {}}}\n",
        value
    )) {
        SupportedResources::ConfigMap(c) => c,
        _ => unreachable!(),
    };
    cm.metadata.generation = Some(generation);
    let hash = crate::util::hash_k8s_resource(&mut cm);
    (
        serde_yaml::to_string(&SupportedResources::ConfigMap(cm)).unwrap(),
        hash,
    )
}

fn apply_expecting(manifest: String, expect: protocol::Expected) -> Request {
    Request::Apply {
        manifest,
        prune: false,
        expect: Some(expect),
    }
}

fn lease_answer(s: &Session) -> protocol::LeaseAnswer {
    s.frames
        .iter()
        .find_map(|f| match f {
            Response::Event { data } => data
                .get(protocol::LEASE_EVENT)
                .map(|a| serde_json::from_value(a.clone()).unwrap()),
            _ => None,
        })
        .expect("no lease event")
}

#[tokio::test]
async fn apply_expecting_no_copy_creates_it() {
    let h = Harness::new().await;
    let (doc, _) = configmap_doc("b", 1);
    let s = h
        .run(&apply_expecting(doc, protocol::Expected::Absent {}))
        .await;
    s.assert_ok();
}

#[tokio::test]
async fn apply_expecting_the_current_copy_updates_it() {
    let h = Harness::new().await;
    let (doc, hash) = configmap_doc("b", 1);
    h.run(&apply(doc)).await.assert_ok();
    let (changed, _) = configmap_doc("c", 2);
    let s = h
        .run(&apply_expecting(
            changed,
            protocol::Expected::Copy {
                generation: 1,
                hash,
            },
        ))
        .await;
    s.assert_ok();
}

#[tokio::test]
async fn apply_expecting_a_copy_that_changed_is_refused() {
    let h = Harness::new().await;
    let (first, first_hash) = configmap_doc("b", 1);
    h.run(&apply(first)).await.assert_ok();
    let (theirs, theirs_hash) = configmap_doc("c", 2);
    h.run(&apply(theirs)).await.assert_ok();

    let (mine, _) = configmap_doc("d", 2);
    let s = h
        .run(&apply_expecting(
            mine,
            protocol::Expected::Copy {
                generation: 1,
                hash: first_hash,
            },
        ))
        .await;
    assert!(!s.success);
    let error = s.status_error();
    assert!(
        error.contains("changed on this node since it was planned"),
        "{}",
        error
    );
    assert!(
        error.contains("expected generation 1, found generation 2"),
        "{}",
        error
    );
    let stored = get_resource(&h.deps.db, &ResourceType::ConfigMap, "conf", "web")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.hash, theirs_hash);
}

#[tokio::test]
async fn apply_expecting_no_copy_is_refused_when_one_appeared() {
    let h = Harness::new().await;
    let (theirs, _) = configmap_doc("c", 1);
    h.run(&apply(theirs)).await.assert_ok();
    let (mine, _) = configmap_doc("d", 1);
    let s = h
        .run(&apply_expecting(mine, protocol::Expected::Absent {}))
        .await;
    assert!(!s.success);
    assert!(
        s.status_error()
            .contains("expected no copy, found generation 1")
    );
}

#[tokio::test]
async fn apply_expecting_a_copy_needs_exactly_one_resource() {
    let h = Harness::new().await;
    let manifest = format!(
        "{}---\n{}",
        client_doc(&pod("a", "web")),
        client_doc(&pod("b", "web"))
    );
    let s = h
        .run(&apply_expecting(manifest, protocol::Expected::Absent {}))
        .await;
    s.assert_rejected("exactly one resource");
    assert!(h.deps.exec.podman_calls().is_empty());
}

#[tokio::test]
async fn lease_is_granted_held_until_input_ends_and_released() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::Lease {
            command: "skate apply".into(),
        })
        .await;
    s.assert_ok();
    assert_eq!(
        lease_answer(&s),
        protocol::LeaseAnswer {
            granted: true,
            holder: None
        }
    );
    assert_eq!(s.audit().operation, "lease");
    let path = h.config.var_path.join(lease::LEASE_FILE);
    let file = std::fs::File::open(&path).unwrap();
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
}

#[tokio::test]
async fn busy_lease_names_its_holder() {
    let h = Harness::new().await;
    let path = h.config.var_path.join(lease::LEASE_FILE);
    let holder = protocol::LeaseHolder {
        deployer: "dev".into(),
        command: "skate apply".into(),
        since: "2026-12-11T21:00:00+01:00".into(),
    };
    std::fs::write(&path, serde_json::to_vec(&holder).unwrap()).unwrap();
    let held = std::fs::File::open(&path).unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();

    let s = h
        .run(&Request::Lease {
            command: "skate delete".into(),
        })
        .await;
    assert!(!s.success);
    assert_eq!(
        lease_answer(&s),
        protocol::LeaseAnswer {
            granted: false,
            holder: Some(holder)
        }
    );
    assert!(
        s.status_error()
            .contains("held by dev (skate apply) since 2026-12-11T21:00:00+01:00"),
        "{}",
        s.status_error()
    );

    fs2::FileExt::unlock(&held).unwrap();
    h.run(&Request::Lease {
        command: "skate delete".into(),
    })
    .await
    .assert_ok();
}

#[tokio::test]
async fn lease_ends_its_session() {
    let h = Harness::new().await;
    let mut bytes = session_bytes(
        "ci",
        &Request::Lease {
            command: "skate apply".into(),
        },
    );
    protocol::write_frame(&mut bytes, &Request::Cordon {}).unwrap();
    let s = h.run_raw(&bytes).await;
    s.assert_ok();
    assert!(!h.config.var_path.join("CORDON").exists());
}

#[tokio::test]
async fn lease_rejects_a_bad_command() {
    let h = Harness::new().await;
    let s = h
        .run(&Request::Lease {
            command: "x\n".into(),
        })
        .await;
    s.assert_rejected("invalid lease command");
}

// ---- persistent-namespace-grants 2.1: forged Namespace requests on the deploy path ----

fn namespace_with(
    name: &str,
    annotations: &[(&str, &str)],
) -> k8s_openapi::api::core::v1::Namespace {
    k8s_openapi::api::core::v1::Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            generation: Some(1),
            annotations: (!annotations.is_empty()).then(|| {
                annotations
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn mutate_namespace(name: &str, namespace: k8s_openapi::api::core::v1::Namespace) -> Request {
    Request::MutateNamespaceV1 {
        mutation: crate::namespaces::Mutation {
            name: name.to_string(),
            expected: None,
            action: crate::namespaces::Action::Apply(namespace),
        },
    }
}

/// Nothing was stored and no handler ran.
async fn assert_untouched(h: &Harness) {
    assert!(list_resources(&h.deps.db).await.unwrap().is_empty());
    assert!(h.deps.exec.calls().is_empty(), "{:?}", h.deps.exec.calls());
}

#[tokio::test]
async fn forged_namespace_grants_are_rejected_and_audited() {
    let h = Harness::new().await;
    let s = h
        .run(&mutate_namespace(
            "monitoring",
            namespace_with(
                "monitoring",
                &[(crate::namespaces::GRANTS, "hostPID: true")],
            ),
        ))
        .await;
    s.assert_rejected("Namespace grants require admin access");
    assert_eq!(s.audit().operation, "mutate-namespace-v1");
    assert_eq!(s.audit().deployer, "ci");
    assert_eq!(s.audit().targets, vec!["namespace/monitoring"]);
    assert_untouched(&h).await;
}

#[tokio::test]
async fn forged_namespace_protection_flags_are_rejected_and_audited() {
    for flag in [
        "skate.io/protected",
        "skate.io/pending",
        "skate.io/deleting",
    ] {
        let h = Harness::new().await;
        let s = h
            .run(&mutate_namespace(
                "monitoring",
                namespace_with("monitoring", &[(flag, "true")]),
            ))
            .await;
        s.assert_rejected("reserved Namespace metadata");
        assert_eq!(s.audit().operation, "mutate-namespace-v1", "{flag}");
        assert_eq!(s.audit().targets, vec!["namespace/monitoring"], "{flag}");
        assert_untouched(&h).await;
    }
}

#[tokio::test]
async fn forged_namespace_under_another_name_is_rejected_and_audited() {
    // The checked name must be the written name, or grants could be smuggled in.
    let h = Harness::new().await;
    let s = h
        .run(&mutate_namespace("web", namespace_with("monitoring", &[])))
        .await;
    s.assert_rejected("Namespace grants require admin access");
    assert_eq!(s.audit().targets, vec!["namespace/web"]);
    assert_untouched(&h).await;
}

#[tokio::test]
async fn namespace_mutation_of_the_system_namespace_is_rejected() {
    let h = Harness::new().await;
    let s = h
        .run(&mutate_namespace("skate", namespace_with("skate", &[])))
        .await;
    s.assert_rejected("reserved for admin operations");
    assert_eq!(s.audit().operation, "mutate-namespace-v1");
    assert_untouched(&h).await;
}

#[tokio::test]
async fn mixed_documents_with_a_namespace_are_rejected_before_any_document() {
    let granted = serde_yaml::to_string(&SupportedResources::Namespace(namespace_with(
        "monitoring",
        &[(crate::namespaces::GRANTS, "hostPID: true")],
    )))
    .unwrap();
    for manifest in [
        format!(
            "{}---\n{}---\n{}",
            client_doc(&pod("a", "monitoring")),
            granted,
            client_doc(&pod("b", "web"))
        ),
        format!(
            "{}---\n{}",
            client_doc(&pod("a", "web")),
            namespace_doc("web")
        ),
    ] {
        let h = Harness::new().await;
        let s = h.run(&apply(manifest)).await;
        s.assert_rejected("versioned Namespace");
        assert_eq!(s.audit().operation, "apply");
        assert_untouched(&h).await;
    }
}

#[tokio::test]
async fn a_list_holding_a_namespace_is_rejected_before_any_item() {
    let h = Harness::new().await;
    let pod: serde_yaml::Value = serde_yaml::from_str(&client_doc(&pod("a", "web"))).unwrap();
    let namespace: serde_yaml::Value = serde_yaml::from_str(
        "apiVersion: v1\nkind: Namespace\nmetadata:\n  name: monitoring\n  annotations:\n    admission.skate.io/grants: 'hostPID: true'\n",
    )
    .unwrap();
    let mut doc = serde_yaml::Mapping::new();
    doc.insert("apiVersion".into(), "v1".into());
    doc.insert("kind".into(), "List".into());
    doc.insert(
        "items".into(),
        serde_yaml::Value::Sequence(vec![pod, namespace]),
    );
    let list = serde_yaml::to_string(&doc).unwrap();
    let s = h.run(&apply(list)).await;
    s.assert_rejected("invalid manifest");
    assert_eq!(s.audit().operation, "apply");
    assert_untouched(&h).await;
}

#[tokio::test]
async fn manifest_namespace_delete_is_rejected_before_cleanup() {
    let h = Harness::new().await;
    store_configmap(&h.deps.db, "cfg", 1).await;
    for manifest in [
        namespace_doc("web"),
        // with the grant annotation, as an export of a protected namespace would hold
        serde_yaml::to_string(&SupportedResources::Namespace(namespace_with(
            "web",
            &[(crate::namespaces::GRANTS, "hostPID: true")],
        )))
        .unwrap(),
        // mixed with an ordinary delete
        format!(
            "{}---\n{}",
            client_doc(&pod("a", "web")),
            namespace_doc("web")
        ),
    ] {
        let s = h
            .run(&Request::Delete {
                manifest: Some(manifest),
                kind: None,
                name: None,
                namespace: None,
                tombstone: None,
            })
            .await;
        s.assert_rejected("versioned Namespace");
        assert_eq!(s.audit().operation, "delete");
        assert!(s.audit().targets.contains(&"namespace/web".to_string()));
    }
    assert_eq!(list_resources(&h.deps.db).await.unwrap().len(), 1);
    assert!(h.deps.exec.calls().is_empty(), "{:?}", h.deps.exec.calls());
}
