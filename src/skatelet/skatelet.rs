use crate::errors::SkateError;
use crate::skatelet::admin::{AdminArgs, admin};
use crate::skatelet::apply;
use crate::skatelet::apply::{ApplyArgs, ApplyDeps};
use crate::skatelet::cordon::{CordonArgs, UncordonArgs, cordon, uncordon};
use crate::skatelet::create::{CreateArgs, CreateDeps, create};
use crate::skatelet::delete::{DeleteArgs, DeleteDeps, Deleter};
use crate::skatelet::deps::SkateletDeps;
use crate::skatelet::dns::{Dns, DnsArgs, DnsDeps};
use crate::skatelet::gateway::{GatewayDeps, gateway_stdio};
use crate::skatelet::gateway_client::gateway_client;
use crate::skatelet::ipvs::{IPVS, IPVSDeps, IpvsArgs};
use crate::skatelet::oci::{OciArgs, oci};
use crate::skatelet::peers::{Peers, PeersArgs, PeersDeps};
use crate::skatelet::routes::{Routes, RoutesArgs, RoutesDeps};
use crate::skatelet::system::{SystemArgs, SystemDeps, system};
use crate::skatelet::template::{TemplateArgs, template};
use crate::util;
use anyhow::anyhow;
use clap::Args;
use clap::{Parser, Subcommand};
use log::{LevelFilter, error};
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use std::panic::PanicHookInfo;
use std::{env, process, thread};
use strum_macros::IntoStaticStr;
use syslog::{BasicLogger, Facility, Formatter3164};

pub const VAR_PATH: &str = "/var/lib/skate";

#[derive(Debug, Parser)]
#[command(name = "skatelet")]
#[command(
    about = "Skatelet",
    version,
    long_about = "Skate agent to be run on nodes",
    arg_required_else_help = true
)]
#[clap(version = util::version(false), long_version = util::version(true))]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand, IntoStaticStr)]
enum Commands {
    #[command(about = "Serve one deploy request in the framed protocol on stdin/stdout")]
    Gateway,
    #[command(about = "Relay a deploy session to the gateway, binding the deployer id")]
    GatewayClient(GatewayClientArgs),
    Apply(ApplyArgs),
    System(SystemArgs),
    Delete(DeleteArgs),
    Template(TemplateArgs),
    Dns(DnsArgs),
    Oci(OciArgs),
    Ipvs(IpvsArgs),
    Create(CreateArgs),
    Cordon(CordonArgs),
    Uncordon(UncordonArgs),
    Routes(RoutesArgs),
    Peers(PeersArgs),
    #[command(about = "Node administration (runs as root through the admin path)")]
    Admin(AdminArgs),
}

#[derive(Debug, Args)]
struct GatewayClientArgs {
    #[arg(
        long,
        long_help = "Deployer id bound to the SSH key; replaces the id in the client's hello."
    )]
    id: String,
}

pub fn log_panic(info: &PanicHookInfo) {
    let thread = thread::current();
    let thread = thread.name().unwrap_or("<unnamed>");

    let msg = match info.payload().downcast_ref::<&'static str>() {
        Some(s) => *s,
        None => match info.payload().downcast_ref::<String>() {
            Some(s) => &**s,
            None => "Box<Any>",
        },
    };

    match info.location() {
        Some(location) => {
            error!(
                target: "panic", "thread '{}' panicked at '{}': {}:{}",
                thread,
                msg,
                location.file(),
                location.line(),
            );
        }
        None => error!(
            target: "panic",
            "thread '{}' panicked at '{}'",
            thread,
            msg,
        ),
    }
}

impl ApplyDeps for SkateletDeps {}
impl SystemDeps for SkateletDeps {}
impl CreateDeps for SkateletDeps {}
impl DeleteDeps for SkateletDeps {}
impl DnsDeps for SkateletDeps {}
impl IPVSDeps for SkateletDeps {}
impl RoutesDeps for SkateletDeps {}
impl PeersDeps for SkateletDeps {}
impl GatewayDeps for SkateletDeps {}

pub async fn skatelet() -> Result<(), SkateError> {
    let args = Cli::parse();

    // The relay runs as the deploy user: no database, no logger, no privileged setup.
    if let Commands::GatewayClient(args) = &args.command {
        return gateway_client(&args.id).map_err(Into::into);
    }
    // Setup creates the skate directories and the database itself, and runs before
    // rsyslog is configured, so it skips the shared database and logger setup.
    let args = match args.command {
        Commands::Admin(args) => return admin(args).await.map_err(Into::into),
        command => Cli { command },
    };

    let db_path =
        env::var("SKATELET_DB_PATH").unwrap_or_else(|_| "/var/lib/skate/db.sqlite".to_string());

    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true);

    let db = SqlitePool::connect_lazy_with(opts);
    sqlx::migrate!("./migrations").run(&db).await?;

    let cmd_name: &'static str = (&args.command).into();
    let formatter = Formatter3164 {
        facility: Facility::LOG_USER,
        hostname: None,
        process: format!("skatelet-{}", cmd_name.to_lowercase()),
        pid: process::id(),
    };
    let logger = match syslog::unix(formatter) {
        Err(e) => return Err(e.into()),
        Ok(logger) => logger,
    };

    log::set_boxed_logger(Box::new(BasicLogger::new(logger)))
        .map(|()| log::set_max_level(LevelFilter::Info))
        .map_err(|e| anyhow!(e))?;

    let deps = SkateletDeps { db };

    let result = match args.command {
        Commands::Gateway => gateway_stdio(deps).await.map_err(Into::into),
        Commands::GatewayClient(_) | Commands::Admin(_) => unreachable!("handled before setup"),
        Commands::Apply(args) => apply::apply(deps, args).await,
        Commands::System(args) => system(deps, args).await,
        Commands::Delete(args) => {
            let deleter = Deleter { deps };
            deleter.delete(args).await
        }
        // TODO - deps
        Commands::Template(args) => template(args),
        Commands::Dns(args) => {
            let dns = Dns { deps };
            dns.dns(args)
        }
        // TODO - deps
        Commands::Oci(args) => oci(args),
        Commands::Ipvs(args) => {
            let ipvs = IPVS { deps };
            ipvs.ipvs(args).await
        }
        Commands::Create(args) => create(deps, args).await,
        Commands::Cordon(args) => cordon(args),
        Commands::Uncordon(args) => uncordon(args),
        Commands::Routes(args) => {
            let routes = Routes { deps };
            routes.routes(args).await
        }
        Commands::Peers(args) => {
            let peers = Peers { deps };
            peers.peers(args).await
        }
    };
    match result {
        Ok(_) => Ok(()),
        Err(e) => {
            error!("{:#}", e);
            Err(e)
        }
    }
}
