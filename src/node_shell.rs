use crate::config::{Cluster, Config};
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::skate::ConfigFileArgs;
use clap::Args;

#[derive(Debug, Clone, Args)]
pub struct NodeShellArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg()]
    node_name: String,
    #[arg(allow_hyphen_values = true, last = true)]
    cmd: Vec<String>,
}

pub trait NodeShellDeps: With<dyn SshManager> {}

pub struct NodeShell<D: NodeShellDeps> {
    pub deps: D,
}

impl<D: NodeShellDeps> NodeShell<D> {
    pub async fn node_shell(&self, args: NodeShellArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        self.run(cluster, &args.node_name, &args.cmd).await
    }

    /// Runs `cmd` on the node over the admin credential. The deploy key's forced command
    /// only speaks the gateway protocol, so it can never run a shell command.
    async fn run(
        &self,
        cluster: &Cluster,
        node_name: &str,
        cmd: &[String],
    ) -> Result<(), SkateError> {
        let ssh_mgr = self.deps.get();
        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == node_name)
            .ok_or("failed to find node".to_string())?;
        let conn = ssh_mgr.node_connect_admin(cluster, node).await?;
        conn.execute_stdout(&cmd.join(" "), false, false).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Node;
    use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use async_trait::async_trait;

    /// Hands out the mock client on the admin path only.
    struct AdminOnly(MockNodeClient);

    #[async_trait]
    impl SshManager for AdminOnly {
        async fn node_connect(
            &self,
            _: &Cluster,
            node: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            Err(NodeClientError {
                node_name: node.name.clone(),
                error: "deploy credential used".into(),
            })
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            unimplemented!()
        }
        async fn node_connect_admin(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            Ok(Box::new(self.0.clone()))
        }
    }

    struct Deps(MockNodeClient);
    impl With<dyn SshManager> for Deps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(AdminOnly(self.0.clone()))
        }
    }
    impl NodeShellDeps for Deps {}

    #[tokio::test]
    async fn node_shell_runs_over_the_admin_credential() {
        let client = MockNodeClient::new("node-1");
        let shell = NodeShell {
            deps: Deps(client.clone()),
        };
        let cluster = Cluster {
            nodes: vec![Node {
                name: "node-1".into(),
                host: "10.0.0.1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        shell
            .run(
                &cluster,
                "node-1",
                &["dig".into(), "+short".into(), "x".into()],
            )
            .await
            .unwrap();

        assert_eq!(
            client.calls(),
            vec![("execute_stdout".to_string(), "dig +short x".to_string())]
        );
    }
}
