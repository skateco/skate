use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client;
use crate::node_client::NodeClients;
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use anyhow::anyhow;
use clap::Args;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

#[derive(Debug, Args)]
#[command(arg_required_else_help(true))]
pub struct LogArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(short, long, long_help = "Specify if the logs should be streamed.")]
    pub follow: bool,
    #[arg(
        short, default_value_t = - 1, long, long_help = "Lines of recent log file to display. Defaults to -1."
    )]
    pub tail: i32,
    #[arg(long, short, long_help = "Filter by resource namespace")]
    namespace: Option<String>,
    #[arg(name = "POD | TYPE/NAME")]
    identifier: String,
}

pub trait LogsDeps: With<dyn SshManager> {}

pub struct Logs<D: LogsDeps> {
    pub deps: D,
}

impl<D: LogsDeps> Logs<D> {
    pub async fn logs(&self, args: LogArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let mgr = self.deps.get();
        let (conns, errors) = mgr
            .cluster_connect(config.active_cluster(args.config.context.clone())?)
            .await;

        if conns.is_none() {
            if errors.is_some() {
                return Err(anyhow!(errors.unwrap().to_string()).into());
            }
            println!("No connections found");
            return Ok(());
        }

        if errors.is_some() {
            eprintln!("{}", errors.as_ref().unwrap())
        }

        let conns = conns.unwrap();

        let name = args.identifier.clone();

        let ns = args.namespace.clone().unwrap_or("default".to_string());

        let (resource_type, name) = name.split_once("/").unwrap_or(("pod", &name));

        match resource_type {
            "pod" => self.log_pod(&conns, name, ns, &args).await,
            "deployment" => {
                self.log_child_pods(&conns, ResourceType::Deployment, name, ns, &args)
                    .await
            }
            "daemonset" => {
                self.log_child_pods(&conns, ResourceType::DaemonSet, name, ns, &args)
                    .await
            }
            "cronjob" => {
                self.log_journalctl(&conns, ResourceType::CronJob, name, ns, &args)
                    .await
            }
            _ => Err(anyhow!("Unexpected resource type {}", resource_type).into()),
        }
    }

    pub async fn log_pod(
        &self,
        conns: &node_client::NodeClients,
        name: &str,
        _ns: String,
        args: &LogArgs,
    ) -> Result<(), SkateError> {
        let fut: FuturesUnordered<_> = conns
            .clients
            .iter()
            .map(|c| c.logs("pod", name, &_ns, args.follow, args.tail))
            .collect();

        let result: Vec<_> = fut.collect().await;

        if result.iter().all(|r| r.is_err()) {
            return Err(format!(
                "{:?}",
                result
                    .into_iter()
                    .map(|r| r.err().unwrap().to_string())
                    .collect::<Vec<String>>()
            )
            .into());
        }

        for res in result {
            if let Err(e) = res {
                eprintln!("{}", e)
            }
        }

        Ok(())
    }

    pub async fn log_child_pods(
        &self,
        conns: &NodeClients,
        resource_type: ResourceType,
        name: &str,
        ns: String,
        args: &LogArgs,
    ) -> Result<(), SkateError> {
        let kind = resource_type.to_string().to_lowercase();
        let fut: FuturesUnordered<_> = conns
            .clients
            .iter()
            .map(|c| c.logs(&kind, name, &ns, args.follow, args.tail))
            .collect();

        let result: Vec<_> = fut.collect().await;

        if result.iter().all(|r| r.is_err()) {
            return Err(format!(
                "{:?}",
                result
                    .into_iter()
                    .map(|r| r.err().unwrap().to_string())
                    .collect::<Vec<String>>()
            )
            .into());
        }

        for res in result {
            if let Err(e) = res {
                eprintln!("{}", e)
            }
        }

        Ok(())
    }
    pub async fn log_journalctl(
        &self,
        conns: &NodeClients,
        resource_type: ResourceType,
        name: &str,
        ns: String,
        args: &LogArgs,
    ) -> Result<(), SkateError> {
        let kind = resource_type.to_string().to_lowercase();
        let fut: FuturesUnordered<_> = conns
            .clients
            .iter()
            .map(|c| c.logs(&kind, name, &ns, args.follow, args.tail))
            .collect();

        let result: Vec<_> = fut.collect().await;

        if result.iter().all(|r| r.is_err()) {
            return Err(format!(
                "{:?}",
                result
                    .into_iter()
                    .map(|r| r.err().unwrap().to_string())
                    .collect::<Vec<String>>()
            )
            .into());
        }

        for res in result {
            if let Err(e) = res {
                eprintln!("{}", e)
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Pins which request `skate logs` sends each node and when it fails (openspec change
    //! `web-ui-api-describe-logs`, design D5).
    use super::*;
    use crate::config::{Cluster, Node};
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use crate::test_helpers::tempdir::TempDir;
    use async_trait::async_trait;

    struct Ssh {
        clients: Vec<MockNodeClient>,
    }

    #[async_trait]
    impl SshManager for Ssh {
        async fn node_connect(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("node_connect used")
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            let clients = self
                .clients
                .iter()
                .map(|c| Box::new(c.clone()) as Box<dyn NodeClient>)
                .collect();
            (Some(NodeClients { clients }), None)
        }
    }

    struct Deps {
        clients: Vec<MockNodeClient>,
    }
    impl With<dyn SshManager> for Deps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(Ssh {
                clients: self.clients.clone(),
            })
        }
    }
    impl LogsDeps for Deps {}

    /// A config file with one cluster of `n1` and `n2`.
    fn config_file(dir: &TempDir) -> String {
        let node = |name: &str, host: &str, cidr: &str| Node {
            name: name.to_string(),
            host: host.to_string(),
            subnet_cidr: cidr.to_string(),
            ..Default::default()
        };
        let config = Config {
            current_context: Some("test".to_string()),
            clusters: vec![Cluster {
                name: "test".to_string(),
                nodes: vec![
                    node("n1", "127.0.0.1", "20.1.0.0/16"),
                    node("n2", "127.0.0.2", "20.2.0.0/16"),
                ],
                ..Default::default()
            }],
        };
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
        path.to_string_lossy().to_string()
    }

    fn args(
        dir: &TempDir,
        identifier: &str,
        namespace: Option<&str>,
        follow: bool,
        tail: i32,
    ) -> LogArgs {
        LogArgs {
            config: ConfigFileArgs {
                skateconfig: config_file(dir),
                context: None,
            },
            follow,
            tail,
            namespace: namespace.map(str::to_string),
            identifier: identifier.to_string(),
        }
    }

    async fn run(clients: &[MockNodeClient], args: LogArgs) -> Result<(), SkateError> {
        Logs {
            deps: Deps {
                clients: clients.to_vec(),
            },
        }
        .logs(args)
        .await
    }

    #[tokio::test]
    async fn each_identifier_sends_its_kind_to_every_node() {
        let dir = TempDir::new();
        for (identifier, ns, follow, tail, sent) in [
            ("web", None, false, -1, "pod web default false -1"),
            ("pod/web", Some("team"), true, 5, "pod web team true 5"),
            (
                "deployment/api",
                Some("web"),
                false,
                10,
                "deployment api web false 10",
            ),
            (
                "daemonset/agent",
                None,
                true,
                -1,
                "daemonset agent default true -1",
            ),
            (
                "cronjob/backup",
                Some("web"),
                false,
                -1,
                "cronjob backup web false -1",
            ),
        ] {
            let clients = [MockNodeClient::new("n1"), MockNodeClient::new("n2")];
            run(&clients, args(&dir, identifier, ns, follow, tail))
                .await
                .unwrap();
            for c in &clients {
                assert_eq!(
                    c.calls(),
                    vec![("logs".to_string(), sent.to_string())],
                    "{identifier}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_unknown_kind_is_an_error_and_sends_nothing() {
        let dir = TempDir::new();
        let clients = [MockNodeClient::new("n1")];
        let err = run(&clients, args(&dir, "service/api", None, false, -1))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Unexpected resource type service"),
            "{err}"
        );
        assert!(clients[0].calls().is_empty());
    }

    #[tokio::test]
    async fn it_fails_only_when_every_node_fails() {
        let dir = TempDir::new();
        let some = [
            MockNodeClient::new("n1"),
            MockNodeClient::new("n2").failing_logs("no such pod"),
        ];
        run(&some, args(&dir, "web", None, false, -1))
            .await
            .unwrap();

        let all = [
            MockNodeClient::new("n1").failing_logs("no such pod"),
            MockNodeClient::new("n2").failing_logs("no such pod"),
        ];
        let err = run(&all, args(&dir, "web", None, false, -1))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"["no such pod", "no such pod"]"#),
            "{err}"
        );
    }
}
