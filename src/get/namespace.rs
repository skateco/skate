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
    let (rows, warnings) = rows_and_warnings(state, args, all);
    for warning in warnings {
        eprintln!("{warning}");
    }
    rows
}

/// The rows for `args`, and the stderr warnings for the Namespaces an export omits.
pub(super) fn rows_and_warnings(
    state: &ClusterState,
    args: &GetObjectArgs,
    all: bool,
) -> (Vec<Row>, Vec<String>) {
    let export = matches!(args.output, Some(OutputFormat::Yaml | OutputFormat::Json));
    let mut result = vec![];
    let mut warnings = vec![];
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
                warnings.push(format!(
                    "warning: omitting {status} Namespace {name} from export"
                ));
                continue;
            }
            if protected(row) && manifest["metadata"]["annotations"].get(GRANTS).is_none() {
                warnings.push(format!(
                    "warning: omitting protected Namespace {name}. Use get namespace --show-grants or get all --show-values for a complete export"
                ));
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
    (result, warnings)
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::deps::{SshManager, With};
    use crate::object_list_item::ObjectListItem;
    use crate::test_helpers::cli_cluster::{Nodes, config_args};
    use crate::test_helpers::objects::node_state;
    use crate::test_helpers::ssh_mocks::{MockNodeClient, namespace_record};
    use crate::test_helpers::tempdir::TempDir;
    use k8s_openapi::api::core::v1::Namespace;

    /// A user annotation of the granted Namespace, which the deploy view must hide too.
    pub(crate) const OWNER: &str = "ops-pager";

    fn record(yaml: &str) -> ObjectListItem {
        namespace_record(&serde_yaml::from_str::<Namespace>(yaml).unwrap())
    }

    /// Grant-free `web`, as both views report it.
    pub(crate) fn plain() -> ObjectListItem {
        record("metadata: {name: web, generation: 1, labels: {team: web}}")
    }

    /// `monitoring` with its grants, as the admin inventory reports it.
    pub(crate) fn granted() -> ObjectListItem {
        record(&format!(
            "metadata:\n  name: monitoring\n  generation: 3\n  annotations:\n    {GRANTS}: 'hostNetwork: true'\n    owner: {OWNER}\n"
        ))
    }

    /// `monitoring` as the deploy inventory reports it: name, generation and status.
    pub(crate) fn redacted() -> ObjectListItem {
        record(
            "metadata: {name: monitoring, generation: 3, annotations: {skate.io/protected: 'true'}}",
        )
    }

    /// The system record, as the deploy inventory reports it.
    pub(crate) fn system() -> ObjectListItem {
        record("metadata: {name: skate, generation: 1, annotations: {skate.io/protected: 'true'}}")
    }

    /// No leak of `monitoring`'s grants or user metadata in `text`.
    pub(crate) fn assert_no_grants(text: &str) {
        assert!(!text.contains("hostNetwork"), "{text}");
        assert!(!text.contains(GRANTS), "{text}");
        assert!(!text.contains(OWNER), "{text}");
    }

    /// Mock nodes `n1` and `n2` whose deploy reads report `deploy` and whose
    /// Namespace inventory holds `inventory` (redacted unless read as admin).
    pub(crate) fn nodes(
        deploy: &[ObjectListItem],
        inventory: &[ObjectListItem],
    ) -> Vec<MockNodeClient> {
        ["n1", "n2"]
            .map(|name| {
                let mut host = node_state(name).host_info.unwrap();
                host.system_info.as_mut().unwrap().resources = deploy.to_vec();
                MockNodeClient::new(name)
                    .with_host_info(host)
                    .with_namespaces(inventory.to_vec())
            })
            .to_vec()
    }

    /// `Nodes` for `get`, which only `apply` and others implement deps for.
    #[derive(Clone)]
    pub(crate) struct Deps(pub Nodes);
    impl With<dyn SshManager> for Deps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(self.0.clone())
        }
    }
    impl GetDeps for Deps {}
    impl RefreshDeps for Deps {}

    fn state(rows: Vec<ObjectListItem>) -> ClusterState {
        let mut node = node_state("n1");
        node.host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = rows;
        ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node],
        }
    }

    fn object(
        config: crate::skate::ConfigFileArgs,
        id: Option<&str>,
        output: Option<OutputFormat>,
    ) -> GetObjectArgs {
        GetObjectArgs {
            config,
            namespace: None,
            all_namespaces: false,
            neat: false,
            id: id.map(str::to_string),
            output,
        }
    }

    /// Task 2.3: the deploy listing shows each name and its protection status, and the
    /// structured output omits protected records with a warning.
    #[test]
    fn deploy_rows_show_protection_status_and_never_grants() {
        let dir = TempDir::new();
        let state = state(vec![plain(), redacted(), system()]);

        let table_rows = rows(&state, &object(config_args(&dir, None), None, None), false);
        let names: Vec<_> = table_rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["monitoring", "skate", "web"]);
        let table = tabled::Table::new(&table_rows).to_string();
        assert_no_grants(&table);
        let line = |name: &str| table.lines().find(|l| l.contains(name)).unwrap();
        assert!(line("monitoring").contains("true"), "{table}");
        assert!(line("skate").contains("true"), "{table}");
        assert!(line("web").contains("false"), "{table}");

        for output in [OutputFormat::Yaml, OutputFormat::Json] {
            let args = object(config_args(&dir, None), None, Some(output.clone()));
            let (export, warnings) = rows_and_warnings(&state, &args, false);
            let names: Vec<_> = export.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, ["web"], "{output:?}");
            assert!(
                warnings
                    .iter()
                    .any(|w| w.starts_with("warning: omitting protected Namespace monitoring")),
                "{warnings:?}"
            );
            let text =
                serde_json::to_string(&export.iter().map(|r| &r.manifest).collect::<Vec<_>>())
                    .unwrap();
            assert!(!text.contains("monitoring"), "{text}");
            assert_no_grants(&text);
        }
    }

    /// Task 3.3: over the deploy path, `get namespace` lists and exports grant-free
    /// records, never reads the admin inventory, and fails for a protected record's
    /// manifest with "unavailable for this view".
    #[tokio::test]
    async fn deploy_get_namespace_never_reads_grants() {
        let dir = TempDir::new();
        let nodes = nodes(
            &[plain(), redacted(), system()],
            &[plain(), granted(), system()],
        );
        let get = Get {
            deps: Deps(Nodes::new(nodes.clone())),
        };
        let run = |id: Option<&str>, output: Option<OutputFormat>, neat: bool| {
            get.get_namespaces(GetNamespaceArgs {
                object: GetObjectArgs {
                    neat,
                    ..object(config_args(&dir, None), id, output)
                },
                show_grants: false,
            })
        };
        run(None, None, false).await.unwrap();
        run(Some("monitoring"), None, false).await.unwrap();
        run(Some("web"), Some(OutputFormat::Yaml), true)
            .await
            .unwrap();
        run(None, Some(OutputFormat::Json), false).await.unwrap();
        for (output, neat) in [
            (OutputFormat::Yaml, false),
            (OutputFormat::Yaml, true),
            (OutputFormat::Json, false),
        ] {
            let err = run(Some("monitoring"), Some(output), neat)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.ends_with("Namespace monitoring unavailable for this view"),
                "{err}"
            );
        }
        for node in &nodes {
            for (op, arg) in node.calls() {
                assert_eq!(op, "get_node_system_info", "{arg}");
                assert!(arg.starts_with("Redacted"), "{arg}");
            }
        }
    }
}
