use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::skate::ConfigFileArgs;
use anyhow::anyhow;
use clap::Args;
use std::error::Error;

#[derive(Clone, Debug, Args)]
pub struct CordonArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    node: String,
}

#[derive(Clone, Debug, Args)]
pub struct UncordonArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    node: String,
}

pub trait CordonDeps: With<dyn SshManager> {}

pub struct Cordon<D: CordonDeps> {
    pub deps: D,
}

impl<D: CordonDeps> Cordon<D> {
    pub async fn cordon(&self, args: CordonArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;

        let cluster = config.active_cluster(config.current_context.clone())?;

        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == args.node)
            .ok_or("node not found".to_string())?;

        let mgr = self.deps.get();
        let conn = mgr.node_connect(cluster, node).await?;

        conn.cordon(true).await?;
        Ok(())
    }

    pub async fn uncordon(&self, args: UncordonArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;

        let cluster = config.active_cluster(config.current_context.clone())?;

        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == args.node)
            .ok_or("node not found".to_string())?;

        let mgr = self.deps.get();
        let conn = mgr
            .node_connect(cluster, node)
            .await
            .map_err(|e| -> Box<dyn Error> { anyhow!("{}", e).into() })?;

        conn.cordon(false).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Pins which node `skate cordon` and `uncordon` change (openspec change
    //! `web-ui-api-actions`, design D5).
    use super::*;
    use crate::test_helpers::cli_cluster::{Nodes, config_args};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use crate::test_helpers::tempdir::TempDir;

    #[tokio::test]
    async fn cordon_and_uncordon_change_only_the_named_node() {
        let dir = TempDir::new();
        let nodes = Nodes::new(vec![MockNodeClient::new("n1"), MockNodeClient::new("n2")]);
        let cordon = Cordon {
            deps: nodes.clone(),
        };
        cordon
            .cordon(CordonArgs {
                config: config_args(&dir, None),
                node: "n2".into(),
            })
            .await
            .unwrap();
        cordon
            .uncordon(UncordonArgs {
                config: config_args(&dir, None),
                node: "n2".into(),
            })
            .await
            .unwrap();
        assert!(nodes.current[0].calls().is_empty());
        assert_eq!(
            nodes.current[1].calls(),
            vec![
                ("cordon".to_string(), "true".to_string()),
                ("cordon".to_string(), "false".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn cordon_of_an_unknown_node_fails() {
        let dir = TempDir::new();
        let cordon = Cordon {
            deps: Nodes::new(vec![MockNodeClient::new("n1")]),
        };
        let err = cordon
            .cordon(CordonArgs {
                config: config_args(&dir, None),
                node: "nope".into(),
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("node not found"), "{err}");
    }
}
