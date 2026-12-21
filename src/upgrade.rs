use crate::admin_session::AdminSession;
use crate::admin_session::ClusterAdmin;
use crate::config::Config;
use crate::config::{Cluster, Node};
use crate::create::node::ensure_pinned_region;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::github;
use crate::node_client::{NodeClient, NodeClients, skatelet_release_url_for_tag};
use crate::node_spec::NodeSpec;
use crate::skate::{ConfigFileArgs, Platform};
use anyhow::{anyhow, bail};
use clap::{Args, Subcommand};
use std::error::Error;
use std::io::Read;

/// The largest skatelet binary accepted from a release archive.
const MAX_SKATELET_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Args)]
pub struct UpgradeArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Clone, Debug, Subcommand)]
pub enum Commands {
    Node(NodeArgs),
}

#[derive(Clone, Debug, Args)]
pub struct NodeArgs {
    pub name: String,
    #[arg(
        long,
        long_help = "Install this local skatelet binary instead of the release matching this skate's version. It must be built for the node's platform."
    )]
    pub skatelet_binary: Option<String>,
    #[arg(
        long,
        long_help = "Don't probe the node's transfer rate, even if its saved rate is over a week old."
    )]
    pub skip_transfer_probe: bool,
}
pub trait UpgradeDeps: With<dyn SshManager> {}

pub struct Upgrade<D: UpgradeDeps> {
    pub deps: D,
}

impl<D: UpgradeDeps> Upgrade<D> {
    pub async fn upgrade(&self, args: UpgradeArgs) -> Result<(), SkateError> {
        match &(args.command) {
            Commands::Node(node_args) => self.upgrade_node(&args, node_args).await?,
        }
        Ok(())
    }

    async fn upgrade_node(
        &self,
        main_args: &UpgradeArgs,
        args: &NodeArgs,
    ) -> Result<(), SkateError> {
        let mut config = Config::load(Some(main_args.config.skateconfig.clone()))?;

        let mut cluster = config
            .active_cluster(main_args.config.context.clone())?
            .clone();

        let ssh_mgr = self.deps.get();

        if cluster.pinned_id_region.is_none() {
            let (conns, errors) = ssh_mgr.cluster_connect_admin(&cluster).await;
            if let Some(errors) = errors {
                eprintln!("{}", errors);
            }
            let conns = conns.unwrap_or(NodeClients { clients: vec![] });
            let conns: Vec<&dyn NodeClient> = conns.clients.iter().map(|c| c.as_ref()).collect();
            ensure_pinned_region(&mut cluster, &conns).await?;
            config.replace_cluster(&cluster)?;
            config.persist(Some(main_args.config.skateconfig.clone()))?;
        }
        let cluster = &cluster;

        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == args.name)
            .ok_or("failed to find node".to_string())?;

        let conn = ssh_mgr.node_connect_admin(cluster, node).await?;

        let info = conn.get_node_bootstrap_info().await?;
        let binary = skatelet_binary(&info.platform, args.skatelet_binary.as_deref()).await?;

        // The same elevation as provisioning: the staged binary is verified against its
        // checksum before it is installed, then setup converges the node to its
        // regenerated spec, which is a no-op if nothing else changed.
        eprintln!(
            "Warning: upgrading {} activates stored ingressClassName values, including public external. Remove ingress.defaultAllowSourceRanges from config. Drain traffic until classes and routes are verified. Legacy whitelist annotations are ignored.",
            node.name
        );
        let session = AdminSession::for_cli();
        converge_node(
            conn.as_ref(),
            session.cluster(&cluster.name),
            cluster,
            node,
            &info.platform,
            Some(&binary),
        )
        .await?;

        if !args.skip_transfer_probe
            && crate::transfer_probe::needs_probe(
                cluster,
                &node.name,
                crate::transfer_probe::PROBE_MAX_AGE,
            )
        {
            let mut cluster = cluster.clone();
            crate::transfer_probe::probe_and_save(
                ssh_mgr.as_ref(),
                &mut config,
                &main_args.config.skateconfig,
                &mut cluster,
                &args.name,
            )
            .await;
        }
        Ok(())
    }
}

/// Generates the node's spec and runs `skatelet admin setup` with it in one elevation,
/// first verifying and installing `binary` if given.
pub(crate) async fn converge_node(
    conn: &dyn NodeClient,
    admin: ClusterAdmin<'_>,
    cluster: &Cluster,
    node: &Node,
    platform: &Platform,
    binary: Option<&[u8]>,
) -> Result<(), Box<dyn Error>> {
    let spec = NodeSpec::generate(cluster, node, platform)?;
    let spec_json = serde_json::to_vec_pretty(&spec)?;
    conn.admin_provision(admin, binary, &spec_json).await
}

/// The release tag this skate was built from, or None for an untagged build.
fn cli_release_tag() -> Option<&'static str> {
    Some(crate::build::TAG).filter(|t| !t.is_empty())
}

/// The skatelet binary to install: a local file, or the node platform's skatelet from
/// the GitHub release tagged with this skate's own version, prereleases included.
pub(crate) async fn skatelet_binary(
    platform: &Platform,
    local: Option<&str>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    skatelet_binary_from(&github::Client::new(), platform, local, cli_release_tag()).await
}

async fn skatelet_binary_from(
    github_client: &github::Client,
    platform: &Platform,
    local: Option<&str>,
    cli_tag: Option<&str>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    if let Some(path) = local {
        let path = shellexpand::tilde(path).to_string();
        return Ok(std::fs::read(&path).map_err(|e| anyhow!("failed to read {}: {}", path, e))?);
    }
    let tag = cli_tag.ok_or_else(|| {
        anyhow!(
            "this skate ({}) is not a tagged release, so no skatelet release matches it; pass --skatelet-binary with a skatelet built for the node's platform",
            crate::util::version(false)
        )
    })?;
    let url = skatelet_release_url_for_tag(github_client, platform, tag).await?;
    println!(
        "downloading skatelet {} (matching this skate) from {}",
        tag, url
    );
    let archive = download_release_archive(&url).await?;
    Ok(skatelet_from_archive(&archive).map_err(|e| anyhow!("{}: {:#}", url, e))?)
}

/// Downloads a release archive. A non-success status, or an HTML page where an archive
/// was expected, is an error naming the URL and the status.
async fn download_release_archive(url: &str) -> anyhow::Result<Vec<u8>> {
    let resp = reqwest::get(url)
        .await
        .map_err(|e| anyhow!("failed to download {}: {}", url, e))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("failed to download {}: HTTP {}", url, status);
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if content_type.starts_with("text/html") {
        bail!(
            "failed to download {}: HTTP {} returned an HTML page ({}), not a release archive",
            url,
            status,
            content_type
        );
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| anyhow!("failed to download {}: HTTP {}: {}", url, status, e))?;
    Ok(body.to_vec())
}

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Extracts `skatelet` from a release archive: a tar, gzipped or not. Releases are
/// named `.tar.gz` but have been plain tars (`tar -cvf`).
fn skatelet_from_archive(archive: &[u8]) -> anyhow::Result<Vec<u8>> {
    let limit = MAX_SKATELET_SIZE + 64 * 1024;
    let mut tar = vec![];
    if archive.starts_with(&GZIP_MAGIC) {
        flate2::read::GzDecoder::new(archive)
            .take(limit)
            .read_to_end(&mut tar)
            .map_err(|e| anyhow!("invalid release archive: {}", e))?;
    } else if archive.len() >= 512 && &archive[257..262] == b"ustar" {
        tar.extend_from_slice(&archive[..archive.len().min(limit as usize)]);
    } else {
        bail!("invalid release archive: neither a tar nor a gzipped tar");
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin_session::testing::{ScriptedPrompt, sudo_ok};
    use crate::admin_session::{SKATELET_INSTALL_PATH, sha256_hex};
    use crate::skate::Distribution;
    use crate::test_helpers::ssh_mocks::{MockNodeClient, MockTransport};

    const STAGE_DIR: &str = "/home/admin/.skate-stage.Up1";

    fn cluster() -> Cluster {
        Cluster {
            name: "c".into(),
            ingress: Default::default(),
            policy: None,
            pinned_id_region: None,
            nodes: vec![
                Node {
                    name: "node-1".into(),
                    host: "10.0.0.1".into(),
                    peer_host: "10.0.0.1".into(),
                    subnet_cidr: "20.1.0.0/16".into(),
                    ..Default::default()
                },
                Node {
                    name: "node-2".into(),
                    host: "10.0.0.2".into(),
                    peer_host: "10.0.0.2".into(),
                    subnet_cidr: "20.2.0.0/16".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn ubuntu() -> Platform {
        Platform {
            arch: "x86_64".into(),
            distribution: Distribution::Ubuntu,
        }
    }

    /// An admin transport for one staged elevation: mkdir, `uploads` uploads, the
    /// elevation, and the unstage.
    fn staged_transport(uploads: usize) -> MockTransport {
        let t = MockTransport::default();
        t.push_events(sudo_ok(&format!("{STAGE_DIR}\n")));
        for _ in 0..uploads {
            t.push_events(sudo_ok(""));
        }
        t.push_events(sudo_ok("setup: done\n"));
        t.push_events(sudo_ok(""));
        t
    }

    #[tokio::test]
    async fn upgrade_verifies_the_checksum_before_install() {
        let t = staged_transport(3);
        let client = MockNodeClient::new("node-1").with_admin_transport(t.clone());
        let prompt = ScriptedPrompt::new(&["pw"]);
        let session = prompt.session();
        let cluster = cluster();

        converge_node(
            &client,
            session.cluster("c"),
            &cluster,
            &cluster.nodes[0],
            &ubuntu(),
            Some(b"new skatelet"),
        )
        .await
        .unwrap();

        let calls = t.calls();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[1].stdin, b"new skatelet");
        let elevation = &calls[4].command;
        assert!(elevation.starts_with("sudo -k -S -p '' sh -c '"));
        let check = elevation
            .find(&format!(
                "check \"$d/skatelet\" {} skatelet",
                sha256_hex(b"new skatelet")
            ))
            .expect("binary checksum checked");
        let install = elevation
            .find(&format!(
                "install -m 0755 \"$d/skatelet\" {SKATELET_INSTALL_PATH}"
            ))
            .expect("binary installed");
        let setup = elevation
            .find(&format!("{SKATELET_INSTALL_PATH} admin setup --spec"))
            .unwrap();
        assert!(check < install && install < setup);
        // the password only as the elevation's first stdin line
        assert_eq!(calls[4].stdin, b"pw\nSKATE-PAYLOAD-1\n");
        assert!(calls.iter().all(|c| !c.command.contains("pw")));
        assert_eq!(prompt.prompts().len(), 1);
        // the spec setup converges to is the node's regenerated one
        let spec: NodeSpec = serde_json::from_slice(&calls[3].stdin).unwrap();
        assert_eq!(
            spec,
            NodeSpec::generate(&cluster, &cluster.nodes[0], &ubuntu()).unwrap()
        );
    }

    /// Peer changes: existing nodes converge to their regenerated specs with the skatelet
    /// they already have, one prompt for all nodes, and no `skatelet peers set`.
    #[tokio::test]
    async fn existing_nodes_learn_peers_through_admin_setup() {
        let prompt = ScriptedPrompt::new(&["pw"]);
        let session = prompt.session();
        let admin = session.cluster("c");
        let cluster = cluster();
        for node in &cluster.nodes {
            let t = staged_transport(1);
            let client = MockNodeClient::new(&node.name).with_admin_transport(t.clone());
            converge_node(&client, admin, &cluster, node, &ubuntu(), None)
                .await
                .unwrap();
            let calls = t.calls();
            assert_eq!(calls.len(), 4);
            let spec: NodeSpec = serde_json::from_slice(&calls[1].stdin).unwrap();
            let peers: Vec<_> = spec.peers.iter().map(|p| p.node_name.clone()).collect();
            let others: Vec<_> = cluster
                .nodes
                .iter()
                .filter(|n| n.name != node.name)
                .map(|n| n.name.clone())
                .collect();
            assert_eq!(peers, others);
            let elevation = &calls[2].command;
            assert!(!elevation.contains("install -m"));
            assert!(elevation.contains(&format!("{SKATELET_INSTALL_PATH} admin setup --spec")));
            assert!(calls.iter().all(|c| !c.command.contains("peers set")));
            assert_eq!(calls[2].stdin, b"pw\nSKATE-PAYLOAD-1\n");
        }
        assert_eq!(prompt.prompts().len(), 1);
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

    /// Releases are built with `tar -cvf`, so the `.tar.gz` asset is a plain tar.
    #[test]
    fn skatelet_is_extracted_from_uncompressed_release_tar() {
        let archive = tar_gz(&[("skatelet", b"\x7fELF binary")]);
        let mut tar = vec![];
        flate2::read::GzDecoder::new(&archive[..])
            .read_to_end(&mut tar)
            .unwrap();
        assert_eq!(skatelet_from_archive(&tar).unwrap(), b"\x7fELF binary");
        let err = skatelet_from_archive(b"<!DOCTYPE html><html>Not Found</html>")
            .unwrap_err()
            .to_string();
        assert!(err.contains("neither a tar nor a gzipped tar"), "{err}");
    }

    /// Serves one HTTP response on a local port and returns its URL.
    async fn serve_once(response: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
        });
        format!("http://{addr}/skatelet-x86_64-unknown-linux-gnu.tar.gz")
    }

    #[tokio::test]
    async fn download_error_names_the_url_and_status() {
        let url = serve_once(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found",
        )
        .await;
        let err = download_release_archive(&url)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(&url), "{err}");
        assert!(err.contains("404"), "{err}");
        assert!(!err.contains("gzip"), "{err}");
    }

    #[tokio::test]
    async fn download_of_an_html_page_is_an_error() {
        let url = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>",
        )
        .await;
        let err = download_release_archive(&url)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(&url), "{err}");
        assert!(err.contains("200"), "{err}");
        assert!(err.contains("HTML page"), "{err}");
    }

    type Routes = Vec<(String, &'static str, Vec<u8>)>;
    type Requested = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// Serves GitHub-like responses by request path on a local port until the test
    /// ends; `routes` gets the server's base URL. Returns the base URL and the log of
    /// requested paths. An unknown path is a 404.
    async fn serve_paths(routes: impl FnOnce(&str) -> Routes) -> (String, Requested) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes = routes(&base);
        let requested: Requested = Default::default();
        let log = requested.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                log.lock().unwrap().push(path.clone());
                let (status, content_type, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path)
                    .map(|(_, ct, body)| ("200 OK", *ct, body.clone()))
                    .unwrap_or(("404 Not Found", "application/json", b"{}".to_vec()));
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
                sock.shutdown().await.unwrap();
            }
        });
        (base, requested)
    }

    const RC: &str = "v1.2.0-rc.1";
    const UBUNTU_ASSET: &str = "skatelet-x86_64-unknown-linux-gnu.tar.gz";

    /// A GitHub API whose only release is the prerelease `RC`, listing `assets`, each of
    /// which downloads as a skatelet archive naming its release.
    async fn rc_release_api(assets: &'static [&'static str]) -> (github::Client, Requested) {
        let (base, requested) = serve_paths(|base| {
            let release = serde_json::json!({
                "tag_name": RC,
                "prerelease": true,
                "assets": assets.iter().map(|name| serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("{base}/download/{RC}/{name}"),
                })).collect::<Vec<_>>(),
            });
            let mut routes: Routes = vec![(
                format!("/releases/tags/{RC}"),
                "application/json",
                release.to_string().into_bytes(),
            )];
            for name in assets {
                routes.push((
                    format!("/download/{RC}/{name}"),
                    "application/octet-stream",
                    tar_gz(&[("skatelet", format!("skatelet {RC}").as_bytes())]),
                ));
            }
            routes
        })
        .await;
        (github::Client::with_repo_api(&base), requested)
    }

    fn requested(r: &Requested) -> Vec<String> {
        r.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn upgrade_downloads_the_skatelet_of_the_matching_prerelease() {
        let (client, log) = rc_release_api(&[UBUNTU_ASSET]).await;
        let binary = skatelet_binary_from(&client, &ubuntu(), None, Some(RC))
            .await
            .unwrap();
        assert_eq!(binary, format!("skatelet {RC}").as_bytes());
        assert_eq!(
            requested(&log),
            vec![
                format!("/releases/tags/{RC}"),
                format!("/download/{RC}/{UBUNTU_ASSET}"),
            ]
        );
    }

    #[tokio::test]
    async fn upgrade_fails_without_a_matching_release_and_does_not_fall_back() {
        let (client, log) = rc_release_api(&[UBUNTU_ASSET]).await;
        let err = skatelet_binary_from(&client, &ubuntu(), None, Some("v1.3.0-rc.2"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no published release with tag v1.3.0-rc.2"),
            "{err}"
        );
        assert!(err.contains("--skatelet-binary"), "{err}");
        // only the exact tag was looked up: no latest release, no download
        assert_eq!(
            requested(&log),
            vec!["/releases/tags/v1.3.0-rc.2".to_string()]
        );
    }

    #[tokio::test]
    async fn upgrade_fails_without_a_matching_platform_asset_and_does_not_fall_back() {
        let (client, log) = rc_release_api(&["skatelet-aarch64-unknown-linux-gnu.tar.gz"]).await;
        let err = skatelet_binary_from(&client, &ubuntu(), None, Some(RC))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "release {RC} has no skatelet asset {UBUNTU_ASSET}"
            )),
            "{err}"
        );
        assert!(err.contains("--skatelet-binary"), "{err}");
        assert_eq!(requested(&log), vec![format!("/releases/tags/{RC}")]);
    }

    #[tokio::test]
    async fn upgrade_of_an_untagged_build_needs_a_local_binary() {
        let (client, log) = rc_release_api(&[UBUNTU_ASSET]).await;
        let err = skatelet_binary_from(&client, &ubuntu(), None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a tagged release"), "{err}");
        assert!(err.contains("--skatelet-binary"), "{err}");
        assert!(requested(&log).is_empty());
    }

    #[tokio::test]
    async fn a_local_skatelet_binary_bypasses_release_lookup() {
        let (client, log) = rc_release_api(&[UBUNTU_ASSET]).await;
        let path = std::env::temp_dir().join(format!("skatelet-local-{}", std::process::id()));
        std::fs::write(&path, b"local skatelet").unwrap();
        let binary = skatelet_binary_from(
            &client,
            &ubuntu(),
            Some(path.to_str().unwrap()),
            Some("v9.9.9"),
        )
        .await;
        std::fs::remove_file(&path).unwrap();
        assert_eq!(binary.unwrap(), b"local skatelet");
        assert!(requested(&log).is_empty());
    }
}
