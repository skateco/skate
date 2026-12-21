use crate::admin_session::{AdminSession, ClusterAdmin};
use crate::config::{Cluster, Config, Node};
use crate::create::CreateDeps;
use crate::errors::SkateError;
use crate::node_client::{NodeClient, NodeClients, SecretValues};
use crate::node_spec::{NodeSpec, PODMAN_VERSION_SEMVER_REQUEST, validate_podman_version_req};
use crate::object_list_item::ObjectListItem;
use crate::refresh::{Refresh, RefreshDeps};
use crate::scheduler::{DefaultScheduler, Scheduler};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::state::state::ClusterState;
use crate::storage::choose_pinned_region;
use crate::supported_resources::SupportedResources;
use crate::upgrade::{converge_node, skatelet_binary};
use crate::util::{RE_CIDR, RE_HOST_SEGMENT, RE_IP};
use crate::validation::validate_resource_names;
use anyhow::{anyhow, ensure};
use clap::Args;
use itertools::Itertools;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::Arc;
use validator::Validate;

const COREDNS_MANIFEST: &str = include_str!("../../manifests/coredns.yaml");
const INGRESS_MANIFEST: &str = include_str!("../../manifests/ingress.yaml");

// The floor tested for userns=auto (design.md D1): Ubuntu 24.04 ships podman 4.9.3 on
// kernel 6.8. Older versions are unsupported rather than known broken.
const MIN_KERNEL_VERSION: (u32, u32) = (6, 8);

#[derive(Debug, Args, Validate)]
pub struct CreateNodeArgs {
    /// Accept the initial source ranges for stored Ingresses without prompting.
    #[arg(long)]
    accept_ingress_classes: bool,
    #[validate(
        regex(path = *RE_HOST_SEGMENT, message = "name can only contain a-z, 0-9, _ or -"),
        length(min = 1, max = 128)
    )]
    #[arg(long, long_help = "Name of the node.")]
    name: String,
    #[validate(length(max = 253))]
    #[arg(long, long_help = "IP or domain name of the node from skate cli.")]
    host: String,
    #[validate(regex(path = *RE_IP, message = "peer-host must be a valid ipv4 address"))]
    #[arg(long, long_help = "IP of the node from other cluster hosts.")]
    peer_host: Option<String>,
    #[arg(long, long_help = "Ssh user for connecting")]
    user: Option<String>,
    #[arg(long, long_help = "Ssh key for connecting")]
    key: Option<String>,
    #[arg(long, long_help = "Ssh port for connecting")]
    port: Option<u16>,
    #[arg(
        long,
        long_help = "Ssh port of the node from other cluster hosts, at peer-host. Defaults to --port. Set it when the cli reaches the node through NAT, port forwarding or a bastion."
    )]
    peer_port: Option<u16>,
    #[validate(regex(path = *RE_CIDR, message = "subnet-cidr must be a valid ipv4 cidr range"))]
    #[arg(
        long,
        long_help = "Subnet cidr for podman network (must be unique range per host)"
    )]
    subnet_cidr: String,
    #[arg(
        long,
        long_help = "Install this local skatelet binary instead of the latest release. It must be built for the node's platform."
    )]
    skatelet_binary: Option<String>,
    #[arg(
        long,
        long_help = "Don't probe the node's transfer rate. Volume moves are then estimated at the default rate until 'skate cluster probe-transfer' measures it."
    )]
    skip_transfer_probe: bool,
    #[arg(
        long,
        long_help = "The SHA256 fingerprint the node's SSH host key must have, as `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` prints it on the node (SHA256:...). Without it, a key listed in ~/.ssh/known_hosts is pinned, or else you're asked to confirm the key (accepted without asking when there's no terminal)."
    )]
    host_key_fingerprint: Option<String>,

    #[command(flatten)]
    config: ConfigFileArgs,
}

/// The cluster config entry for the node `args` describes.
fn node_from_args(args: &CreateNodeArgs) -> Node {
    Node {
        name: args.name.clone(),
        host: args.host.clone(),
        peer_host: args.peer_host.clone().unwrap_or(args.host.clone()),
        port: args.port,
        peer_port: args.peer_port,
        user: args.user.clone(),
        key: args.key.clone(),
        admin_user: None,
        admin_key: None,
        subnet_cidr: args.subnet_cidr.clone(),
        transfer_rate: None,
        host_key: None,
    }
}

async fn connect_ingress_nodes<D: CreateDeps>(
    deps: &D,
    cluster: &Cluster,
) -> Result<NodeClients, SkateError> {
    let (conns, errors) = deps.get().cluster_connect(cluster).await;
    if let Some(errors) = errors {
        return Err(anyhow!(
            "Cannot check ingress support. Reconnect these nodes and retry:\n{errors}"
        )
        .into());
    }
    conns.ok_or_else(|| anyhow!("Cannot check ingress support. No nodes connected.").into())
}

async fn check_ingress_peers<D: CreateDeps>(
    deps: &D,
    config: &Config,
    cluster: &Cluster,
    new_node: &str,
) -> Result<(), SkateError> {
    let mut peers = cluster.clone();
    peers.nodes.retain(|n| n.name != new_node);
    if peers.nodes.is_empty() {
        return Ok(());
    }
    let conns = connect_ingress_nodes(deps, &peers).await?;
    let scope = InfoScope {
        kinds: Some(vec![]),
        pods: false,
        host: false,
        pod_names: None,
    };
    let mut state = Refresh::<D>::refreshed_state(&cluster.name, &conns, config, &scope).await?;
    // Refresh also includes configured nodes that have no connection.
    state.nodes.retain(|n| n.node_name != new_node);
    crate::scheduler::check_ingress_compatibility(&state)?;
    Ok(())
}

/// Provisions a node: checks it, then stages the skatelet binary and a node spec and
/// runs `skatelet admin setup` in one password-authenticated sudo elevation (design.md
/// D5). Then it re-runs setup on the existing nodes so they learn the new peer, and
/// applies the cluster manifests. Every elevation shares one `AdminSession`, so the sudo
/// password is prompted once for the whole command.
pub async fn create_node<D: CreateDeps>(deps: &D, args: CreateNodeArgs) -> Result<(), SkateError> {
    args.validate()?;
    let mut config = Config::load(Some(args.config.skateconfig.clone()))?;

    let mut cluster = config.active_cluster(args.config.context.clone())?.clone();
    let previous_cluster = cluster.clone();

    let mut nodes_iter = cluster.nodes.clone().into_iter();

    let existing_index = nodes_iter
        .find_position(|n| n.name == args.name)
        .map(|(p, _n)| p);

    // will clobber
    // TODO - ask

    let mut node = node_from_args(&args);

    let previous_key = existing_index
        .map(|i| &cluster.nodes[i])
        .filter(|n| n.host == node.host && n.port.unwrap_or(22) == node.port.unwrap_or(22))
        .and_then(|n| n.host_key.clone());
    if let Some(presented) = deps
        .get()
        .fetch_host_key(&node)
        .await
        .map_err(|e| anyhow!("node {}: {}", node.name, e))?
    {
        let ask = crate::host_key::ask_or_accept;
        let trust = match args.host_key_fingerprint.as_deref() {
            Some(fp) => crate::host_key::Trust::Fingerprint(fp),
            None => crate::host_key::Trust::Ask(&ask),
        };
        let line =
            crate::host_key::decide_for(&node, previous_key.as_deref(), false, &presented, trust)
                .map_err(|e| anyhow!(e))?;
        println!(
            "node {} host key {}",
            node.name,
            crate::host_key::fingerprint(&presented)
        );
        node.host_key = Some(line);
    }

    match existing_index {
        Some(idx) => {
            cluster.nodes[idx] = node.clone();
        }
        None => {
            cluster.nodes.push(node.clone());
        }
    };

    config.replace_cluster(&cluster)?;

    let conn = deps
        .get()
        .node_connect_admin(&cluster, &node)
        .await
        .map_err(|e| -> Box<dyn Error> { anyhow!("{}", e).into() })?;
    let info = conn.get_node_bootstrap_info().await?;

    println!("{:}", &info.platform);

    // Check the runtime floor before changing anything, on the node or in the config.
    // A podman that isn't installed yet is checked by setup after installing it.
    let kernel = conn.execute("uname -r", false).await?;
    validate_kernel_version(kernel.trim())?;
    if let Some(version) = info.podman_version.as_ref() {
        validate_podman_version_req(version, PODMAN_VERSION_SEMVER_REQUEST)?;
    }
    if cluster.pinned_id_region.is_none() {
        let (others, errors) = deps.get().cluster_connect_admin(&cluster).await;
        if let Some(errors) = errors {
            for e in errors.errors.iter().filter(|e| e.node_name != node.name) {
                eprintln!("{} - {}", e.node_name, e.error)
            }
        }
        let others = others.unwrap_or(NodeClients { clients: vec![] });
        let conns: Vec<&dyn NodeClient> = std::iter::once(conn.as_ref())
            .chain(
                others
                    .clients
                    .iter()
                    .filter(|c| c.node_name() != node.name)
                    .map(|c| c.as_ref()),
            )
            .collect();
        ensure_pinned_region(&mut cluster, &conns).await?;
        config.replace_cluster(&cluster)?;
    }
    let mut spec = NodeSpec::generate(&cluster, &node, &info.platform)?;
    // Without a deploy key the node would get an empty authorized_keys and no way to
    // reach the gateway, and later deploy connections fail with confusing auth errors.
    if spec.deploy.keys.is_empty() {
        return Err(anyhow!(
            "no deploy key configured for cluster {}: set deploy_keys, or default_key (whose .pub is used), in the cluster config",
            cluster.name
        )
        .into());
    }
    // Adding a node reapplies the ingress DaemonSet. Check peer support before
    // provisioning, and transfer Namespace records while the existing cluster is leased.
    check_ingress_peers(deps, &config, &cluster, &node.name).await?;
    let binary = skatelet_binary(&info.platform, args.skatelet_binary.as_deref()).await?;
    let session = Arc::new(AdminSession::for_cli());
    let admin = session.cluster(&cluster.name);
    let peers = if previous_cluster.nodes.is_empty() {
        NodeClients { clients: vec![] }
    } else {
        let (conns, errors) = deps.get().cluster_connect(&previous_cluster).await;
        if let Some(errors) = errors {
            return Err(anyhow!(
                "Cannot verify Namespace inventory. Reconnect these nodes and retry:\n{errors}"
            )
            .into());
        }
        let conns = conns
            .ok_or_else(|| anyhow!("Cannot verify Namespace inventory. No nodes connected."))?;
        let configured: BTreeSet<_> = previous_cluster
            .nodes
            .iter()
            .map(|n| n.name.clone())
            .collect();
        let connected: BTreeSet<_> = conns.clients.iter().map(|c| c.node_name()).collect();
        if configured != connected {
            return Err(anyhow!(
                "Cannot verify Namespace inventory. Reconnect all configured nodes and retry."
            )
            .into());
        }
        conns
    };
    let lease = crate::write_lease::WriteLease::acquire(&peers, "skate create node").await?;
    let watch = lease.watch();
    let provision: Result<(), SkateError> = async {
        if !peers.clients.is_empty() {
            spec.namespace_inventory = Some(verified_namespace_inventory(&peers, admin).await?);
        }
        watch.check()?;
        let spec_json = serde_json::to_vec_pretty(&spec)?;
        conn.admin_provision(admin, Some(&binary), &spec_json)
            .await?;
        watch.check()?;

        // The new node learned its peers from its spec. Reconverge the existing nodes
        // using ordinary specs that preserve local Namespace records.
        let (all_conns, errors) = deps.get().cluster_connect_admin(&cluster).await;
        if let Some(errors) = errors {
            return Err(anyhow!(
                "Cannot update cluster peers. Reconnect these nodes and retry:\n{errors}"
            )
            .into());
        }
        let all_conns =
            all_conns.ok_or_else(|| anyhow!("Cannot update cluster peers. No nodes connected."))?;
        for other in all_conns
            .clients
            .iter()
            .filter(|c| c.node_name() != node.name)
        {
            watch.check()?;
            reconfigure_node(other.as_ref(), admin, &cluster).await?;
        }
        watch.check()?;
        config.persist(Some(args.config.skateconfig.clone()))?;
        Ok(())
    }
    .await;
    lease.release().await;
    provision?;

    let scheduler = DefaultScheduler::with_admin_session(session.clone());
    install_cluster_manifests_with(
        deps,
        &args.config,
        &cluster,
        &scheduler,
        Some(&node.name),
        args.accept_ingress_classes,
    )
    .await?;

    propagate_to_new_node(deps, &config, &cluster, &node, &session, &scheduler).await?;

    if !args.skip_transfer_probe {
        crate::transfer_probe::probe_and_save(
            deps.get().as_ref(),
            &mut config,
            &args.config.skateconfig,
            &mut cluster,
            &node.name,
        )
        .await;
    }
    Ok(())
}

async fn verified_namespace_inventory(
    peers: &NodeClients,
    admin: ClusterAdmin<'_>,
) -> anyhow::Result<Vec<ObjectListItem>> {
    let mut reports = Vec::new();
    for peer in &peers.clients {
        let node = peer.node_name();
        let report = peer.namespace_inventory(Some(admin)).await.map_err(|e| {
            anyhow!("{node}: could not read namespace inventory: {e:#}. Ensure every configured node runs the matching skatelet and has completed setup")
        })?;
        reports.push((node, report));
    }
    merge_namespace_inventories(reports)
}

fn merge_namespace_inventories(
    reports: Vec<(String, Vec<ObjectListItem>)>,
) -> anyhow::Result<Vec<ObjectListItem>> {
    use crate::namespaces::{deleting, pending, protected};

    let mut inventory: BTreeMap<String, (ObjectListItem, usize)> = BTreeMap::new();
    let nodes = reports.len();
    for (node, objects) in reports {
        let mut seen = BTreeSet::new();
        for object in objects {
            let name = object.name.name.clone();
            ensure!(
                object.resource_type == ResourceType::Namespace
                    && object.name.namespace.is_empty()
                    && object.manifest.is_some()
                    && seen.insert(name.clone()),
                "{node}: invalid Namespace inventory"
            );
            ensure!(
                !deleting(&object) && !pending(&object),
                "{node}: Namespace {name} has deletion or policy activation pending. Finish or repair the operation before joining a node."
            );
            let (existing, count) = inventory
                .entry(name.clone())
                .or_insert_with(|| (object.clone(), 0));
            ensure!(
                existing.generation == object.generation
                    && existing.manifest_hash == object.manifest_hash
                    && protected(existing) == protected(&object),
                "{node}: Namespace {name} differs across peers. Use an admin-reviewed manifest to repair the cluster before joining a node."
            );
            *count += 1;
        }
        ensure!(
            seen.contains("skate"),
            "{node}: system Namespace is missing. Complete node setup before joining."
        );
    }
    for (name, (object, count)) in &inventory {
        ensure!(
            !protected(object) || *count == nodes,
            "Namespace {name} is protected and missing on some peers. Repair the cluster before joining a node."
        );
    }
    Ok(inventory.into_values().map(|(object, _)| object).collect())
}

/// Copies the cluster's Ingresses, Services, Secrets and ConfigMaps to the new `node`. Connects
/// over the deploy path, since resources outside the `skate` namespace are applied
/// through the gateway, which admin-only connections can't reach. Secrets are read with
/// their values through each deploy connection's admin side; otherwise the new node
/// would get redacted copies.
async fn propagate_to_new_node<D: RefreshDeps>(
    deps: &D,
    config: &Config,
    cluster: &Cluster,
    node: &Node,
    session: &AdminSession,
    scheduler: &DefaultScheduler,
) -> Result<(), SkateError> {
    let (conns, errors) = deps.get().cluster_connect(cluster).await;
    if let Some(errors) = errors {
        for e in errors.errors {
            eprintln!("{} - {}", e.node_name, e.error)
        }
    }
    let conns = conns.ok_or_else(|| anyhow!("failed to create cluster connections"))?;

    let lease = crate::write_lease::WriteLease::acquire(&conns, "skate create node").await?;
    let result: Result<(), SkateError> = async {
        let state = Refresh::<D>::refreshed_state_with_secret_values(
            &cluster.name,
            &conns,
            config,
            SecretValues::Include(session.cluster(&cluster.name)),
        )
        .await?;

        // Re-check after obtaining this lease. Never copy sites using a stale policy.
        if !matches!(
            class_provisioning(&state, None)?,
            ClassProvisioning::Current
        ) {
            return Err(anyhow!("IngressClasses must be provisioned before copying routes").into());
        }
        propagate_static_resources(scheduler, &conns, node, &state).await?;
        Ok(())
    }
    .await;
    lease.release().await;
    result
}

/// Chooses the cluster's pinned ID region if it has none, above every subuid and subgid
/// entry on the nodes reachable through `conns` (design D2). Nodes that can't be read
/// are skipped with a warning: if one of them overlaps the region, its setup refuses.
pub(crate) async fn ensure_pinned_region(
    cluster: &mut Cluster,
    conns: &[&dyn NodeClient],
) -> Result<(), Box<dyn Error>> {
    if cluster.pinned_id_region.is_some() {
        return Ok(());
    }
    let mut files = vec![];
    for conn in conns {
        match conn
            .execute("cat /etc/subuid /etc/subgid 2>/dev/null; true", false)
            .await
        {
            Ok(contents) => files.push(contents),
            Err(e) => eprintln!(
                "{} - failed to read /etc/subuid and /etc/subgid: {}",
                conn.node_name(),
                e
            ),
        }
    }
    let read: Vec<&str> = files.iter().map(String::as_str).collect();
    let region = choose_pinned_region(&read);
    println!(
        "reserving subuid/subgid region {}:{} for PVC UID ranges",
        region.base, region.size
    );
    cluster.pinned_id_region = Some(region);
    Ok(())
}

/// Converges an existing node to its regenerated spec with the skatelet already
/// installed there. Used for peer and policy changes.
pub(crate) async fn reconfigure_node(
    conn: &dyn NodeClient,
    admin: ClusterAdmin<'_>,
    cluster: &Cluster,
) -> Result<(), Box<dyn Error>> {
    let name = conn.node_name();
    let node = cluster
        .nodes
        .iter()
        .find(|n| n.name == name)
        .ok_or_else(|| anyhow!("{} is not in the cluster config", name))?;
    let info = conn.get_node_bootstrap_info().await?;
    converge_node(conn, admin, cluster, node, &info.platform, None).await
}

/// Checks `uname -r` output (eg `6.8.0-142-generic`) against `MIN_KERNEL_VERSION`.
fn validate_kernel_version(installed: &str) -> Result<(), Box<dyn Error>> {
    let (min_major, min_minor) = MIN_KERNEL_VERSION;
    let parse_err = || {
        anyhow!(
            "failed to parse installed kernel version {:?} (minimum {}.{})",
            installed,
            min_major,
            min_minor
        )
    };
    let release = installed
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap_or_default();
    let mut parts = release.split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return Err(parse_err().into());
    };

    if (major, minor) < MIN_KERNEL_VERSION {
        return Err(anyhow!(
            "installed kernel version {} is below the minimum {}.{}",
            installed,
            min_major,
            min_minor
        )
        .into());
    }
    Ok(())
}

// propagate existing resources to new node, such as secrets, ingress, services
// for now just takes them from the first node
// TODO - do some kind of lookup and merge
// could be to take only resources that are the same on all nodes, log others
async fn propagate_static_resources(
    scheduler: &DefaultScheduler,
    all_conns: &NodeClients,
    node: &Node,
    state: &ClusterState,
) -> Result<(), Box<dyn Error>> {
    let replan = |kinds: &[ResourceType]| -> Result<Vec<SupportedResources>, Box<dyn Error>> {
        state
            .catalogue(None, kinds, None, None)
            .into_iter()
            .map(|item| {
                // planned against the new node alone, so the generation is carried over
                // rather than restarting at 1 there
                let mut manifest = SupportedResources::from_record(item.object)?;
                manifest.metadata_mut().generation = Some(item.object.generation);
                Ok(manifest)
            })
            .collect()
    };
    let manifests = replan(&[
        ResourceType::Ingress,
        ResourceType::Secret,
        ResourceType::ConfigMap,
    ])?;
    // Services are planned against the whole cluster, so the new node gets the IP and node
    // ports the other nodes have, and only the new node's operations run
    let services =
        crate::scheduler::node_ports::prepare_replan(state, replan(&[ResourceType::Service])?);

    println!("propagating {} resources", manifests.len() + services.len());

    let mut filtered_state = state.clone();
    filtered_state.nodes = vec![
        state
            .nodes
            .iter()
            .find(|n| n.node_name == node.name)
            .cloned()
            .unwrap(),
    ];

    scheduler
        .schedule(all_conns, &mut filtered_state, manifests, false)
        .await?
        .check()?;
    scheduler
        .only_on(&node.name)
        .schedule(all_conns, &mut state.clone(), services, false)
        .await?
        .check()?;

    // PVC records and StorageClasses are copied as they are: planning them against the
    // new node alone would give each PVC a new UID base and lose its home node.
    let records: Result<Vec<_>, _> = state
        .catalogue(None, &[ResourceType::PersistentVolumeClaim], None, None)
        .into_iter()
        .chain(state.catalogue(
            None,
            &[ResourceType::StorageClass],
            Some(crate::supported_resources::STORAGE_CLASS_NAMESPACE),
            None,
        ))
        .map(|item| SupportedResources::try_from(item.object))
        .collect();
    let records = records?;
    println!("copying {} PVC and StorageClass records", records.len());
    scheduler
        .copy_records(all_conns, &state.cluster_name, &node.name, &records)
        .await?;

    Ok(())
}

fn template_coredns_manifest(config: &Cluster) -> String {
    let noop_dns_server = "127.0.0.1:6053";

    let mut gathersrv_list = vec![];
    let mut forward_list = vec![];
    let mut rewrite_list = vec![];

    let padding = " ".repeat(15); // get past the yaml indentation

    // the gathersrv stanza needs a list of upstreams to forward to
    config.nodes.iter().enumerate().for_each(|(i, n)| {
        let node_name = &n.name;
        let domain = format!("pod.n-{node_name}.skate.",);
        let peer_host = &n.peer_host;

        gathersrv_list.push(format!("{padding}{domain} {i}"));

        forward_list.push(format!(
            r#"{padding}forward {domain} {peer_host}:5553 {noop_dns_server} {{
{padding}    policy sequential
{padding}    health_check 0.5s
{padding}}}"#,
        ));
        rewrite_list.push(format!(
            "{padding}rewrite name suffix .n-{node_name}.skate. .cluster.skate."
        ))
    });

    COREDNS_MANIFEST
        .replace("%%rewrite_list%%", &rewrite_list.join("\n"))
        .replace("%%forward_list%%", &forward_list.join("\n"))
        .replace("%%gathersrv_list%%", &gathersrv_list.join("\n"))
        .replace("%%cluster_dns%%", crate::node_spec::CLUSTER_DNS_IP)
}

/// Applies the cluster manifests (coredns, nginx ingress) to every node. They live in
/// the admin-only `skate` namespace, so they go through the admin path.
pub async fn install_cluster_manifests<D: CreateDeps>(
    deps: &D,
    args: &ConfigFileArgs,
    config: &Cluster,
    accept_ingress_classes: bool,
) -> Result<(), Box<dyn Error>> {
    install_cluster_manifests_with(
        deps,
        args,
        config,
        &DefaultScheduler::new(),
        None,
        accept_ingress_classes,
    )
    .await
}

/// The cluster manifests: coredns, templated for the cluster's nodes, and nginx ingress.
///
/// coredns serves .cluster.skate to the host on 127.0.0.1:5053 and to pods on
/// [`crate::node_spec::CLUSTER_DNS_IP`]:53. Pod names come from every node's coredns on
/// port 5553, through the gathersrv plugin.
fn cluster_manifests(cluster: &Cluster) -> Result<Vec<SupportedResources>, Box<dyn Error>> {
    let mut resources = vec![];
    for yaml in [
        template_coredns_manifest(cluster),
        INGRESS_MANIFEST.to_string(),
    ] {
        for doc in serde_yaml::Deserializer::from_str(&yaml) {
            let value = serde_yaml::Value::deserialize(doc)?;
            if let serde_yaml::Value::Mapping(_) = value {
                let resource = SupportedResources::try_from(&value)?.fixup()?;
                validate_resource_names(&resource).map_err(|e| anyhow!("{}: {}", resource, e))?;
                resources.push(resource);
            }
        }
    }
    Ok(resources)
}

enum ClassProvisioning {
    Seed(Vec<SupportedResources>, Vec<String>),
    Copy(String, Vec<SupportedResources>),
    Current,
}

// Compare each node's inventory directly. The merged catalogue can hide a
// missing or stale copy, which must never be treated as a fresh cluster.
fn class_provisioning(
    state: &ClusterState,
    joining: Option<&str>,
) -> Result<ClassProvisioning, Box<dyn Error>> {
    use crate::ingress_access::{self, EXTERNAL, INTERNAL};
    use std::collections::BTreeMap;
    crate::scheduler::check_ingress_compatibility(state)?;
    let mut peers = None;
    let mut target = None;
    let mut stored = vec![];
    for node in &state.nodes {
        let mut classes = BTreeMap::new();
        let info = node
            .system_info()
            .ok_or_else(|| anyhow!("Cannot read {}", node.node_name))?;
        for row in &info.resources {
            match row.resource_type {
                ResourceType::IngressClass => {
                    let record = SupportedResources::try_from(row)?;
                    let SupportedResources::IngressClass(class) = &record else {
                        return Err(anyhow!("Invalid IngressClass {}", row.name).into());
                    };
                    validate_resource_names(&record)?;
                    ingress_access::ranges(class)?;
                    if record.name() != row.name {
                        return Err(anyhow!("Invalid class identity {}", row.name).into());
                    }
                    classes.insert(
                        row.name.name.clone(),
                        (row.generation, row.manifest_hash.clone(), record),
                    );
                }
                ResourceType::Ingress => stored.push((&node.node_name, row)),
                _ => {}
            }
        }
        if joining == Some(&node.node_name) && state.nodes.len() > 1 {
            target = Some((node.node_name.clone(), classes));
        } else if let Some(expected) = &peers {
            if expected != &classes {
                return Err(anyhow!(
                    "IngressClass copies differ on {}. Reapply the intended classes before provisioning.",
                    node.node_name
                ).into());
            }
        } else {
            peers = Some(classes);
        }
    }
    let peers = peers.ok_or_else(|| anyhow!("No class inventory available"))?;
    if !peers.is_empty() && (!peers.contains_key(INTERNAL) || !peers.contains_key(EXTERNAL)) {
        return Err(anyhow!("Missing protected IngressClass. Apply the intended internal and external classes explicitly.").into());
    }
    if let Some((name, target)) = target {
        if !target.is_empty() && target != peers {
            return Err(anyhow!(
                "Joining node has conflicting IngressClasses. Reconcile its records first."
            )
            .into());
        }
        if peers.is_empty() {
            return Err(anyhow!("Initialize the existing cluster with skate create cluster-resources before adding a node").into());
        }
        if target.is_empty() {
            return Ok(ClassProvisioning::Copy(
                name,
                peers.into_values().map(|(_, _, r)| r).collect(),
            ));
        }
    }
    if !peers.is_empty() {
        return Ok(ClassProvisioning::Current);
    }
    let defaults = ingress_access::defaults();
    let mut preview = vec![];
    for (node, row) in stored {
        let SupportedResources::Ingress(site) = SupportedResources::try_from(row)? else {
            return Err(anyhow!("Invalid Ingress {}", row.name).into());
        };
        let name = ingress_access::selected(&site);
        let allowed = match defaults
            .iter()
            .find(|c| c.metadata.name.as_deref() == Some(name))
        {
            Some(class) => ingress_access::ranges(class)?.join(", "),
            None => "DENY ALL (unknown class)".into(),
        };
        preview.push(format!("{node}: {} -> {name}: {allowed}", row.name));
    }
    let seed = defaults
        .into_iter()
        .map(|class| SupportedResources::IngressClass(class).fixup())
        .collect::<Result<_, _>>()?;
    preview.sort();
    Ok(ClassProvisioning::Seed(seed, preview))
}

/// Applies the cluster manifests with `scheduler`, so a caller can share its admin
/// session.
async fn install_cluster_manifests_with<D: CreateDeps>(
    deps: &D,
    args: &ConfigFileArgs,
    cluster: &Cluster,
    scheduler: &DefaultScheduler,
    joining: Option<&str>,
    accept_ingress_classes: bool,
) -> Result<(), Box<dyn Error>> {
    println!("applying cluster manifests");
    let config = Config::load(Some(args.skateconfig.clone()))?;
    let conns = connect_ingress_nodes(deps, cluster).await?;
    let mut approved = Vec::new();
    loop {
        let lease = crate::write_lease::WriteLease::acquire(&conns, "skate create").await?;
        let result: Result<Option<Vec<String>>, Box<dyn Error>> = async {
            let mut state = Refresh::<D>::refreshed_state(
                &cluster.name,
                &conns,
                &config,
                &InfoScope::everything(),
            )
            .await?;
            let classes = class_provisioning(&state, joining)?;
            let resources = cluster_manifests(cluster)?;
            let watch = lease.watch();
            match classes {
                ClassProvisioning::Seed(seed, preview) => {
                    if preview != approved {
                        return Ok(Some(preview));
                    }
                    watch.check()?;
                    scheduler
                        .schedule(&conns, &mut state, seed, false)
                        .await?
                        .check()?;
                }
                ClassProvisioning::Copy(node, records) => {
                    watch.check()?;
                    scheduler
                        .copy_records(&conns, &cluster.name, &node, &records)
                        .await?;
                }
                ClassProvisioning::Current => {}
            }
            watch.check()?;
            scheduler
                .schedule(&conns, &mut state, resources, false)
                .await?
                .check()?;
            Ok(None)
        }
        .await;
        lease.release().await;
        let Some(preview) = result? else {
            return Ok(());
        };
        // Never hold the write lease during operator input. Refresh and
        // compare the exact preview again under the next lease before seeding.
        if !approved.is_empty() {
            return Err(anyhow!(
                "Stored Ingresses changed during confirmation. Retry initialization."
            )
            .into());
        }
        for row in &preview {
            eprintln!("{row}");
        }
        if !accept_ingress_classes && !dialoguer::Confirm::new()
            .with_prompt("Apply these source ranges to stored Ingresses? Unresolved classes will deny all traffic")
            .default(false)
            .interact()?
        {
            return Err(anyhow!("IngressClass initialization cancelled").into());
        }
        approved = preview;
    }
}

#[cfg(test)]
mod ingress_tests {
    use super::*;
    use crate::test_helpers::{
        cli_cluster::{Nodes, config_args},
        objects::node_state,
        ssh_mocks::MockNodeClient,
        tempdir::TempDir,
    };

    #[tokio::test]
    async fn join_inventory_errors_name_the_node_and_the_cause() {
        let peers = NodeClients {
            clients: vec![Box::new(
                MockNodeClient::new("n1").failing_namespace_admin("sudo rejected the password"),
            )],
        };
        let session = crate::admin_session::AdminSession::with_password(None);
        let err = verified_namespace_inventory(&peers, session.cluster("c"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("n1: could not read namespace inventory")
                && err.contains("sudo rejected the password"),
            "{err}"
        );
    }

    // 4.2: a newer CLI joining a node to a cluster whose skatelet predates the namespace
    // protocol stops with the node name, the cause and the upgrade hint.
    #[tokio::test]
    async fn join_names_a_peer_skatelet_without_the_namespace_protocol() {
        let old = "sudo: skatelet admin namespace-inventory-v1: error: unrecognized subcommand 'namespace-inventory-v1'";
        let peers = NodeClients {
            clients: vec![
                Box::new(MockNodeClient::new("n1")),
                Box::new(MockNodeClient::new("n2").failing_namespace_admin(old)),
            ],
        };
        let session = crate::admin_session::AdminSession::with_password(None);
        let err = verified_namespace_inventory(&peers, session.cluster("c"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("n2: could not read namespace inventory")
                && err.contains("unrecognized subcommand 'namespace-inventory-v1'")
                && err.contains("runs the matching skatelet"),
            "{err}"
        );
    }

    #[test]
    fn joins_refuse_inconsistent_grants_and_verify_empty_namespaces() {
        let item = |name, annotations| ObjectListItem {
            resource_type: ResourceType::Namespace,
            name: crate::util::NamespacedName::new(name, ""),
            manifest_hash: "revision".into(),
            generation: 1,
            manifest: Some(
                serde_yaml::from_str(&format!(
                    "metadata: {{name: {name}, annotations: {annotations}}}"
                ))
                .unwrap(),
            ),
            ..Default::default()
        };
        let skate = item("skate", "{}");
        let empty = item("empty", "{}");
        let granted = item("monitoring", "{admission.skate.io/grants: 'hostPID: true'}");
        let good = vec![skate.clone(), granted.clone(), empty];
        let merge =
            |one, two| merge_namespace_inventories(vec![("one".into(), one), ("two".into(), two)]);
        let inventory = merge(good.clone(), vec![skate.clone(), granted.clone()]).unwrap();
        assert_eq!(inventory.len(), 3);
        assert!(inventory.iter().any(|item| item.name.name == "empty"));

        let missing = merge(good.clone(), vec![skate.clone()]).unwrap_err();
        assert!(missing.to_string().contains("protected and missing"));
        let mut changed = granted.clone();
        changed.generation += 1;
        let divergent = merge(good.clone(), vec![skate.clone(), changed]).unwrap_err();
        assert!(divergent.to_string().contains("differs across peers"));

        let pending = item("monitoring", "{skate.io/pending: 'true'}");
        assert!(
            merge(good.clone(), vec![skate.clone(), pending])
                .unwrap_err()
                .to_string()
                .contains("activation pending")
        );
        let deleting = item("empty", "{skate.io/deleting: 'true'}");
        assert!(
            merge(good, vec![skate, granted, deleting])
                .unwrap_err()
                .to_string()
                .contains("deletion")
        );
    }

    #[test]
    fn legacy_converter_fixture_passes_namespace_manifest_parser() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/namespace-migration.yaml"
        );
        let documents = crate::apply::read_manifests(vec![path.into()]).unwrap();
        let mut entries = BTreeMap::new();
        for doc in documents {
            let resource = doc.fixup().unwrap();
            let SupportedResources::Namespace(ns) = resource else {
                panic!("expected Namespace")
            };
            crate::namespaces::validate(&ns).unwrap();
            entries.insert(
                ns.metadata.name.clone().unwrap(),
                crate::namespaces::grants(&ns).unwrap(),
            );
        }
        assert_eq!(
            entries.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "default",
                "empty",
                "implicit-only",
                "monitoring",
                "runtime-only",
                "web",
            ]
        );
        let grants = entries["monitoring"].as_ref().unwrap();
        assert!(grants.host_pid);
        assert_eq!(grants.host_path[0].prefix, "/proc");
        assert!(grants.host_path[0].read_only);
        assert_eq!(entries.into_values().flatten().count(), 1);
    }

    #[test]
    fn provision_classes_only_on_empty_clusters_and_copy_edited_records() {
        use crate::test_helpers::objects::{class_records, stored_record};
        let mut state = ClusterState {
            nodes: vec![node_state("one")],
            ..Default::default()
        };
        let resources = |n: &mut crate::state::state::NodeState, rows| {
            n.host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources = rows
        };
        let sites = ["external", "nginx"].map(|name| {
            let yaml = format!(
                "apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {{name: {name}, namespace: web}}
spec: {{ingressClassName: {name}}}"
            );
            stored_record(&yaml, |_| {})
        });
        resources(&mut state.nodes[0], sites.into());
        let ClassProvisioning::Seed(seed, preview) =
            class_provisioning(&state, Some("one")).unwrap()
        else {
            panic!()
        };
        assert_eq!(seed.len(), 2);
        assert!(preview[0].contains("0.0.0.0/0"));
        assert!(preview[1].contains("DENY ALL"));
        let mut edited = class_records();
        edited[0] = stored_record(
            include_str!("../../examples/ingress-class.yaml")
                .replace("name: vpn", "name: internal")
                .as_str(),
            |m| m.generation = Some(7),
        );
        edited.push(stored_record(
            include_str!("../../examples/ingress-class.yaml"),
            |_| {},
        ));
        resources(&mut state.nodes[0], edited.clone());
        assert!(matches!(
            class_provisioning(&state, None).unwrap(),
            ClassProvisioning::Current
        ));
        state.nodes.push(node_state("two"));
        let ClassProvisioning::Copy(node, records) =
            class_provisioning(&state, Some("two")).unwrap()
        else {
            panic!()
        };
        assert_eq!(node, "two");
        assert_eq!(records.len(), 3);
        assert!(records.iter().any(
            |r| matches!(r,SupportedResources::IngressClass(c) if c.metadata.generation==Some(7))
        ));
        resources(&mut state.nodes[1], class_records());
        assert!(class_provisioning(&state, None).is_err());
        resources(&mut state.nodes[1], edited);
        state.nodes[1]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .features
            .retain(|f| f != crate::ingress_access::FEATURE);
        assert!(class_provisioning(&state, None).is_err());
        state.nodes[1].host_info = None;
        assert!(class_provisioning(&state, None).is_err());
    }

    fn peer(current: bool) -> MockNodeClient {
        let mut host = node_state("n1").host_info.unwrap();
        if !current {
            host.system_info.as_mut().unwrap().features.clear();
        }
        MockNodeClient::new("n1").with_host_info(host)
    }

    #[tokio::test]
    async fn unattended_initialization_rechecks_stored_sites_before_writing() {
        let dir = TempDir::new();
        let args = config_args(&dir, None);
        let config = Config::load(Some(args.skateconfig.clone())).unwrap();
        let cluster = config.active_cluster(None).unwrap();
        let clients = ["n1", "n2"].map(|name| {
            let mut host = node_state(name).host_info.unwrap();
            host.system_info.as_mut().unwrap().resources = vec![
                crate::test_helpers::objects::stored_record(
                    "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata: {name: api, namespace: web}\nspec: {ingressClassName: external}",
                    |_| {},
                )
            ];
            MockNodeClient::new(name).with_host_info(host)
        });
        let deps = Nodes::new(clients.to_vec());
        install_cluster_manifests(&deps, &args, cluster, true)
            .await
            .unwrap();
        for client in clients {
            let calls = client.calls();
            let first_write = calls
                .iter()
                .position(|(op, _)| op.starts_with("apply"))
                .unwrap();
            assert_eq!(
                calls[..first_write]
                    .iter()
                    .filter(|(op, _)| op == "take_write_lease")
                    .count(),
                2
            );
            assert!(calls[first_write].1.contains("IngressClass"));
        }
    }

    #[tokio::test]
    async fn ingress_precheck_excludes_the_node_being_added() {
        let dir = TempDir::new();
        let args = config_args(&dir, None);
        let config = Config::load(Some(args.skateconfig)).unwrap();
        let cluster = config.active_cluster(None).unwrap();
        let deps = Nodes::new(vec![peer(true)]);
        check_ingress_peers(&deps, &config, cluster, "n2")
            .await
            .unwrap();
        assert_eq!(deps.connected().len(), 1);
    }

    #[tokio::test]
    async fn ingress_blocks_node_creation_and_cluster_resources_for_old_or_offline_peers() {
        let dir = TempDir::new();
        let args = config_args(&dir, None);
        let config = Config::load(Some(args.skateconfig.clone())).unwrap();
        let cluster = config.active_cluster(None).unwrap();
        for offline in [false, true] {
            let client = peer(false);
            let second =
                MockNodeClient::new("n2").with_host_info(node_state("n2").host_info.unwrap());
            let mut deps = Nodes::new(vec![]);
            let expected = if offline {
                deps.unreachable.push("n1".into());
                "Reconnect"
            } else {
                deps.current.push(client.clone());
                "skate upgrade node n1"
            };
            let err = check_ingress_peers(&deps, &config, cluster, "n2")
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected) && err.contains("n1"), "{err}");
            deps.current.push(second.clone());
            let err = install_cluster_manifests(&deps, &args, cluster, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected) && err.contains("n1"), "{err}");
            for node in [&client, &second] {
                assert!(
                    node.calls().iter().all(|(op, _)| !op.starts_with("apply")),
                    "{:?}",
                    node.calls()
                );
            }
        }
    }
}

#[cfg(test)]
mod pvc_propagation_tests {
    use super::*;
    use crate::scheduler::DefaultScheduler;
    use crate::test_helpers::objects::node_state;
    use crate::test_helpers::ssh_mocks::MockNodeClient;

    #[tokio::test]
    async fn new_node_gets_pvc_records_unchanged() {
        let v: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: db-data\n  namespace: web\n  annotations: {skate.io/uid-base: \"102401024\", skate.io/home-node: node-1}\nspec: {storageClassName: skate-local}\n",
        )
        .unwrap();
        let mut r = SupportedResources::try_from(&v).unwrap().fixup().unwrap();
        if let SupportedResources::PersistentVolumeClaim(p) = &mut r {
            p.metadata.generation = Some(2);
            crate::util::hash_k8s_resource(p);
        }
        let mut node1 = node_state("node-1");
        node1
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources
            .push((&r).try_into().unwrap());
        let state = ClusterState {
            cluster_name: "c".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![node1, node_state("node-2")],
        };
        let client = MockNodeClient::new("node-2");
        let conns = NodeClients {
            clients: vec![Box::new(client.clone())],
        };
        let session = Arc::new(AdminSession::with_password(Some("pw".to_string().into())));
        let scheduler = DefaultScheduler::with_admin_session(session);
        let node = Node {
            name: "node-2".into(),
            ..Default::default()
        };

        propagate_static_resources(&scheduler, &conns, &node, &state)
            .await
            .unwrap();

        let applied: Vec<_> = client
            .calls()
            .into_iter()
            .filter(|(op, _)| op == "apply_resource")
            .map(|(_, m)| m)
            .collect();
        assert_eq!(applied.len(), 1, "{:?}", client.calls());
        assert!(
            applied[0].contains("skate.io/uid-base: '102401024'"),
            "{}",
            applied[0]
        );
        assert!(
            applied[0].contains("skate.io/home-node: node-1"),
            "{}",
            applied[0]
        );
        assert!(applied[0].contains("generation: 2"), "{}", applied[0]);
    }
}

#[cfg(test)]
mod propagation_tests {
    use super::*;
    use crate::deps::{SshManager, With};
    use crate::node_client::{NodeClientError, NodeClientErrors};
    use crate::refresh::RefreshDeps;
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use async_trait::async_trait;

    /// Hands out `client` on the deploy path, which carries the admin connection too;
    /// the admin-only path panics, since its connections can't reach the gateway.
    struct DeploySsh {
        client: MockNodeClient,
    }

    #[async_trait]
    impl SshManager for DeploySsh {
        async fn node_connect(
            &self,
            _: &Cluster,
            _: &Node,
        ) -> Result<Box<dyn NodeClient>, NodeClientError> {
            panic!("not used")
        }
        async fn cluster_connect(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            (
                Some(NodeClients {
                    clients: vec![Box::new(self.client.clone())],
                }),
                None,
            )
        }
        async fn cluster_connect_admin(
            &self,
            _: &Cluster,
        ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
            panic!("admin-only connections can't apply resources through the gateway")
        }
    }

    struct TestDeps {
        client: MockNodeClient,
    }
    impl With<dyn SshManager> for TestDeps {
        fn get(&self) -> Box<dyn SshManager> {
            Box::new(DeploySsh {
                client: self.client.clone(),
            })
        }
    }
    impl RefreshDeps for TestDeps {}

    // Services and Secrets outside the `skate` namespace are applied through the
    // gateway, which admin-only connections can't reach; Secrets must still be read
    // with their values, or the new node would get redacted copies.
    #[tokio::test]
    async fn propagation_uses_deploy_connections_and_reads_secret_values() {
        let node = Node {
            name: "node-1".to_string(),
            host: "127.0.0.1".to_string(),
            subnet_cidr: "20.1.0.0/16".to_string(),
            ..Default::default()
        };
        let cluster = Cluster {
            name: "test".to_string(),
            nodes: vec![node.clone()],
            ..Default::default()
        };
        let config = Config {
            current_context: Some("test".to_string()),
            clusters: vec![cluster.clone()],
        };
        let mut host = crate::test_helpers::objects::node_state("node-1")
            .host_info
            .unwrap();
        host.system_info.as_mut().unwrap().resources =
            crate::test_helpers::objects::class_records();
        let client = MockNodeClient::new("node-1").with_host_info(host);
        let deps = TestDeps {
            client: client.clone(),
        };
        let session = Arc::new(AdminSession::with_password(Some("pw".to_string().into())));
        let scheduler = DefaultScheduler::with_admin_session(session.clone());

        propagate_to_new_node(&deps, &config, &cluster, &node, &session, &scheduler)
            .await
            .unwrap();

        let calls = client.calls();
        assert_eq!(calls[0].0, "take_write_lease", "{calls:?}");
        assert_eq!(calls[1].0, "get_node_system_info", "{calls:?}");
        assert!(calls[1].1.starts_with("Include"), "{calls:?}");
    }

    #[tokio::test]
    async fn services_reach_the_new_node_with_the_cluster_ip() {
        let svc_ip = |generation: i64, ip: &str| {
            crate::test_helpers::objects::stored_record(
                &format!(
                    "apiVersion: v1\nkind: Service\nmetadata: {{name: web, namespace: apps}}\nspec:\n  clusterIP: {ip}\n  selector: {{app.kubernetes.io/name: web}}\n  ports: [{{port: 80}}]\n"
                ),
                |m| m.generation = Some(generation),
            )
        };
        let svc = |generation: i64| svc_ip(generation, "10.30.0.9");
        let with = |name: &str, items| {
            let mut n = crate::test_helpers::objects::node_state(name);
            n.host_info
                .as_mut()
                .unwrap()
                .system_info
                .as_mut()
                .unwrap()
                .resources = items;
            n
        };
        // node-3 holds a stale copy: planning against the whole cluster sees it, but
        // only the new node is written
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![
                with("node-1", vec![svc(2)]),
                with("node-2", vec![]),
                with("node-3", vec![svc_ip(1, "10.30.0.8")]),
            ],
        };
        let new_node = MockNodeClient::new("node-2");
        let stale_node = MockNodeClient::new("node-3");
        let conns = NodeClients {
            clients: vec![Box::new(new_node.clone()), Box::new(stale_node.clone())],
        };
        let node = Node {
            name: "node-2".to_string(),
            ..Default::default()
        };
        propagate_static_resources(
            &DefaultScheduler::with_admin_session(Arc::new(AdminSession::with_password(None))),
            &conns,
            &node,
            &state,
        )
        .await
        .unwrap();
        let applied: Vec<_> = new_node
            .calls()
            .into_iter()
            .filter(|(op, _)| op == "apply_resource")
            .collect();
        assert_eq!(applied.len(), 1, "{applied:?}");
        assert!(
            applied[0].1.contains("clusterIP: 10.30.0.9"),
            "{}",
            applied[0].1
        );
        assert!(applied[0].1.contains("generation: 2"), "{}", applied[0].1);
        assert!(stale_node.calls().is_empty(), "{:?}", stale_node.calls());
    }

    #[tokio::test]
    async fn configmaps_are_copied_to_the_new_node() {
        let mut donor = crate::test_helpers::objects::node_state("node-1");
        donor
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![crate::test_helpers::objects::stored_record(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: app-config, namespace: web}\ndata: {A: b}\n",
            |_| {},
        )];
        let state = ClusterState {
            cluster_name: "test".into(),
            pinned_region: None,
            node_rates: Default::default(),
            nodes: vec![donor, crate::test_helpers::objects::node_state("node-2")],
        };
        let new_node = MockNodeClient::new("node-2");
        let conns = NodeClients {
            clients: vec![
                Box::new(MockNodeClient::new("node-1")),
                Box::new(new_node.clone()),
            ],
        };
        let node = Node {
            name: "node-2".to_string(),
            ..Default::default()
        };
        propagate_static_resources(
            &DefaultScheduler::with_admin_session(Arc::new(AdminSession::with_password(None))),
            &conns,
            &node,
            &state,
        )
        .await
        .unwrap();
        let applied: Vec<_> = new_node
            .calls()
            .into_iter()
            .filter(|(op, _)| op == "apply_resource")
            .collect();
        assert_eq!(applied.len(), 1, "{applied:?}");
        assert!(applied[0].1.contains("kind: ConfigMap"), "{}", applied[0].1);
        assert!(
            applied[0].1.contains("name: app-config"),
            "{}",
            applied[0].1
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{Cluster, Node};
    use crate::create::node::{template_coredns_manifest, validate_kernel_version};
    use k8s_openapi::api::apps::v1::DaemonSet;

    #[test]
    fn test_should_template_coredns_manifest() {
        let cluster = Cluster {
            name: "".to_string(),
            admin_user: None,
            admin_key: None,
            default_user: None,
            default_key: None,
            deploy_keys: vec![],
            ingress: Default::default(),
            pinned_id_region: None,
            nodes: vec![
                Node {
                    name: "node-1".to_string(),
                    host: "".to_string(),
                    peer_host: "10.0.0.1".to_string(),
                    ..Default::default()
                },
                Node {
                    name: "node-2".to_string(),
                    host: "".to_string(),
                    peer_host: "10.0.0.2".to_string(),
                    ..Default::default()
                },
            ],
        };

        let manifest = template_coredns_manifest(&cluster);

        println!("{manifest}");

        let daemonset: DaemonSet = serde_yaml::from_str(&manifest).unwrap();

        let envs = daemonset
            .spec
            .unwrap_or_default()
            .template
            .spec
            .unwrap_or_default()
            .containers[0]
            .env
            .clone()
            .unwrap_or_default();
        let core_file_env = envs.into_iter().find(|e| e.name == "CORE_FILE");
        assert!(core_file_env.is_some());
        let core_file = core_file_env.unwrap();

        let expect = r#"# What's going on here you might ask? This is to provide at least 2 upstreams to the forward plugin in
# order for it to keep doing healthchecks. It doesnt if there's only 1 upstream.
.:6053 {

}
# serve dns for this node
.:5553 {

    # rewrite name suffix .n-node-1.skate. .cluster.skate.
    # rewrite name suffix .n-node-2.skate. .cluster.skate.
    #...
                   rewrite name suffix .n-node-1.skate. .cluster.skate.
   rewrite name suffix .n-node-2.skate. .cluster.skate.

    # public since other nodes need to reach this
    bind lo 0.0.0.0

    hosts /var/lib/skate/dns/addnhosts
}

(svc_zone) {
    hosts /var/lib/skate/dns/addnhosts
}

svc.cluster.skate:5053 {
    bind lo
    import svc_zone
}

svc.cluster.skate:53 {
    bind 169.254.53.53
    import svc_zone
}

(pod_zone) {
    gathersrv pod.cluster.skate. {
      # n-node-1.skate. 1-
                     pod.n-node-1.skate. 0
   pod.n-node-2.skate. 1
    }

    #forward pod.n-node-1.skate. 127.0.0.1:5553 127.0.0.1:6053 {
    #  policy sequential
    #  prefer_udp
    #  health_check 0.1s
    #}
                   forward pod.n-node-1.skate. 10.0.0.1:5553 127.0.0.1:6053 {
       policy sequential
       health_check 0.5s
   }
   forward pod.n-node-2.skate. 10.0.0.2:5553 127.0.0.1:6053 {
       policy sequential
       health_check 0.5s
   }

    cache {
        disable success
    }

    loadbalance round_robin
}

pod.cluster.skate:5053 {
    bind lo
    import pod_zone
}

pod.cluster.skate:53 {
    bind 169.254.53.53
    import pod_zone
}

.:5053 {
    bind lo 0.0.0.0
    forward . 8.8.8.8
}

.:53 {
    bind 169.254.53.53
    forward . /etc/host-resolv.conf
    cache 30
    loop
}
"#;
        assert_eq!(core_file.value.clone().unwrap().as_str(), expect);

        // podman's YAML parser refuses a block scalar with an indentation indicator
        let parsed: DaemonSet = serde_yaml::from_str(&manifest).unwrap();
        let pod_yaml = serde_yaml::to_string(&parsed).unwrap();
        assert!(!pod_yaml.contains("|2"), "{pod_yaml}");
    }

    #[test]
    fn test_validate_kernel_version() {
        let table = [
            ("5.15.0-91-generic", false),
            ("6.1.0-18-amd64", false),
            ("6.7.12", false),
            ("6.8", true),
            ("6.8.0-142-generic", true),
            ("6.8.0-1012-raspi", true),
            ("6.19.10-300.fc44.aarch64", true),
            ("6.10.0+rpt-rpi-v8", true),
            ("7.0.0", true),
            ("", false),
            ("6", false),
            ("garbage", false),
        ];
        for (input, expected) in table {
            assert_eq!(
                validate_kernel_version(input).is_ok(),
                expected,
                "input: {}",
                input
            );
        }
    }

    fn parse_args(extra: &[&str]) -> super::CreateNodeArgs {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: super::CreateNodeArgs,
        }
        let mut argv = vec![
            "skate",
            "--name",
            "n1",
            "--host",
            "127.0.0.1",
            "--peer-host",
            "172.17.0.2",
            "--port",
            "2221",
            "--subnet-cidr",
            "20.1.0.0/16",
        ];
        argv.extend_from_slice(extra);
        Cli::try_parse_from(argv).unwrap().args
    }

    #[test]
    fn peer_port_flag_is_stored_in_node_config() {
        let node = super::node_from_args(&parse_args(&["--peer-port", "22"]));
        assert_eq!(node.peer_host, "172.17.0.2");
        assert_eq!(node.port, Some(2221));
        assert_eq!(node.peer_port, Some(22));
        assert_eq!(node.effective_peer_port(), 22);
    }

    #[test]
    fn peer_port_is_unset_without_the_flag() {
        let node = super::node_from_args(&parse_args(&[]));
        assert_eq!(node.peer_port, None);
        assert_eq!(node.effective_peer_port(), 2221);
    }

    #[test]
    fn kernel_version_error_names_installed_and_minimum() {
        let msg = validate_kernel_version("5.15.0-91-generic")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("5.15.0-91-generic"), "{}", msg);
        assert!(msg.contains("6.8"), "{}", msg);
    }

    #[tokio::test]
    async fn cluster_manifests_are_applied_through_the_admin_path() {
        use crate::scheduler::apply_on_node;
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        let cluster = Cluster {
            name: "c".to_string(),
            admin_user: None,
            admin_key: None,
            default_user: None,
            default_key: None,
            deploy_keys: vec![],
            ingress: Default::default(),
            pinned_id_region: None,
            nodes: vec![Node {
                name: "node-1".to_string(),
                peer_host: "10.0.0.1".to_string(),
                ..Default::default()
            }],
        };
        let client = MockNodeClient::new("node-1");
        let session = crate::admin_session::testing::ScriptedPrompt::new(&[]).session();
        let resources = super::cluster_manifests(&cluster).unwrap();
        let count = resources.len();
        for r in &resources {
            apply_on_node(&client, session.cluster("c"), r, "m")
                .await
                .unwrap();
        }
        assert!(count >= 2);
        assert!(
            client
                .calls()
                .iter()
                .all(|(op, _)| op == "apply_resource_admin"),
            "{:?}",
            client.calls()
        );
    }
}
