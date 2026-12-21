//! `skate get all` (openspec `get-all-applyable-yaml`, design D3): every kind `skate apply`
//! takes except Pods, from one refresh, as per-kind tables or as one export that can be
//! applied again.

use crate::admin_session::AdminSession;
use crate::api;
use crate::api::manifest::export_manifest;
use crate::config::Config;
use crate::errors::SkateError;
use crate::get::configmap::ConfigMapListItem;
use crate::get::cronjob::CronListItem;
use crate::get::daemonset::DaemonsetListItem;
use crate::get::deployment::DeploymentListItem;
use crate::get::ingress::IngressListItem;
use crate::get::lister::{Lister, NameFilters, ResourceLister};
use crate::get::pvc::PvcListItem;
use crate::get::secret::SecretListItem;
use crate::get::service::ServiceListItem;
use crate::get::statefulset::StatefulSetListItem;
use crate::get::{Get, GetDeps, GetListV1, GetObjectArgs, OutputFormat};
use crate::node_client::SecretValues;
use crate::object_list_item::ObjectListItem;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::state::state::ClusterState;
use crate::storage::{SKATE_LOCAL_CLASS, SKATE_MOVABLE_CLASS};
use crate::supported_resources::{STORAGE_CLASS_NAMESPACE, SupportedResources};
use crate::util::age;
use anyhow::anyhow;
use clap::Args;
use itertools::Itertools;
use serde::Serialize;
use serde_yaml::Value;
use tabled::settings::Style;
use tabled::{Table, Tabled};

pub(crate) const REDACTED_WARNING: &str =
    "warning: Secret values are redacted; re-run with --show-values for an export you can apply";

pub(crate) const NEAT_HINT: &str = "hint: this output is the stored record and can't be re-applied as is; add --neat for manifests skate apply accepts";

#[derive(Clone, Debug, Args)]
#[command(mut_arg("id", |a| a.hide(true).value_parser(reject_name)))]
pub struct GetAllArgs {
    #[command(flatten)]
    pub(crate) object: GetObjectArgs,
    #[arg(
        long,
        long_help = "Include full Namespace grants and print the Secrets' values instead of `<redacted>`, so an export taken with --neat can be applied. Reads them over the admin credential, so it asks for the sudo password (or takes it from --sudo-password-stdin)."
    )]
    pub(crate) show_values: bool,
}

fn reject_name(_: &str) -> Result<String, String> {
    Err("`get all` takes no resource name".to_string())
}

/// A `get all` row for the cluster-scoped kinds skate records in namespace `skate`.
#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ClusterObjectListItem {
    #[serde(skip)]
    #[tabled(skip)]
    pub namespace: String,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub age: String,
    #[tabled(skip)]
    #[serde(flatten)]
    pub manifest: Value,
}

impl From<ObjectListItem> for ClusterObjectListItem {
    fn from(item: ObjectListItem) -> Self {
        ClusterObjectListItem {
            namespace: item.name.namespace.clone(),
            name: item.name.name.clone(),
            age: age(item.created_at),
            manifest: item.manifest.clone().unwrap_or_default(),
        }
    }
}

impl NameFilters for ClusterObjectListItem {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn namespace(&self) -> String {
        self.namespace.clone()
    }
}

/// One kind's resources, sorted by namespace then name.
pub(crate) struct Section {
    title: &'static str,
    resource_type: ResourceType,
    table: String,
    manifests: Vec<Value>,
}

impl Section {
    fn new<T: Tabled + Serialize + NameFilters>(
        title: &'static str,
        resource_type: ResourceType,
        mut items: Vec<T>,
        neat: bool,
    ) -> Option<Self> {
        if items.is_empty() {
            return None;
        }
        items.sort_by_key(|i| (i.namespace(), i.name()));
        let mut table = Table::new(&items);
        table.with(Style::empty());
        Some(Section {
            title,
            resource_type,
            table: table.to_string(),
            // the items serialize as their stored manifest
            manifests: items
                .iter()
                .map(|i| serde_yaml::to_value(i).expect("failed to serialize manifest"))
                .map(|m| match neat {
                    true => export_manifest(&m),
                    false => m,
                })
                .collect(),
        })
    }
}

/// The rank `skate apply` schedules a kind in (`SupportedResources::apply_rank`).
fn apply_rank(t: &ResourceType) -> u8 {
    let sample = match t {
        ResourceType::Namespace => SupportedResources::Namespace(Default::default()),
        ResourceType::IngressClass => SupportedResources::IngressClass(Default::default()),
        ResourceType::StorageClass => SupportedResources::StorageClass(Default::default()),
        ResourceType::PersistentVolumeClaim => {
            SupportedResources::PersistentVolumeClaim(Default::default())
        }
        ResourceType::Secret => SupportedResources::Secret(Default::default()),
        ResourceType::ConfigMap => SupportedResources::ConfigMap(Default::default()),
        ResourceType::ClusterIssuer => SupportedResources::ClusterIssuer(Default::default()),
        ResourceType::Service => SupportedResources::Service(Default::default()),
        ResourceType::Deployment => SupportedResources::Deployment(Default::default()),
        ResourceType::StatefulSet => SupportedResources::StatefulSet(Default::default()),
        ResourceType::DaemonSet => SupportedResources::DaemonSet(Default::default()),
        ResourceType::CronJob => SupportedResources::CronJob(Default::default()),
        ResourceType::Ingress => SupportedResources::Ingress(Default::default()),
        _ => return u8::MAX,
    };
    sample.apply_rank()
}

/// Every non-empty kind in `state` that `args` selects, in apply order. Implicit PVCs are
/// left out: applying the workload that uses one recreates it. StorageClasses and
/// ClusterIssuers, recorded under `skate`, are included unless another namespace is given.
/// The rows `list` gives for `filter`, each built from an `api` summary.
fn rows<S, T: From<S>>(
    list: fn(&ClusterState, &api::Filter) -> Vec<S>,
    state: &ClusterState,
    filter: &api::Filter,
) -> Vec<T> {
    list(state, filter).into_iter().map(T::from).collect()
}

pub(crate) fn collect_sections(state: &ClusterState, args: &GetObjectArgs) -> Vec<Section> {
    let args = &GetObjectArgs {
        id: None,
        ..args.clone()
    };
    let filter = api::Filter::from(args);
    let pvcs = rows::<_, PvcListItem>(api::pvcs, state, &filter)
        .into_iter()
        .filter(|p| !p.implicit)
        .collect();
    let mut sections = vec![
        Section::new(
            "deployments",
            ResourceType::Deployment,
            rows::<_, DeploymentListItem>(api::deployments, state, &filter),
            args.neat,
        ),
        Section::new(
            "statefulsets",
            ResourceType::StatefulSet,
            rows::<_, StatefulSetListItem>(api::statefulsets, state, &filter),
            args.neat,
        ),
        Section::new(
            "daemonsets",
            ResourceType::DaemonSet,
            rows::<_, DaemonsetListItem>(api::daemonsets, state, &filter),
            args.neat,
        ),
        Section::new(
            "cronjobs",
            ResourceType::CronJob,
            rows::<_, CronListItem>(api::cronjobs, state, &filter),
            args.neat,
        ),
        Section::new(
            "services",
            ResourceType::Service,
            rows::<_, ServiceListItem>(api::services, state, &filter),
            args.neat,
        ),
        Section::new(
            "ingresses",
            ResourceType::Ingress,
            rows::<_, IngressListItem>(api::ingresses, state, &filter),
            args.neat,
        ),
        Section::new(
            "secrets",
            ResourceType::Secret,
            rows::<_, SecretListItem>(api::secrets, state, &filter),
            args.neat,
        ),
        Section::new(
            "configmaps",
            ResourceType::ConfigMap,
            rows::<_, ConfigMapListItem>(api::configmaps, state, &filter),
            args.neat,
        ),
        Section::new(
            "persistentvolumeclaims",
            ResourceType::PersistentVolumeClaim,
            pvcs,
            args.neat,
        ),
    ];
    if args.namespace.is_none() {
        sections.push(Section::new(
            "namespaces",
            ResourceType::Namespace,
            super::namespace::rows(state, args, true),
            args.neat,
        ));
    }
    let ns = args.namespace.as_deref();
    if ns.is_none() || ns == Some(STORAGE_CLASS_NAMESPACE) {
        let skate_ns = GetObjectArgs {
            namespace: Some(STORAGE_CLASS_NAMESPACE.to_string()),
            ..args.clone()
        };
        sections.push(Section::new(
            "ingressclasses",
            ResourceType::IngressClass,
            ResourceLister::<crate::get::ingress::ClassListItem>::new().list(
                ResourceType::IngressClass,
                &skate_ns,
                state,
            ),
            args.neat,
        ));
        let classes = ResourceLister::<ClusterObjectListItem>::new()
            .list(ResourceType::StorageClass, &skate_ns, state)
            .into_iter()
            // built in, never recorded; skip them should one ever be
            .filter(|c| c.name != SKATE_LOCAL_CLASS && c.name != SKATE_MOVABLE_CLASS)
            .collect();
        let issuers = ResourceLister::<ClusterObjectListItem>::new().list(
            ResourceType::ClusterIssuer,
            &skate_ns,
            state,
        );
        sections.push(Section::new(
            "storageclasses",
            ResourceType::StorageClass,
            classes,
            args.neat,
        ));
        sections.push(Section::new(
            "clusterissuers",
            ResourceType::ClusterIssuer,
            issuers,
            args.neat,
        ));
    }
    sections
        .into_iter()
        .flatten()
        .sorted_by_key(|s| apply_rank(&s.resource_type))
        .collect()
}

/// What `get all` prints on stdout.
pub(crate) fn render(
    sections: &[Section],
    output: Option<OutputFormat>,
    namespace: Option<&str>,
) -> String {
    if sections.is_empty() {
        return match namespace {
            Some(ns) => format!("No resources found for namespace {ns}\n"),
            None => "No resources found\n".to_string(),
        };
    }
    let manifests = || sections.iter().flat_map(|s| &s.manifests);
    match output.unwrap_or(OutputFormat::Name) {
        OutputFormat::Name => sections
            .iter()
            .map(|s| format!("{}\n{}\n", s.title, s.table))
            .join("\n"),
        OutputFormat::Yaml => manifests()
            .map(|m| serde_yaml::to_string(m).expect("failed to serialize manifest"))
            .join("---\n"),
        OutputFormat::Json => {
            let items: Vec<&Value> = manifests().collect();
            serde_json::to_string_pretty(&GetListV1 { items: &items })
                .expect("failed to serialize manifests")
                + "\n"
        }
    }
}

/// The stderr warning for an export whose Secrets hold `<redacted>` (design D6).
pub(crate) fn redaction_warning(
    sections: &[Section],
    output: &Option<OutputFormat>,
    show_values: bool,
) -> Option<&'static str> {
    let export = matches!(output, Some(OutputFormat::Yaml | OutputFormat::Json));
    let secrets = sections
        .iter()
        .any(|s| s.resource_type == ResourceType::Secret);
    (export && !show_values && secrets).then_some(REDACTED_WARNING)
}

/// The stderr hint for a yaml or json `get all` without `--neat` (design D6).
pub(crate) fn neat_hint(
    sections: &[Section],
    output: &Option<OutputFormat>,
    neat: bool,
) -> Option<&'static str> {
    let export = matches!(output, Some(OutputFormat::Yaml | OutputFormat::Json));
    (export && !neat && !sections.is_empty()).then_some(NEAT_HINT)
}

impl<D: GetDeps + RefreshDeps> Get<D> {
    pub(crate) async fn get_all(&self, args: GetAllArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.object.config.skateconfig.clone()))?;
        let sections = self
            .all_sections(&config, &args, &AdminSession::for_cli())
            .await?;
        let output = args.object.output.clone();
        print!(
            "{}",
            render(&sections, output.clone(), args.object.namespace.as_deref())
        );
        if let Some(warning) = redaction_warning(&sections, &output, args.show_values) {
            eprintln!("{warning}");
        }
        if let Some(hint) = neat_hint(&sections, &output, args.object.neat) {
            eprintln!("{hint}");
        }
        Ok(())
    }

    /// One refresh: over the admin credential with Secret values for `--show-values`,
    /// otherwise over the deploy path.
    pub(crate) async fn all_sections(
        &self,
        config: &Config,
        args: &GetAllArgs,
        session: &AdminSession,
    ) -> Result<Vec<Section>, SkateError> {
        let cluster = config.active_cluster(args.object.config.context.clone())?;
        let mgr = self.deps.get();
        let (conns, errors) = match args.show_values {
            true => mgr.cluster_connect_admin(cluster).await,
            false => mgr.cluster_connect(cluster).await,
        };
        if let Some(errors) = errors {
            if args.show_values {
                return Err(anyhow!("Incomplete backup: {errors}").into());
            }
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to connect to any node"))?;
        let secret_values = match args.show_values {
            true => SecretValues::Include(session.cluster(&cluster.name)),
            false => SecretValues::Redacted(&InfoScope::everything()),
        };
        let mut state = Refresh::<D>::refreshed_state_with_secret_values(
            &cluster.name,
            &conns,
            config,
            secret_values,
        )
        .await?;
        if args.show_values && args.object.namespace.is_none() {
            super::namespace::full_inventory(&mut state, &conns, session.cluster(&cluster.name))
                .await?;
            crate::namespaces::verify_inventory(&state, None)?;
        }
        Ok(collect_sections(&state, &args.object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::read_manifests;
    use crate::skate::ConfigFileArgs;
    use crate::storage::{HOME_NODE_ANNOTATION, IMPLICIT_LABEL, UID_BASE_ANNOTATION};
    use crate::test_helpers::objects::{node_state, resource_hash, stored_record};
    use crate::test_helpers::tempdir::TempDir;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    /// A pod spec using every Secret reference form, indented by `n` spaces.
    fn pod_spec(n: usize) -> String {
        "containers:\n- name: app\n  image: busybox\n  env:\n  - name: PW\n    valueFrom: {secretKeyRef: {name: db, key: password}}\n  envFrom:\n  - secretRef: {name: app-env}\n  volumeMounts: [{name: certs, mountPath: /certs}]\nvolumes:\n- name: certs\n  secret: {secretName: tls}\n"
            .lines()
            .map(|l| format!("{}{l}\n", " ".repeat(n)))
            .collect()
    }

    fn pvc_state(m: &mut ObjectMeta) {
        let a = m.annotations.get_or_insert_default();
        a.insert(UID_BASE_ANNOTATION.to_string(), "102400000".to_string());
        a.insert(HOME_NODE_ANNOTATION.to_string(), "node-1".to_string());
    }

    /// Records of every exported kind, as the scheduler stores them, plus an implicit PVC
    /// and one of skate's own Deployments, which `get all` leaves out.
    fn records() -> Vec<ObjectListItem> {
        vec![
            stored_record(
                &format!(
                    "apiVersion: apps/v1\nkind: Deployment\nmetadata: {{name: api, namespace: web, labels: {{app: api}}}}\nspec:\n  replicas: 2\n  selector: {{matchLabels: {{app: api}}}}\n  template:\n    metadata: {{labels: {{app: api}}}}\n    spec:\n{}",
                    pod_spec(6)
                ),
                |_| {},
            ),
            stored_record(
                &crate::test_helpers::objects::statefulset_yaml("db", "web", 2, ""),
                |_| {},
            ),
            stored_record(
                &format!(
                    "apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {{name: agent, namespace: default}}\nspec:\n  selector: {{matchLabels: {{app: agent}}}}\n  template:\n    metadata: {{labels: {{app: agent}}}}\n    spec:\n{}",
                    pod_spec(6)
                ),
                |_| {},
            ),
            stored_record(
                &format!(
                    "apiVersion: batch/v1\nkind: CronJob\nmetadata: {{name: backup, namespace: web}}\nspec:\n  schedule: \"0 * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n{}",
                    pod_spec(10)
                ),
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: Service\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {app: api}\n  ports: [{port: 80, targetPort: 8080}]\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec:\n  rules:\n  - host: example.com\n    http:\n      paths:\n      - path: /\n        pathType: Prefix\n        backend: {service: {name: api, port: {number: 80}}}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: hunter2}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: Secret\nmetadata: {name: app-env, namespace: web}\ndata: {TOKEN: c2VjcmV0}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {LOG_LEVEL: debug, app.conf: \"a=1\\n\"}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: db-data, namespace: web}\nspec:\n  storageClassName: fast\n  resources: {requests: {storage: 1Gi}}\n",
                pvc_state,
            ),
            stored_record(
                "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: scratch, namespace: web}\nspec:\n  storageClassName: skate-local\n",
                |m| {
                    pvc_state(m);
                    m.labels
                        .get_or_insert_default()
                        .insert(IMPLICIT_LABEL.to_string(), "true".to_string());
                },
            ),
            stored_record(
                "apiVersion: storage.k8s.io/v1\nkind: StorageClass\nmetadata: {name: fast}\nprovisioner: skate-movable\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: cert-manager.io/v1\nkind: ClusterIssuer\nmetadata: {name: letsencrypt, namespace: skate}\nspec:\n  acme: {email: ops@example.com, server: https://acme.example.com/directory}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: internal, namespace: skate}\nspec:\n  selector: {}\n  template:\n    spec:\n      containers: [{name: app, image: busybox}]\n",
                |_| {},
            ),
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
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    fn args(namespace: Option<&str>) -> GetObjectArgs {
        GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: namespace.map(str::to_string),
            all_namespaces: namespace.is_none(),
            neat: true,
            id: None,
            output: None,
        }
    }

    fn titles(sections: &[Section]) -> Vec<&str> {
        sections.iter().map(|s| s.title).collect()
    }

    #[test]
    fn ingress_class_exports_preserve_only_policy_and_user_metadata() {
        let mut state = state();
        let rows = &mut state.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources;
        rows.extend(crate::test_helpers::objects::class_records());
        rows.push(stored_record(
            include_str!("../../examples/ingress-class.yaml"),
            |m| {
                m.annotations.as_mut().unwrap().insert(
                    "ingressclass.kubernetes.io/is-default-class".into(),
                    "true".into(),
                );
            },
        ));
        let sections = collect_sections(&state, &args(None));
        let classes = sections
            .iter()
            .find(|s| s.title == "ingressclasses")
            .unwrap();
        assert_eq!(classes.manifests.len(), 3);
        assert!(!titles(&collect_sections(&state, &args(Some("web")))).contains(&"ingressclasses"));
        assert!(
            classes
                .table
                .lines()
                .any(|l| l.contains("internal") && l.contains("yes"))
        );
        assert!(
            classes
                .table
                .lines()
                .any(|l| l.contains("vpn") && l.contains("no"))
        );
        let yaml = render(&sections, Some(OutputFormat::Yaml), None);
        assert!(yaml.find("kind: IngressClass").unwrap() < yaml.find("kind: Ingress\n").unwrap());
        let json: serde_json::Value =
            serde_json::from_str(&render(&sections, Some(OutputFormat::Json), None)).unwrap();
        let vpn = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["metadata"]["name"] == "vpn")
            .unwrap();
        assert_eq!(
            vpn["metadata"]["annotations"]["ingressclass.kubernetes.io/is-default-class"],
            "true"
        );
        assert!(vpn["metadata"].get("namespace").is_none());
        for manifest in &classes.manifests {
            assert!(manifest["metadata"].get("labels").is_none());
            let fixed = SupportedResources::try_from(manifest)
                .unwrap()
                .fixup()
                .unwrap();
            assert!(crate::scheduler::needs_admin_path(&fixed));
            assert_eq!(fixed.name().namespace, "skate");
            assert_eq!(
                crate::api::manifest::to_manifest(&fixed.unfixup()).unwrap(),
                *manifest
            );
        }
    }

    #[test]
    fn sections_follow_apply_order_and_skip_internal_and_implicit_resources() {
        let sections = collect_sections(&state(), &args(None));
        assert_eq!(
            titles(&sections),
            [
                "storageclasses",
                "persistentvolumeclaims",
                "secrets",
                "configmaps",
                "clusterissuers",
                "services",
                "deployments",
                "statefulsets",
                "daemonsets",
                "cronjobs",
                "ingresses"
            ]
        );
        let names = |title: &str| -> Vec<String> {
            let s = sections.iter().find(|s| s.title == title).unwrap();
            s.manifests
                .iter()
                .map(|m| m["metadata"]["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names("deployments"), ["api"]);
        assert_eq!(names("statefulsets"), ["db"]);
        assert_eq!(names("persistentvolumeclaims"), ["db-data"]);
        // sorted by namespace, then name
        assert_eq!(names("secrets"), ["app-env", "db"]);
        assert_eq!(names("configmaps"), ["app-config"]);

        // a namespace leaves out the kinds recorded under `skate`
        let web = collect_sections(&state(), &args(Some("web")));
        assert!(!titles(&web).contains(&"storageclasses"));
        assert!(!titles(&web).contains(&"daemonsets"));
        assert!(collect_sections(&state(), &args(Some("empty"))).is_empty());
    }

    #[test]
    fn render_prints_titled_tables_a_yaml_stream_or_a_json_list() {
        let sections = collect_sections(&state(), &args(None));

        let tables = render(&sections, None, None);
        assert!(tables.starts_with("storageclasses\n"), "{tables}");
        assert!(tables.contains("\ndeployments\n"), "{tables}");
        assert!(!tables.contains("pods"), "{tables}");
        assert_eq!(render(&sections, Some(OutputFormat::Name), None), tables);

        let yaml = render(&sections, Some(OutputFormat::Yaml), None);
        assert!(!yaml.contains("kind: List"), "{yaml}");
        assert!(!yaml.contains("skate.io/"), "{yaml}");
        let docs: Vec<&str> = yaml.split("---\n").collect();
        assert_eq!(docs.len(), 12, "{yaml}");
        let secret = docs
            .iter()
            .rposition(|d| d.contains("kind: Secret"))
            .unwrap();
        let deployment = docs
            .iter()
            .position(|d| d.contains("kind: Deployment"))
            .unwrap();
        assert!(secret < deployment, "{yaml}");

        let json: serde_json::Value =
            serde_json::from_str(&render(&sections, Some(OutputFormat::Json), None)).unwrap();
        assert_eq!(json["kind"], "List");
        assert_eq!(json["items"].as_array().unwrap().len(), 12);
        assert_eq!(json["items"][0]["kind"], "StorageClass");

        assert_eq!(
            render(&[], Some(OutputFormat::Yaml), Some("empty")),
            "No resources found for namespace empty\n"
        );
        assert_eq!(render(&[], None, None), "No resources found\n");
    }

    #[test]
    fn redaction_warning_only_for_exports_without_values_that_hold_secrets() {
        let with_secrets = collect_sections(&state(), &args(None));
        let without_secrets: Vec<Section> = collect_sections(&state(), &args(None))
            .into_iter()
            .filter(|s| s.resource_type != ResourceType::Secret)
            .collect();
        let yaml = Some(OutputFormat::Yaml);
        let json = Some(OutputFormat::Json);
        assert_eq!(
            redaction_warning(&with_secrets, &yaml, false),
            Some(REDACTED_WARNING)
        );
        assert_eq!(
            redaction_warning(&with_secrets, &json, false),
            Some(REDACTED_WARNING)
        );
        assert_eq!(redaction_warning(&with_secrets, &yaml, true), None);
        assert_eq!(redaction_warning(&with_secrets, &None, false), None);
        assert_eq!(
            redaction_warning(&with_secrets, &Some(OutputFormat::Name), false),
            None
        );
        assert_eq!(redaction_warning(&without_secrets, &yaml, false), None);
    }

    /// Spec "Export round-trips through apply": re-applying `get all -o yaml` gives every
    /// record the hash it has, so apply plans no change.
    #[test]
    fn yaml_export_reapplies_with_the_stored_hashes() {
        let state = state();
        let yaml = render(
            &collect_sections(&state, &args(None)),
            Some(OutputFormat::Yaml),
            None,
        );
        let dir = TempDir::new();
        let file = dir.path().join("all.yaml");
        std::fs::write(&file, &yaml).unwrap();

        let reapplied = read_manifests(vec![file.to_string_lossy().to_string()]).unwrap();
        assert_eq!(reapplied.len(), 12, "{yaml}");
        let stored = records();
        for r in reapplied {
            let mut fixed = r.fixup().unwrap();
            let rt: ResourceType = (&fixed).into();
            let name = fixed.name();
            let record = stored
                .iter()
                .find(|s| s.resource_type == rt && s.name == name)
                .unwrap_or_else(|| panic!("{rt} {name} is not a stored record"));
            // the PVC scheduler carries the state annotations over from the record
            if let SupportedResources::PersistentVolumeClaim(p) = &mut fixed {
                let kept: k8s_openapi::api::core::v1::PersistentVolumeClaim =
                    serde_yaml::from_value(record.manifest.clone().unwrap()).unwrap();
                p.metadata.annotations = kept.metadata.annotations;
            }
            assert_eq!(resource_hash(&fixed), record.manifest_hash, "{rt} {name}");
        }
    }

    #[test]
    fn sections_print_the_stored_record_without_neat() {
        let raw_args = GetObjectArgs {
            neat: false,
            ..args(None)
        };
        let raw = render(
            &collect_sections(&state(), &raw_args),
            Some(OutputFormat::Yaml),
            None,
        );
        assert!(raw.contains("skate.io/"), "{raw}");
        let neat = render(
            &collect_sections(&state(), &args(None)),
            Some(OutputFormat::Yaml),
            None,
        );
        assert!(!neat.contains("skate.io/"), "{neat}");
    }

    #[test]
    fn neat_hint_only_for_exports_without_neat() {
        let sections = collect_sections(&state(), &args(None));
        let yaml = Some(OutputFormat::Yaml);
        let json = Some(OutputFormat::Json);
        assert_eq!(neat_hint(&sections, &yaml, false), Some(NEAT_HINT));
        assert_eq!(neat_hint(&sections, &json, false), Some(NEAT_HINT));
        assert_eq!(neat_hint(&sections, &yaml, true), None);
        assert_eq!(neat_hint(&sections, &None, false), None);
        assert_eq!(neat_hint(&sections, &Some(OutputFormat::Name), false), None);
        assert_eq!(neat_hint(&[], &yaml, false), None);
    }

    /// Spec "Safe deploy export": over the deploy path, a structured `get all` lists a
    /// grant-free Namespace once, omits the protected one with a warning and leaks no
    /// grants. The admin inventory is never read.
    #[tokio::test]
    async fn deploy_export_warns_and_omits_protected_namespaces() {
        use crate::get::namespace::tests::{
            Deps, assert_no_grants, granted, nodes, plain, redacted, system,
        };
        use crate::test_helpers::cli_cluster::{Nodes, config_args};
        let dir = TempDir::new();
        let mut deploy = records();
        deploy.extend([plain(), redacted(), system()]);
        let nodes = nodes(&deploy, &[plain(), granted(), system()]);
        let get = Get {
            deps: Deps(Nodes::new(nodes.clone())),
        };
        for output in [OutputFormat::Yaml, OutputFormat::Json] {
            let args = GetAllArgs {
                object: GetObjectArgs {
                    config: config_args(&dir, None),
                    output: Some(output.clone()),
                    ..args(None)
                },
                show_values: false,
            };
            let sections = get
                .all_sections(
                    &Config::load(Some(args.object.config.skateconfig.clone())).unwrap(),
                    &args,
                    &AdminSession::with_password(None),
                )
                .await
                .unwrap();
            let text = render(&sections, Some(output.clone()), None);
            assert_no_grants(&text);
            let namespaces = sections
                .iter()
                .find(|s| s.resource_type == ResourceType::Namespace)
                .unwrap();
            let names: Vec<_> = namespaces
                .manifests
                .iter()
                .map(|m| m["metadata"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, ["web"], "{text}");
            // a plain namespace with contents is still exported, before them
            assert_eq!(sections[0].resource_type, ResourceType::Namespace);
            assert!(titles(&sections).contains(&"deployments"));
        }
        // the warning `get all` prints for the omitted document
        let mut state = state();
        let si = state.nodes[0].host_info.as_mut().unwrap();
        si.system_info.as_mut().unwrap().resources = deploy;
        let export = GetObjectArgs {
            output: Some(OutputFormat::Yaml),
            ..args(None)
        };
        let (rows, warnings) = crate::get::namespace::rows_and_warnings(&state, &export, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("warning: omitting protected Namespace monitoring"),
            "{warnings:?}"
        );
        for node in &nodes {
            for (op, arg) in node.calls() {
                assert_eq!(op, "get_node_system_info", "{arg}");
                assert!(arg.starts_with("Redacted"), "{arg}");
            }
        }
    }

    /// Spec "Full backup": with `--show-values` every user Namespace comes from the
    /// admin inventory with its user metadata and complete grants, before every
    /// resource it holds, and IngressClasses still come before Ingresses.
    #[tokio::test]
    async fn admin_backup_puts_granted_namespaces_first_and_classes_before_ingresses() {
        use crate::get::namespace::tests::{Deps, OWNER, granted, nodes, plain, redacted, system};
        use crate::test_helpers::cli_cluster::{Nodes, config_args};
        let dir = TempDir::new();
        let mut deploy = records();
        deploy.extend(crate::test_helpers::objects::class_records());
        deploy.extend([plain(), redacted(), system()]);
        let nodes = nodes(&deploy, &[plain(), granted(), system()]);
        let get = Get {
            deps: Deps(Nodes::new(nodes.clone())),
        };
        let args = GetAllArgs {
            object: GetObjectArgs {
                config: config_args(&dir, None),
                output: Some(OutputFormat::Yaml),
                ..args(None)
            },
            show_values: true,
        };
        let sections = get
            .all_sections(
                &Config::load(Some(args.object.config.skateconfig.clone())).unwrap(),
                &args,
                &AdminSession::with_password(Some("pw".to_string().into())),
            )
            .await
            .unwrap();
        let yaml = render(&sections, Some(OutputFormat::Yaml), None);
        let docs: Vec<Value> = serde_yaml::Deserializer::from_str(&yaml)
            .map(|d| <Value as serde::Deserialize>::deserialize(d).unwrap())
            .collect();
        let kinds: Vec<&str> = docs.iter().map(|d| d["kind"].as_str().unwrap()).collect();
        let namespaces: Vec<&Value> = docs.iter().filter(|d| d["kind"] == "Namespace").collect();
        let names: Vec<_> = namespaces
            .iter()
            .map(|d| d["metadata"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["monitoring", "web"], "{yaml}");
        assert!(kinds[..2].iter().all(|k| *k == "Namespace"), "{kinds:?}");
        let monitoring = &namespaces[0]["metadata"]["annotations"];
        assert_eq!(
            monitoring[crate::namespaces::GRANTS].as_str(),
            Some("hostNetwork: true"),
            "{yaml}"
        );
        assert_eq!(monitoring["owner"].as_str(), Some(OWNER), "{yaml}");
        assert!(monitoring.get("skate.io/protected").is_none(), "{yaml}");
        // the restored Namespace parses with its grants
        let SupportedResources::Namespace(ns) =
            SupportedResources::try_from(namespaces[0]).unwrap()
        else {
            panic!("not a Namespace")
        };
        assert!(
            crate::namespaces::grants(&ns)
                .unwrap()
                .unwrap()
                .host_network
        );
        let first = |kind: &str| kinds.iter().position(|k| *k == kind).unwrap();
        let last = |kind: &str| kinds.iter().rposition(|k| *k == kind).unwrap();
        for workload in [
            "Deployment",
            "StatefulSet",
            "DaemonSet",
            "CronJob",
            "Secret",
        ] {
            assert!(last("Namespace") < first(workload), "{kinds:?}");
        }
        assert!(last("IngressClass") < first("Ingress"), "{kinds:?}");
        for node in &nodes {
            let calls = node.calls();
            assert!(
                calls.contains(&("namespace_inventory".to_string(), "admin".to_string())),
                "{calls:?}"
            );
        }
    }
}
