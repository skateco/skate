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
}

#[derive(Debug, Args)]
struct SetupArgs {
    #[arg(long, long_help = "Path to the node spec JSON.")]
    spec: PathBuf,
    #[arg(long, long_help = "List the planned changes without making them.")]
    dry_run: bool,
}

pub async fn admin(args: AdminArgs) -> anyhow::Result<()> {
    match args.command {
        AdminCommands::Setup(args) => admin_setup(args).await,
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
    setup::setup(&mut host, &spec, &SetupOptions { db_path }).await?;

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
