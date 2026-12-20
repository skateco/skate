#![allow(unused)]

use crate::apply::{Apply, ApplyArgs, ApplyDeps};
use crate::cluster::{Cluster, ClusterArgs, ClusterDeps};
use crate::config;
use crate::config_cmd::ConfigArgs;
use crate::cordon::{Cordon, CordonArgs, CordonDeps, UncordonArgs};
use crate::create::{Create, CreateArgs, CreateDeps};
use crate::delete::{Delete, DeleteArgs, DeleteDeps};
use crate::deps::SkateDeps;
use crate::describe::{Describe, DescribeArgs, DescribeDeps};
use crate::drain::{Drain, DrainArgs, DrainDeps};
use crate::edit::{Edit, EditArgs, EnvEditor};
use crate::errors::SkateError;
use crate::get::{Get, GetArgs, GetDeps};
use crate::logs::{LogArgs, Logs, LogsDeps};
use crate::node_shell::{NodeShell, NodeShellArgs, NodeShellDeps};
use crate::pod_exec::{Exec, ExecArgs, ExecDeps};
use crate::refresh::{Refresh, RefreshArgs, RefreshDeps};
use crate::rollout::{Rollout, RolloutArgs, RolloutDeps};
use crate::skate::Distribution::{Debian, Fedora, FedoraCoreOs, Raspbian, Ubuntu, Unknown};
use crate::top::{Top, TopArgs, TopDeps};
use crate::ui::{Ui, UiArgs, UiDeps};
use crate::upgrade::{Upgrade, UpgradeArgs, UpgradeDeps};
use crate::util;
use clap::{Args, Parser, Subcommand};
use env_logger::{Builder, Env};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, SqliteConnection};
use std::fmt::{Display, Formatter};
use strum_macros::Display;

#[derive(Debug, Parser)]
#[command(name = "skate")]
#[command(about = "Skate CLI", long_about = None, arg_required_else_help = true, version)]
#[clap(version = util::version(false), long_version = util::version(true))]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    #[arg(
        long,
        short = 'v',
        action = clap::ArgAction::Count,
        global = true,
        long_help = "Increase verbosity. Use multiple times, up to a max of -vvv for more verbosity. Levels are 'info', 'debug', and 'trace'. Default is 'off'.",
    )]
    verbose: u8,
    #[arg(
        long,
        global = true,
        long_help = "Read the sudo password for admin operations as the first line of stdin, instead of prompting on a terminal. Stdin is read once, at startup; anything after the first line is left for the command (eg `apply -f -`). A password sudo rejects is an error, not a new prompt."
    )]
    sudo_password_stdin: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(long_about = "Create resources")]
    Create(CreateArgs),
    #[command(long_about = "Delete resources")]
    Delete(DeleteArgs),
    #[command(long_about = "Apply kubernetes manifest files")]
    Apply(ApplyArgs),
    #[command(long_about = "Refresh cluster state")]
    Refresh(RefreshArgs),
    #[command(long_about = "List resources")]
    Get(GetArgs),
    #[command(long_about = "View a resource")]
    Describe(DescribeArgs),
    #[command(long_about = "What pods and nodes use: CPU and memory")]
    Top(TopArgs),
    #[command(long_about = "View resource logs")]
    Logs(LogArgs),
    #[command(long_about = "Run a command in a pod's container")]
    Exec(ExecArgs),
    #[command(long_about = "Configuration actions")]
    Config(ConfigArgs),
    #[command(long_about = "Taint a node as unschedulable")]
    Cordon(CordonArgs),
    #[command(long_about = "Remove unschedulable taint on a node")]
    Uncordon(UncordonArgs),
    #[command(
        long_about = "Cordon a node and reschedule everything running on it: Deployments, StatefulSets, CronJobs and bare pods. DaemonSet pods keep running on the node. Pods that can't leave the node (eg a skate-local PVC lives there) keep running and make the command fail, unless --force stops them."
    )]
    Drain(DrainArgs),
    #[command(long_about = "Cluster actions")]
    Cluster(ClusterArgs),
    #[command(long_about = "Rollout actions")]
    Rollout(RolloutArgs),
    #[command(long_about = "Upgrade actions")]
    Upgrade(UpgradeArgs),
    #[command(
        long_about = "Serve a web UI for the cluster on 127.0.0.1. Prints a link with an access token; anyone with the link can see the cluster."
    )]
    Ui(UiArgs),
    #[command(long_about = "Start a shell on a node")]
    NodeShell(NodeShellArgs),
    #[command(
        long_about = "Edit a resource in $KUBE_EDITOR, $EDITOR or vi, and apply it on save. Secrets show their values, read over the admin credential."
    )]
    Edit(EditArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ConfigFileArgs {
    #[arg(
        long,
        long_help = "Configuration for skate.",
        global = true,
        default_value = "~/.skate/config.yaml"
    )]
    pub skateconfig: String,
    #[arg(long, long_help = "Name of the context to use.", global = true)]
    pub context: Option<String>,
}

impl ApplyDeps for SkateDeps {}
impl ClusterDeps for SkateDeps {}
impl CreateDeps for SkateDeps {}
impl DeleteDeps for SkateDeps {}
impl CordonDeps for SkateDeps {}
impl DrainDeps for SkateDeps {}
impl RefreshDeps for SkateDeps {}
impl GetDeps for SkateDeps {}
impl DescribeDeps for SkateDeps {}
impl LogsDeps for SkateDeps {}
impl ExecDeps for SkateDeps {}
impl RolloutDeps for SkateDeps {}

impl TopDeps for SkateDeps {}

impl UpgradeDeps for SkateDeps {}

impl NodeShellDeps for SkateDeps {}

impl UiDeps for SkateDeps {}

pub trait AllDeps:
    ApplyDeps
    + ClusterDeps
    + CreateDeps
    + DeleteDeps
    + CordonDeps
    + DrainDeps
    + RefreshDeps
    + GetDeps
    + DescribeDeps
    + LogsDeps
    + ExecDeps
    + RolloutDeps
    + TopDeps
    + UpgradeDeps
    + NodeShellDeps
    + UiDeps
{
}

impl AllDeps for SkateDeps {}

async fn skate_with_args<D: AllDeps>(deps: D, args: Cli) -> Result<(), SkateError> {
    config::ensure_config()?;

    if args.sudo_password_stdin {
        crate::admin_session::read_stdin_password()?;
    }

    match args.command {
        Commands::Create(args) => {
            let create = Create { deps };
            create.create(args).await
        }
        Commands::Delete(args) => {
            let delete = Delete { deps };
            delete.delete(args).await
        }

        Commands::Apply(args) => {
            let apply = Apply { deps };
            apply.apply_self(args).await
        }
        Commands::Refresh(args) => {
            let refresh = Refresh { deps };
            refresh.refresh(args).await
        }
        Commands::Get(args) => {
            let get = Get { deps };
            get.get(args).await
        }
        Commands::Describe(args) => {
            let describe = Describe { deps };
            describe.describe(args).await
        }
        Commands::Top(args) => {
            let top = Top { deps };
            top.top(args).await
        }
        Commands::Logs(args) => {
            let logs = Logs { deps };
            logs.logs(args).await
        }
        Commands::Exec(args) => Exec { deps }.exec(args).await,
        Commands::Config(args) => crate::config_cmd::config(args),
        Commands::Cordon(args) => {
            let cordon = Cordon { deps };
            cordon.cordon(args).await
        }
        Commands::Uncordon(args) => {
            let cordon = Cordon { deps };
            cordon.uncordon(args).await
        }
        Commands::Drain(args) => {
            let drain = Drain {
                deps,
                confirm: crate::drain::ask,
            };
            drain.drain(args).await
        }
        Commands::Cluster(args) => {
            let cluster = Cluster { deps };
            cluster.cluster(args).await
        }
        Commands::Rollout(args) => {
            let rollout = Rollout { deps };
            rollout.rollout(args).await
        }
        Commands::Upgrade(args) => {
            let upgrade = Upgrade { deps };
            upgrade.upgrade(args).await
        }
        Commands::Ui(args) => {
            let ui = Ui { deps };
            ui.ui(args).await
        }
        Commands::NodeShell(args) => {
            let node_shell = NodeShell { deps };
            node_shell.node_shell(args).await
        }
        Commands::Edit(args) => {
            let edit = Edit {
                deps,
                editor: std::sync::Arc::new(EnvEditor),
            };
            edit.edit(args).await
        }
    }?;
    Ok(())
}

pub async fn skate<D: AllDeps>(deps: D) -> Result<(), SkateError> {
    let args = Cli::parse();

    env_logger::builder()
        .filter_module("skate", count_to_log_level(args.verbose))
        .format_target(false)
        .format_timestamp(None)
        .init();
    skate_with_args(deps, args).await
}

fn count_to_log_level(count: u8) -> log::LevelFilter {
    match count {
        0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Info,
        2 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Platform {
    pub arch: String,
    pub distribution: Distribution,
}

impl Platform {
    pub fn arch_as_linux_target_triple(&self) -> (&str, &str, &str) {
        match self.arch.as_str() {
            "amd64" => ("x86_64", "unknown-linux", "gnu"),
            "armv6l" => ("arm", "unknown-linux", "gnueabi"),
            "armv7l" => ("arm7", "unknown-linux", "gnueabi"),
            "arm64" => ("aarch64", "unknown-linux", "gnu"),
            _ => (self.arch.as_str(), "unknown-linux", "gnu"),
        }
    }
}

impl Display for Platform {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&format!(
            "arch: {}, distribution: {}",
            self.arch, self.distribution
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, Display)]
pub enum Distribution {
    #[default]
    Unknown,
    Debian,
    Raspbian,
    Ubuntu,
    Fedora,
    FedoraCoreOs,
}

impl From<&str> for Distribution {
    fn from(s: &str) -> Self {
        match s.to_lowercase().trim_matches(|c| c == '\'' || c == '"') {
            s if s.starts_with("debian") => Debian,
            s if s.starts_with("raspbian") => Raspbian,
            s if s.starts_with("ubuntu") => Ubuntu,
            s if s.starts_with("fedora") => Fedora,
            s if s.starts_with("fcos") => FedoraCoreOs,
            _ => Unknown,
        }
    }
}
impl Distribution {
    pub fn from_dist_variant(dist_name: &str, variant_id: &str) -> Self {
        let d = Distribution::from(dist_name);
        match d {
            Fedora => {
                if variant_id.starts_with("coreos") {
                    FedoraCoreOs
                } else {
                    d
                }
            }
            _ => d,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::apply::ApplyDeps;
    use crate::cluster::ClusterDeps;
    use crate::cordon::CordonDeps;
    use crate::create::CreateDeps;
    use crate::delete::DeleteDeps;
    use crate::deps::{SshManager, With};
    use crate::describe::DescribeDeps;
    use crate::get::GetDeps;
    use crate::logs::LogsDeps;
    use crate::node_shell::NodeShellDeps;
    use crate::refresh::{RefreshArgs, RefreshDeps};
    use crate::rollout::RolloutDeps;
    use crate::skate::Commands::Refresh;
    use crate::skate::Distribution::{Debian, Fedora, Raspbian, Ubuntu, Unknown};
    use crate::skate::{Cli, ConfigFileArgs, Distribution, Platform, skate_with_args};
    use crate::test_helpers::ssh_mocks::MockSshManager;
    use crate::upgrade::UpgradeDeps;
    use crate::{AllDeps, skate};

    #[derive(Clone)]
    struct TestDeps {}

    impl With<dyn SshManager> for TestDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(MockSshManager {}) as Box<dyn SshManager>
        }
    }

    impl ApplyDeps for TestDeps {}
    impl RefreshDeps for TestDeps {}
    impl ClusterDeps for TestDeps {}
    impl CreateDeps for TestDeps {}
    impl DeleteDeps for TestDeps {}
    impl CordonDeps for TestDeps {}
    impl crate::drain::DrainDeps for TestDeps {}
    impl GetDeps for TestDeps {}
    impl DescribeDeps for TestDeps {}
    impl LogsDeps for TestDeps {}
    impl crate::pod_exec::ExecDeps for TestDeps {}
    impl RolloutDeps for TestDeps {}
    impl crate::top::TopDeps for TestDeps {}
    impl UpgradeDeps for TestDeps {}
    impl NodeShellDeps for TestDeps {}
    impl crate::ui::UiDeps for TestDeps {}

    impl AllDeps for TestDeps {}

    #[tokio::test]
    async fn test_runs() {
        let deps = TestDeps {};

        skate_with_args(
            deps,
            Cli {
                verbose: 0,
                sudo_password_stdin: false,
                command: Refresh(RefreshArgs {
                    json: false,
                    config: ConfigFileArgs {
                        skateconfig: "".to_string(),
                        context: None,
                    },
                }),
            },
        )
        .await;
    }

    /// What each command asks the nodes for (openspec change `scoped-refresh`).
    mod command_scopes {
        use super::*;
        use crate::config::{Cluster as ClusterConfig, Config, Node as NodeConfig};
        use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        use crate::test_helpers::tempdir::TempDir;
        use clap::Parser;

        /// Connects to `0` as the cluster's only node, so its calls can be read.
        #[derive(Clone)]
        struct Recording(MockNodeClient);

        #[async_trait::async_trait]
        impl SshManager for Recording {
            async fn node_connect(
                &self,
                _: &ClusterConfig,
                _: &NodeConfig,
            ) -> Result<Box<dyn NodeClient>, NodeClientError> {
                Ok(Box::new(self.0.clone()))
            }
            async fn cluster_connect(
                &self,
                _: &ClusterConfig,
            ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
                let clients = vec![Box::new(self.0.clone()) as Box<dyn NodeClient>];
                (Some(NodeClients { clients }), None)
            }
        }

        impl With<dyn SshManager> for Recording {
            fn get(&self) -> Box<dyn SshManager> {
                Box::new(self.clone())
            }
        }
        impl ApplyDeps for Recording {}
        impl RefreshDeps for Recording {}
        impl ClusterDeps for Recording {}
        impl CreateDeps for Recording {}
        impl DeleteDeps for Recording {}
        impl CordonDeps for Recording {}
        impl crate::drain::DrainDeps for Recording {}
        impl GetDeps for Recording {}
        impl DescribeDeps for Recording {}
        impl LogsDeps for Recording {}
        impl crate::pod_exec::ExecDeps for Recording {}
        impl RolloutDeps for Recording {}
        impl crate::top::TopDeps for Recording {}
        impl UpgradeDeps for Recording {}
        impl NodeShellDeps for Recording {}
        impl crate::ui::UiDeps for Recording {}
        impl AllDeps for Recording {}

        const DEPLOYMENT: &str = "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers: [{name: app, image: busybox}]\n";
        const SECRET: &str = "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\nstringData: {password: x}\n";

        /// The scopes `skate <argv>` refreshed with, as the mock node recorded them. A
        /// `{manifest}` in `argv` is replaced by a file holding `manifest`.
        async fn scopes_of(argv: &[&str], manifest: &str) -> Vec<String> {
            let dir = TempDir::new();
            let config_path = dir.path().join("config.yaml");
            Config {
                current_context: Some("test".to_string()),
                clusters: vec![ClusterConfig {
                    name: "test".to_string(),
                    nodes: vec![NodeConfig {
                        name: "node-1".to_string(),
                        host: "127.0.0.1".to_string(),
                        subnet_cidr: "20.1.0.0/16".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .persist(Some(config_path.to_string_lossy().to_string()))
            .unwrap();
            let manifest_path = dir.path().join("manifest.yaml");
            std::fs::write(&manifest_path, manifest).unwrap();
            let manifest_path = manifest_path.to_string_lossy().to_string();
            let config_path = config_path.to_string_lossy().to_string();
            let mut full = vec!["skate"];
            full.extend(argv.iter().map(|a| match *a {
                "{manifest}" => manifest_path.as_str(),
                a => a,
            }));
            full.extend(["--skateconfig", config_path.as_str()]);
            let cli = Cli::try_parse_from(&full).unwrap_or_else(|e| panic!("{full:?}: {e}"));
            let client = MockNodeClient::new("node-1");
            // what happens after the refresh doesn't matter here
            let _ = skate_with_args(Recording(client.clone()), cli).await;
            client
                .calls()
                .into_iter()
                .filter_map(|(op, arg)| match op.as_str() {
                    "get_node_system_info" => Some(arg),
                    // only `skate ui`'s refresh and `skate top pods` may ask for details
                    // (openspec change `pod-usage`, design D3)
                    "get_node_details" => Some("details".to_string()),
                    _ => None,
                })
                .collect()
        }

        fn scope(kinds: &str, pods: bool, host: bool) -> String {
            format!(
                "Redacted(InfoScope {{ kinds: {kinds}, pods: {pods}, host: {host}, pod_names: None }})"
            )
        }

        #[tokio::test]
        async fn each_command_asks_only_for_what_it_uses() {
            let cases: Vec<(&[&str], &str, String)> = vec![
                (
                    &["get", "pods"],
                    "",
                    scope(
                        "Some([Pod, Deployment, StatefulSet, DaemonSet, CronJob])",
                        true,
                        false,
                    ),
                ),
                (
                    &["get", "secrets"],
                    "",
                    scope("Some([Secret])", false, false),
                ),
                (
                    &["get", "deployments"],
                    "",
                    scope("Some([Deployment])", true, false),
                ),
                (
                    &["get", "service"],
                    "",
                    scope("Some([Service])", false, false),
                ),
                (&["get", "node"], "", scope("Some([])", true, true)),
                (
                    &["describe", "pvc", "data", "-n", "web"],
                    "",
                    scope("Some([PersistentVolumeClaim])", true, false),
                ),
                (
                    &["apply", "-f", "{manifest}", "--dry-run"],
                    DEPLOYMENT,
                    scope(
                        "Some([Deployment, PersistentVolumeClaim, StorageClass])",
                        true,
                        true,
                    ),
                ),
                (
                    &["apply", "-f", "{manifest}", "--dry-run"],
                    SECRET,
                    scope("Some([Secret])", false, false),
                ),
                (
                    &[
                        "rollout",
                        "restart",
                        "deployment/api",
                        "-n",
                        "web",
                        "--dry-run",
                        "-y",
                    ],
                    "",
                    scope(
                        "Some([Deployment, PersistentVolumeClaim, StorageClass])",
                        true,
                        true,
                    ),
                ),
                (
                    &["delete", "pvc", "data", "--namespace", "web"],
                    "",
                    scope("Some([PersistentVolumeClaim, CronJob])", true, false),
                ),
                (
                    &[
                        "create",
                        "job",
                        "--from",
                        "cronjob/backup",
                        "backup-now",
                        "-n",
                        "web",
                    ],
                    "",
                    scope("Some([CronJob])", false, false),
                ),
            ];
            for (argv, manifest, want) in cases {
                let got = scopes_of(argv, manifest).await;
                assert_eq!(got, vec![want], "skate {argv:?}");
            }
            // `top pods` asks for pods and each node's details; `top nodes` only for the
            // host figures it already has
            let mut got = scopes_of(&["top", "pods", "-A"], "").await;
            got.sort();
            assert_eq!(
                got,
                vec![
                    scope(
                        "Some([Pod, Deployment, StatefulSet, DaemonSet, CronJob])",
                        true,
                        false
                    ),
                    "details".to_string()
                ]
            );
            assert_eq!(
                scopes_of(&["top", "nodes"], "").await,
                vec![scope("Some([])", true, true)]
            );
        }
    }

    #[test]
    fn sudo_password_stdin_is_an_opt_in_on_every_admin_command() {
        use clap::Parser;
        let commands: [&[&str]; 7] = [
            &[
                "create",
                "node",
                "--name",
                "n",
                "--host",
                "h",
                "--subnet-cidr",
                "20.1.0.0/16",
            ],
            &["upgrade", "node", "n"],
            &["apply", "-f", "x.yaml"],
            &["delete", "deployment", "d", "--namespace", "skate"],
            &["rollout", "restart", "deployment/d"],
            &["cluster", "reschedule"],
            &["refresh"],
        ];
        for argv in commands {
            let without = Cli::try_parse_from([&["skate"], argv].concat());
            let without = without.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(!without.sudo_password_stdin, "{argv:?}");
            let with = Cli::try_parse_from([&["skate"], argv, &["--sudo-password-stdin"]].concat())
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(with.sudo_password_stdin, "{argv:?}");
            // it takes no value: the password never goes on the command line
            assert!(
                Cli::try_parse_from([&["skate"], argv, &["--sudo-password-stdin=pw"]].concat())
                    .is_err(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn test_distribution_from_str() {
        assert_eq!(Distribution::from("Debian"), Debian);
        assert_eq!(Distribution::from("Raspbian"), Raspbian);
        assert_eq!(Distribution::from("Ubuntu"), Ubuntu);
        assert_eq!(Distribution::from(r#""Fedora Linux""#), Fedora);
        assert_eq!(Distribution::from("unknown"), Unknown);
    }
}
