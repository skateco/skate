//! The UI's everyday actions as typed, non-printing functions, shared with the CLI
//! (openspec change `web-ui-api-actions`). Callers pick the cluster and own any prompts.
use crate::config::Cluster;
use crate::deps::SshManager;
use crate::errors::SkateError;

/// Cordons (`true`) or uncordons (`false`) `node` of `cluster`.
pub(crate) async fn cordon(
    ssh: &dyn SshManager,
    cluster: &Cluster,
    node: &str,
    cordon: bool,
) -> Result<(), SkateError> {
    let node = cluster
        .nodes
        .iter()
        .find(|n| n.name == node)
        .ok_or("node not found".to_string())?;
    let conn = ssh
        .node_connect(cluster, node)
        .await
        .map_err(|e| SkateError::from(anyhow::anyhow!("{}", e)))?;
    conn.cordon(cordon).await?;
    Ok(())
}
