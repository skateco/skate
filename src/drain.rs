//! `skate drain`: cordon a node and reschedule what runs on it (openspec change
//! `drain-nodes`).
use crate::api::drain::{DrainOutcome, DrainPlan, drain, drain_scope, plan_drain};
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::DefaultScheduler;
use crate::skate::ConfigFileArgs;
use anyhow::anyhow;
use clap::Args;
use dialoguer::Confirm;

#[derive(Clone, Debug, Args)]
pub struct DrainArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    pub node: String,
    #[arg(long, long_help = "Print what the drain would do, and change nothing")]
    pub dry_run: bool,
    #[arg(long, short, long_help = "Answer yes to confirmation")]
    pub yes: bool,
    #[arg(
        long,
        long_help = "Stop pods that can't be rescheduled elsewhere (eg mounting a skate-local PVC on the node), instead of leaving them running. Their volumes stay on the node."
    )]
    pub force: bool,
}

pub trait DrainDeps: With<dyn SshManager> {}

pub struct Drain<D: DrainDeps + RefreshDeps> {
    pub deps: D,
    /// Asks whether to go ahead with the plan.
    pub confirm: fn(&str) -> bool,
}

/// Asks on the terminal.
pub fn ask(prompt: &str) -> bool {
    Confirm::new()
        .with_prompt(prompt)
        .wait_for_newline(true)
        .interact()
        .unwrap_or(false)
}

impl<D: DrainDeps + RefreshDeps> Drain<D> {
    pub async fn drain(&self, args: DrainArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;

        let mgr = self.deps.get();
        let (conns, _) = mgr.cluster_connect(cluster).await;
        let conns = conns.ok_or("failed to get cluster connections".to_string())?;
        let lease =
            crate::write_lease::WriteLease::unless_dry_run(&conns, "skate drain", args.dry_run)
                .await?;
        let state =
            Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &drain_scope()).await?;

        let scheduler = DefaultScheduler::new().watching(lease.as_ref().map(|l| l.watch()));
        let plan = plan_drain(&scheduler, &conns, &state, &args.node).await?;
        println!("{}", plan_text(&plan, args.force));
        if args.dry_run {
            return Ok(());
        }
        if !args.yes && !(self.confirm)(&format!("Drain node {}?", args.node)) {
            return Ok(());
        }
        let outcome = drain(&scheduler, &conns, plan, args.force).await?;
        for line in outcome_lines(&outcome) {
            println!("{line}");
        }
        match outcome.errors.is_empty() {
            true => Ok(()),
            false => Err(anyhow!(
                "{} problem(s) draining {}:\n{}",
                outcome.errors.len(),
                args.node,
                crate::report::summary(&outcome.errors).join("\n")
            )
            .into()),
        }
    }
}

/// The plan as printed before the prompt (design D5).
fn plan_text(plan: &DrainPlan, force: bool) -> String {
    if plan.is_empty() {
        let mut text = format!(
            "Nothing to reschedule on {}; it will be cordoned.",
            plan.node
        );
        for line in plan.lines(force) {
            text.push_str(&format!("\n  {line}"));
        }
        return text;
    }
    let mut text = format!("Draining {} will:", plan.node);
    for line in plan.lines(force) {
        text.push_str(&format!("\n  {line}"));
    }
    if !force && plan.pinned.iter().any(|p| p.stoppable()) {
        text.push_str("\nPods marked ✖ keep running on the node; --force stops them.");
    }
    text
}

/// What's printed after a drain: what `--force` stopped, and how to bring it back.
fn outcome_lines(outcome: &DrainOutcome) -> Vec<String> {
    if outcome.stopped.is_empty() {
        return vec![];
    }
    let mut lines = vec!["Stopped by --force:".to_string()];
    lines.extend(outcome.stopped.iter().map(|s| format!("  {s}")));
    lines.push(
        "They don't restart when the node is uncordoned: reapply them (or `skate rollout restart` their workload) after `skate uncordon`.".to_string(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::HostInfo;
    use crate::test_helpers::cli_cluster::{Nodes, OTHER, config_args};
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use crate::test_helpers::tempdir::TempDir;
    use crate::util::SkateLabels;

    const POD: &str = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: tool\n  namespace: web\nspec:\n  containers:\n  - {name: app, image: busybox}\n";

    /// A schedulable host, holding bare pod `web/tool` (running) when `with_pod`.
    fn host(name: &str, with_pod: bool) -> HostInfo {
        let mut host = node_state(name).host_info.unwrap();
        let si = host.system_info.as_mut().unwrap();
        si.pods = Some(vec![]);
        si.resources.push(stored_record(POD, |_| {}));
        if with_pod {
            let v: serde_yaml::Value = serde_yaml::from_str(POD).unwrap();
            let r = crate::supported_resources::SupportedResources::try_from(&v)
                .unwrap()
                .fixup()
                .unwrap();
            let crate::supported_resources::SupportedResources::Pod(mut pod) = r else {
                unreachable!()
            };
            pod.metadata.name = Some("tool.web".into());
            pod.metadata
                .labels
                .get_or_insert_default()
                .insert(SkateLabels::Name.to_string(), "tool".into());
            let mut info: crate::skatelet::system::podman::PodmanPodInfo = pod.into();
            info.status = crate::skatelet::system::podman::PodmanPodStatus::Running;
            si.pods = Some(vec![info]);
        }
        host
    }

    fn nodes() -> Nodes {
        Nodes::new(vec![
            MockNodeClient::new("n1").with_host_info(host("n1", true)),
            MockNodeClient::new("n2").with_host_info(host("n2", false)),
        ])
    }

    fn args(
        dir: &TempDir,
        node: &str,
        yes: bool,
        dry_run: bool,
        context: Option<&str>,
    ) -> DrainArgs {
        DrainArgs {
            config: config_args(dir, context),
            node: node.into(),
            dry_run,
            yes,
            force: false,
        }
    }

    /// The calls that change something: cordons, applies and removes.
    fn changes(m: &MockNodeClient) -> Vec<String> {
        m.calls()
            .into_iter()
            .filter(|(op, _)| {
                op == "cordon" || op.starts_with("apply_") || op.starts_with("remove_")
            })
            .map(|(op, arg)| match op.as_str() {
                "cordon" => format!("cordon {arg}"),
                _ => op,
            })
            .collect()
    }

    async fn run(
        nodes: &Nodes,
        args: DrainArgs,
        confirm: fn(&str) -> bool,
    ) -> Result<(), SkateError> {
        Drain {
            deps: nodes.clone(),
            confirm,
        }
        .drain(args)
        .await
    }

    #[tokio::test]
    async fn drain_cordons_the_named_node_and_moves_its_pod() {
        let dir = TempDir::new();
        let nodes = nodes();
        run(&nodes, args(&dir, "n1", true, false, None), |_| {
            panic!("-y asks nothing")
        })
        .await
        .unwrap();
        let n1 = changes(&nodes.current[0]);
        assert_eq!(n1[0], "cordon true", "{n1:?}");
        assert!(
            n1.contains(&"remove_resource_by_manifest".to_string()),
            "{n1:?}"
        );
        assert_eq!(changes(&nodes.current[1]), ["apply_resource"]);
    }

    #[tokio::test]
    async fn declining_changes_nothing() {
        let dir = TempDir::new();
        let nodes = nodes();
        run(&nodes, args(&dir, "n1", false, false, None), |_| false)
            .await
            .unwrap();
        assert!(nodes.current.iter().all(|m| changes(m).is_empty()));
    }

    #[tokio::test]
    async fn a_dry_run_changes_nothing() {
        let dir = TempDir::new();
        let nodes = nodes();
        run(&nodes, args(&dir, "n1", false, true, None), |_| {
            panic!("a dry run asks nothing")
        })
        .await
        .unwrap();
        assert!(nodes.current.iter().all(|m| changes(m).is_empty()));
    }

    #[tokio::test]
    async fn drain_honours_context() {
        let dir = TempDir::new();
        let mut nodes = nodes();
        nodes.other = vec![
            MockNodeClient::new("o1").with_host_info(host("o1", true)),
            MockNodeClient::new("o2").with_host_info(host("o2", false)),
        ];
        run(&nodes, args(&dir, "o1", true, false, Some(OTHER)), |_| true)
            .await
            .unwrap();
        assert!(nodes.connected().iter().all(|c| c == OTHER));
        assert_eq!(changes(&nodes.other[0])[0], "cordon true");
        assert!(nodes.current.iter().all(|m| m.calls().is_empty()));
    }

    /// The format the README's example shows.
    #[tokio::test]
    async fn the_plan_prints_as_the_readme_shows() {
        let node = |name: &str, with_pod: bool| crate::state::state::NodeState {
            host_info: Some(host(name, with_pod)),
            ..node_state(name)
        };
        let state = crate::state::state::ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node("n1", true), node("n2", false)],
        };
        let conns = crate::node_client::NodeClients { clients: vec![] };
        let plan = plan_drain(&DefaultScheduler::new(), &conns, &state, "n1")
            .await
            .unwrap();
        assert_eq!(
            plan_text(&plan, false),
            "Draining n1 will:\n  - pod web/tool removed from n1\n  + pod web/tool on n2"
        );
        let empty = plan_drain(&DefaultScheduler::new(), &conns, &state, "n2")
            .await
            .unwrap();
        assert_eq!(
            plan_text(&empty, false),
            "Nothing to reschedule on n2; it will be cordoned."
        );
    }

    #[test]
    fn force_output_names_what_it_stopped_and_how_to_restore_it() {
        let outcome = DrainOutcome {
            stopped: vec!["pod web/pg".into()],
            errors: vec![],
        };
        assert_eq!(
            outcome_lines(&outcome),
            [
                "Stopped by --force:",
                "  pod web/pg",
                "They don't restart when the node is uncordoned: reapply them (or `skate rollout restart` their workload) after `skate uncordon`.",
            ]
        );
        assert!(outcome_lines(&DrainOutcome::default()).is_empty());
    }
}
