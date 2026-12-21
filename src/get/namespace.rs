use super::{Get, GetDeps, GetObjectArgs, OutputFormat};
use crate::admin_session::{AdminSession, ClusterAdmin};
use crate::config::Config;
use crate::errors::SkateError;
use crate::get::lister::NameFilters;
use crate::namespaces::{GRANTS, deleting, pending, protected};
use crate::node_client::NodeClients;
use crate::refresh::{Refresh, RefreshDeps};
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::state::state::ClusterState;
use anyhow::anyhow;
use clap::Args;
use serde::Serialize;
use tabled::Tabled;

#[derive(Clone, Debug, Args)]
pub struct GetNamespaceArgs {
    #[command(flatten)]
    object: GetObjectArgs,
    /// Read full Namespace grants using the admin credential and password sudo.
    #[arg(long)]
    show_grants: bool,
}

#[derive(Tabled, Serialize)]
#[tabled(rename_all = "UPPERCASE")]
pub(super) struct Row {
    #[serde(skip)]
    name: String,
    #[serde(skip)]
    protected: bool,
    #[serde(skip)]
    status: &'static str,
    #[tabled(skip)]
    #[serde(flatten)]
    manifest: serde_yaml::Value,
}

impl NameFilters for Row {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn namespace(&self) -> String {
        String::new()
    }
}

pub(super) fn rows(state: &ClusterState, args: &GetObjectArgs, all: bool) -> Vec<Row> {
    let export = matches!(args.output, Some(OutputFormat::Yaml | OutputFormat::Json));
    let mut result = vec![];
    for item in state.catalogue(None, &[ResourceType::Namespace], None, args.id.as_deref()) {
        let row = item.object;
        let name = &row.name.name;
        if all && name == "skate" {
            continue;
        }
        let Some(manifest) = &row.manifest else {
            continue;
        };
        let status = if deleting(row) {
            "Deleting"
        } else if pending(row) {
            "Pending"
        } else {
            "Active"
        };
        if export {
            if status != "Active" || name == "skate" {
                eprintln!("warning: omitting {status} Namespace {name} from export");
                continue;
            }
            if protected(row) && manifest["metadata"]["annotations"].get(GRANTS).is_none() {
                eprintln!(
                    "warning: omitting protected Namespace {name}. Use get namespace --show-grants or get all --show-values for a complete export"
                );
                continue;
            }
        }
        result.push(Row {
            name: name.clone(),
            status,
            protected: protected(row),
            manifest: manifest.clone(),
        });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

impl<D: GetDeps + RefreshDeps> Get<D> {
    pub(super) async fn get_namespaces(&self, args: GetNamespaceArgs) -> Result<(), SkateError> {
        let mut object = args.object;
        if object.namespace.is_some() {
            return Err(anyhow!("Namespace is cluster-scoped, omit -n").into());
        }
        let config = Config::load(Some(object.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(object.config.context.clone())?;
        let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
        if let Some(errors) = errors {
            return Err(anyhow!("Cannot verify all Namespace copies: {errors}").into());
        }
        let conns = conns.ok_or_else(|| anyhow!("no connected nodes"))?;
        let mut state = Refresh::<D>::refreshed_state(
            &cluster.name,
            &conns,
            &config,
            &InfoScope::of(&[ResourceType::Namespace]),
        )
        .await?;
        if args.show_grants {
            object.output.get_or_insert(OutputFormat::Yaml);
            full_inventory(
                &mut state,
                &conns,
                AdminSession::for_cli().cluster(&cluster.name),
            )
            .await?;
        }
        let rows = rows(&state, &object, false);
        if rows.is_empty() && object.id.is_some() {
            return Err(
                anyhow!("Namespace {} unavailable for this view", object.id.unwrap()).into(),
            );
        }
        Self::print_objects(rows, &object);
        Ok(())
    }
}

/// Keep authenticated documents local to the command. UI and general refresh
/// always use the redacted inventory, including when fetching Secret values.
pub(crate) async fn full_inventory(
    state: &mut ClusterState,
    conns: &NodeClients,
    admin: ClusterAdmin<'_>,
) -> Result<(), SkateError> {
    for node in &mut state.nodes {
        let name = &node.node_name;
        let conn = conns
            .find(name)
            .ok_or_else(|| anyhow!("missing node {name}"))?;
        let inventory = conn
            .namespace_inventory(Some(admin))
            .await
            .map_err(|e| anyhow!("{name}: {e}"))?;
        let info = node
            .host_info
            .as_mut()
            .and_then(|h| h.system_info.as_mut())
            .ok_or_else(|| anyhow!("missing inventory on {name}"))?;
        info.resources
            .retain(|r| r.resource_type != ResourceType::Namespace);
        info.resources.extend(inventory);
    }
    Ok(())
}
