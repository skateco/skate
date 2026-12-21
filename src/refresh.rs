use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::node_client::{NodeClients, SecretValues};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::state::state::{ClusterState, NodeStatus};
use crate::util::{CHECKBOX_EMOJI, CROSS_EMOJI};
use anyhow::anyhow;
use clap::Args;
use itertools::{Either, Itertools};

#[derive(Debug, Args)]
pub struct RefreshArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(long, long_help = "print state as json to stdout")]
    pub json: bool,
}

pub trait RefreshDeps: With<dyn SshManager> {}

pub struct Refresh<D: RefreshDeps> {
    pub deps: D,
}

impl<D: RefreshDeps> Refresh<D> {
    pub async fn refresh(&self, args: RefreshArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig))?;
        let cluster = config.active_cluster(args.config.context)?;

        let mgr = self.deps.get();
        let (clients, errors) = mgr.cluster_connect(cluster).await;

        if errors.is_some() {
            eprintln!();
            eprintln!("{}", errors.expect("should have had errors"))
        }

        if clients.is_none() {
            return Err(anyhow!("failed to connect to any hosts").into());
        }
        let clients = clients.expect("should have had clients");

        let state =
            Self::refreshed_state(&cluster.name, &clients, &config, &InfoScope::everything())
                .await
                .expect("failed to refresh state");

        if args.json {
            serde_json::to_writer(std::io::stdout(), &state)?;
        } else {
            for node in &(state.nodes) {
                let emoji = match node.status {
                    NodeStatus::Unhealthy => CROSS_EMOJI,
                    NodeStatus::Healthy => CHECKBOX_EMOJI,
                    NodeStatus::Unknown => ' ',
                };
                println!("node {} {} - {} ", node.node_name, node.status, emoji)
            }
        }

        Ok(())
    }

    /// The cluster as the nodes report it, limited to what `scope` asks for: build it with
    /// one of [`InfoScope`]'s builders for what the command uses (openspec change
    /// `scoped-refresh`, D3).
    pub async fn refreshed_state(
        cluster_name: &str,
        conns: &NodeClients,
        config: &Config,
        scope: &InfoScope,
    ) -> Result<ClusterState, SkateError> {
        Self::refreshed_state_with_secret_values(
            cluster_name,
            conns,
            config,
            SecretValues::Redacted(scope),
        )
        .await
    }

    pub async fn refreshed_state_with_secret_values(
        cluster_name: &str,
        conns: &NodeClients,
        config: &Config,
        secret_values: SecretValues<'_>,
    ) -> Result<ClusterState, SkateError> {
        let host_infos = conns.get_nodes_system_info(secret_values).await;
        let (healthy_host_infos, errors): (Vec<_>, Vec<SkateError>) =
            host_infos.into_iter().partition_map(|r| match r {
                Ok(r) => Either::Left(r),
                Err(e) => Either::Right(e.into()),
            });

        if !errors.is_empty() {
            return Err(SkateError::Multi(errors));
        }

        let mut state = Self::cached_state(cluster_name);
        let _ = state.reconcile_all_nodes(cluster_name, config, &healthy_host_infos)?;
        Ok(state)
    }

    /// An empty state for the cluster, which a refresh fills from the nodes. Nothing is
    /// cached between commands (openspec change `scoped-refresh`, D6).
    pub(crate) fn cached_state(cluster_name: &str) -> ClusterState {
        ClusterState {
            cluster_name: cluster_name.to_string(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![],
        }
    }
}

/// Workload kinds: placing or removing one involves pods, PVCs and node capacity.
const WORKLOADS: [ResourceType; 5] = [
    ResourceType::Pod,
    ResourceType::Deployment,
    ResourceType::StatefulSet,
    ResourceType::DaemonSet,
    ResourceType::CronJob,
];

/// What each command asks the nodes for (openspec change `scoped-refresh`, D3). A
/// command picks one of these, so the choice of what it fetches lives here.
impl InfoScope {
    /// Only `kinds`, without pods or host figures.
    pub fn of(kinds: &[ResourceType]) -> Self {
        InfoScope {
            kinds: Some(dedup(kinds.to_vec())),
            pods: false,
            host: false,
            pod_names: None,
        }
    }

    /// What listing or describing `kind` uses: the kind, plus pods where its rows count
    /// or show them, and host figures for nodes.
    pub fn listing(kind: ResourceType) -> Self {
        match kind {
            // a pod's row and its source come from its workload's stored manifest
            ResourceType::Pod => InfoScope {
                pods: true,
                ..InfoScope::of(&WORKLOADS)
            },
            ResourceType::Deployment
            | ResourceType::StatefulSet
            | ResourceType::DaemonSet
            | ResourceType::CronJob
            | ResourceType::PersistentVolumeClaim => InfoScope {
                pods: true,
                ..InfoScope::of(&[kind])
            },
            ResourceType::Node => InfoScope {
                pods: true,
                host: true,
                ..InfoScope::of(&[])
            },
            _ => InfoScope::of(&[kind]),
        }
    }

    /// What planning `kinds` onto nodes uses (`apply`, `rollout restart`): the kinds,
    /// plus, for workloads and PVCs, the pods, PVCs, StorageClasses and node capacity
    /// that placement reads.
    pub fn placing(kinds: &[ResourceType]) -> Self {
        let mut scope = InfoScope::of(kinds);
        if kinds
            .iter()
            .any(|k| WORKLOADS.contains(k) || *k == ResourceType::PersistentVolumeClaim)
        {
            scope = InfoScope {
                pods: true,
                host: true,
                ..InfoScope::of(
                    &[
                        kinds,
                        &[
                            ResourceType::PersistentVolumeClaim,
                            ResourceType::StorageClass,
                        ],
                    ]
                    .concat(),
                )
            };
        }
        if kinds.contains(&ResourceType::Ingress)
            && let Some(requested) = scope.kinds.as_mut()
            && !requested.contains(&ResourceType::IngressClass)
        {
            requested.push(ResourceType::IngressClass);
        }
        scope
    }

    /// What removing `kinds` uses: the kinds, plus pods for workloads and PVCs, whose
    /// delete checks what mounts them, and CronJobs for PVCs, which they mount between
    /// runs too.
    pub fn removing(kinds: &[ResourceType]) -> Self {
        let pvc = kinds.contains(&ResourceType::PersistentVolumeClaim);
        let kinds = if pvc {
            [kinds, &[ResourceType::CronJob]].concat()
        } else {
            kinds.to_vec()
        };
        InfoScope {
            pods: pvc || kinds.iter().any(|k| WORKLOADS.contains(k)),
            ..InfoScope::of(&kinds)
        }
    }
}

fn dedup(mut kinds: Vec<ResourceType>) -> Vec<ResourceType> {
    let mut seen = vec![];
    kinds.retain(|k| {
        let new = !seen.contains(k);
        if new {
            seen.push(k.clone());
        }
        new
    });
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;
    use ResourceType::*;

    fn kinds(scope: &InfoScope) -> Vec<ResourceType> {
        scope.kinds.clone().expect("a scoped list of kinds")
    }

    #[test]
    fn listing_a_kind_asks_for_it_and_what_its_rows_count() {
        let s = InfoScope::listing(Secret);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![Secret], false, false));
        let s = InfoScope::listing(Service);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![Service], false, false));
        let s = InfoScope::listing(Deployment);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![Deployment], true, false));
        let s = InfoScope::listing(PersistentVolumeClaim);
        assert!(s.pods);
        // a pod's source is its workload's stored manifest
        let s = InfoScope::listing(Pod);
        assert_eq!(
            kinds(&s),
            vec![Pod, Deployment, StatefulSet, DaemonSet, CronJob]
        );
        assert!(s.pods && !s.host);
        let s = InfoScope::listing(Node);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![], true, true));
    }

    #[test]
    fn placing_workloads_adds_what_placement_reads() {
        let s = InfoScope::placing(&[Deployment, Service]);
        assert_eq!(
            kinds(&s),
            vec![Deployment, Service, PersistentVolumeClaim, StorageClass]
        );
        assert!(s.pods && s.host);
        assert!(!s.includes(&Secret) && !s.includes(&Ingress));
        // a Secret or an Ingress alone needs nothing else
        let s = InfoScope::placing(&[Secret]);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![Secret], false, false));
        let s = InfoScope::placing(&[Ingress, Ingress]);
        assert_eq!(kinds(&s), vec![Ingress, IngressClass]);
        let s = InfoScope::placing(&[PersistentVolumeClaim]);
        assert!(s.pods && s.host && s.includes(&StorageClass));
    }

    #[test]
    fn removing_a_workload_or_pvc_lists_pods() {
        assert!(InfoScope::removing(&[PersistentVolumeClaim]).pods);
        assert!(InfoScope::removing(&[PersistentVolumeClaim]).includes(&CronJob));
        assert!(!InfoScope::removing(&[DaemonSet]).includes(&CronJob));
        assert!(InfoScope::removing(&[DaemonSet]).pods);
        let s = InfoScope::removing(&[ConfigMap]);
        assert_eq!((kinds(&s), s.pods, s.host), (vec![ConfigMap], false, false));
    }

    #[test]
    fn everything_includes_every_kind() {
        let s = InfoScope::everything();
        assert!(s.pods && s.host && s.kinds.is_none());
        assert!(s.includes(&Namespace) && s.includes(&Secret));
    }

    #[test]
    fn a_refresh_starts_empty_and_leaves_no_state_file() {
        let name = "scoped-refresh-test-cluster";
        let state = Refresh::<crate::deps::SkateDeps>::cached_state(name);
        assert_eq!(state.cluster_name, name);
        assert!(state.nodes.is_empty());
        let file = format!("{}/{}.state", crate::config::cache_dir(), name);
        assert!(!std::path::Path::new(&file).exists(), "{file}");
    }

    /// Task 2.3: `skate refresh --json` prints the deploy view only: it never reads
    /// the admin Namespace inventory, and it writes no state file with Namespaces.
    #[tokio::test]
    async fn refresh_reads_namespaces_only_over_the_deploy_path() {
        use crate::get::namespace::tests::{granted, nodes, plain, redacted, system};
        use crate::test_helpers::cli_cluster::{CURRENT, Nodes, config_args};
        let dir = crate::test_helpers::tempdir::TempDir::new();
        // a stale file from an older release may exist: the refresh must not touch it
        let file = format!("{}/{}.state", crate::config::cache_dir(), CURRENT);
        let stat = || {
            std::fs::metadata(&file)
                .ok()
                .map(|m| (m.len(), m.modified().unwrap()))
        };
        let before = stat();
        let nodes = nodes(
            &[plain(), redacted(), system()],
            &[plain(), granted(), system()],
        );
        Refresh {
            deps: Nodes::new(nodes.clone()),
        }
        .refresh(RefreshArgs {
            config: config_args(&dir, None),
            json: true,
        })
        .await
        .unwrap();
        for node in &nodes {
            for (op, arg) in node.calls() {
                assert_eq!(op, "get_node_system_info", "{arg}");
                assert!(arg.starts_with("Redacted"), "{arg}");
            }
        }
        assert_eq!(stat(), before, "{file}");
    }
}
