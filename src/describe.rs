use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh;
use crate::refresh::Refresh;
use crate::scheduler::{DefaultScheduler, pvc_label};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::{ClusterState, NodeState};
use crate::storage::{
    describe_stale_copies, pvc_class, pvc_home_node, pvc_implicit, pvc_size, pvc_uid_base,
};
use anyhow::anyhow;
use clap::{Args, Subcommand};
use k8s_openapi::api::core::v1::Node as K8sNode;
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim};

#[derive(Debug, Clone, Args)]
pub struct DescribeArgs {
    #[command(subcommand)]
    commands: DescribeCommands,
}

#[derive(Clone, Debug, Args)]
pub struct DescribeObjectArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(long, short, long_help = "Filter by resource namespace")]
    namespace: Option<String>,
    id: String,
}

#[derive(Clone, Debug, Subcommand)]
pub enum DescribeCommands {
    #[command(alias("pods"))]
    Pod(DescribeObjectArgs),
    #[command(alias("deployments"))]
    Deployment(DescribeObjectArgs),
    #[command(alias("nodes"))]
    Node(DescribeObjectArgs),
    #[command(aliases(["pvcs", "persistentvolumeclaim", "persistentvolumeclaims"]))]
    Pvc(DescribeObjectArgs),
    #[command(aliases(["configmaps", "cm"]))]
    Configmap(DescribeObjectArgs),
}

pub trait Describer<T> {
    fn find(&self, filters: &DescribeObjectArgs, state: &ClusterState) -> Option<T>;
    fn print(&self, item: T);
}

struct NodeDescriber {}

impl Describer<NodeState> for NodeDescriber {
    fn find(&self, filters: &DescribeObjectArgs, state: &ClusterState) -> Option<NodeState> {
        state
            .nodes
            .iter()
            .find(|n| filters.id == n.node_name)
            .cloned()
    }

    fn print(&self, item: NodeState) {
        let k8s_node: K8sNode = (&item).into();
        println!("{}", serde_yaml::to_string(&k8s_node).unwrap());
    }
}

/// A PVC record and the pods that mount it.
pub(crate) struct PvcDescription {
    pvc: PersistentVolumeClaim,
    pods: Vec<(String, String)>,
}

struct PvcDescriber {}

impl Describer<PvcDescription> for PvcDescriber {
    fn find(&self, filters: &DescribeObjectArgs, state: &ClusterState) -> Option<PvcDescription> {
        let ns = filters.namespace.clone().unwrap_or("default".to_string());
        let pvc = DefaultScheduler::pvc_record(state, &ns, &filters.id)?;
        let label = pvc_label(&filters.id);
        let pods = state
            .filter_pods(&|p| p.namespace() == ns && p.labels.contains_key(&label))
            .into_iter()
            .map(|(p, n)| (p.name, n.node_name.clone()))
            .collect();
        Some(PvcDescription { pvc, pods })
    }

    fn print(&self, item: PvcDescription) {
        print!("{}", describe_pvc(&item));
    }
}

fn describe_pvc(item: &PvcDescription) -> String {
    let pvc = &item.pvc;
    let or_none = |v: Option<String>| v.unwrap_or_else(|| "<none>".to_string());
    let mut out = format!(
        "Name:        {}\nNamespace:   {}\nClass:       {}\nHome node:   {}\nUID base:    {}\nSize:        {}\nImplicit:    {}\nMounted by:",
        pvc.metadata.name.clone().unwrap_or_default(),
        pvc.metadata.namespace.clone().unwrap_or_default(),
        or_none(pvc_class(pvc).map(str::to_string)),
        or_none(pvc_home_node(pvc).map(str::to_string)),
        or_none(pvc_uid_base(pvc).map(|b| b.to_string())),
        or_none(pvc_size(pvc)),
        pvc_implicit(pvc),
    );
    if item.pods.is_empty() {
        out.push_str(" <none>\n");
    } else {
        out.push('\n');
        for (pod, node) in &item.pods {
            out.push_str(&format!("  {} on {}\n", pod, node));
        }
    }
    let stale = describe_stale_copies(pvc);
    if !stale.is_empty() {
        out.push_str("Stale copies:\n");
        for copy in stale {
            out.push_str(&format!("  {}\n", copy));
        }
    }
    out
}

struct ConfigMapDescriber {}

impl Describer<ConfigMap> for ConfigMapDescriber {
    fn find(&self, filters: &DescribeObjectArgs, state: &ClusterState) -> Option<ConfigMap> {
        let ns = filters.namespace.clone().unwrap_or("default".to_string());
        state
            .catalogue(
                None,
                &[ResourceType::ConfigMap],
                Some(&ns),
                Some(&filters.id),
            )
            .first()
            .and_then(|i| i.object.manifest.clone())
            .and_then(|m| serde_yaml::from_value(m).ok())
    }

    fn print(&self, item: ConfigMap) {
        print!("{}", describe_configmap(&item));
    }
}

fn describe_configmap(cm: &ConfigMap) -> String {
    let mut out = format!(
        "Name:        {}\nNamespace:   {}\nData\n====\n",
        cm.metadata.name.clone().unwrap_or_default(),
        cm.metadata.namespace.clone().unwrap_or_default(),
    );
    for (key, value) in cm.data.iter().flatten() {
        out.push_str(&format!(
            "{}:\n----\n{}\n",
            key,
            value.trim_end_matches('\n')
        ));
    }
    out
}

pub trait DescribeDeps: With<dyn SshManager> {}

pub struct Describe<D: DescribeDeps> {
    pub deps: D,
}

impl<D: DescribeDeps + refresh::RefreshDeps> Describe<D> {
    pub async fn describe(&self, args: DescribeArgs) -> Result<(), SkateError> {
        let global_args = args.clone();
        match args.commands {
            DescribeCommands::Pod(_p_args) => Ok(()),
            DescribeCommands::Deployment(_d_args) => Ok(()),
            DescribeCommands::Node(n_args) => self.describe_node(global_args, n_args).await,
            DescribeCommands::Pvc(p_args) => {
                self.describe_object(global_args, p_args, &PvcDescriber {})
                    .await
            }
            DescribeCommands::Configmap(c_args) => {
                self.describe_object(global_args, c_args, &ConfigMapDescriber {})
                    .await
            }
        }
    }
    async fn describe_node(
        &self,
        global_args: DescribeArgs,
        args: DescribeObjectArgs,
    ) -> Result<(), SkateError> {
        let inspector = NodeDescriber {};
        self.describe_object(global_args, args, &inspector).await
    }

    async fn describe_object<T>(
        &self,
        _global_args: DescribeArgs,
        args: DescribeObjectArgs,
        inspector: &dyn Describer<T>,
    ) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let mgr = self.deps.get();
        let (conns, errs) = mgr.cluster_connect(cluster).await;
        if errs.is_some() && conns.as_ref().map(|c| c.clients.len()).unwrap_or(0) == 0 {
            return Err(anyhow!("failed to connect to any hosts: {}", errs.unwrap()).into());
        }

        let state = Refresh::<D>::refreshed_state(&cluster.name, &conns.unwrap(), &config).await?;

        let node = inspector.find(&args, &state);

        if let Some(node) = node {
            inspector.print(node)
        };

        if errs.is_some() {
            return Err(anyhow!(
                "failed to connect to some hosts: {}",
                errs.as_ref().unwrap()
            )
            .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::util::SkateLabels;
    use std::path::PathBuf;

    /// What `skate describe <kind> <id> -n <namespace>` prints for `state`, `None` when it
    /// finds nothing (openspec change `web-ui-api-describe-logs`, design D5).
    fn described(
        kind: &str,
        namespace: Option<&str>,
        id: &str,
        state: &ClusterState,
    ) -> Option<String> {
        let args = DescribeObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: namespace.map(str::to_string),
            id: id.to_string(),
        };
        match kind {
            "node" => NodeDescriber {}.find(&args, state).map(|n| {
                let k8s_node: K8sNode = (&n).into();
                format!("{}\n", serde_yaml::to_string(&k8s_node).unwrap())
            }),
            "pvc" => PvcDescriber {}.find(&args, state).map(|d| describe_pvc(&d)),
            "configmap" => ConfigMapDescriber {}
                .find(&args, state)
                .map(|c| describe_configmap(&c)),
            _ => unreachable!(),
        }
    }

    /// Two nodes: `n1` with a PVC, a ConfigMap and a pod mounting the PVC; `n2` empty.
    fn state() -> ClusterState {
        let mut n1 = node_state("n1");
        let si = n1.host_info.as_mut().unwrap().system_info.as_mut().unwrap();
        si.resources = vec![
            stored_record(
                "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: db-data\n  namespace: web\n  annotations: {skate.io/uid-base: \"102400000\", skate.io/home-node: n1}\nspec:\n  storageClassName: skate-local\n  resources: {requests: {storage: 1Gi}}\n",
                |_| {},
            ),
            stored_record(
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: conf, namespace: web}\ndata: {A: one}\n",
                |_| {},
            ),
        ];
        si.pods = Some(vec![crate::skatelet::system::podman::PodmanPodInfo {
            id: "id-db".into(),
            name: "db.web".into(),
            status: crate::skatelet::system::podman::PodmanPodStatus::Running,
            created: chrono::Local::now(),
            labels: std::collections::BTreeMap::from([
                (SkateLabels::Name.to_string(), "db".to_string()),
                (SkateLabels::Namespace.to_string(), "web".to_string()),
                (pvc_label("db-data"), "true".to_string()),
            ]),
            containers: None,
        }]);
        si.cordoned = true;
        let mut n2 = node_state("n2");
        n2.message = Some("disk full".into());
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![n1, n2],
        }
    }

    #[test]
    fn describe_node_prints_the_pinned_yaml() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/describe/node.yaml");
        let actual = described("node", None, "n1", &state()).unwrap()
            + &described("node", None, "n2", &state()).unwrap();
        if std::env::var_os("SKATE_UPDATE_PINNED").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &actual).unwrap();
        }
        assert_eq!(actual, std::fs::read_to_string(&path).unwrap());
        assert_eq!(described("node", None, "nope", &state()), None);
    }

    #[test]
    fn describe_pvc_finds_the_claim_and_the_pods_mounting_it() {
        assert_eq!(
            described("pvc", Some("web"), "db-data", &state()).unwrap(),
            "Name:        db-data\nNamespace:   web\nClass:       skate-local\nHome node:   n1\nUID base:    102400000\nSize:        1Gi\nImplicit:    false\nMounted by:\n  db.web on n1\n"
        );
        // the namespace defaults to `default`
        assert_eq!(described("pvc", None, "db-data", &state()), None);
    }

    #[test]
    fn describe_configmap_finds_it_in_its_namespace() {
        assert_eq!(
            described("configmap", Some("web"), "conf", &state()).unwrap(),
            "Name:        conf\nNamespace:   web\nData\n====\nA:\n----\none\n"
        );
        assert_eq!(described("configmap", None, "conf", &state()), None);
    }

    #[test]
    fn configmap_description_shows_each_key() {
        let cm: ConfigMap = serde_yaml::from_str(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: conf, namespace: web}\ndata: {A: one, b.conf: \"x=1\\n\"}\n",
        )
        .unwrap();
        assert_eq!(
            describe_configmap(&cm),
            "Name:        conf\nNamespace:   web\nData\n====\nA:\n----\none\nb.conf:\n----\nx=1\n"
        );
    }

    #[test]
    fn configmap_commands_parse() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            describe: DescribeCommands,
        }
        let cli = Cli::try_parse_from(["skate", "cm", "conf", "-n", "web"]).unwrap();
        let DescribeCommands::Configmap(args) = cli.describe else {
            panic!("expected configmap")
        };
        assert_eq!(
            (args.id.as_str(), args.namespace.as_deref()),
            ("conf", Some("web"))
        );

        #[derive(Parser)]
        struct DeleteCli {
            #[command(subcommand)]
            delete: crate::delete::DeleteCommands,
        }
        assert!(matches!(
            DeleteCli::try_parse_from(["skate", "configmap", "conf", "-n", "web"])
                .unwrap()
                .delete,
            crate::delete::DeleteCommands::Configmap(_)
        ));
    }

    #[test]
    fn pvc_description_shows_its_fields_and_pods() {
        let pvc: PersistentVolumeClaim = serde_yaml::from_str(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: db-data\n  namespace: web\n  annotations: {skate.io/uid-base: \"102400000\", skate.io/home-node: slop}\nspec:\n  storageClassName: skate-local\n  resources: {requests: {storage: 1Gi}}\n",
        )
        .unwrap();
        let text = describe_pvc(&PvcDescription {
            pvc: pvc.clone(),
            pods: vec![("db.web".into(), "slop".into())],
        });
        assert_eq!(
            text,
            "Name:        db-data\nNamespace:   web\nClass:       skate-local\nHome node:   slop\nUID base:    102400000\nSize:        1Gi\nImplicit:    false\nMounted by:\n  db.web on slop\n"
        );
        let text = describe_pvc(&PvcDescription {
            pvc: pvc.clone(),
            pods: vec![],
        });
        assert!(text.ends_with("Mounted by: <none>\n"), "{text}");

        let mut moved = pvc;
        crate::storage::set_stale_copies(
            &mut moved,
            &std::collections::BTreeMap::from([(
                "flim".to_string(),
                (chrono::Utc::now() - chrono::Duration::days(2))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            )]),
        );
        let text = describe_pvc(&PvcDescription {
            pvc: moved,
            pods: vec![],
        });
        assert!(
            text.ends_with("Mounted by: <none>\nStale copies:\n  flim (2d)\n"),
            "{text}"
        );
    }
}
