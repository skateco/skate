use crate::apply::{Apply, ApplyArgs};
use crate::config::{Cluster, Config, Node};
use crate::create::CreateDeps;
use crate::errors::SkateError;
use crate::node_client::{NodeClient, NodeClients, skatelet_release_url};
use crate::node_spec::{NodeSpec, PODMAN_VERSION_SEMVER_REQUEST, validate_podman_version_req};
use crate::refresh::Refresh;
use crate::scheduler::{DefaultScheduler, Scheduler};
use crate::skate::{ConfigFileArgs, Platform};
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::{RE_CIDR, RE_HOST_SEGMENT, RE_IP};
use anyhow::{anyhow, bail};
use clap::Args;
use itertools::Itertools;
use std::error::Error;
use std::fs::File;
use std::io::{Read, Write};
use validator::Validate;
use zeroize::Zeroizing;

const COREDNS_MANIFEST: &str = include_str!("../../manifests/coredns.yaml");
const INGRESS_MANIFEST: &str = include_str!("../../manifests/ingress.yaml");

// The floor tested for userns=auto (design.md D1): Ubuntu 24.04 ships podman 4.9.3 on
// kernel 6.8. Older versions are unsupported rather than known broken.
const MIN_KERNEL_VERSION: (u32, u32) = (6, 8);

/// The largest skatelet binary accepted from a release archive.
const MAX_SKATELET_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Args, Validate)]
pub struct CreateNodeArgs {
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

    #[command(flatten)]
    config: ConfigFileArgs,
}

/// Provisions a node: checks it, then stages the skatelet binary and a node spec and
/// runs `skatelet admin setup` in one password-authenticated sudo elevation (design.md
/// D5), then applies the cluster manifests.
pub async fn create_node<D: CreateDeps>(deps: &D, args: CreateNodeArgs) -> Result<(), SkateError> {
    args.validate()?;
    let mut config = Config::load(Some(args.config.skateconfig.clone()))?;

    let mut cluster = config.active_cluster(args.config.context.clone())?.clone();

    let mut nodes_iter = cluster.nodes.clone().into_iter();

    let existing_index = nodes_iter
        .find_position(|n| n.name == args.name)
        .map(|(p, _n)| p);

    // will clobber
    // TODO - ask

    let node = Node {
        name: args.name.clone(),
        host: args.host.clone(),
        peer_host: args.peer_host.clone().unwrap_or(args.host.clone()),
        port: args.port,
        user: args.user.clone(),
        key: args.key.clone(),
        admin_user: None,
        admin_key: None,
        subnet_cidr: args.subnet_cidr.clone(),
    };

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
    let spec = NodeSpec::generate(&cluster, &node, &info.platform)?;
    let spec_json = serde_json::to_vec_pretty(&spec)?;

    config.persist(Some(args.config.skateconfig.clone()))?;

    let binary = skatelet_binary(&info.platform, args.skatelet_binary.as_deref()).await?;
    let password = prompt_sudo_password(&node.name)?;
    conn.admin_provision(&binary, &spec_json, &password).await?;
    drop(password);

    let (all_conns, _) = deps.get().cluster_connect_admin(&cluster).await;
    let all_conns = &all_conns.unwrap_or(NodeClients { clients: vec![] });

    // The new node got its peers from its spec. The existing nodes learn about it here.
    // TODO(tasks.md 8.6): route this through the admin path too.
    for other in all_conns
        .clients
        .iter()
        .filter(|c| c.node_name() != node.name)
    {
        sync_peers(other.as_ref(), &cluster).await?;
    }

    // Refresh state so that we can apply coredns later
    let state = Refresh::<D>::refreshed_state_with_secret_values(
        &cluster.name,
        all_conns,
        &config,
        crate::node_client::SecretValues::Include,
    )
    .await?;

    install_cluster_manifests(deps, &args.config, &cluster).await?;

    propagate_static_resources(&config, all_conns, &node, &state).await?;

    Ok(())
}

/// Prompts on the local terminal, without echo. Fails without a terminal, so admin
/// operations can't run unattended.
fn prompt_sudo_password(node_name: &str) -> Result<Zeroizing<String>, Box<dyn Error>> {
    let password = dialoguer::Password::new()
        .with_prompt(format!("sudo password for the admin user on {}", node_name))
        .allow_empty_password(true)
        .interact()
        .map_err(|e| anyhow!("failed to read the sudo password for {}: {}", node_name, e))?;
    Ok(Zeroizing::new(password))
}

/// The skatelet binary to install: a local file, or the latest release for the
/// node's platform from GitHub.
async fn skatelet_binary(
    platform: &Platform,
    local: Option<&str>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    if let Some(path) = local {
        let path = shellexpand::tilde(path).to_string();
        return Ok(std::fs::read(&path).map_err(|e| anyhow!("failed to read {}: {}", path, e))?);
    }
    let (version, url) = skatelet_release_url(platform).await?;
    println!("downloading skatelet version {} from {}", version, url);
    let archive = reqwest::get(&url)
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(skatelet_from_archive(&archive)?)
}

/// Extracts `skatelet` from a release `.tar.gz`.
fn skatelet_from_archive(archive: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut tar = vec![];
    flate2::read::GzDecoder::new(archive)
        .take(MAX_SKATELET_SIZE + 64 * 1024)
        .read_to_end(&mut tar)?;
    let mut rest = &tar[..];
    // ustar: 512-byte headers, each followed by its data padded to 512 bytes
    while rest.len() >= 512 {
        let (header, after) = rest.split_at(512);
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let field = |r: std::ops::Range<usize>| {
            let f = &header[r];
            let end = f.iter().position(|b| *b == 0).unwrap_or(f.len());
            String::from_utf8_lossy(&f[..end]).trim().to_string()
        };
        let name = field(0..100);
        let size = u64::from_str_radix(&field(124..136), 8)
            .map_err(|_| anyhow!("invalid tar header for {:?}", name))?;
        let typeflag = header[156];
        let padded = size.div_ceil(512) * 512;
        if padded > after.len() as u64 {
            bail!("truncated skatelet archive");
        }
        if matches!(typeflag, b'0' | 0)
            && name.trim_start_matches("./") == "skatelet"
            && size <= MAX_SKATELET_SIZE
        {
            return Ok(after[..size as usize].to_vec());
        }
        rest = &after[padded as usize..];
    }
    bail!("skatelet not found in release archive")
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
    _conf: &Config,
    all_conns: &NodeClients,
    node: &Node,
    state: &ClusterState,
) -> Result<(), Box<dyn Error>> {
    let catalogue = state.catalogue(
        None,
        &[
            ResourceType::Ingress,
            ResourceType::Service,
            ResourceType::Secret,
        ],
        None,
        None,
    );

    let all_manifests: Result<Vec<_>, _> = catalogue
        .into_iter()
        .map(|item| SupportedResources::try_from(item.object))
        .collect();
    let all_manifests = all_manifests?;

    println!("propagating {} resources", all_manifests.len());

    let mut filtered_state = state.clone();
    filtered_state.nodes = vec![
        state
            .nodes
            .iter()
            .find(|n| n.node_name == node.name)
            .cloned()
            .unwrap(),
    ];

    let scheduler = DefaultScheduler::new();

    // TODO - remove
    scheduler
        .schedule(all_conns, &mut filtered_state, all_manifests, false)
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

    let coredns_yaml = COREDNS_MANIFEST
        .replace("%%rewrite_list%%", &rewrite_list.join("\n"))
        .replace("%%forward_list%%", &forward_list.join("\n"))
        .replace("%%gathersrv_list%%", &gathersrv_list.join("\n"));

    coredns_yaml
}

pub async fn install_cluster_manifests<D: CreateDeps>(
    deps: &D,
    args: &ConfigFileArgs,
    config: &Cluster,
) -> Result<(), Box<dyn Error>> {
    println!("applying cluster manifests");
    // COREDNS
    // coredns listens on port 53 and 5533
    // port 53 serves .cluster.skate by forwarding to all coredns instances on port 5553
    // uses gathersrv plugin
    let coredns_yaml = template_coredns_manifest(config);

    let coredns_yaml_path = format!("/tmp/skate-coredns.yaml");
    let mut file = File::create(&coredns_yaml_path)?;
    file.write_all(coredns_yaml.as_bytes())?;

    Apply::<D>::apply(
        deps,
        ApplyArgs {
            filename: vec![coredns_yaml_path],
            grace_period: 0,
            config: args.clone(),
            dry_run: false,
        },
    )
    .await?;

    // nginx ingress

    let nginx_yaml_path = "/tmp/skate-nginx-ingress.yaml".to_string();
    let mut file = File::create(&nginx_yaml_path)?;
    file.write_all(INGRESS_MANIFEST.as_bytes())?;

    Apply::<D>::apply(
        deps,
        ApplyArgs {
            filename: vec![nginx_yaml_path],
            grace_period: 0,
            config: args.clone(),
            dry_run: false,
        },
    )
    .await?;

    Ok(())
}

/// Sets the peers on an existing node and re-adds its routes.
async fn sync_peers(conn: &dyn NodeClient, cluster_conf: &Cluster) -> Result<(), Box<dyn Error>> {
    let peers_args = cluster_conf
        .nodes
        .iter()
        .filter(|n| n.name != conn.node_name())
        .map(|p| format!("--peer {}:{}:{}", p.name, p.peer_host, p.subnet_cidr))
        .join(" ");

    conn.execute_stdout(
        &format!("sudo skatelet peers set {peers_args} && sudo skatelet routes"),
        true,
        true,
    )
    .await
}

#[cfg(test)]
mod tests {
    use crate::config::{Cluster, Node};
    use crate::create::node::{
        skatelet_from_archive, template_coredns_manifest, validate_kernel_version,
    };
    use k8s_openapi::api::apps::v1::DaemonSet;

    #[test]
    fn test_should_template_coredns_manifest() {
        let cluster = Cluster {
            name: "".to_string(),
            admin_user: None,
            admin_key: None,
            default_user: None,
            default_key: None,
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

        let expect = r#"
# What's going on here you might ask? This is to provide at least 2 upstreams to the forward plugin in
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

svc.cluster.skate:5053 {
    
        bind lo
    
        hosts /var/lib/skate/dns/addnhosts
    
}

pod.cluster.skate:5053 {

    bind lo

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
.:5053 {
    bind lo 0.0.0.0
    forward . 8.8.8.8
}
"#;
        assert_eq!(core_file.value.clone().unwrap().as_str(), expect);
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
        use crate::supported_resources::SupportedResources;
        use crate::test_helpers::ssh_mocks::MockNodeClient;
        let cluster = Cluster {
            name: "c".to_string(),
            admin_user: None,
            admin_key: None,
            default_user: None,
            default_key: None,
            nodes: vec![Node {
                name: "node-1".to_string(),
                peer_host: "10.0.0.1".to_string(),
                ..Default::default()
            }],
        };
        let manifests = [
            super::template_coredns_manifest(&cluster),
            super::INGRESS_MANIFEST.to_string(),
        ];
        let client = MockNodeClient::new("node-1");
        let mut count = 0;
        for manifest in &manifests {
            for doc in serde_yaml::Deserializer::from_str(manifest) {
                let v = <serde_yaml::Value as serde::Deserialize>::deserialize(doc).unwrap();
                if v.is_null() {
                    continue;
                }
                let r = SupportedResources::try_from(&v).unwrap().fixup().unwrap();
                apply_on_node(&client, &r, "m").await.unwrap();
                count += 1;
            }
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

    /// A minimal ustar archive with the given (name, content) entries, gzipped.
    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = vec![];
        for (name, content) in entries {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[100..107].copy_from_slice(b"0000755");
            let size = format!("{:011o}", content.len());
            h[124..135].copy_from_slice(size.as_bytes());
            h[156] = b'0';
            h[257..262].copy_from_slice(b"ustar");
            tar.extend_from_slice(&h);
            tar.extend_from_slice(content);
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn skatelet_is_extracted_from_release_archive() {
        let archive = tar_gz(&[("README", b"hello"), ("./skatelet", b"\x7fELF binary")]);
        assert_eq!(skatelet_from_archive(&archive).unwrap(), b"\x7fELF binary");
        let archive = tar_gz(&[("skatelet-other", b"x")]);
        assert!(skatelet_from_archive(&archive).is_err());
        assert!(skatelet_from_archive(b"not gzip").is_err());
    }
}
