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
                capture: Capture::None,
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

/// A Namespace as the client sends it (the k8s yaml parser doesn't accept Namespaces).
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
    }
}

fn delete_named(kind: &str, name: &str, namespace: &str) -> Request {
    Request::Delete {
        manifest: None,
        kind: Some(kind.into()),
        name: Some(name.into()),
        namespace: Some(namespace.into()),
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
    })
    .await
    .assert_rejected("either a manifest or");
    assert!(h.deps.exec.calls().is_empty());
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
async fn get_info_returns_system_info() {
    let h = Harness::new().await;
    let s = h.run(&Request::GetInfo {}).await;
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
impl WithPolicy for SecretStoreDeps {
    fn get_policy(&self) -> Result<Policy, anyhow::Error> {
        Ok(no_grants())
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
    let s = run_with(&deps, &h.config, &session_bytes("ci", &Request::GetInfo {})).await;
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
async fn apply_doc_without_namespace_defaults_to_default() {
    let h = Harness::new().await;
    // a Namespace has no metadata.namespace; skate defaults it to "default"
    let doc = namespace_doc("web");
    let r = &parse_resources(&doc).unwrap()[0];
    assert_eq!(
        resource_namespaces(r),
        BTreeSet::from(["default".to_string(), "web".to_string()])
    );
    let s = h.run(&apply(doc)).await;
    s.assert_ok();
    assert_eq!(s.audit().targets, vec!["namespace/default/web"]);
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
