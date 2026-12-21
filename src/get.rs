mod all;
pub(crate) mod configmap;
pub(crate) mod cronjob;
pub(crate) mod daemonset;
pub(crate) mod deployment;
pub(crate) mod ingress;
pub(crate) mod lister;
pub(crate) mod namespace;
mod node;
#[cfg(test)]
mod pinned;
pub(crate) mod pod;
pub(crate) mod pvc;
pub(crate) mod secret;
pub(crate) mod service;
pub(crate) mod statefulset;

use crate::admin_session::AdminSession;
use crate::api;
use crate::config::Config;
use crate::node_client::SecretValues;
use crate::refresh::Refresh;
use crate::skatelet::protocol::InfoScope;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use strum_macros::EnumString;
use tabled::settings::Style;
use tabled::{Table, Tabled};

use crate::skate::ConfigFileArgs;

use crate::api::manifest::{export_manifest, printable_record};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
pub use crate::get::all::GetAllArgs;
use crate::get::configmap::ConfigMapListItem;
use crate::get::cronjob::CronListItem;
use crate::get::daemonset::DaemonsetListItem;
use crate::get::deployment::DeploymentListItem;
use crate::get::ingress::IngressListItem;
use crate::get::lister::{Lister, NameFilters, ResourceLister};
use crate::get::node::NodeLister;
use crate::get::pod::{PodListItem, neat_pods};
use crate::get::pvc::PvcListItem;
use crate::get::secret::SecretListItem;
use crate::get::service::ServiceListItem;
use crate::get::statefulset::StatefulSetListItem;
use crate::refresh;
use crate::skatelet::database::resource::ResourceType;

#[derive(Debug, Clone, Args)]
pub struct GetArgs {
    #[command(subcommand)]
    commands: GetCommands,
}

#[derive(Clone, Debug, EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum OutputFormat {
    Json,
    Yaml,
    Name,
}

struct GetListV1<'a, T: Serialize> {
    pub items: &'a Vec<T>,
}

impl<'a, T: Serialize> Serialize for GetListV1<'a, T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("GetListV1", 3)?;
        state.serialize_field("apiVersion", "v1")?;
        state.serialize_field("kind", "List")?;
        state.serialize_field("items", &self.items)?;
        state.end()
    }
}

impl OutputFormat {
    /// Prints `value` as json or yaml; `Name` has no table for it and prints yaml.
    pub fn print_serialized<T: Serialize>(self, value: &T) {
        match self {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(value).unwrap()),
            OutputFormat::Yaml | OutputFormat::Name => {
                println!("{}", serde_yaml::to_string(value).unwrap())
            }
        }
    }
    pub fn print_one<T: Tabled + Serialize>(self, object: &T) {
        match self {
            OutputFormat::Json => {
                let json = serde_json::to_string_pretty(object).unwrap();
                println!("{}", json);
            }
            OutputFormat::Yaml => {
                let yaml = serde_yaml::to_string(object).unwrap();
                println!("{}", yaml);
            }
            OutputFormat::Name => {
                let mut table = Table::new(vec![object]);
                table.with(Style::empty());
                println!("{}", table);
            }
        }
    }
    pub fn print_many<T: Tabled + Serialize>(self, objects: &Vec<T>) {
        match self {
            OutputFormat::Json => {
                let json = serde_json::to_string_pretty(&GetListV1 { items: objects }).unwrap();
                println!("{}", json);
            }
            OutputFormat::Yaml => {
                let yaml = serde_yaml::to_string(&GetListV1 { items: objects }).unwrap();
                println!("{}", yaml);
            }
            OutputFormat::Name => {
                let mut table = Table::new(objects);
                table.with(Style::empty());
                println!("{}", table);
            }
        }
    }
}

#[derive(Clone, Debug, Args)]
pub struct GetObjectArgs {
    #[command(flatten)]
    pub(crate) config: ConfigFileArgs,
    #[arg(long, short, long_help = "Filter by resource namespace")]
    pub(crate) namespace: Option<String>,
    #[arg(
        long,
        short = 'A',
        conflicts_with = "namespace",
        long_help = "List resources in every namespace except skate's internal `skate` namespace. This is the default without -n; `get all` also lists StorageClasses, IngressClasses and ClusterIssuers."
    )]
    pub(crate) all_namespaces: bool,
    #[arg(
        long,
        long_help = "With -o yaml or json, print each manifest as you applied it, without what `skate apply` added (the `<name>.<namespace>` form of Secret names and references, `skate.io/*` labels and annotations, `metadata.generation`), so `skate apply -f` accepts it again. Without it, the stored record prints. For pods, prints the manifest each pod was declared with (a directly applied Pod, or its Deployment, StatefulSet, DaemonSet or CronJob template as a Pod) and fails for pods whose original can't be found or no longer matches them; without it, pods print as they run, with what the runtime doesn't report filled in from that manifest. No effect on nodes or tables."
    )]
    pub(crate) neat: bool,
    #[arg()]
    pub(crate) id: Option<String>,
    #[arg(long, short, long_help = "Output format. One of: (json, yaml, name)")]
    pub(crate) output: Option<OutputFormat>,
}

#[derive(Clone, Debug, Args)]
pub struct GetSecretArgs {
    #[command(flatten)]
    object: GetObjectArgs,
    #[arg(
        long,
        long_help = "Show the Secret's values instead of `<redacted>`. Needs a Secret name. Reads them over the admin credential, so it asks for the sudo password (or takes it from --sudo-password-stdin). Output defaults to yaml."
    )]
    show_values: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum GetCommands {
    #[command(aliases(["namespaces","ns"]))]
    Namespace(namespace::GetNamespaceArgs),
    #[command(alias("pods"))]
    Pod(GetObjectArgs),
    #[command(alias("deployments"))]
    Deployment(GetObjectArgs),
    #[command(aliases(["statefulsets", "sts"]))]
    Statefulset(GetObjectArgs),
    #[command(alias("daemonsets"))]
    Daemonset(GetObjectArgs),
    #[command(alias("nodes"))]
    Node(GetObjectArgs),
    #[command()]
    Ingress(GetObjectArgs),
    #[command(alias = "ingressclasses")]
    Ingressclass(GetObjectArgs),
    #[command(alias("cronjobs"))]
    Cronjob(GetObjectArgs),
    #[command(alias("secrets"))]
    Secret(GetSecretArgs),
    #[command(aliases(["configmaps", "cm"]))]
    Configmap(GetObjectArgs),
    #[command(alias("services"))]
    Service(GetObjectArgs),
    #[command(aliases(["pvcs", "persistentvolumeclaim", "persistentvolumeclaims"]))]
    Pvc(GetObjectArgs),
    /// Every resource kind `skate apply` takes, except Pods: Deployments, StatefulSets, DaemonSets,
    /// CronJobs, Services, Ingresses, Secrets, ConfigMaps, PVCs, StorageClasses, IngressClasses and
    /// ClusterIssuers.
    /// With `-o yaml --neat`, the output can be applied again.
    #[command()]
    All(GetAllArgs),
}

pub trait GetDeps: With<dyn SshManager> {}

pub struct Get<D: GetDeps> {
    pub deps: D,
}

impl<D: GetDeps + refresh::RefreshDeps> Get<D> {
    pub async fn get(&self, args: GetArgs) -> Result<(), SkateError> {
        let global_args = args.clone();
        match args.commands {
            GetCommands::Namespace(args) => self.get_namespaces(args).await,
            GetCommands::Pod(args) => self.get_pod(global_args, args).await,
            GetCommands::Deployment(args) => self.get_deployment(global_args, args).await,
            GetCommands::Statefulset(args) => {
                self.get_summaries::<_, StatefulSetListItem>(
                    args,
                    ResourceType::StatefulSet,
                    api::statefulsets,
                )
                .await
            }
            GetCommands::Daemonset(args) => self.get_daemonsets(global_args, args).await,
            GetCommands::Node(args) => self.get_nodes(global_args, args).await,
            GetCommands::Ingressclass(mut args) => {
                args.namespace = Some("skate".into());
                self.get_objects(
                    ResourceType::IngressClass,
                    global_args,
                    args,
                    &ResourceLister::<ingress::ClassListItem>::new(),
                )
                .await
            }
            GetCommands::Ingress(args) => self.get_ingress(global_args, args).await,
            GetCommands::Cronjob(args) => self.get_cronjobs(global_args, args).await,
            GetCommands::Secret(args) => self.get_secrets(global_args, args).await,
            GetCommands::Configmap(args) => {
                self.get_summaries::<_, ConfigMapListItem>(
                    args,
                    ResourceType::ConfigMap,
                    api::configmaps,
                )
                .await
            }
            GetCommands::Service(args) => self.get_services(global_args, args).await,
            GetCommands::All(args) => self.get_all(args).await,
            GetCommands::Pvc(args) => {
                self.get_summaries::<_, PvcListItem>(
                    args,
                    ResourceType::PersistentVolumeClaim,
                    api::pvcs,
                )
                .await
            }
        }
    }

    fn print_objects<T: Tabled + serde::Serialize>(objects: Vec<T>, args: &GetObjectArgs) {
        if objects.is_empty() {
            if args.namespace.as_ref().is_some() {
                println!(
                    "No resources found for namespace {}",
                    args.namespace.as_ref().unwrap()
                );
            } else {
                println!("No resources found");
            }
            return;
        }

        let output_format = args.output.clone().unwrap_or(OutputFormat::Name);
        let one = args.id.is_some() && objects.len() == 1;

        if args.neat && !matches!(output_format, OutputFormat::Name) {
            // the items serialize as their stored manifest
            let manifests: Vec<serde_yaml::Value> = objects
                .iter()
                .map(|o| export_manifest(&serde_yaml::to_value(o).expect("failed to serialize")))
                .collect();
            match one {
                true => output_format.print_serialized(&manifests[0]),
                false => output_format.print_serialized(&GetListV1 { items: &manifests }),
            }
            return;
        }

        if !matches!(output_format, OutputFormat::Name) {
            let records: Vec<serde_yaml::Value> = objects
                .iter()
                .map(|o| printable_record(&serde_yaml::to_value(o).expect("failed to serialize")))
                .collect();
            match one {
                true => output_format.print_serialized(&records[0]),
                false => output_format.print_serialized(&GetListV1 { items: &records }),
            }
            return;
        }

        if one {
            output_format.print_one(&objects[0]);
        } else {
            output_format.print_many(&objects);
        }
    }

    /// Prints the rows `list` gives for `args`' filter, each built from an `api` summary.
    async fn get_summaries<S, T>(
        &self,
        args: GetObjectArgs,
        kind: ResourceType,
        list: fn(&crate::state::state::ClusterState, &api::Filter) -> Vec<S>,
    ) -> Result<(), SkateError>
    where
        T: From<S> + Tabled + serde::Serialize,
    {
        let Some(state) = self
            .refreshed_state(&args, &InfoScope::listing(kind))
            .await?
        else {
            return Ok(());
        };
        let rows: Vec<T> = list(&state, &api::Filter::from(&args))
            .into_iter()
            .map(T::from)
            .collect();
        Self::print_objects(rows, &args);
        Ok(())
    }

    /// The refreshed cluster state for `args`' context, or `None` when no node connects.
    async fn refreshed_state(
        &self,
        args: &GetObjectArgs,
        scope: &InfoScope,
    ) -> Result<Option<crate::state::state::ClusterState>, SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let refreshed =
            crate::api::refreshed_state(&self.deps, &config, args.config.context.clone(), scope)
                .await?;
        if let Some(errors) = refreshed.connect_errors {
            eprintln!("{}", errors)
        }
        Ok(refreshed.state)
    }

    // TODO - move everything in as a resource and remove this
    async fn get_objects<T: Tabled + NameFilters + serde::Serialize>(
        &self,
        resource_type: ResourceType,
        _global_args: GetArgs,
        args: GetObjectArgs,
        lister: &dyn Lister<T>,
    ) -> Result<(), SkateError> {
        let Some(state) = self
            .refreshed_state(&args, &InfoScope::listing(resource_type.clone()))
            .await?
        else {
            return Ok(());
        };

        let objects = lister.list(resource_type, &args, &state);

        Self::print_objects(objects, &args);

        Ok(())
    }

    async fn get_deployment(
        &self,
        _global_args: GetArgs,
        args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        self.get_summaries::<_, DeploymentListItem>(
            args,
            ResourceType::Deployment,
            api::deployments,
        )
        .await
    }

    async fn get_daemonsets(
        &self,
        _global_args: GetArgs,
        args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        self.get_summaries::<_, DaemonsetListItem>(args, ResourceType::DaemonSet, api::daemonsets)
            .await
    }

    async fn get_pod(
        &self,
        _global_args: GetArgs,
        mut args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        let structured = matches!(args.output, Some(OutputFormat::Json | OutputFormat::Yaml));
        if !(args.neat && structured) {
            // the live view: runtime data filled out from the pod's source
            args.neat = false;
            return self
                .get_summaries::<_, PodListItem>(args, ResourceType::Pod, api::pods)
                .await;
        }

        // --neat: the original manifest of each pod, never its live view in its place
        let Some(state) = self
            .refreshed_state(&args, &InfoScope::listing(ResourceType::Pod))
            .await?
        else {
            return Ok(());
        };
        let (pods, unavailable) = neat_pods(&args, &state);
        let output_format = args.output.clone().unwrap_or(OutputFormat::Yaml);
        if pods.is_empty() && unavailable.is_empty() {
            Self::print_objects(Vec::<PodListItem>::new(), &args);
            return Ok(());
        }
        if !pods.is_empty() {
            match args.id.is_some() && pods.len() == 1 && unavailable.is_empty() {
                true => output_format.print_serialized(&pods[0]),
                false => output_format.print_serialized(&GetListV1 { items: &pods }),
            }
        }
        if !unavailable.is_empty() {
            return Err(SkateError::String(unavailable.join("\n")));
        }
        Ok(())
    }

    async fn get_ingress(
        &self,
        _global_args: GetArgs,
        args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        self.get_summaries::<_, IngressListItem>(args, ResourceType::Ingress, api::ingresses)
            .await
    }

    async fn get_cronjobs(
        &self,
        _global_args: GetArgs,
        args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        self.get_summaries::<_, CronListItem>(args, ResourceType::CronJob, api::cronjobs)
            .await
    }

    async fn get_nodes(
        &self,
        global_args: GetArgs,
        mut args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        args.neat = false;
        let lister = NodeLister {};
        self.get_objects(ResourceType::Node, global_args, args, &lister)
            .await
    }

    async fn get_secrets(
        &self,
        _global_args: GetArgs,
        args: GetSecretArgs,
    ) -> Result<(), SkateError> {
        if !args.show_values {
            return self
                .get_summaries::<_, SecretListItem>(args.object, ResourceType::Secret, api::secrets)
                .await;
        }
        let config = Config::load(Some(args.object.config.skateconfig.clone()))?;
        self.get_secret_values(&config, args.object, &AdminSession::for_cli())
            .await
    }

    /// `get secret <name> --show-values`: the deploy path only ever returns redacted
    /// Secrets, so this reads them over the admin credential, elevating with `session`.
    async fn get_secret_values(
        &self,
        config: &Config,
        mut args: GetObjectArgs,
        session: &AdminSession,
    ) -> Result<(), SkateError> {
        if args.id.is_none() {
            return Err(anyhow!("--show-values needs a Secret name").into());
        }
        args.output.get_or_insert(OutputFormat::Yaml);

        let cluster = config.active_cluster(args.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect_admin(cluster).await;
        if let Some(errors) = errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to connect to any node"))?;

        let state = Refresh::<D>::refreshed_state_with_secret_values(
            &cluster.name,
            &conns,
            config,
            SecretValues::Include(session.cluster(&cluster.name)),
        )
        .await?;

        let objects =
            ResourceLister::<SecretListItem>::new().list(ResourceType::Secret, &args, &state);
        Self::print_objects(objects, &args);
        Ok(())
    }

    async fn get_services(
        &self,
        _global_args: GetArgs,
        args: GetObjectArgs,
    ) -> Result<(), SkateError> {
        self.get_summaries::<_, ServiceListItem>(args, ResourceType::Service, api::services)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cluster, Node};
    use crate::node_client::{NodeClientErrors, NodeClients};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use async_trait::async_trait;

    /// Hands out `client` on the admin path only, or on the deploy path only when
    /// `deploy`; the other path panics.
    struct OnePathSsh {
        client: MockNodeClient,
        deploy: bool,
    }

    impl OnePathSsh {
        fn conns(&self, deploy: bool) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            assert_eq!(deploy, self.deploy, "wrong connection path used");
            (
                Some(NodeClients {
                    clients: vec![Box::new(self.client.clone())],
                }),
                None,
            )
        }
    }

    #[async_trait]
    impl SshManager for OnePathSsh {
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
            self.conns(true)
        }
        async fn cluster_connect_admin(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            self.conns(false)
        }
    }

    struct TestDeps {
        client: MockNodeClient,
        deploy: bool,
    }
    impl With<dyn SshManager> for TestDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(OnePathSsh {
                client: self.client.clone(),
                deploy: self.deploy,
            })
        }
    }
    impl GetDeps for TestDeps {}
    impl refresh::RefreshDeps for TestDeps {}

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

    fn args(id: Option<&str>) -> GetObjectArgs {
        GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: Some("homepage".to_string()),
            all_namespaces: false,
            neat: false,
            id: id.map(str::to_string),
            output: None,
        }
    }

    #[tokio::test]
    async fn show_values_reads_secrets_over_the_admin_path() {
        let client = MockNodeClient::new("node-1");
        let get = Get {
            deps: TestDeps {
                client: client.clone(),
                deploy: false,
            },
        };
        get.get_secret_values(
            &config(),
            args(Some("config")),
            &AdminSession::with_password(Some("pw".to_string().into())),
        )
        .await
        .unwrap();
        let calls = client.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "get_node_system_info");
        assert!(calls[0].1.starts_with("Include"), "{calls:?}");
    }

    #[tokio::test]
    async fn show_values_needs_a_secret_name_and_does_not_connect() {
        let client = MockNodeClient::new("node-1");
        let get = Get {
            deps: TestDeps {
                client: client.clone(),
                deploy: false,
            },
        };
        let err = get
            .get_secret_values(
                &config(),
                args(None),
                &AdminSession::with_password(Some("pw".to_string().into())),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("needs a Secret name"), "{err}");
        assert!(client.calls().is_empty());
    }

    #[derive(clap::Parser, Debug)]
    struct GetCli {
        #[command(subcommand)]
        #[allow(unused)]
        command: GetCommands,
    }

    /// Parses `skate get <argv>`.
    fn parse(argv: &[&str]) -> Result<GetCli, clap::Error> {
        use clap::Parser;
        GetCli::try_parse_from([&["get"], argv].concat())
    }

    #[test]
    fn all_namespaces_conflicts_with_namespace() {
        parse(&["pod", "-A"]).unwrap();
        parse(&["pod", "--all-namespaces"]).unwrap();
        let err = parse(&["pod", "-A", "-n", "web"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        let err = parse(&["all", "-A", "-n", "web"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn get_all_parses_and_rejects_a_name() {
        parse(&["all"]).unwrap();
        parse(&["all", "-A", "-o", "yaml", "--show-values"]).unwrap();
        parse(&["all", "-n", "web"]).unwrap();
        let err = parse(&["all", "api"]).unwrap_err();
        assert!(err.to_string().contains("takes no resource name"), "{err}");
    }

    fn all_args(show_values: bool) -> GetAllArgs {
        GetAllArgs {
            object: GetObjectArgs {
                namespace: None,
                ..args(None)
            },
            show_values,
        }
    }

    #[tokio::test]
    async fn get_all_reads_secret_values_only_with_show_values() {
        for show_values in [true, false] {
            // An admin backup also reads the protected Namespace inventory into
            // the node's system info, so the node must report system info.
            let client =
                MockNodeClient::new("node-1").with_host_info(crate::node_client::HostInfo {
                    system_info: Some(Default::default()),
                    ..Default::default()
                });
            let get = Get {
                deps: TestDeps {
                    client: client.clone(),
                    deploy: !show_values,
                },
            };
            get.all_sections(
                &config(),
                &all_args(show_values),
                &AdminSession::with_password(Some("pw".to_string().into())),
            )
            .await
            .unwrap();
            let calls = client.calls();
            assert_eq!(calls[0].0, "get_node_system_info");
            assert_eq!(calls[0].1.starts_with("Include"), show_values, "{calls:?}");
            // Only the admin backup reads the full Namespace inventory, with sudo.
            let expected: &[(&str, &str)] = if show_values {
                &[("namespace_inventory", "admin")]
            } else {
                &[]
            };
            let rest: Vec<(&str, &str)> = calls[1..]
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            assert_eq!(rest, expected, "{calls:?}");
        }
    }
}
