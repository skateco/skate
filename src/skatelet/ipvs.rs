use crate::controllers::service::SERVICE_VIP_CIDR;
use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::scheduler::node_ports::{NODE_PORT_MAX, NODE_PORT_MIN, is_node_port};
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::resource::{Resource, ResourceType, list_resources_by_type};
use crate::util::NamespacedName;
use crate::validation::parse_fqn;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use handlebars::Handlebars;
use itertools::Itertools;
use k8s_openapi::api::core::v1::Service;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use log::{debug, error, info};
use serde::Serialize;
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::fs;
use std::fs::OpenOptions;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::prelude::*;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};

const TERMINATED_MAX_AGE: i64 = 300; // seconds
const CLEANUP_INTERVAL: i64 = 30; //seconds

/// The nftables table that marks and masquerades node-port traffic (openspec change
/// `add-node-port-service`, design D2). Skate owns it and rewrites it whole.
pub(crate) const NODE_PORT_TABLE: &str = "skate-nodeports";
/// The mark bit for node-port traffic; the bits below it hold `port - NODE_PORT_MIN`.
const NODE_PORT_MARK: i32 = 0x4000;
/// The nftables table that masquerades virtual IP traffic from the node, and from pods to
/// a backend on the same bridge (openspec change `service-cluster-ip-from-pods`).
pub(crate) const SERVICES_TABLE: &str = "skate-services";
const VIP_MASQ_MARK: u32 = 0x8000;
const VIP_POD_MARK: u32 = 0x10000;
const POD_BRIDGE: &str = "podman1";

#[derive(Clone, Debug, Subcommand)]
pub enum Commands {
    #[command(about = "synchronise every service's ips with keepalived")]
    SyncAll,
    #[command(about = "disable a service's target ips")]
    DisableIp(DisableIpArgs),
}

#[derive(Debug, Args)]
pub struct IpvsArgs {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Debug, Args)]
pub struct DisableIpArgs {
    host: String,
    ips: Vec<String>,
}

pub trait IPVSDeps: With<dyn ShellExec> + WithDB {}

pub struct IPVS<D: IPVSDeps> {
    pub deps: D,
}

/// Where the sync keeps keepalived configs and its per-service state.
pub(crate) struct IpvsPaths {
    pub keepalived_dir: PathBuf,
    pub run_dir: PathBuf,
}

impl Default for IpvsPaths {
    fn default() -> Self {
        IpvsPaths {
            keepalived_dir: Path::new(VAR_PATH).join("keepalived"),
            run_dir: PathBuf::from("/run"),
        }
    }
}

/// A host:port's addresses as the node's resolver returns them.
fn resolve(domain: &str) -> HashSet<String> {
    domain
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip().to_string()).collect())
        .unwrap_or_default()
}

impl<D: IPVSDeps> IPVS<D> {
    pub async fn ipvs(&self, args: IpvsArgs) -> Result<(), SkateError> {
        match args.command {
            Commands::SyncAll => {
                let execer = With::<dyn ShellExec>::get(&self.deps);
                sync_all(
                    &self.deps.get_db(),
                    execer.as_ref(),
                    &IpvsPaths::default(),
                    &resolve,
                )
                .await
            }
            Commands::DisableIp(args) => {
                // args.host is the fqn of the deployment, and ends up in a file name
                let name = parse_fqn("deployment", &args.host)?;
                IpvsPaths::default().terminated_add(&name.to_string(), &args.ips)
            }
        }
    }
}

/// Syncs every Service in the db with keepalived, removes the configs of Services that
/// are gone, and reloads keepalived once if anything changed. A Service that can't be
/// synced is logged and skipped so it can't hold up the others.
pub(crate) async fn sync_all(
    db: &SqlitePool,
    execer: &dyn ShellExec,
    paths: &IpvsPaths,
    resolve: &dyn Fn(&str) -> HashSet<String>,
) -> Result<(), SkateError> {
    let services = list_resources_by_type(db, &ResourceType::Service).await?;
    let mut changed = false;
    let mut known = HashSet::new();
    // the node ports with a keepalived virtual server: only these get a firewall mark
    let mut ports: Vec<i32> = vec![];
    for record in &services {
        let name = NamespacedName::new(&record.name, &record.namespace);
        known.insert(format!("{}.conf", name));
        // a port another Service already has (only possible in records stored before
        // the scheduler checked conflicts) is left to the first Service
        let own: Vec<NodePort> = serde_json::from_value::<Service>(record.manifest.clone())
            .map(|svc| node_ports(&svc))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| {
                let taken = ports.contains(&p.node_port);
                if taken {
                    error!(
                        "service {}: node port {} is already used by another service",
                        name, p.node_port
                    );
                }
                !taken
            })
            .collect();
        match sync_service(paths, &name, record, &own, resolve) {
            Ok(c) => {
                changed |= c;
                ports.extend(own.iter().map(|p| p.node_port));
            }
            Err(e) => error!("failed to sync service {}: {}", name, e),
        }
    }
    changed |= remove_orphan_confs(paths, &known)?;
    if changed {
        execer.exec("systemctl", &["reload", "keepalived"], None)?;
    }
    // after keepalived, so a failing ip or nft can't hold up the cluster IPs
    if let Err(e) = ensure_vip_route(execer) {
        error!(
            "failed to add the local route for {}: {}",
            SERVICE_VIP_CIDR, e
        );
    }
    let services = render_services_table();
    if let Err(e) = sync_nft_table(execer, paths, SERVICES_TABLE, &services, true) {
        error!(
            "failed to sync the {} nftables table: {}",
            SERVICES_TABLE, e
        );
    }
    let node_ports = render_node_port_table(&ports);
    if let Err(e) = sync_nft_table(
        execer,
        paths,
        NODE_PORT_TABLE,
        &node_ports,
        !ports.is_empty(),
    ) {
        error!(
            "failed to sync the {} nftables table: {}",
            NODE_PORT_TABLE, e
        );
    }
    Ok(())
}

/// Makes the whole virtual IP range local, so IPVS takes pod traffic to it in `LOCAL_IN`.
fn ensure_vip_route(execer: &dyn ShellExec) -> Result<(), SkateError> {
    let shown = execer
        .exec(
            "ip",
            &[
                "-4",
                "route",
                "show",
                "table",
                "local",
                "type",
                "local",
                "exact",
                SERVICE_VIP_CIDR,
            ],
            None,
        )
        .map_err(|e| anyhow!("ip route show: {}", e))?;
    if !shown.trim().is_empty() {
        return Ok(());
    }
    info!("adding the local route for {}", SERVICE_VIP_CIDR);
    execer
        .exec(
            "ip",
            &[
                "route",
                "replace",
                "local",
                SERVICE_VIP_CIDR,
                "dev",
                "lo",
                "table",
                "local",
            ],
            None,
        )
        .map_err(|e| anyhow!("ip route replace: {}", e))?;
    Ok(())
}

/// The `nft -f` script that replaces the virtual IP tables. The range is local, so the
/// node would otherwise answer ARP for it and draw in another node's virtual IP traffic.
pub(crate) fn render_services_table() -> String {
    let t = SERVICES_TABLE;
    let vip = SERVICE_VIP_CIDR;
    let br = POD_BRIDGE;
    let masq = VIP_MASQ_MARK;
    let pod = VIP_POD_MARK;
    let dns = crate::node_spec::CLUSTER_DNS_IP;
    format!(
        "table ip {t}\ndelete table ip {t}\ntable arp {t}\ndelete table arp {t}\ntable ip {t} {{
\tchain prerouting {{
\t\ttype filter hook prerouting priority mangle; policy accept;
\t\tip daddr {vip} iifname \"{br}\" meta mark set meta mark or {pod:#x}
\t\tip daddr {vip} iifname != \"{br}\" meta mark set meta mark or {masq:#x}
\t}}
\tchain output {{
\t\ttype route hook output priority mangle; policy accept;
\t\tip daddr {vip} meta mark set meta mark or {masq:#x}
\t}}
\tchain postrouting {{
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tmeta mark & {masq:#x} == {masq:#x} masquerade
\t\tmeta mark & {pod:#x} == {pod:#x} oifname \"{br}\" masquerade
\t}}
}}
table arp {t} {{
\tchain input {{
\t\ttype filter hook input priority filter; policy accept;
\t\tarp operation request arp daddr ip {vip} drop
\t\tarp operation request arp daddr ip {dns} drop
\t}}
}}
"
    )
}

/// One node port of a Service, as the keepalived template uses it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct NodePort {
    pub node_port: i32,
    /// The firewall mark that selects the port's IPVS virtual server.
    pub mark: i32,
    /// The pods' port.
    pub target_port: i32,
}

/// The node ports of a NodePort Service. Ignores a node port outside the range, which
/// the scheduler never gives.
pub(crate) fn node_ports(service: &Service) -> Vec<NodePort> {
    if !is_node_port(service) {
        return vec![];
    }
    service
        .spec
        .as_ref()
        .and_then(|s| s.ports.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let node_port = p
                .node_port
                .filter(|n| (NODE_PORT_MIN..=NODE_PORT_MAX).contains(n))?;
            let target_port = match &p.target_port {
                Some(IntOrString::Int(t)) => *t,
                _ => p.port,
            };
            Some(NodePort {
                node_port,
                mark: node_port_mark(node_port),
                target_port,
            })
        })
        .collect()
}

fn node_port_mark(node_port: i32) -> i32 {
    NODE_PORT_MARK | (node_port - NODE_PORT_MIN)
}

/// The `nft -f` script that replaces the node-port table: one mark rule per port in
/// prerouting and output, and a masquerade of marked traffic. With no ports, the script
/// only deletes the table.
pub(crate) fn render_node_port_table(ports: &[i32]) -> String {
    // declaring the table first makes the delete safe when it doesn't exist
    let mut out = format!("table ip {NODE_PORT_TABLE}\ndelete table ip {NODE_PORT_TABLE}\n");
    let ports: Vec<_> = ports.iter().copied().sorted().dedup().collect();
    if ports.is_empty() {
        return out;
    }
    let rules = |indent: &str| {
        ports
            .iter()
            .map(|p| {
                format!(
                    "{indent}ip daddr != {{ 127.0.0.0/8, {SERVICE_VIP_CIDR} }} fib daddr type local tcp dport {p} meta mark set {:#x}\n",
                    node_port_mark(*p)
                )
            })
            .collect::<String>()
    };
    out.push_str(&format!("table ip {NODE_PORT_TABLE} {{\n"));
    out.push_str(
        "\tchain prerouting {\n\t\ttype filter hook prerouting priority mangle; policy accept;\n",
    );
    out.push_str(&rules("\t\t"));
    out.push_str("\t}\n");
    out.push_str("\tchain output {\n\t\ttype route hook output priority mangle; policy accept;\n");
    out.push_str(&rules("\t\t"));
    out.push_str("\t}\n");
    out.push_str(
        "\tchain postrouting {\n\t\ttype nat hook postrouting priority srcnat; policy accept;\n",
    );
    out.push_str(&format!(
        "\t\tmeta mark & {NODE_PORT_MARK:#x} == {NODE_PORT_MARK:#x} masquerade\n"
    ));
    out.push_str("\t}\n}\n");
    out
}

/// Applies a skate-owned table, whose last applied text is `<table>.nft` in `run_dir`, when it differs from the last one applied, or when it is
/// gone (a reboot or a firewall flush). An unwanted table is only deleted when an earlier
/// run applied it, so a node that never had it never runs `nft`.
fn sync_nft_table(
    execer: &dyn ShellExec,
    paths: &IpvsPaths,
    table: &str,
    rendered: &str,
    wanted: bool,
) -> Result<(), SkateError> {
    let file = format!("{table}.nft");
    let applied = paths.run_dir.join(&file);
    let previous = fs::read_to_string(&applied).ok();
    let stale = previous.as_deref() != Some(rendered);
    if !wanted {
        if previous.is_none() || !stale {
            return Ok(());
        }
    } else if !stale
        && execer
            .exec("nft", &["list", "table", "ip", table], None)
            .is_ok()
    {
        return Ok(());
    }

    info!("applying the {} nftables table", table);
    fs::create_dir_all(&paths.run_dir)?;
    let pending = paths.run_dir.join(format!("{file}.new"));
    fs::write(&pending, rendered)?;
    let path = pending.to_string_lossy().to_string();
    if let Err(e) = execer.exec("nft", &["-f", &path], None) {
        // a record no table matches, so the next run tries again, also to delete it
        fs::write(&applied, "failed\n")?;
        return Err(anyhow!("nft -f {}: {}", path, e).into());
    }
    fs::rename(&pending, &applied)?;
    Ok(())
}

/// Removes keepalived configs named like a service (`<name>.<namespace>.conf`) that
/// aren't in `known`. Returns whether any were removed.
fn remove_orphan_confs(paths: &IpvsPaths, known: &HashSet<String>) -> Result<bool, SkateError> {
    let mut removed = false;
    let entries = match fs::read_dir(&paths.keepalived_dir) {
        Ok(e) => e,
        Err(_) => return Ok(false),
    };
    for entry in entries {
        let file_name = entry?.file_name().to_string_lossy().to_string();
        let Some(stem) = file_name.strip_suffix(".conf") else {
            continue;
        };
        if parse_fqn("service", stem).is_err() || known.contains(&file_name) {
            continue;
        }
        info!("removing keepalived config of deleted service {}", stem);
        fs::remove_file(paths.keepalived_dir.join(&file_name))?;
        removed = true;
    }
    Ok(removed)
}

/// Rewrites one Service's keepalived config if its backends changed. Returns whether it did.
fn sync_service(
    paths: &IpvsPaths,
    svc_name: &NamespacedName,
    record: &Resource,
    node_ports: &[NodePort],
    resolve: &dyn Fn(&str) -> HashSet<String>,
) -> Result<bool, SkateError> {
    let out = paths.keepalived_dir.join(format!("{}.conf", svc_name));
    let mut manifest: Service = serde_json::from_value(record.manifest.clone())?;

    let spec = manifest.spec.clone().unwrap_or_default();
    let host = spec
        .cluster_ip
        .clone()
        .filter(|ip| !ip.is_empty())
        .ok_or_else(|| anyhow!("service has no clusterIP"))?;
    let name = spec
        .selector
        .unwrap_or_default()
        .get("app.kubernetes.io/name")
        .unwrap_or(&"".to_string())
        .clone();
    if name.is_empty() {
        return Err(anyhow!("service selector app.kubernetes.io/name is required").into());
    }
    let ns = manifest
        .metadata
        .namespace
        .clone()
        .unwrap_or("default".to_string());
    let fqn = NamespacedName {
        name,
        namespace: ns.clone(),
    };

    let cleaned = paths.cleanup(&fqn.to_string());

    manifest.metadata.namespace = Some(ns);

    // 80 is just to have a port, could be anything
    let domain = format!("{}.pod.cluster.skate:80", fqn);
    // get all pod ips from dns <args.service_name>.cluster.skate
    debug!("looking up ips for {}", &domain);
    let addrs = resolve(&domain);

    let terminating = paths.terminated_list(&fqn.to_string())?;

    // the IP and ports too, so a changed IP replaces the old virtual server
    let frontend = format!(
        "{host}|{}",
        serde_json::to_string(&spec.ports).unwrap_or_default()
    );
    // the hash is kept per service (several services can share a selector)
    let something_changed = paths.hash_changed(
        &addrs,
        &terminating,
        node_ports,
        &frontend,
        &svc_name.to_string(),
    )? || cleaned
        || !out.exists();
    if !something_changed {
        debug!("no changes detected: {:?}", &addrs.into_iter().sorted());
        return Ok(false);
    }

    info!(
        "changes detected, rewriting keepalived config for {} -> {:?}",
        svc_name, &addrs
    );
    // check the old ADD ips in the cache file (remove those with a DEL line)
    let last_result = paths.lastresult_list(&fqn.to_string())?;
    paths.lastresult_save(
        &fqn.to_string(),
        &addrs.iter().cloned().collect::<Vec<String>>(),
    )?;
    // remove deleted items that are in the latest result
    let deleted = terminating
        .iter()
        .filter(|&i| !addrs.contains(i))
        .cloned()
        .collect::<Vec<String>>();

    // find those that are now missing, add those to the cache file under DEL
    let missing_now: Vec<_> = last_result.difference(&addrs).cloned().collect();
    paths.terminated_add(&fqn.to_string(), &missing_now)?;

    let new: Vec<_> = addrs.difference(&last_result).cloned().collect();
    info!("added: {:?}", new);
    info!("deleted: {:?}", missing_now);

    // append newly missing to deleted list
    let deleted = [deleted, missing_now].concat();

    // rewrite keepalived include file
    let mut handlebars = Handlebars::new();
    handlebars.set_strict_mode(true);

    handlebars
        .register_template_string(
            "keepalived",
            include_str!("../resources/keepalived-service.conf"),
        )
        .map_err(|e| anyhow!(e).context("failed to load keepalived file"))?;

    fs::create_dir_all(&paths.keepalived_dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&out)?;
    handlebars.render_to_write(
        "keepalived",
        &json!({
            "host": host,
            "manifest": manifest,
            "target_ips": addrs,
            "deleted_ips": deleted,
            "node_ports": node_ports,
        }),
        file,
    )?;
    Ok(true)
}

impl IpvsPaths {
    fn hash_changed(
        &self,
        addrs: &HashSet<String>,
        terminating: &HashSet<String>,
        node_ports: &[NodePort],
        frontend: &str,
        service_name: &str,
    ) -> Result<bool, SkateError> {
        let mut addrs_hasher = DefaultHasher::new();
        let addrs: Vec<_> = addrs.iter().cloned().sorted().collect();
        addrs.hash(&mut addrs_hasher);

        let mut terminating_hasher = DefaultHasher::new();
        let deleted: Vec<_> = terminating.iter().cloned().sorted().collect();
        deleted.hash(&mut terminating_hasher);

        let mut node_ports_hasher = DefaultHasher::new();
        node_ports.hash(&mut node_ports_hasher);
        frontend.hash(&mut node_ports_hasher);

        let new_hash = format!(
            "{:x}|{:x}|{:x}",
            addrs_hasher.finish(),
            terminating_hasher.finish(),
            node_ports_hasher.finish()
        );
        let hash_file_name = self.run_file(service_name, "hash");

        let old_hash = fs::read_to_string(&hash_file_name).unwrap_or_default();

        let changed = old_hash != new_hash;
        if changed {
            fs::write(&hash_file_name, new_hash)?;
        }
        Ok(changed)
    }

    fn cleanup(&self, service_name: &str) -> bool {
        let cleanup_file = self.run_file(service_name, "cleanup");
        let now = chrono::Utc::now().timestamp();
        let last_run = fs::read_to_string(&cleanup_file)
            .unwrap_or_default()
            .parse::<i64>()
            .unwrap_or_default();
        if now - last_run > CLEANUP_INTERVAL {
            let changed = self
                .cleanup_terminated_list(service_name)
                .unwrap_or_else(|e| {
                    info!("failed to clean up terminated list: {}", e);
                    false
                });

            if let Err(e) = fs::write(cleanup_file, format!("{}", now)) {
                info!("failed to write cleanup file: {}", e);
            };
            return changed;
        }
        false
    }

    fn run_file(&self, service_name: &str, kind: &str) -> PathBuf {
        self.run_dir
            .join(format!("skatelet-ipvsmon-{}.{}", service_name, kind))
    }

    fn lastresult_save(&self, service_name: &str, ips: &[String]) -> Result<(), SkateError> {
        fs::write(self.run_file(service_name, "lastresult"), ips.join("\n"))?;
        Ok(())
    }
    fn lastresult_list(&self, service_name: &str) -> Result<HashSet<String>, SkateError> {
        let contents = match fs::read_to_string(self.run_file(service_name, "lastresult")) {
            Ok(contents) => contents,
            Err(_) => return Ok(HashSet::new()),
        };

        Ok(contents.lines().map(|i| i.to_string()).collect())
    }

    fn terminated_add(&self, service_name: &str, ips: &Vec<String>) -> Result<(), SkateError> {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.run_file(service_name, "terminated"))?;
        for ip in ips {
            file.write_all(format!("{} {}\n", ip, chrono::Utc::now().timestamp()).as_bytes())?;
        }
        Ok(())
    }

    fn terminated_list(&self, service_name: &str) -> Result<HashSet<String>, SkateError> {
        let now = chrono::Utc::now().timestamp();

        let contents = match fs::read_to_string(self.run_file(service_name, "terminated")) {
            Ok(contents) => contents,
            Err(_) => return Ok(HashSet::new()),
        };

        let mut deleted = HashSet::new();

        for line in contents.lines().sorted().rev() {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() != 2 {
                continue;
            }
            let ip = parts[0];
            let ts = parts[1];

            if now - ts.parse::<i64>().map_err(|e| anyhow!(e))? > TERMINATED_MAX_AGE {
                continue;
            }

            if deleted.contains(ip) {
                continue;
            }
            deleted.insert(ip.to_string());
        }

        Ok(deleted)
    }
    // TODO - remove straight away if ipvs active + inactive conns = 0
    fn cleanup_terminated_list(&self, service_name: &str) -> Result<bool, SkateError> {
        debug!("cleaning up terminated list for {}", service_name);
        let contents = match fs::read_to_string(self.run_file(service_name, "terminated")) {
            Ok(contents) => contents,
            Err(_) => return Ok(false),
        };

        let mut new_contents = String::new();
        // want DEL lines first

        let now = chrono::Utc::now().timestamp();

        let mut keep_set = HashSet::new();

        let mut changed = false;

        for line in contents.lines().sorted().rev() {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() != 2 {
                continue;
            }
            let ip = parts[0];
            let ts = parts[1].parse::<i64>().map_err(|e| anyhow!(e))?;

            if keep_set.contains(ip) {
                changed = true;
                continue;
            }
            // terminated less than 5 minutes ago
            if now - ts < TERMINATED_MAX_AGE {
                info!(
                    "keeping {} since it was terminated {} seconds ago ( < {} seconds ago )",
                    ip,
                    now - ts,
                    TERMINATED_MAX_AGE,
                );
                keep_set.insert(ip);
                new_contents.push_str(line);
                new_contents.push('\n');
                continue;
            }

            changed = true
        }

        if changed {
            fs::write(self.run_file(service_name, "terminated"), new_contents)?;
        }

        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Commands,
    }

    use crate::skatelet::database::resource::upsert_resource;
    use crate::test_helpers::deps::test_db;
    use crate::test_helpers::exec::RecordingExec;
    use crate::test_helpers::tempdir::TempDir;

    fn paths(dir: &TempDir) -> IpvsPaths {
        IpvsPaths {
            keepalived_dir: dir.path().join("keepalived"),
            run_dir: dir.path().join("run"),
        }
    }

    async fn store_service(db: &SqlitePool, name: &str, cluster_ip: Option<&str>, selector: bool) {
        let mut spec = serde_json::json!({"ports": [{"port": 80}]});
        if let Some(ip) = cluster_ip {
            spec["clusterIP"] = ip.into();
        }
        if selector {
            spec["selector"] = serde_json::json!({"app.kubernetes.io/name": name});
        }
        let record = Resource {
            name: name.to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::Service,
            manifest: serde_json::json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": name, "namespace": "web"},
                "spec": spec,
            }),
            ..Default::default()
        };
        upsert_resource(db, &record).await.unwrap();
    }

    fn reloads(exec: &RecordingExec) -> usize {
        exec.calls()
            .iter()
            .filter(|c| *c == "systemctl reload keepalived")
            .count()
    }

    #[tokio::test]
    async fn sync_all_reloads_once_and_only_on_change() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "a", Some("10.30.0.2"), true).await;
        store_service(&db, "b", Some("10.30.0.3"), true).await;
        let ips = |_: &str| HashSet::from(["20.1.0.5".to_string()]);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("a.web.conf")).unwrap();
        assert!(conf.contains("virtual_server 10.30.0.2 80"), "{conf}");
        assert!(conf.contains("real_server 20.1.0.5 80"), "{conf}");
        assert!(p.keepalived_dir.join("b.web.conf").exists());

        // nothing changed: no reload
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 0, "{:?}", exec.calls());

        // one service's backends change: one reload
        let exec = RecordingExec::default();
        let changed = |d: &str| match d.starts_with("a.web") {
            true => HashSet::from(["20.1.0.6".to_string()]),
            false => HashSet::from(["20.1.0.5".to_string()]),
        };
        sync_all(&db, &exec, &p, &changed).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
    }

    #[tokio::test]
    async fn a_changed_ip_or_port_replaces_the_virtual_server() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "a", Some("10.30.0.5"), true).await;
        let ips = |_: &str| HashSet::from(["20.1.0.5".to_string()]);
        sync_all(&db, &RecordingExec::default(), &p, &ips)
            .await
            .unwrap();

        store_service(&db, "a", Some("10.30.0.9"), true).await;
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("a.web.conf")).unwrap();
        assert!(conf.contains("virtual_server 10.30.0.9 80"), "{conf}");
        assert!(!conf.contains("10.30.0.5"), "{conf}");

        let mut record = crate::skatelet::database::resource::get_resource(
            &db,
            &ResourceType::Service,
            "a",
            "web",
        )
        .await
        .unwrap()
        .unwrap();
        record.manifest["spec"]["ports"] = serde_json::json!([{"port": 81}]);
        upsert_resource(&db, &record).await.unwrap();
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("a.web.conf")).unwrap();
        assert!(conf.contains("virtual_server 10.30.0.9 81"), "{conf}");
    }

    #[tokio::test]
    async fn sync_all_skips_a_bad_service_and_syncs_the_rest() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "noip", None, true).await;
        store_service(&db, "nosel", Some("10.30.0.4"), false).await;
        store_service(&db, "good", Some("10.30.0.5"), true).await;

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert!(p.keepalived_dir.join("good.web.conf").exists());
        assert!(!p.keepalived_dir.join("noip.web.conf").exists());
        assert!(!p.keepalived_dir.join("nosel.web.conf").exists());
        assert_eq!(reloads(&exec), 1);
    }

    #[tokio::test]
    async fn sync_all_removes_configs_of_deleted_services() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        std::fs::create_dir_all(&p.keepalived_dir).unwrap();
        for f in ["gone.web.conf", "service-ips", "keepalived.conf"] {
            std::fs::write(p.keepalived_dir.join(f), "x").unwrap();
        }

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert!(!p.keepalived_dir.join("gone.web.conf").exists());
        assert!(p.keepalived_dir.join("service-ips").exists());
        assert!(p.keepalived_dir.join("keepalived.conf").exists());
        assert_eq!(reloads(&exec), 1);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(reloads(&exec), 0);
    }

    async fn store_node_port_service(db: &SqlitePool, name: &str, node_port: Option<i32>) {
        let mut port = serde_json::json!({"port": 80, "targetPort": 8080});
        let mut spec = serde_json::json!({
            "clusterIP": "10.30.0.9",
            "selector": {"app.kubernetes.io/name": name},
        });
        if let Some(np) = node_port {
            port["nodePort"] = np.into();
            spec["type"] = "NodePort".into();
        }
        spec["ports"] = serde_json::json!([port]);
        let record = Resource {
            name: name.to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::Service,
            manifest: serde_json::json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": name, "namespace": "web"},
                "spec": spec,
            }),
            ..Default::default()
        };
        upsert_resource(db, &record).await.unwrap();
    }

    fn nft_applies(exec: &RecordingExec) -> usize {
        exec.calls()
            .iter()
            .filter(|c| c.starts_with("nft -f ") && c.contains(NODE_PORT_TABLE))
            .count()
    }

    fn touches_node_port_table(exec: &RecordingExec) -> bool {
        exec.calls()
            .iter()
            .any(|c| c.starts_with("nft") && c.contains(NODE_PORT_TABLE))
    }

    fn applied_table(p: &IpvsPaths) -> Option<String> {
        std::fs::read_to_string(p.run_dir.join(format!("{NODE_PORT_TABLE}.nft"))).ok()
    }

    #[test]
    fn renders_the_node_port_table() {
        let empty = "table ip skate-nodeports\ndelete table ip skate-nodeports\n";
        assert_eq!(render_node_port_table(&[]), empty);
        assert_eq!(
            render_node_port_table(&[30002]),
            format!(
                "{empty}table ip skate-nodeports {{
\tchain prerouting {{
\t\ttype filter hook prerouting priority mangle; policy accept;
\t\tip daddr != {{ 127.0.0.0/8, 10.30.0.0/16 }} fib daddr type local tcp dport 30002 meta mark set 0x4002
\t}}
\tchain output {{
\t\ttype route hook output priority mangle; policy accept;
\t\tip daddr != {{ 127.0.0.0/8, 10.30.0.0/16 }} fib daddr type local tcp dport 30002 meta mark set 0x4002
\t}}
\tchain postrouting {{
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tmeta mark & 0x4000 == 0x4000 masquerade
\t}}
}}
"
            )
        );
        // sorted, and the same whatever order the services come in
        let two = render_node_port_table(&[32767, 30000]);
        assert_eq!(two, render_node_port_table(&[30000, 32767, 30000]));
        let p0 = two.find("dport 30000 meta mark set 0x4000\n").unwrap();
        let p1 = two.find("dport 32767 meta mark set 0x4acf\n").unwrap();
        assert!(p0 < p1, "{two}");
    }

    #[tokio::test]
    async fn sync_all_serves_node_ports() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_node_port_service(&db, "pg", Some(30002)).await;
        let ips = |_: &str| HashSet::from(["20.1.0.5".to_string()]);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("pg.web.conf")).unwrap();
        assert!(conf.contains("virtual_server 10.30.0.9 80"), "{conf}");
        assert!(conf.contains("virtual_server fwmark 16386 {"), "{conf}");
        assert_eq!(
            conf.matches("real_server 20.1.0.5 8080").count(),
            2,
            "{conf}"
        );
        assert_eq!(nft_applies(&exec), 1, "{:?}", exec.calls());
        assert_eq!(applied_table(&p).unwrap(), render_node_port_table(&[30002]));

        // nothing changed: the table is checked, not applied, and keepalived not reloaded
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 0, "{:?}", exec.calls());
        assert_eq!(nft_applies(&exec), 0, "{:?}", exec.calls());
        assert!(
            exec.calls()
                .contains(&"nft list table ip skate-nodeports".to_string())
        );

        // the node port changes: one rewrite and reload, and the table follows
        store_node_port_service(&db, "pg", Some(30010)).await;
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("pg.web.conf")).unwrap();
        assert!(conf.contains("virtual_server fwmark 16394 {"), "{conf}");
        assert!(!conf.contains("fwmark 16386"), "{conf}");
        assert_eq!(nft_applies(&exec), 1);
        assert_eq!(applied_table(&p).unwrap(), render_node_port_table(&[30010]));
    }

    #[tokio::test]
    async fn sync_all_reapplies_a_missing_table() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_node_port_service(&db, "pg", Some(30002)).await;
        sync_all(&db, &RecordingExec::default(), &p, &|_| HashSet::new())
            .await
            .unwrap();

        // eg a reboot or a firewall flush
        let exec = RecordingExec::default().fail_on("nft list");
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(nft_applies(&exec), 1, "{:?}", exec.calls());
    }

    #[tokio::test]
    async fn a_failing_nft_does_not_stop_the_keepalived_sync() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_node_port_service(&db, "pg", Some(30002)).await;

        let exec = RecordingExec::default().fail_on("nft");
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        assert_eq!(applied_table(&p).as_deref(), Some("failed\n"));

        // the next run tries again
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(nft_applies(&exec), 1, "{:?}", exec.calls());
    }

    #[tokio::test]
    async fn node_port_rules_go_with_the_service() {
        for change in ["cluster-ip", "delete"] {
            let db = test_db().await;
            let dir = TempDir::new();
            let p = paths(&dir);
            std::fs::create_dir_all(&p.run_dir).unwrap();
            store_node_port_service(&db, "pg", Some(30002)).await;
            let ips = |_: &str| HashSet::from(["20.1.0.5".to_string()]);
            sync_all(&db, &RecordingExec::default(), &p, &ips)
                .await
                .unwrap();

            match change {
                "cluster-ip" => store_node_port_service(&db, "pg", None).await,
                _ => crate::skatelet::database::resource::delete_resource(
                    &db,
                    &ResourceType::Service,
                    "pg",
                    "web",
                )
                .await
                .unwrap(),
            }
            let exec = RecordingExec::default();
            sync_all(&db, &exec, &p, &ips).await.unwrap();
            assert_eq!(reloads(&exec), 1, "{change}: {:?}", exec.calls());
            let conf = std::fs::read_to_string(p.keepalived_dir.join("pg.web.conf"));
            match change {
                "cluster-ip" => {
                    let conf = conf.unwrap();
                    assert!(conf.contains("virtual_server 10.30.0.9 80"), "{conf}");
                    assert!(!conf.contains("fwmark"), "{conf}");
                }
                _ => assert!(conf.is_err(), "{change}"),
            }
            assert_eq!(nft_applies(&exec), 1, "{change}: {:?}", exec.calls());
            assert_eq!(applied_table(&p).unwrap(), render_node_port_table(&[]));

            // with no node port left, later runs leave the node-port table alone
            let exec = RecordingExec::default();
            sync_all(&db, &exec, &p, &ips).await.unwrap();
            assert!(
                !touches_node_port_table(&exec),
                "{change}: {:?}",
                exec.calls()
            );
        }
    }

    #[tokio::test]
    async fn a_failed_delete_of_the_table_is_tried_again() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_node_port_service(&db, "pg", Some(30002)).await;
        sync_all(&db, &RecordingExec::default(), &p, &|_| HashSet::new())
            .await
            .unwrap();

        store_node_port_service(&db, "pg", None).await;
        let exec = RecordingExec::default().fail_on("nft -f");
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(nft_applies(&exec), 1, "{:?}", exec.calls());

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(nft_applies(&exec), 1, "{:?}", exec.calls());
        assert_eq!(applied_table(&p).unwrap(), render_node_port_table(&[]));
    }

    #[tokio::test]
    async fn only_served_and_unique_node_ports_are_marked() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_node_port_service(&db, "a", Some(30002)).await;
        // stored before the scheduler checked conflicts
        store_node_port_service(&db, "b", Some(30002)).await;
        // no selector: keepalived gets no virtual server for it
        let record = Resource {
            name: "nosel".to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::Service,
            manifest: serde_json::json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": "nosel", "namespace": "web"},
                "spec": {"type": "NodePort", "clusterIP": "10.30.0.8",
                         "ports": [{"port": 80, "nodePort": 30005}]},
            }),
            ..Default::default()
        };
        upsert_resource(&db, &record).await.unwrap();

        sync_all(&db, &RecordingExec::default(), &p, &|_| HashSet::new())
            .await
            .unwrap();
        assert_eq!(applied_table(&p).unwrap(), render_node_port_table(&[30002]));
        let a = std::fs::read_to_string(p.keepalived_dir.join("a.web.conf")).unwrap();
        let b = std::fs::read_to_string(p.keepalived_dir.join("b.web.conf")).unwrap();
        assert_eq!(
            a.contains("fwmark") as u8 + b.contains("fwmark") as u8,
            1,
            "{a}\n{b}"
        );
    }

    #[tokio::test]
    async fn a_node_without_node_ports_never_touches_the_node_port_table() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "a", Some("10.30.0.2"), true).await;
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert!(!touches_node_port_table(&exec), "{:?}", exec.calls());
    }

    /// Answers `ip route show` with `route`, records every call, and fails commands that
    /// start with `fail`.
    #[derive(Default)]
    struct RouteExec {
        route: String,
        fail: Option<String>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl ShellExec for RouteExec {
        fn exec(
            &self,
            command: &str,
            args: &[&str],
            _stdin: Option<String>,
        ) -> Result<String, Box<dyn std::error::Error>> {
            let line = [vec![command], args.to_vec()].concat().join(" ");
            self.calls.lock().unwrap().push(line.clone());
            if self
                .fail
                .as_ref()
                .is_some_and(|f| line.starts_with(f.as_str()))
            {
                return Err("failed".into());
            }
            Ok(match line.starts_with("ip -4 route show") {
                true => self.route.clone(),
                false => String::new(),
            })
        }

        fn exec_stdout(
            &self,
            command: &str,
            args: &[&str],
            stdin: Option<String>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.exec(command, args, stdin).map(|_| ())
        }
    }

    const ROUTE_SHOW: &str = "ip -4 route show table local type local exact 10.30.0.0/16";
    const ROUTE_ADD: &str = "ip route replace local 10.30.0.0/16 dev lo table local";

    #[tokio::test]
    async fn sync_all_adds_a_missing_vip_route() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        let exec = RouteExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        let calls = exec.calls.lock().unwrap().clone();
        assert!(calls.contains(&ROUTE_SHOW.to_string()), "{calls:?}");
        assert!(calls.contains(&ROUTE_ADD.to_string()), "{calls:?}");
    }

    #[tokio::test]
    async fn sync_all_leaves_a_present_vip_route() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        let exec = RouteExec {
            route: "local 10.30.0.0/16 dev lo scope host\n".to_string(),
            ..Default::default()
        };
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        let calls = exec.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|c| c.starts_with("ip route replace")),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn a_failing_ip_does_not_stop_the_sync() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "a", Some("10.30.0.2"), true).await;
        let exec = RouteExec {
            fail: Some("ip".to_string()),
            ..Default::default()
        };
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        let calls = exec.calls.lock().unwrap().clone();
        assert!(
            calls.contains(&"systemctl reload keepalived".to_string()),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("nft -f ") && c.contains(SERVICES_TABLE)),
            "{calls:?}"
        );
    }

    #[test]
    fn renders_the_services_table() {
        assert_eq!(
            render_services_table(),
            "table ip skate-services
delete table ip skate-services
table arp skate-services
delete table arp skate-services
table ip skate-services {
\tchain prerouting {
\t\ttype filter hook prerouting priority mangle; policy accept;
\t\tip daddr 10.30.0.0/16 iifname \"podman1\" meta mark set meta mark or 0x10000
\t\tip daddr 10.30.0.0/16 iifname != \"podman1\" meta mark set meta mark or 0x8000
\t}
\tchain output {
\t\ttype route hook output priority mangle; policy accept;
\t\tip daddr 10.30.0.0/16 meta mark set meta mark or 0x8000
\t}
\tchain postrouting {
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tmeta mark & 0x8000 == 0x8000 masquerade
\t\tmeta mark & 0x10000 == 0x10000 oifname \"podman1\" masquerade
\t}
}
table arp skate-services {
\tchain input {
\t\ttype filter hook input priority filter; policy accept;
\t\tarp operation request arp daddr ip 10.30.0.0/16 drop
\t\tarp operation request arp daddr ip 169.254.53.53 drop
\t}
}
"
        );
        // never the node-port bit, so it can't select a node-port virtual server
        assert_eq!((VIP_MASQ_MARK | VIP_POD_MARK) & NODE_PORT_MARK as u32, 0);
    }

    fn services_applies(exec: &RecordingExec) -> usize {
        exec.calls()
            .iter()
            .filter(|c| c.starts_with("nft -f ") && c.contains(SERVICES_TABLE))
            .count()
    }

    #[tokio::test]
    async fn sync_all_keeps_the_services_table() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(services_applies(&exec), 1, "{:?}", exec.calls());
        let applied = std::fs::read_to_string(p.run_dir.join("skate-services.nft")).unwrap();
        assert_eq!(applied, render_services_table());

        // present and unchanged: checked, not applied
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(services_applies(&exec), 0, "{:?}", exec.calls());
        assert!(
            exec.calls()
                .contains(&"nft list table ip skate-services".to_string())
        );

        // eg a reboot or a firewall flush
        let exec = RecordingExec::default().fail_on("nft list table ip skate-services");
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(services_applies(&exec), 1, "{:?}", exec.calls());

        // a failed apply is tried again
        let exec = RecordingExec::default().fail_on("nft");
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(services_applies(&exec), 1, "{:?}", exec.calls());
    }

    #[test]
    fn sync_all_parses() {
        let cli = Cli::try_parse_from(["ipvs", "sync-all"]).unwrap();
        assert!(matches!(cli.command, Commands::SyncAll));
        assert!(Cli::try_parse_from(["ipvs", "sync", "web.default", "10.30.0.2"]).is_err());
    }

    #[test]
    fn sync_service_names_must_be_valid() {
        for bad in [
            "web",
            "../../etc/passwd.default",
            "web.default/../../x",
            "web\n.default",
            "a.b.default",
        ] {
            assert!(parse_fqn("service", bad).is_err(), "{:?}", bad);
        }
    }
}
