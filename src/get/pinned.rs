//! Pins what `skate get <kind>` prints, as a table and as `-o json`, so moving each kind
//! onto the `api` module can't change it (openspec change `web-ui-api-groundwork`, design
//! D5). The expected output lives in `testdata/get/<kind>.table` and `.json`; run with
//! `SKATE_UPDATE_PINNED=1` to rewrite them, then review the diff.
//!
//! Lists aren't sorted today (the catalogue is a hash map), so rows are sorted by namespace
//! and name before printing. Every object and pod is three days old, so AGE prints `3d`;
//! `creationTimestamp` in the JSON is masked, since it follows the clock.
use super::GetListV1;
use super::GetObjectArgs;
use super::configmap::ConfigMapListItem;
use super::cronjob::CronListItem;
use super::daemonset::DaemonsetListItem;
use super::deployment::DeploymentListItem;
use super::ingress::IngressListItem;
use super::lister::NameFilters;
use super::pod::PodListItem;
use super::pvc::PvcListItem;
use super::secret::SecretListItem;
use super::service::ServiceListItem;
use super::statefulset::StatefulSetListItem;
use crate::api;
use crate::object_list_item::ObjectListItem;
use crate::skate::ConfigFileArgs;
use crate::skatelet::system::podman::{
    ContainerRuntimeSpec, PodmanContainerInfo, PodmanPodInfo, PodmanPodStatus,
};
use crate::state::state::ClusterState;
use crate::storage::{HOME_NODE_ANNOTATION, UID_BASE_ANNOTATION};
use crate::test_helpers::objects::{node_state, stored_record};
use crate::util::SkateLabels;
use chrono::{DateTime, Duration, Local};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use tabled::settings::Style;
use tabled::{Table, Tabled};

fn three_days_ago() -> DateTime<Local> {
    Local::now() - Duration::days(3) - Duration::hours(1)
}

fn aged(mut item: ObjectListItem) -> ObjectListItem {
    item.created_at = three_days_ago();
    item.updated_at = item.created_at;
    item
}

fn records() -> Vec<ObjectListItem> {
    let pod_spec = "    spec:\n      containers: [{name: app, image: busybox}]\n";
    [
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: api, namespace: web}}\nspec:\n  replicas: 2\n  selector: {{matchLabels: {{app: api}}}}\n  template:\n    metadata: {{labels: {{app: api}}}}\n{pod_spec}"
        ),
        format!(
            "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {{name: agent, namespace: default}}\nspec:\n  selector: {{matchLabels: {{app: agent}}}}\n  template:\n    metadata: {{labels: {{app: agent}}}}\n{pod_spec}"
        ),
        format!(
            "apiVersion: apps/v1\nkind: StatefulSet\nmetadata: {{name: db, namespace: web}}\nspec:\n  replicas: 2\n  selector: {{matchLabels: {{app: db}}}}\n  template:\n    metadata: {{labels: {{app: db}}}}\n{pod_spec}"
        ),
        "apiVersion: batch/v1\nkind: CronJob\nmetadata: {name: backup, namespace: web}\nspec:\n  schedule: \"0 * * * *\"\n  timeZone: Europe/Dublin\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          containers: [{name: app, image: busybox}]\n".to_string(),
        "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports: [{port: 80, targetPort: 8080}]\n".to_string(),
        "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules:\n  - host: example.com\n    http:\n      paths:\n      - path: /\n        pathType: Prefix\n        backend: {service: {name: api, port: {number: 80}}}\n".to_string(),
        "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: hunter2}\n".to_string(),
        "apiVersion: v1\nkind: Secret\nmetadata: {name: app-env, namespace: web}\ndata: {TOKEN: c2VjcmV0, OTHER: c2VjcmV0}\n".to_string(),
        "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {LOG_LEVEL: debug, app.conf: \"a=1\\n\"}\n".to_string(),
        "apiVersion: v1\nkind: Pod\nmetadata: {name: solo, namespace: web}\nspec:\n  containers: [{name: app, image: busybox}]\n".to_string(),
        // skate's own objects, which a list without a namespace or name leaves out
        "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: internal, namespace: skate}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers: [{name: app, image: busybox}]\n".to_string(),
    ]
    .iter()
    .map(|yaml| aged(stored_record(yaml, |_| {})))
    .chain([aged(stored_record(
        "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: fast\n  resources: {requests: {storage: 1Gi}}\n",
        |m| {
            let a = m.annotations.get_or_insert_default();
            a.insert(UID_BASE_ANNOTATION.to_string(), "102400000".to_string());
            a.insert(HOME_NODE_ANNOTATION.to_string(), "node-1".to_string());
        },
    ))])
    .collect()
}

/// A pod named `name` in `namespace`, three days old, with `labels` added to its name
/// and namespace labels and one container per entry of `containers` (status, restarts).
fn pod(
    name: &str,
    namespace: &str,
    status: PodmanPodStatus,
    labels: &[(SkateLabels, &str)],
    containers: &[(&str, usize)],
) -> PodmanPodInfo {
    let podman_name = format!("{name}.{namespace}");
    let mut all_labels = BTreeMap::from([
        (SkateLabels::Name.to_string(), name.to_string()),
        (SkateLabels::Namespace.to_string(), namespace.to_string()),
    ]);
    all_labels.extend(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    PodmanPodInfo {
        id: format!("id-{name}"),
        name: podman_name.clone(),
        status,
        created: three_days_ago(),
        labels: all_labels,
        containers: Some(
            containers
                .iter()
                .enumerate()
                .map(|(i, (status, restarts))| PodmanContainerInfo {
                    id: format!("c{i}"),
                    names: format!("{podman_name}-app{i}"),
                    status: status.to_string(),
                    restart_count: Some(*restarts),
                    runtime: Some(ContainerRuntimeSpec {
                        image: Some("busybox:1.36".to_string()),
                        ..Default::default()
                    }),
                })
                .collect(),
        ),
    }
}

fn pods() -> Vec<PodmanPodInfo> {
    use PodmanPodStatus::*;
    use SkateLabels::{Cronjob, Daemonset, Deployment, Statefulset};
    vec![
        pod(
            "api-1",
            "web",
            Running,
            &[(Deployment, "api")],
            &[("running", 0), ("running", 2)],
        ),
        pod(
            "api-2",
            "web",
            Degraded,
            &[(Deployment, "api")],
            &[("running", 1), ("exited", 5)],
        ),
        pod(
            "sts-db-0",
            "web",
            Running,
            &[(Statefulset, "db")],
            &[("running", 0)],
        ),
        pod(
            "agent-node-1",
            "default",
            Running,
            &[(Daemonset, "agent")],
            &[("running", 0)],
        ),
        pod(
            "backup-123",
            "web",
            Exited,
            &[(Cronjob, "backup")],
            &[("exited", 0)],
        ),
        // applied directly, so its stored record is its source
        pod("solo", "web", Running, &[], &[("running", 0)]),
        // no stored source at all
        pod("stray", "web", Running, &[], &[("running", 3)]),
        pod("coredns", "skate", Running, &[], &[("running", 0)]),
    ]
}

fn state() -> ClusterState {
    let mut node = node_state("node-1");
    let si = node
        .host_info
        .as_mut()
        .unwrap()
        .system_info
        .as_mut()
        .unwrap();
    si.resources = records();
    si.pods = Some(pods());
    ClusterState {
        cluster_name: "pinned".into(),
        pinned_region: None,
        node_rates: Default::default(),
        nodes: vec![node],
    }
}

fn args() -> GetObjectArgs {
    GetObjectArgs {
        config: ConfigFileArgs {
            skateconfig: String::new(),
            context: None,
        },
        namespace: None,
        all_namespaces: false,
        neat: false,
        id: None,
        output: None,
    }
}

/// The table and `-o json` that `get` prints for `rows`, sorted by namespace and name.
fn printed<T: Tabled + Serialize + NameFilters>(mut rows: Vec<T>) -> (String, String) {
    rows.sort_by_key(|r| (r.namespace(), r.name()));
    let mut table = Table::new(&rows);
    table.with(Style::empty());
    let mut json = serde_json::to_value(GetListV1 { items: &rows }).unwrap();
    mask_created(&mut json);
    let json = serde_json::to_string_pretty(&json).unwrap();
    (format!("{table}\n"), format!("{json}\n"))
}

/// Replaces each `creationTimestamp`, which follows the clock, with a placeholder.
fn mask_created(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                match k.as_str() {
                    "creationTimestamp" => *v = "<created>".into(),
                    _ => mask_created(v),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(mask_created),
        _ => {}
    }
}

fn check(kind: &str, (table, json): (String, String)) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/get");
    for (ext, actual) in [("table", table), ("json", json)] {
        let path = dir.join(format!("{kind}.{ext}"));
        if std::env::var_os("SKATE_UPDATE_PINNED").is_some() {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, &actual).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e}; run with SKATE_UPDATE_PINNED=1", path.display()));
        assert_eq!(actual, expected, "{} changed", path.display());
    }
}

/// The rows `get` prints for a kind that lists through `api`.
fn summaries<S, T: From<S>>(list: fn(&ClusterState, &api::Filter) -> Vec<S>) -> Vec<T> {
    list(&state(), &api::Filter::from(&args()))
        .into_iter()
        .map(T::from)
        .collect()
}

#[test]
fn deployments() {
    check(
        "deployment",
        printed(summaries::<_, DeploymentListItem>(api::deployments)),
    );
}

#[test]
fn statefulsets() {
    check(
        "statefulset",
        printed(summaries::<_, StatefulSetListItem>(api::statefulsets)),
    );
}

#[test]
fn daemonsets() {
    check(
        "daemonset",
        printed(summaries::<_, DaemonsetListItem>(api::daemonsets)),
    );
}

#[test]
fn cronjobs() {
    check(
        "cronjob",
        printed(summaries::<_, CronListItem>(api::cronjobs)),
    );
}

#[test]
fn pods_table_and_live_json() {
    check("pod", printed(summaries::<_, PodListItem>(api::pods)));
}

#[test]
fn services() {
    check(
        "service",
        printed(summaries::<_, ServiceListItem>(api::services)),
    );
}

#[test]
fn ingresses() {
    check(
        "ingress",
        printed(summaries::<_, IngressListItem>(api::ingresses)),
    );
}

#[test]
fn pvcs() {
    check("pvc", printed(summaries::<_, PvcListItem>(api::pvcs)));
}

#[test]
fn secrets() {
    check(
        "secret",
        printed(summaries::<_, SecretListItem>(api::secrets)),
    );
}

#[test]
fn configmaps() {
    check(
        "configmap",
        printed(summaries::<_, ConfigMapListItem>(api::configmaps)),
    );
}
