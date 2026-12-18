//! `skate exec`: runs a command in a pod's container, like `kubectl exec`.
//!
//! Podman runs pods as root, and the deploy credential only reaches the gateway, so the
//! command runs as `sudo podman exec` over the admin credential.
use crate::admin_session::{AdminSession, shell_quote, sudo_stream_command, sudo_stream_preamble};
use crate::api::pod_source::resolve_source;
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::gateway_session::{ChannelEvent, ExecChannel, ExecTransport, PtySize};
use crate::node_client::NodeClient;
use crate::node_shell::{RemoteExit, pump, read_stdin};
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::ClusterState;
use anyhow::anyhow;
use async_trait::async_trait;
use clap::Args;
use std::error::Error;
use std::io::IsTerminal;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const DEFAULT_CONTAINER_ANNOTATION: &str = "kubectl.kubernetes.io/default-container";

/// Printed once the remote terminal no longer echoes, so the password can be sent.
const READY_MARKER: &str = "SKATE-EXEC-READY";
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_READY_OUTPUT: usize = 64 * 1024;

const NO_TTY_WARNING: &str =
    "Unable to use a TTY - input is not a terminal or the right kind of file";

#[derive(Debug, Clone, Args)]
#[command(arg_required_else_help(true))]
pub struct ExecArgs {
    #[command(flatten)]
    config: ConfigFileArgs,
    #[arg(
        long,
        short,
        long_help = "Namespace of the pod. Defaults to `default`."
    )]
    namespace: Option<String>,
    #[arg(
        long,
        short,
        long_help = "Container to run the command in. Defaults to the container that the `kubectl.kubernetes.io/default-container` annotation of the pod's applied manifest (the Pod, or its workload's pod template) names, or else the pod's first container."
    )]
    container: Option<String>,
    #[arg(long, short = 'i', long_help = "Pass stdin to the command.")]
    stdin: bool,
    #[arg(
        long,
        short = 't',
        long_help = "Run the command on a terminal. Needs `-i` and a terminal as stdin; otherwise ignored."
    )]
    tty: bool,
    #[arg(name = "POD | TYPE/NAME")]
    target: String,
    #[arg(allow_hyphen_values = true, last = true, required = true)]
    command: Vec<String>,
}

pub trait ExecDeps: With<dyn SshManager> + RefreshDeps {}

pub struct Exec<D: ExecDeps> {
    pub deps: D,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target<'a> {
    Pod(&'a str),
    Deployment(&'a str),
    StatefulSet(&'a str),
    DaemonSet(&'a str),
}

fn parse_target(s: &str) -> Result<Target<'_>, String> {
    let (kind, name) = s.split_once('/').unwrap_or(("pod", s));
    if name.is_empty() {
        return Err(format!("no name in {s:?}"));
    }
    match kind {
        "pod" | "pods" | "po" => Ok(Target::Pod(name)),
        "deployment" | "deployments" | "deploy" => Ok(Target::Deployment(name)),
        "statefulset" | "statefulsets" | "sts" => Ok(Target::StatefulSet(name)),
        "daemonset" | "daemonsets" | "ds" => Ok(Target::DaemonSet(name)),
        _ => Err(format!("can't exec into a {kind}")),
    }
}

/// The pod `target` names, and the node it runs on. For a workload, the first of its
/// running pods by name.
fn resolve_pod(
    state: &ClusterState,
    target: Target,
    ns: &str,
) -> Result<(PodmanPodInfo, String), String> {
    let (mut pods, what) = match target {
        Target::Pod(name) => (state.locate_pods(name, ns), format!("pod {name}")),
        Target::Deployment(name) => (
            state.locate_deployment_pods(name, ns),
            format!("deployment {name}"),
        ),
        Target::StatefulSet(name) => (
            state.locate_statefulset_pods(name, ns),
            format!("statefulset {name}"),
        ),
        Target::DaemonSet(name) => (
            state.filter_pods(&|p| p.daemonset() == name && p.namespace() == ns),
            format!("daemonset {name}"),
        ),
    };
    if pods.is_empty() {
        return Err(format!("no pods found for {what} in namespace {ns}"));
    }
    pods.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let statuses: Vec<_> = pods.iter().map(|(p, _)| p.status.to_string()).collect();
    pods.into_iter()
        .find(|(p, _)| p.status == PodmanPodStatus::Running)
        .map(|(p, n)| (p, n.node_name.clone()))
        .ok_or_else(|| {
            format!(
                "no running pod for {what} in namespace {ns} (status: {})",
                statuses.join(", ")
            )
        })
}

/// The default container that the pod's applied manifest names. Podman keeps no pod
/// annotations, so it comes from the stored Pod or workload.
fn default_container(state: &ClusterState, pod: &PodmanPodInfo) -> Option<String> {
    resolve_source(state, pod)
        .ok()?
        .metadata
        .annotations?
        .remove(DEFAULT_CONTAINER_ANNOTATION)
}

/// The podman name of the container to run in, and its name in the pod spec.
fn select_container(
    pod: &PodmanPodInfo,
    requested: Option<&str>,
    default: Option<&str>,
    warn: &mut dyn FnMut(String),
) -> Result<(String, String), String> {
    let prefix = format!("{}-", pod.name);
    let containers: Vec<_> = pod
        .containers
        .as_deref()
        .ok_or_else(|| format!("no container information for pod {}", pod.name))?
        .iter()
        .filter(|c| !c.is_infra(&prefix))
        .map(|c| (c.names.clone(), c.container_name(&prefix)))
        .collect();
    let names = || {
        containers
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let find = |name: &str| containers.iter().find(|(_, n)| n == name).cloned();
    if let Some(name) = requested {
        return find(name).ok_or_else(|| {
            format!(
                "container {name} not found in pod {}; choose one of: {}",
                pod.name,
                names()
            )
        });
    }
    if let Some(name) = default {
        match find(name) {
            Some(c) => return Ok(c),
            None => warn(format!(
                "default container {name} not found in pod {}",
                pod.name
            )),
        }
    }
    let first = containers
        .first()
        .cloned()
        .ok_or_else(|| format!("pod {} has no containers", pod.name))?;
    if containers.len() > 1 {
        warn(format!(
            "Defaulted container \"{}\" out of: {}",
            first.1,
            names()
        ));
    }
    Ok(first)
}

/// Whether to use a remote terminal, and the warning to print, as kubectl decides: `-t`
/// needs `-i` and a local terminal.
fn terminal_choice(tty: bool, stdin: bool, local_tty: bool) -> (bool, Option<&'static str>) {
    match (tty, stdin, local_tty) {
        (true, true, true) => (true, None),
        (true, true, false) => (false, Some(NO_TTY_WARNING)),
        _ => (false, None),
    }
}

/// The `podman exec` command line for `container`, each argument quoted.
fn podman_exec_command(container: &str, command: &[String], stdin: bool, tty: bool) -> String {
    let mut argv = vec!["podman".to_string(), "exec".to_string()];
    if stdin {
        argv.push("-i".to_string());
    }
    if tty {
        argv.push("-t".to_string());
    }
    argv.push(container.to_string());
    argv.extend(command.iter().cloned());
    let quoted: Vec<_> = argv.iter().map(|a| shell_quote(a)).collect();
    format!("exec {}", quoted.join(" "))
}

/// What the node runs. On a terminal, echo is off while the shell reads the password and
/// marker lines, which the client sends only after `READY_MARKER`. sudo gets those two
/// lines on a pipe, so a rejected password ends sudo at end of input and no keystroke is
/// read as a password. The command then takes the terminal as its stdin.
fn remote_command(podman: &str, tty: bool) -> String {
    if tty {
        format!(
            r#"stty -echo && echo {READY_MARKER} && IFS= read -r p && IFS= read -r m && printf '%s\n%s\n' "$p" "$m" | {}"#,
            sudo_stream_command(&format!("exec </dev/tty\nstty echo\n{podman}"))
        )
    } else {
        sudo_stream_command(podman)
    }
}

/// Runs admin checks on the node's exec channels.
struct ClientTransport<'a>(&'a dyn NodeClient);

#[async_trait]
impl ExecTransport for ClientTransport<'_> {
    async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
        self.0
            .exec_channel(command)
            .await
            .map_err(|e| anyhow!("{e}"))
    }
}

struct Terminal {
    term: String,
    size: PtySize,
}

struct Plan {
    node_name: String,
    container: String,
    command: Vec<String>,
    stdin: bool,
    tty: Option<Terminal>,
}

/// The local side of a session. Each call starts reading from the local terminal, so
/// [`session`] makes them only once the password is known.
trait LocalTerminal: Send + Sync {
    fn raw_mode(&self) -> std::io::Result<Box<dyn Send>>;
    fn stdin(&self) -> mpsc::Receiver<Vec<u8>>;
    fn resizes(&self) -> mpsc::Receiver<PtySize>;
}

struct Console;

impl LocalTerminal for Console {
    fn raw_mode(&self) -> std::io::Result<Box<dyn Send>> {
        Ok(Box::new(RawMode::enable()?))
    }
    fn stdin(&self) -> mpsc::Receiver<Vec<u8>> {
        read_stdin(true)
    }
    fn resizes(&self) -> mpsc::Receiver<PtySize> {
        watch_resize()
    }
}

impl<D: ExecDeps> Exec<D> {
    pub async fn exec(&self, args: ExecArgs) -> Result<(), SkateError> {
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let cluster = config.active_cluster(args.config.context.clone())?;
        let ns = args.namespace.clone().unwrap_or("default".to_string());
        let target = parse_target(&args.target)?;

        let ssh_mgr = self.deps.get();
        let (conns, errors) = ssh_mgr.cluster_connect(cluster).await;
        if let Some(errors) = errors {
            eprintln!("{errors}");
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to connect to any node"))?;
        // the stored manifests give the default container annotation
        let scope = InfoScope {
            kinds: Some(vec![
                ResourceType::Pod,
                ResourceType::Deployment,
                ResourceType::StatefulSet,
                ResourceType::DaemonSet,
                ResourceType::CronJob,
            ]),
            pods: true,
            host: false,
            pod_names: None,
        };
        let state = Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &scope).await?;

        let (pod, node_name) = resolve_pod(&state, target, &ns)?;
        let default = default_container(&state, &pod);
        let (container, _) = select_container(
            &pod,
            args.container.as_deref(),
            default.as_deref(),
            &mut |w| eprintln!("{w}"),
        )?;
        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == node_name)
            .ok_or_else(|| anyhow!("node {node_name} is not in the cluster config"))?;
        let conn = ssh_mgr.node_connect_admin(cluster, node).await?;

        let (tty, warning) = terminal_choice(args.tty, args.stdin, std::io::stdin().is_terminal());
        if let Some(w) = warning {
            eprintln!("{w}");
        }
        let plan = Plan {
            node_name,
            container,
            command: args.command,
            stdin: args.stdin,
            tty: tty.then(|| Terminal {
                term: std::env::var("TERM").unwrap_or("xterm".to_string()),
                size: terminal_size().unwrap_or(PtySize { cols: 80, rows: 24 }),
            }),
        };
        let session_admin = AdminSession::for_cli();
        let admin = session_admin.cluster(&cluster.name);
        let transport = ClientTransport(conn.as_ref());
        let password = admin.checked_password(&transport, &plan.node_name);
        let exit = session(
            conn.as_ref(),
            &plan,
            password,
            &Console,
            &mut tokio::io::stdout(),
            &mut tokio::io::stderr(),
        )
        .await?;
        match exit_code(exit) {
            Some(0) => Ok(()),
            Some(code) => std::process::exit(code as i32),
            None => Err(anyhow!("remote command ended without an exit status").into()),
        }
    }
}

/// skate's exit status for `exit`: the remote one, else 128 plus the signal number.
fn exit_code(exit: RemoteExit) -> Option<u32> {
    exit.status.or(exit.signal.map(|n| 128 + n))
}

/// Runs `plan` once `password` resolves. Only then does it read the local terminal: in
/// raw mode for a remote terminal, and stdin with `-i`. The terminal is restored before
/// it returns.
async fn session(
    conn: &dyn NodeClient,
    plan: &Plan,
    password: impl Future<Output = Result<Zeroizing<String>, Box<dyn Error>>>,
    local: &dyn LocalTerminal,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> Result<RemoteExit, SkateError> {
    let password = password.await?;
    let _raw = match plan.tty {
        Some(_) => Some(local.raw_mode()?),
        None => None,
    };
    let stdin = if plan.stdin {
        local.stdin()
    } else {
        mpsc::channel(1).1
    };
    let resize = plan.tty.as_ref().map(|_| local.resizes());
    run(conn, plan, &password, stdin, resize, out, err).await
}

/// Runs `plan` on `conn`, the admin connection to its node.
async fn run(
    conn: &dyn NodeClient,
    plan: &Plan,
    password: &str,
    stdin: mpsc::Receiver<Vec<u8>>,
    resize: Option<mpsc::Receiver<PtySize>>,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> Result<RemoteExit, SkateError> {
    let tty = plan.tty.is_some();
    let podman = podman_exec_command(&plan.container, &plan.command, plan.stdin, tty);
    let command = remote_command(&podman, tty);
    let mut ch = match &plan.tty {
        Some(t) => conn.exec_pty_channel(&command, &t.term, t.size).await?,
        None => conn.exec_channel(&command).await?,
    };
    drive(ch.as_mut(), tty, password, stdin, resize, out, err)
        .await
        .map_err(|e| anyhow!("{}: {e}", plan.node_name).into())
}

/// Sends the password, on a terminal only after `READY_MARKER`, then pumps the streams.
async fn drive(
    ch: &mut dyn ExecChannel,
    tty: bool,
    password: &str,
    stdin: mpsc::Receiver<Vec<u8>>,
    resize: Option<mpsc::Receiver<PtySize>>,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> anyhow::Result<RemoteExit> {
    if tty {
        let rest = wait_ready(ch, err, READY_TIMEOUT).await?;
        out.write_all(&rest).await?;
        out.flush().await?;
    }
    ch.write_stdin(&sudo_stream_preamble(password)).await?;
    pump(ch, stdin, resize, out, err).await
}

/// Reads output until `READY_MARKER`, and returns what came after it.
async fn wait_ready(
    ch: &mut dyn ExecChannel,
    err: &mut (impl AsyncWrite + Unpin + Send),
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    tokio::time::timeout(timeout, read_until_ready(ch, err))
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "the remote terminal did not start within {}s",
                timeout.as_secs()
            ))
        })
}

async fn read_until_ready(
    ch: &mut dyn ExecChannel,
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> anyhow::Result<Vec<u8>> {
    let marker = READY_MARKER.as_bytes();
    let mut buf = vec![];
    let mut exit = None;
    while let Some(event) = ch.next_event().await {
        match event {
            ChannelEvent::Stdout(data) => {
                buf.extend(data);
                if let Some(i) = buf.windows(marker.len()).position(|w| w == marker) {
                    let mut rest = buf.split_off(i + marker.len());
                    let eol = rest
                        .iter()
                        .take_while(|b| matches!(b, b'\r' | b'\n'))
                        .count();
                    rest.drain(..eol);
                    return Ok(rest);
                }
                if buf.len() > MAX_READY_OUTPUT {
                    return Err(anyhow!(
                        "the remote terminal did not start: no {READY_MARKER} in the first {MAX_READY_OUTPUT} bytes of output"
                    ));
                }
            }
            ChannelEvent::Stderr(data) => err.write_all(&data).await?,
            ChannelEvent::Exit(code) => exit = Some(code),
            ChannelEvent::Signal(_) => {}
        }
    }
    Err(anyhow!(
        "the remote terminal did not start (exit status {:?}): {}",
        exit,
        String::from_utf8_lossy(&buf).trim()
    ))
}

fn terminal_size() -> Option<PtySize> {
    [libc::STDOUT_FILENO, libc::STDIN_FILENO]
        .into_iter()
        .find_map(|fd| {
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0;
            (ok && ws.ws_col > 0).then_some(PtySize {
                cols: ws.ws_col.into(),
                rows: ws.ws_row.into(),
            })
        })
}

/// Sends the local terminal's new size on each `SIGWINCH`.
fn watch_resize() -> mpsc::Receiver<PtySize> {
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut sig) = signal(SignalKind::window_change()) else {
            return;
        };
        while sig.recv().await.is_some() {
            if let Some(size) = terminal_size()
                && tx.send(size).await.is_err()
            {
                break;
            }
        }
    });
    rx
}

/// The local terminal in raw mode, restored on drop, and before skate exits on
/// `SIGTERM`, `SIGHUP` or `SIGQUIT`.
struct RawMode {
    saved: libc::termios,
    signals: tokio::task::JoinHandle<()>,
}

impl RawMode {
    fn enable() -> std::io::Result<Self> {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let saved = t;
        let signals = restore_on_signals(saved)?;
        unsafe { libc::cfmakeraw(&mut t) };
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) } != 0 {
            signals.abort();
            return Err(std::io::Error::last_os_error());
        }
        Ok(RawMode { saved, signals })
    }
}

fn restore_terminal(saved: &libc::termios) {
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, saved) };
}

/// Listens before raw mode starts, so no signal can end skate with the terminal raw.
fn restore_on_signals(saved: libc::termios) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut quit = signal(SignalKind::quit())?;
    Ok(tokio::spawn(async move {
        let n = tokio::select! {
            _ = term.recv() => libc::SIGTERM,
            _ = hup.recv() => libc::SIGHUP,
            _ = quit.recv() => libc::SIGQUIT,
        };
        restore_terminal(&saved);
        std::process::exit(128 + n);
    }))
}

impl Drop for RawMode {
    fn drop(&mut self) {
        self.signals.abort();
        restore_terminal(&self.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin_session::ClusterAdmin;
    use crate::admin_session::testing::sudo_ok;
    use crate::skatelet::system::podman::PodmanContainerInfo;
    use crate::test_helpers::objects::node_state;
    use crate::test_helpers::ssh_mocks::{MockNodeClient, MockTransport};
    use crate::util::SkateLabels;
    use chrono::Local;
    use std::collections::BTreeMap;

    fn container(names: &str) -> PodmanContainerInfo {
        PodmanContainerInfo {
            id: names.to_string(),
            names: names.to_string(),
            status: "running".to_string(),
            restart_count: None,
            runtime: None,
        }
    }

    fn pod(
        name: &str,
        ns: &str,
        status: PodmanPodStatus,
        labels: &[(SkateLabels, &str)],
    ) -> PodmanPodInfo {
        let podman_name = format!("{name}.{ns}");
        let mut l: BTreeMap<String, String> = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        l.insert(SkateLabels::Name.to_string(), name.to_string());
        l.insert(SkateLabels::Namespace.to_string(), ns.to_string());
        PodmanPodInfo {
            id: podman_name.clone(),
            containers: Some(vec![
                container("0123abcd-infra"),
                container(&format!("{podman_name}-app")),
            ]),
            name: podman_name,
            status,
            created: Local::now(),
            labels: l,
        }
    }

    fn state(nodes: &[(&str, Vec<PodmanPodInfo>)]) -> ClusterState {
        ClusterState {
            nodes: nodes
                .iter()
                .map(|(n, pods)| {
                    let mut s = node_state(n);
                    s.host_info
                        .as_mut()
                        .unwrap()
                        .system_info
                        .as_mut()
                        .unwrap()
                        .pods = Some(pods.clone());
                    s
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn flags_combine_and_the_command_keeps_its_own_flags() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            exec: ExecArgs,
        }
        let cli = Cli::parse_from([
            "skate",
            "-it",
            "-n",
            "web",
            "-c",
            "app",
            "deploy/api",
            "--",
            "ls",
            "-la",
        ]);
        let a = cli.exec;
        assert!(a.stdin && a.tty);
        assert_eq!(
            (a.namespace.as_deref(), a.container.as_deref()),
            (Some("web"), Some("app"))
        );
        assert_eq!(a.target, "deploy/api");
        assert_eq!(a.command, vec!["ls", "-la"]);
        assert!(Cli::try_parse_from(["skate", "web"]).is_err());
    }

    #[test]
    fn targets_parse_like_kubectl() {
        assert_eq!(parse_target("web"), Ok(Target::Pod("web")));
        assert_eq!(parse_target("pod/web"), Ok(Target::Pod("web")));
        assert_eq!(parse_target("deploy/api"), Ok(Target::Deployment("api")));
        assert_eq!(
            parse_target("deployment/api"),
            Ok(Target::Deployment("api"))
        );
        assert_eq!(parse_target("sts/db"), Ok(Target::StatefulSet("db")));
        assert_eq!(
            parse_target("daemonset/agent"),
            Ok(Target::DaemonSet("agent"))
        );
        assert!(parse_target("service/api").unwrap_err().contains("service"));
        assert!(parse_target("pod/").is_err());
    }

    #[test]
    fn a_pod_resolves_to_its_node() {
        let s = state(&[
            (
                "n1",
                vec![pod("web", "default", PodmanPodStatus::Running, &[])],
            ),
            (
                "n2",
                vec![pod("web", "team", PodmanPodStatus::Running, &[])],
            ),
        ]);
        let (p, node) = resolve_pod(&s, Target::Pod("web"), "team").unwrap();
        assert_eq!((p.name.as_str(), node.as_str()), ("web.team", "n2"));
    }

    #[test]
    fn a_workload_resolves_to_its_first_running_pod() {
        let d = |name: &str, status| pod(name, "web", status, &[(SkateLabels::Deployment, "api")]);
        let s = state(&[
            ("n1", vec![d("api-a", PodmanPodStatus::Exited)]),
            (
                "n2",
                vec![
                    d("api-c", PodmanPodStatus::Running),
                    d("api-b", PodmanPodStatus::Running),
                ],
            ),
        ]);
        let (p, node) = resolve_pod(&s, Target::Deployment("api"), "web").unwrap();
        assert_eq!((p.name.as_str(), node.as_str()), ("api-b.web", "n2"));

        let ds = pod(
            "agent-1",
            "skate",
            PodmanPodStatus::Running,
            &[(SkateLabels::Daemonset, "agent")],
        );
        let sts = pod(
            "db-0",
            "web",
            PodmanPodStatus::Running,
            &[(SkateLabels::Statefulset, "db")],
        );
        let s = state(&[("n1", vec![ds, sts])]);
        assert_eq!(
            resolve_pod(&s, Target::DaemonSet("agent"), "skate")
                .unwrap()
                .0
                .name,
            "agent-1.skate"
        );
        assert_eq!(
            resolve_pod(&s, Target::StatefulSet("db"), "web")
                .unwrap()
                .0
                .name,
            "db-0.web"
        );
    }

    #[test]
    fn resolving_fails_without_a_running_pod() {
        let s = state(&[(
            "n1",
            vec![pod("web", "default", PodmanPodStatus::Exited, &[])],
        )]);
        let err = resolve_pod(&s, Target::Pod("web"), "default").unwrap_err();
        assert!(
            err.contains("no running pod for pod web") && err.contains("Exited"),
            "{err}"
        );
        let err = resolve_pod(&s, Target::Deployment("api"), "default").unwrap_err();
        assert!(err.contains("no pods found for deployment api"), "{err}");
    }

    fn multi() -> PodmanPodInfo {
        let mut p = pod("web", "default", PodmanPodStatus::Running, &[]);
        p.containers
            .as_mut()
            .unwrap()
            .push(container("web.default-sidecar"));
        p
    }

    #[test]
    fn the_first_container_is_the_default() {
        let mut warnings = vec![];
        let c = select_container(&multi(), None, None, &mut |w| warnings.push(w)).unwrap();
        assert_eq!(c, ("web.default-app".to_string(), "app".to_string()));
        assert_eq!(
            warnings,
            vec!["Defaulted container \"app\" out of: app, sidecar"]
        );

        let mut warnings = vec![];
        let single = pod("web", "default", PodmanPodStatus::Running, &[]);
        select_container(&single, None, None, &mut |w| warnings.push(w)).unwrap();
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_default_and_the_flag_choose_the_container() {
        let c = select_container(&multi(), None, Some("sidecar"), &mut |_| {}).unwrap();
        assert_eq!(c.1, "sidecar");
        let c = select_container(&multi(), Some("app"), Some("sidecar"), &mut |_| {}).unwrap();
        assert_eq!(c.1, "app");

        let mut warnings = vec![];
        let c = select_container(&multi(), None, Some("gone"), &mut |w| warnings.push(w)).unwrap();
        assert_eq!(c.1, "app");
        assert!(warnings[0].contains("default container gone not found"));
    }

    /// A running pod `web` in `default` with containers `app` and `sidecar`, and its
    /// stored manifest with `annotations`.
    fn stored_pod(annotations: &str) -> ClusterState {
        use crate::object_list_item::ObjectListItem;
        use crate::supported_resources::SupportedResources;
        use crate::util::{NamespacedName, hash_k8s_resource};
        let v: serde_yaml::Value = serde_yaml::from_str(&format!(
            "apiVersion: v1\nkind: Pod\nmetadata: {{name: web, namespace: default, annotations: {{{annotations}}}}}\nspec:\n  containers:\n  - {{name: app, image: busybox}}\n  - {{name: sidecar, image: busybox}}\n"
        ))
        .unwrap();
        let SupportedResources::Pod(mut p) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            unreachable!()
        };
        let hash = hash_k8s_resource(&mut p);
        let mut info = multi();
        info.labels = p.metadata.labels.clone().unwrap();
        let mut s = state(&[("n1", vec![info])]);
        s.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![ObjectListItem {
            resource_type: ResourceType::Pod,
            name: NamespacedName::new("web", "default"),
            manifest_hash: hash,
            manifest: Some(serde_yaml::to_value(&p).unwrap()),
            generation: 1,
            updated_at: Local::now(),
            created_at: Local::now(),
        }];
        s
    }

    #[test]
    fn the_annotation_of_the_stored_manifest_names_the_default() {
        let s = stored_pod("kubectl.kubernetes.io/default-container: sidecar");
        let (p, _) = resolve_pod(&s, Target::Pod("web"), "default").unwrap();
        assert_eq!(default_container(&s, &p).as_deref(), Some("sidecar"));
        let c =
            select_container(&p, None, default_container(&s, &p).as_deref(), &mut |_| {}).unwrap();
        assert_eq!(c.1, "sidecar");

        let s = stored_pod("example.com/x: y");
        let (p, _) = resolve_pod(&s, Target::Pod("web"), "default").unwrap();
        assert_eq!(default_container(&s, &p), None);
        // a stale record is not the pod's manifest
        let mut s = stored_pod("kubectl.kubernetes.io/default-container: sidecar");
        let (mut p, _) = resolve_pod(&s, Target::Pod("web"), "default").unwrap();
        p.labels
            .insert(SkateLabels::Hash.to_string(), "other".to_string());
        assert_eq!(default_container(&s, &p), None);
        s.nodes[0]
            .host_info
            .as_mut()
            .unwrap()
            .system_info
            .as_mut()
            .unwrap()
            .resources = vec![];
        assert_eq!(default_container(&s, &p), None);
    }

    #[test]
    fn an_unknown_container_is_an_error() {
        let err = select_container(&multi(), Some("db"), None, &mut |_| {}).unwrap_err();
        assert_eq!(
            err,
            "container db not found in pod web.default; choose one of: app, sidecar"
        );
    }

    /// Runs `script` the way the node's login shell would, and returns its arguments.
    fn sh_argv(script: &str) -> Vec<String> {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{script}; printf '%s\\0' \"$@\""))
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn arguments_with_spaces_and_quotes_reach_podman_unchanged() {
        let args: Vec<String> = [
            "sh",
            "-c",
            "echo 'a b' \"$HOME\" `id`; x=$(y)",
            "",
            "it's",
            "\\",
        ]
        .map(String::from)
        .to_vec();
        let cmd = podman_exec_command("web.default-app", &args, true, false);
        // replace `exec podman` so the shell shows the words it would pass
        let script = cmd.replacen("exec podman", "set --", 1);
        let mut expected = vec!["exec".to_string(), "-i".into(), "web.default-app".into()];
        expected.extend(args);
        assert_eq!(sh_argv(&script), expected);
    }

    #[test]
    fn the_sudo_script_survives_a_second_round_of_quoting() {
        let podman = podman_exec_command("c", &["echo".into(), "it's \"x\"".into()], false, true);
        let line = remote_command(&podman, true);
        assert!(line.starts_with("stty -echo && echo SKATE-EXEC-READY && IFS= read -r p"));
        assert!(line.contains(r#"| sudo -k -S -p '' sh -c "#));
        let quoted = line.split_once("sh -c ").unwrap().1;
        let script = sh_argv(&format!("set -- {quoted}")).remove(0);
        assert!(
            script.ends_with(
                "\nexec </dev/tty\nstty echo\nexec podman exec -t c echo 'it'\\''s \"x\"'"
            ),
            "{script}"
        );
        assert!(script.starts_with("IFS= read -r l"));
    }

    /// Runs the terminal's remote command with `stdin`, a no-op `stty`, and a `sudo` that
    /// rejects the password. Returns the command's stdout and what sudo got on stdin and
    /// as arguments.
    fn run_with_rejecting_sudo(stdin: &[u8]) -> (std::process::Output, String, String) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "skate-exec-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script("stty", "exit 0");
        script(
            "sudo",
            &format!(
                "printf '%s\\n' \"$@\" > {d}/argv; cat > {d}/stdin; exit 1",
                d = dir.display()
            ),
        );
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(remote_command("exec podman exec -i -t c sh", true))
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
        let res = (out, read("stdin"), read("argv"));
        std::fs::remove_dir_all(&dir).unwrap();
        res
    }

    #[test]
    fn a_rejected_password_fails_without_reading_keystrokes() {
        let (out, sudo_stdin, sudo_argv) =
            run_with_rejecting_sudo(b"secret-pw\nSKATE-PAYLOAD-1\nls -la\nmore typing\n");
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(out.stdout, b"SKATE-EXEC-READY\n");
        assert_eq!(sudo_stdin, "secret-pw\nSKATE-PAYLOAD-1\n");
        assert!(!sudo_argv.contains("secret-pw"), "{sudo_argv}");
        assert!(
            sudo_argv.starts_with("-k\n-S\n-p\n\nsh\n-c\n"),
            "{sudo_argv}"
        );
    }

    fn plan(tty: bool) -> Plan {
        Plan {
            node_name: "n1".to_string(),
            container: "web.default-app".to_string(),
            command: vec!["cat".to_string()],
            stdin: true,
            tty: tty.then(|| Terminal {
                term: "xterm-256color".to_string(),
                size: PtySize {
                    cols: 120,
                    rows: 40,
                },
            }),
        }
    }

    fn stdin_of(chunks: &[&[u8]]) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(chunks.len().max(1));
        for c in chunks {
            tx.try_send(c.to_vec()).unwrap();
        }
        rx
    }

    #[tokio::test]
    async fn exec_sends_the_password_then_stdin_and_keeps_streams_apart() {
        let transport = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"out".to_vec()),
            ChannelEvent::Stderr(b"err".to_vec()),
            ChannelEvent::Exit(3),
        ])
        .staying_open();
        let client = MockNodeClient::new("n1").with_admin_transport(transport.clone());
        let (mut out, mut err) = (vec![], vec![]);

        let code = run(
            &client,
            &plan(false),
            "pw",
            stdin_of(&[b"in"]),
            None,
            &mut out,
            &mut err,
        )
        .await
        .unwrap();

        assert_eq!(code.status, Some(3));
        assert_eq!((out.as_slice(), err.as_slice()), (&b"out"[..], &b"err"[..]));
        let calls = transport.calls();
        assert_eq!(
            calls[0].command,
            remote_command("exec podman exec -i web.default-app cat", false)
        );
        assert_eq!(calls[0].stdin, b"pw\nSKATE-PAYLOAD-1\nin");
        assert!(calls[0].stdin_closed);
    }

    #[tokio::test]
    async fn exec_on_a_terminal_waits_for_echo_to_be_off() {
        let transport = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"SKATE-EXEC-READY\r\n$ ".to_vec()),
            ChannelEvent::Exit(0),
        ]);
        let client = MockNodeClient::new("n1").with_admin_transport(transport.clone());
        let mut out = vec![];

        let code = run(
            &client,
            &plan(true),
            "pw",
            stdin_of(&[]),
            None,
            &mut out,
            &mut vec![],
        )
        .await
        .unwrap();

        assert_eq!(code.status, Some(0));
        assert_eq!(out, b"$ ");
        let podman = "exec podman exec -i -t web.default-app cat";
        assert_eq!(
            client.calls(),
            vec![(
                "exec_pty_channel".to_string(),
                format!("xterm-256color 120x40 {}", remote_command(podman, true))
            )]
        );
        assert!(
            transport.calls()[0]
                .stdin
                .starts_with(b"pw\nSKATE-PAYLOAD-1\n")
        );
    }

    #[tokio::test]
    async fn a_terminal_that_never_starts_is_an_error() {
        let transport = MockTransport::with_events(vec![
            ChannelEvent::Stdout(b"stty: not a tty".to_vec()),
            ChannelEvent::Exit(1),
        ]);
        let client = MockNodeClient::new("n1").with_admin_transport(transport);
        let err = run(
            &client,
            &plan(true),
            "pw",
            stdin_of(&[]),
            None,
            &mut vec![],
            &mut vec![],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("stty: not a tty"), "{err}");
    }

    #[tokio::test]
    async fn the_password_is_checked_before_the_command() {
        let transport = MockTransport::with_events(sudo_ok(""));
        let client = MockNodeClient::new("n1").with_admin_transport(transport.clone());
        let session = AdminSession::with_password(Some("pw".to_string().into()));
        let admin: ClusterAdmin = session.cluster("c");

        let pw = admin
            .checked_password(&ClientTransport(&client), "n1")
            .await
            .unwrap();

        assert_eq!(pw.as_str(), "pw");
        let calls = transport.calls();
        assert!(calls[0].command.starts_with("sudo -k -S -p '' sh -c"));
        assert!(calls[0].stdin.starts_with(b"pw\n"));
    }

    #[test]
    fn a_terminal_needs_stdin_and_a_local_terminal() {
        assert_eq!(terminal_choice(true, true, true), (true, None));
        // `echo hi | skate exec -it web -- cat`
        assert_eq!(
            terminal_choice(true, true, false),
            (false, Some(NO_TTY_WARNING))
        );
        // as kubectl, -t without -i is dropped without a warning
        assert_eq!(terminal_choice(true, false, true), (false, None));
        assert_eq!(terminal_choice(true, false, false), (false, None));
        assert_eq!(terminal_choice(false, true, true), (false, None));
    }

    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl Log {
        fn push(&self, s: impl Into<String>) {
            self.0.lock().unwrap().push(s.into());
        }
        fn get(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    struct FakeLocal(Log);

    impl LocalTerminal for FakeLocal {
        fn raw_mode(&self) -> std::io::Result<Box<dyn Send>> {
            self.0.push("raw");
            Ok(Box::new(()))
        }
        fn stdin(&self) -> mpsc::Receiver<Vec<u8>> {
            self.0.push("stdin");
            stdin_of(&[b"typed"])
        }
        fn resizes(&self) -> mpsc::Receiver<PtySize> {
            self.0.push("resizes");
            mpsc::channel(1).1
        }
    }

    #[tokio::test]
    async fn the_local_terminal_is_read_only_once_the_password_is_known() {
        for tty in [true, false] {
            let log = Log::default();
            let transport = MockTransport::with_events(vec![ChannelEvent::Stdout(
                b"SKATE-EXEC-READY\r\n".to_vec(),
            )])
            .staying_open();
            let client = MockNodeClient::new("n1").with_admin_transport(transport.clone());
            let password = {
                let log = log.clone();
                async move {
                    tokio::task::yield_now().await;
                    log.push("password");
                    Ok::<_, Box<dyn Error>>(Zeroizing::new("pw".to_string()))
                }
            };

            session(
                &client,
                &plan(tty),
                password,
                &FakeLocal(log.clone()),
                &mut vec![],
                &mut vec![],
            )
            .await
            .unwrap();

            let expected: &[&str] = if tty {
                &["password", "raw", "stdin", "resizes"]
            } else {
                &["password", "stdin"]
            };
            assert_eq!(log.get(), expected);
            assert_eq!(transport.calls()[0].stdin, b"pw\nSKATE-PAYLOAD-1\ntyped");
        }
    }

    #[tokio::test]
    async fn a_failed_password_check_reads_nothing_locally() {
        let log = Log::default();
        let client = MockNodeClient::new("n1");
        let password =
            async { Err::<Zeroizing<String>, Box<dyn Error>>("sudo check failed".into()) };

        let err = session(
            &client,
            &plan(true),
            password,
            &FakeLocal(log.clone()),
            &mut vec![],
            &mut vec![],
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("sudo check failed"), "{err}");
        assert!(log.get().is_empty());
        assert!(client.calls().is_empty());
    }

    /// Logs each output event it hands out and each write, in order.
    struct Ordered {
        events: std::collections::VecDeque<ChannelEvent>,
        log: Log,
    }

    #[async_trait]
    impl ExecChannel for Ordered {
        async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
            self.log
                .push(format!("write {}", String::from_utf8_lossy(data)));
            Ok(())
        }
        async fn close_stdin(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn next_event(&mut self) -> Option<ChannelEvent> {
            let event = self.events.pop_front();
            if let Some(ChannelEvent::Stdout(d)) = &event {
                self.log
                    .push(format!("read {}", String::from_utf8_lossy(d)));
            }
            event
        }
    }

    #[tokio::test]
    async fn the_password_is_written_only_after_the_whole_marker() {
        let log = Log::default();
        let mut ch = Ordered {
            events: vec![
                ChannelEvent::Stdout(b"SKATE-EX".to_vec()),
                ChannelEvent::Stdout(b"EC-READY\r\n$ ".to_vec()),
                ChannelEvent::Exit(0),
            ]
            .into(),
            log: log.clone(),
        };
        let mut out = vec![];

        let exit = drive(
            &mut ch,
            true,
            "pw",
            stdin_of(&[]),
            None,
            &mut out,
            &mut vec![],
        )
        .await
        .unwrap();

        assert_eq!(exit.status, Some(0));
        assert_eq!(out, b"$ ");
        assert_eq!(
            log.get(),
            [
                "read SKATE-EX",
                "read EC-READY\r\n$ ",
                "write pw\nSKATE-PAYLOAD-1\n"
            ]
        );
    }

    /// Repeats `Some` output for ever, or with `None` never sends anything.
    struct Endless(Option<Vec<u8>>);

    #[async_trait]
    impl ExecChannel for Endless {
        async fn write_stdin(&mut self, _: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn close_stdin(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn next_event(&mut self) -> Option<ChannelEvent> {
            match &self.0 {
                Some(d) => Some(ChannelEvent::Stdout(d.clone())),
                None => std::future::pending().await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_the_terminal_is_bounded() {
        let err = wait_ready(
            &mut Endless(Some(vec![b'x'; 1000])),
            &mut vec![],
            READY_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("in the first 65536 bytes"),
            "{err}"
        );

        let err = wait_ready(&mut Endless(None), &mut vec![], READY_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the remote terminal did not start within 15s"
        );
    }

    #[tokio::test]
    async fn a_signal_exit_maps_like_kubectl() {
        let transport = MockTransport::with_events(vec![ChannelEvent::Signal(9)]);
        let client = MockNodeClient::new("n1").with_admin_transport(transport);
        let exit = run(
            &client,
            &plan(false),
            "pw",
            stdin_of(&[]),
            None,
            &mut vec![],
            &mut vec![],
        )
        .await
        .unwrap();
        assert_eq!(exit_code(exit), Some(137));

        let exit = |status, signal| RemoteExit { status, signal };
        assert_eq!(exit_code(exit(Some(3), None)), Some(3));
        assert_eq!(exit_code(exit(Some(0), Some(15))), Some(0));
        assert_eq!(exit_code(exit(None, None)), None);
    }
}
