//! `skatelet admin ...`: node administration that runs as root, reached only through the
//! password-authenticated admin path (design.md D5).

mod host;
mod setup;
#[cfg(test)]
mod tests;

use crate::exec::RealExec;
use crate::node_spec::NodeSpec;
use crate::skatelet::VAR_PATH;
use anyhow::{Context, anyhow};
use clap::{Args, Subcommand};
use host::{Host, Outcome};
use setup::SetupOptions;
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct AdminArgs {
    #[command(subcommand)]
    command: AdminCommands,
}

#[derive(Debug, Subcommand)]
enum AdminCommands {
    #[command(about = "Converge this node to a node spec")]
    Setup(SetupArgs),
    NamespaceInventoryV1,
    MutateNamespaceV1,
}

#[derive(Debug, Args)]
struct SetupArgs {
    #[arg(long, long_help = "Path to the node spec JSON.")]
    spec: PathBuf,
    #[arg(long, long_help = "List the planned changes without making them.")]
    dry_run: bool,
    #[arg(
        long,
        help = "Reconfigure an installed node and defer unavailable ingress routes"
    )]
    reconfigure: bool,
}

pub async fn admin(args: AdminArgs) -> anyhow::Result<()> {
    match args.command {
        AdminCommands::Setup(args) => admin_setup(args).await,
        command => {
            anyhow::ensure!(
                unsafe { libc::geteuid() } == 0,
                "admin namespace commands require root"
            );
            let path = std::env::var("SKATELET_DB_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(format!("{VAR_PATH}/db.sqlite")));
            let db = setup::open_db(&path).await?;
            if matches!(command, AdminCommands::NamespaceInventoryV1) {
                let items = super::namespaces::inventory(&db, true).await?;
                println!("{}", serde_json::to_string(&items)?);
            } else {
                let request = serde_json::from_reader(std::io::stdin().lock())?;
                super::namespaces::mutate(&db, &request, true).await?;
            }
            Ok(())
        }
    }
}

async fn admin_setup(args: SetupArgs) -> anyhow::Result<()> {
    let contents = std::fs::read_to_string(&args.spec)
        .with_context(|| format!("failed to read {}", args.spec.display()))?;
    let spec: NodeSpec = serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse {}", args.spec.display()))?;
    spec.validate().context("invalid node spec")?;

    if !args.dry_run && unsafe { libc::geteuid() } != 0 {
        return Err(anyhow!("admin setup must run as root"));
    }

    let db_path = std::env::var("SKATELET_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{VAR_PATH}/db.sqlite")));
    let exec = RealExec {};
    let mut host = Host::new("/", &exec, args.dry_run);
    let opts = SetupOptions { db_path };
    setup_node(
        &mut host,
        &spec,
        &opts,
        args.reconfigure,
        Box::new(RealExec {}),
    )
    .await?;

    let count = |o| host.results().iter().filter(|r| r.outcome == o).count();
    let changed = count(Outcome::Changed);
    let planned = count(Outcome::Planned);
    let warnings = count(Outcome::Warning);
    let unchanged = count(Outcome::Unchanged);
    if args.dry_run {
        println!("dry run: {planned} planned, {unchanged} unchanged, nothing modified");
    } else {
        println!("setup: {changed} changed, {unchanged} unchanged, {warnings} warnings");
    }
    Ok(())
}

async fn setup_node(
    host: &mut Host<'_>,
    spec: &NodeSpec,
    opts: &SetupOptions,
    reconfigure: bool,
    exec: Box<dyn crate::exec::ShellExec>,
) -> anyhow::Result<()> {
    // Check before persisting a policy that would break subsequent route updates.
    let policy = host.path(crate::ingress_access::PATH);
    if !host.dry_run()
        && spec.ingress.metrics.as_ref().is_some_and(|m| m.enabled)
        && host
            .path(&format!("{VAR_PATH}/ingress/nginx.conf"))
            .try_exists()?
        && !crate::ingress_access::IngressAccess::load(&policy)
            .is_ok_and(|current| current.metrics == spec.ingress.metrics)
    {
        crate::controllers::ingress::check_metrics_support(exec.as_ref())
            .map_err(|e| anyhow!(
                "{}: cannot enable ingress metrics: {e}. Upgrade all skatelets with metrics disabled, \
                 then run skate create cluster-resources to install ingress image 1.2.0.",
                spec.node_name
            ))?;
    }
    setup::setup(host, spec, opts).await?;
    if host.dry_run() {
        return Ok(());
    }
    let db = setup::open_db(&opts.db_path).await?;
    let controller =
        crate::controllers::ingress::IngressController::under_root(db, exec, &host.path("/"));
    if let Err(e) = controller.reconcile(true).await {
        if !reconfigure {
            return Err(anyhow!(
                "{}: ingress migration failed: {e}. Previous routes may still be public. \
                 Remove this node from public traffic, correct the error and retry setup.",
                spec.node_name
            ));
        }
        host.record("ingress", Outcome::Warning, format!(
            "{}: ingress activation pending: {e}. Previous routes may still be public. The routes timer will retry.", spec.node_name
        ));
    }
    Ok(())
}
