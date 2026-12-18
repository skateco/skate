//! `skate exec`: runs a command in a pod's container, like `kubectl exec`.
//!
//! Podman runs pods as root, and the deploy credential only reaches the gateway, so the
//! command runs as `sudo podman exec` over the admin credential.
use crate::admin_session::{AdminSession, shell_quote, sudo_stream_command, sudo_stream_preamble};
use crate::config::Config;
use crate::deps::{SshManager, With};
use crate::errors::SkateError;
use crate::gateway_session::{ChannelEvent, ExecChannel, ExecTransport, PtySize};
use crate::node_client::NodeClient;
use crate::node_shell::{pump, read_stdin};
use crate::refresh::{Refresh, RefreshDeps};
use crate::skate::ConfigFileArgs;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::podman::{PodmanPodInfo, PodmanPodStatus};
use crate::state::state::ClusterState;
use anyhow::anyhow;
use async_trait::async_trait;
use clap::Args;
use std::io::IsTerminal;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const DEFAULT_CONTAINER_ANNOTATION: &str = "kubectl.kubernetes.io/default-container";

/// Printed once the remote terminal no longer echoes, so the password can be sent.
const READY_MARKER: &str = "SKATE-EXEC-READY";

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
        long_help = "Container to run the command in. Defaults to the pod's `kubectl.kubernetes.io/default-container` annotation, or else its first container."
    )]
    container: Option<String>,
    #[arg(long, short = 'i', long_help = "Pass stdin to the command.")]
    stdin: bool,
    #[arg(long, short = 't', long_help = "Run the command on a terminal.")]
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

/// The podman name of the container to run in, and its name in the pod spec.
fn select_container(
    pod: &PodmanPodInfo,
    requested: Option<&str>,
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
    if let Some(name) = pod.labels.get(DEFAULT_CONTAINER_ANNOTATION) {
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

/// What the node runs. On a terminal, echo is off while sudo reads the password, and the
/// client sends it only after `READY_MARKER`.
fn remote_command(podman: &str, tty: bool) -> String {
    if tty {
        format!(
            "stty -echo && echo {READY_MARKER} && {}",
            sudo_stream_command(&format!("stty echo\n{podman}"))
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
        let scope = InfoScope {
            kinds: Some(vec![]),
            pods: true,
            host: false,
            pod_names: None,
        };
        let state = Refresh::<D>::refreshed_state(&cluster.name, &conns, &config, &scope).await?;

        let (pod, node_name) = resolve_pod(&state, target, &ns)?;
        let (container, _) =
            select_container(&pod, args.container.as_deref(), &mut |w| eprintln!("{w}"))?;
        let node = cluster
            .nodes
            .iter()
            .find(|n| n.name == node_name)
            .ok_or_else(|| anyhow!("node {node_name} is not in the cluster config"))?;
        let conn = ssh_mgr.node_connect_admin(cluster, node).await?;

        let local_tty = std::io::stdin().is_terminal();
        if args.tty && !local_tty {
            eprintln!("Unable to use a TTY - input is not a terminal");
        }
        let tty = args.tty.then(|| Terminal {
            term: std::env::var("TERM").unwrap_or("xterm".to_string()),
            size: terminal_size().unwrap_or(PtySize { cols: 80, rows: 24 }),
        });
        let plan = Plan {
            node_name,
            container,
            command: args.command,
            stdin: args.stdin,
            tty,
        };
        let stdin = if args.stdin {
            read_stdin(true)
        } else {
            mpsc::channel(1).1
        };
        let session = AdminSession::for_cli();
        let admin = session.cluster(&cluster.name);
        let password = admin
            .checked_password(&ClientTransport(conn.as_ref()), &plan.node_name)
            .await?;

        let _raw = match (&plan.tty, local_tty) {
            (Some(_), true) => Some(RawMode::enable()?),
            _ => None,
        };
        let resize = plan.tty.as_ref().map(|_| watch_resize());
        let code = run(
            conn.as_ref(),
            &plan,
            &password,
            stdin,
            resize,
            &mut tokio::io::stdout(),
            &mut tokio::io::stderr(),
        )
        .await;
        drop(_raw);
        match code? {
            Some(0) => Ok(()),
            Some(code) => std::process::exit(code as i32),
            None => Err(anyhow!("remote command ended without an exit status").into()),
        }
    }
}

/// Runs `plan` on `conn`, the admin connection to its node. Returns the remote exit
/// status, if the node sent one.
async fn run(
    conn: &dyn NodeClient,
    plan: &Plan,
    password: &str,
    stdin: mpsc::Receiver<Vec<u8>>,
    resize: Option<mpsc::Receiver<PtySize>>,
    out: &mut (impl AsyncWrite + Unpin + Send),
    err: &mut (impl AsyncWrite + Unpin + Send),
) -> Result<Option<u32>, SkateError> {
    let podman = podman_exec_command(
        &plan.container,
        &plan.command,
        plan.stdin,
        plan.tty.is_some(),
    );
    let command = remote_command(&podman, plan.tty.is_some());
    let mut ch = match &plan.tty {
        Some(t) => conn.exec_pty_channel(&command, &t.term, t.size).await?,
        None => conn.exec_channel(&command).await?,
    };
    if plan.tty.is_some() {
        let rest = wait_ready(ch.as_mut(), err).await?;
        out.write_all(&rest).await?;
        out.flush().await?;
    }
    ch.write_stdin(&sudo_stream_preamble(password))
        .await
        .map_err(|e| anyhow!("{}: {e}", plan.node_name))?;
    Ok(pump(ch.as_mut(), stdin, resize, out, err).await?)
}

/// Reads output until `READY_MARKER`, and returns what came after it.
async fn wait_ready(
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
            }
            ChannelEvent::Stderr(data) => err.write_all(&data).await?,
            ChannelEvent::Exit(code) => exit = Some(code),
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

/// The local terminal in raw mode, restored on drop.
struct RawMode(libc::termios);

impl RawMode {
    fn enable() -> std::io::Result<Self> {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let saved = t;
        unsafe { libc::cfmakeraw(&mut t) };
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(RawMode(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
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

    fn multi(labels: &[(&str, &str)]) -> PodmanPodInfo {
        let mut p = pod("web", "default", PodmanPodStatus::Running, &[]);
        p.containers
            .as_mut()
            .unwrap()
            .push(container("web.default-sidecar"));
        for (k, v) in labels {
            p.labels.insert(k.to_string(), v.to_string());
        }
        p
    }

    #[test]
    fn the_first_container_is_the_default() {
        let mut warnings = vec![];
        let c = select_container(&multi(&[]), None, &mut |w| warnings.push(w)).unwrap();
        assert_eq!(c, ("web.default-app".to_string(), "app".to_string()));
        assert_eq!(
            warnings,
            vec!["Defaulted container \"app\" out of: app, sidecar"]
        );

        let mut warnings = vec![];
        let single = pod("web", "default", PodmanPodStatus::Running, &[]);
        select_container(&single, None, &mut |w| warnings.push(w)).unwrap();
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_annotation_and_the_flag_choose_the_container() {
        let annotated = multi(&[(DEFAULT_CONTAINER_ANNOTATION, "sidecar")]);
        let c = select_container(&annotated, None, &mut |_| {}).unwrap();
        assert_eq!(c.1, "sidecar");
        let c = select_container(&annotated, Some("app"), &mut |_| {}).unwrap();
        assert_eq!(c.1, "app");

        let mut warnings = vec![];
        let stale = multi(&[(DEFAULT_CONTAINER_ANNOTATION, "gone")]);
        let c = select_container(&stale, None, &mut |w| warnings.push(w)).unwrap();
        assert_eq!(c.1, "app");
        assert!(warnings[0].contains("default container gone not found"));
    }

    #[test]
    fn an_unknown_container_is_an_error() {
        let err = select_container(&multi(&[]), Some("db"), &mut |_| {}).unwrap_err();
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
        assert!(line.starts_with("stty -echo && echo SKATE-EXEC-READY && sudo -k -S -p '' sh -c "));
        let quoted = line.split_once("sh -c ").unwrap().1;
        let script = sh_argv(&format!("set -- {quoted}")).remove(0);
        assert!(
            script.ends_with("\nstty echo\nexec podman exec -t c echo 'it'\\''s \"x\"'"),
            "{script}"
        );
        assert!(script.starts_with("IFS= read -r l"));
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

        assert_eq!(code, Some(3));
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

        assert_eq!(code, Some(0));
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
}
