use crate::deps::With;
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::sind::GlobalArgs;
use anyhow::anyhow;
use clap::Args;
use itertools::Itertools;
use zeroize::Zeroizing;

/// The sudo password of the `skate` user in the sind images. TEST ONLY: sind nodes are
/// throwaway local containers, and this password is public.
pub const SIND_TEST_SUDO_PASSWORD: &str = "skate-test";

/// The ssh user sind nodes are administered as (password sudo).
const SIND_ADMIN_USER: &str = "skate";

#[derive(Debug, Args, Clone)]
pub struct CreateArgs {
    // force
    #[arg(short, long, long_help = "Force removal of existing containers")]
    force: bool,
    #[command(flatten)]
    global: GlobalArgs,
    #[arg(long, long_help = "SSH private key path", default_value_t= String::from("~/.ssh/id_rsa"))]
    ssh_private_key: String,
    #[arg(long, long_help = "SSH public key path", default_value_t= String::from("~/.ssh/id_rsa.pub"))]
    ssh_public_key: String,
    #[arg(
        long,
        long_help = "Path to skatelet binary to use instead of downloading"
    )]
    skatelet_binary_path: Option<String>,
    #[arg(long, long_help = "Container image to use", default_value_t = String::from("ghcr.io/skateco/sind"))]
    image: String,
    #[arg(
        long,
        long_help = "Number of nodes in the cluster",
        default_value_t = 2
    )]
    nodes: usize,
    #[arg(
        long,
        long_help = "File whose first line is the sudo password of the `skate` user in the node image. Defaults to `skate-test`, the test-only password the sind images set."
    )]
    sudo_password_file: Option<String>,
}

/// The sudo password for the nodes: the first line of `file`, or the sind images'
/// test-only default.
fn sudo_password(file: Option<&str>) -> Result<Zeroizing<String>, SkateError> {
    let Some(file) = file else {
        return Ok(Zeroizing::new(SIND_TEST_SUDO_PASSWORD.to_string()));
    };
    let path = shellexpand::tilde(file).to_string();
    let f = std::fs::File::open(&path)
        .map_err(|e| anyhow!("failed to read the sudo password file {}: {}", path, e))?;
    Ok(crate::admin_session::read_password_line(f).map_err(|e| anyhow!("{}: {:#}", path, e))?)
}

/// `skate create cluster` arguments: admin as `skate` (password sudo), deploy as
/// `skate-deploy` with the same key, whose `.pub` becomes the deploy key.
fn create_cluster_args(cluster: &str, private_key: &str) -> Vec<String> {
    [
        "create",
        "cluster",
        cluster,
        "--admin-user",
        SIND_ADMIN_USER,
        "--admin-key",
        private_key,
        "--default-user",
        crate::node_spec::DEPLOY_USER,
        "--default-key",
        private_key,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `skate create node` arguments. No `--user`/`--key`: they would override the
/// cluster's deploy credentials. The sudo password goes on stdin, never here.
fn create_node_args(
    name: &str,
    peer_host: &str,
    ssh_port: usize,
    index: usize,
    skatelet_binary: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "create",
        "node",
        "--name",
        name,
        "--host",
        "127.0.0.1",
        "--peer-host",
        peer_host,
        "--port",
        &ssh_port.to_string(),
        // Nodes reach each other on the Docker network at sshd's own port, not the
        // host port map the cli uses.
        "--peer-port",
        "22",
        "--subnet-cidr",
        &format!("20.{index}.0.0/16"),
        "--sudo-password-stdin",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(binary) = skatelet_binary {
        args.push("--skatelet-binary".to_string());
        args.push(binary.to_string());
    }
    args
}

/// Runs `skate create node`, writing the sudo password as the first line of its stdin.
fn create_node(
    shell_exec: &dyn ShellExec,
    args: &[String],
    password: &Zeroizing<String>,
) -> Result<(), SkateError> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    shell_exec.exec_stdout("skate", &args, Some(format!("{}\n", password.as_str())))?;
    Ok(())
}

pub trait CreateDeps: With<dyn ShellExec> {}

pub const CONTAINER_LABEL: &str = "io.github.skateco.sind=true";

pub async fn create<D: CreateDeps>(deps: D, main_args: CreateArgs) -> Result<(), SkateError> {
    let public_key = ensure_file(&main_args.ssh_public_key)?;
    let public_key_contents = std::fs::read_to_string(&public_key)
        .map_err(|_| format!("Failed to read public key from {}", public_key))?;
    let private_key = ensure_file(&main_args.ssh_private_key)?;
    // the deploy key is derived from default_key's .pub
    ensure_file(&format!("{}.pub", private_key)).map_err(|_| {
        anyhow!(
            "{}.pub not found: sind configures the deploy key from the private key's .pub file",
            private_key
        )
    })?;
    let sudo_password = sudo_password(main_args.sudo_password_file.as_deref())?;
    let skatelet_binary = main_args
        .skatelet_binary_path
        .as_deref()
        .map(|p| -> Result<String, SkateError> {
            let p = ensure_file(p)?;
            let abs =
                std::fs::canonicalize(&p).map_err(|e| anyhow!("failed to resolve {}: {}", p, e))?;
            Ok(abs.to_string_lossy().to_string())
        })
        .transpose()?;

    let tuples = (1..=main_args.nodes)
        .map(|f| (f, format!("sind-node-{}", f)))
        .collect::<Vec<_>>();

    // remove existing nodes
    let shell_exec: Box<dyn ShellExec> = deps.get();

    if main_args.force {
        println!("Removing existing nodes");
        shell_exec.exec_stdout(
            "docker",
            &[
                vec!["rm", "-fv"],
                tuples
                    .iter()
                    .map(|(_, name)| name.as_str())
                    .collect::<Vec<_>>(),
            ]
            .concat(),
            None,
        )?;
    }

    println!("Creating new nodes");
    for (index, name) in &tuples {
        let http_port = 8880 + index;
        let ssh_port = 2220 + index;
        shell_exec.exec_stdout(
            "docker",
            &[
                "run",
                "-d",
                "--privileged",
                "-p",
                &format!("127.0.0.1:{ssh_port}:22",),
                "-p",
                &format!("127.0.0.1:{http_port}:80",),
                "--dns",
                "127.0.0.1",
                "--cgroupns",
                "host",
                "--hostname",
                name,
                "--tmpfs",
                "/tmp",
                "--tmpfs",
                "/run",
                "--tmpfs",
                "/run/lock",
                "--label",
                CONTAINER_LABEL,
                "--name",
                name,
                &main_args.image,
            ],
            None,
        )?;

        // inject public key in authorized_keys
        shell_exec.exec_stdout(
            "docker",
            &[
                "exec",
                name,
                "bash",
                "-c",
                &format!(
                    "echo '{}' > /home/skate/.ssh/authorized_keys; chown -R skate:skate /home/skate/.ssh &&  chmod 600 /home/skate/.ssh/authorized_keys",
                    public_key_contents
                ),
            ],
            None,
        )?;

        println!("Node {} created", name);
    }

    // create skate cluster if not exists
    let clusters = shell_exec.exec("skate", &["config", "get-clusters"], None)?;
    let cluster_exists = clusters
        .lines()
        .skip(1)
        .filter(|line| !line.is_empty())
        .contains(main_args.global.cluster.as_str());

    if !cluster_exists {
        // create cluster
        println!("creating cluster {}", main_args.global.cluster);
        let args = create_cluster_args(&main_args.global.cluster, &private_key);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        shell_exec.exec_stdout("skate", &args, None)?;
    } else {
        println!(
            "using the existing cluster {} in the skate config; it needs admin and deploy credentials (see `skate create cluster --help`)",
            main_args.global.cluster
        );
    }

    // use cluster as context
    shell_exec.exec_stdout(
        "skate",
        &["config", "use-context", &main_args.global.cluster],
        None,
    )?;

    let nodes = shell_exec.exec("skate", &["config", "get-nodes"], None)?;
    let has_nodes = nodes.lines().count() > 0;

    if has_nodes {
        // warn that there are nodes and to remove them or the cluster first
        return Err(format!(
            "There are nodes in the cluster named {}. Please remove them or the cluster first.",
            main_args.global.cluster
        )
        .into());
    }

    // peer_host=$(docker inspect -f '{{range.NetworkSettings.Networks}}{{.IPAddress}}{{end}}' node-$f)

    for (index, name) in tuples {
        let ssh_port = 2220 + index;

        let peer_host = shell_exec.exec(
            "docker",
            &[
                "inspect",
                "-f",
                "{{range.NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                &name,
            ],
            None,
        )?;

        // Docker's port proxy accepts TCP before sshd is listening in the container, so
        // wait for sshd's banner rather than an open port.
        let mut result: Result<_, _> = Err("never ran".into());
        for _ in 0..SSH_READY_ATTEMPTS {
            println!("Waiting for sshd on {}...", name);
            result = ssh_ready("127.0.0.1", ssh_port as u32, 5).await;
            if result.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        if let Err(e) = result {
            return Err(format!("sshd on 127.0.0.1:{} never became ready: {}", ssh_port, e).into());
        }

        let args = create_node_args(
            &name,
            &peer_host,
            ssh_port,
            index,
            skatelet_binary.as_deref(),
        );
        create_node(shell_exec.as_ref(), &args, &sudo_password)?;
    }

    Ok(())
}

pub fn ensure_file(path: &str) -> Result<String, SkateError> {
    let path = shellexpand::tilde(path).to_string();
    if !std::path::Path::new(&path).exists() {
        return Err(format!("File {} does not exist", path).into());
    }
    Ok(path)
}

/// How many times `create` checks a node's sshd, a second apart, before giving up.
const SSH_READY_ATTEMPTS: u32 = 60;

/// Succeeds once whatever listens on `ip:port` sends an SSH identification banner.
async fn ssh_ready(
    ip: &str,
    port: u32,
    timeout_seconds: u64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(std::time::Duration::from_secs(timeout_seconds), async {
        let mut stream = tokio::net::TcpStream::connect(format!("{}:{}", ip, port)).await?;
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await?;
        if &buf != b"SSH-" {
            return Err("not an SSH banner".into());
        }
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::exec::RecordingExec;
    use crate::test_helpers::tempdir::TempDir;
    use tokio::io::AsyncWriteExt;

    async fn listener_sending(reply: &'static [u8]) -> u32 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port() as u32;
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.write_all(reply).await;
        });
        port
    }

    #[tokio::test]
    async fn ssh_ready_when_banner_is_sent() {
        let port = listener_sending(b"SSH-2.0-OpenSSH_9.6\r\n").await;
        assert!(ssh_ready("127.0.0.1", port, 2).await.is_ok());
    }

    #[tokio::test]
    async fn not_ssh_ready_when_connection_is_closed_without_banner() {
        // what docker's port proxy does before sshd listens in the container
        let port = listener_sending(b"").await;
        assert!(ssh_ready("127.0.0.1", port, 2).await.is_err());
    }

    #[test]
    fn cluster_is_administered_as_skate_and_deployed_to_as_skate_deploy() {
        let args = create_cluster_args("sind", "/tmp/k");
        assert_eq!(
            args.join(" "),
            "create cluster sind --admin-user skate --admin-key /tmp/k --default-user skate-deploy --default-key /tmp/k"
        );
    }

    #[test]
    fn node_args_pass_the_binary_and_ask_for_the_password_on_stdin() {
        let args = create_node_args("sind-node-1", "172.17.0.2", 2221, 1, Some("/b/skatelet"));
        assert_eq!(
            args.join(" "),
            "create node --name sind-node-1 --host 127.0.0.1 --peer-host 172.17.0.2 --port 2221 --peer-port 22 --subnet-cidr 20.1.0.0/16 --sudo-password-stdin --skatelet-binary /b/skatelet"
        );
        assert!(!args.iter().any(|a| a == "--user" || a == "--key"));
        let args = create_node_args("n", "1.2.3.4", 2222, 2, None);
        assert!(!args.iter().any(|a| a == "--skatelet-binary"));
    }

    #[test]
    fn create_node_pipes_the_password_on_stdin_not_argv() {
        let exec = RecordingExec::default();
        let pw = Zeroizing::new("s3cret".to_string());
        let args = create_node_args("n", "1.2.3.4", 2222, 2, None);
        create_node(&exec, &args, &pw).unwrap();
        let calls = exec.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with("skate create node"));
        assert!(!calls[0].contains("s3cret"));
        assert_eq!(exec.stdins(), vec![Some("s3cret\n".to_string())]);
    }

    #[test]
    fn sudo_password_defaults_to_the_test_password_or_reads_the_file() {
        assert_eq!(sudo_password(None).unwrap().as_str(), "skate-test");
        let tmp = TempDir::new();
        let f = tmp.path().join("pw");
        std::fs::write(&f, "from-file\nignored\n").unwrap();
        assert_eq!(
            sudo_password(Some(f.to_str().unwrap())).unwrap().as_str(),
            "from-file"
        );
        let missing = tmp.path().join("missing");
        let err = sudo_password(Some(missing.to_str().unwrap()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sudo password file"), "{err}");
    }
}
