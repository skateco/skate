use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::skate::ConfigFileArgs;
use clap::Args;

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
        self.set(&args.config, &args.node, true).await
    }

    pub async fn uncordon(&self, args: UncordonArgs) -> Result<(), SkateError> {
        self.set(&args.config, &args.node, false).await
    }

    async fn set(
        &self,
        config: &ConfigFileArgs,
        node: &str,
        cordon: bool,
    ) -> Result<(), SkateError> {
        let loaded = Config::load(Some(config.skateconfig.clone()))?;
        let cluster = loaded.active_cluster(config.context.clone())?;
        crate::api::cordon(&*self.deps.get(), cluster, node, cordon).await
    }
}

#[cfg(test)]
mod tests {
    //! Pins which node `skate cordon` and `uncordon` change (openspec change
    //! `web-ui-api-actions`, design D5).
    use super::*;
    use crate::test_helpers::cli_cluster::{Nodes, OTHER, config_args};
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

    #[tokio::test]
    async fn cordon_honours_context() {
        let dir = TempDir::new();
        let nodes = Nodes::new(vec![MockNodeClient::new("n1")]);
        let cordon = Cordon {
            deps: nodes.clone(),
        };
        cordon
            .cordon(CordonArgs {
                config: config_args(&dir, Some(OTHER)),
                node: "o1".into(),
            })
            .await
            .unwrap();
        assert_eq!(nodes.connected(), vec![OTHER]);
        assert_eq!(
            nodes.other[0].calls(),
            vec![("cordon".to_string(), "true".to_string())]
        );
    }
}
