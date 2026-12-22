//! Convergence tests for `admin setup` against a temp dir root and a fake node that
//! keeps package, unit, user and podman state.

use super::host::{Host, Outcome, StepResult};
use super::setup::{SetupOptions, setup};
use crate::config::{Cluster, Node};
use crate::exec::ShellExec;
use crate::node_spec::NodeSpec;
use crate::skate::{Distribution, Platform};
use crate::test_helpers::tempdir::TempDir;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    calls: Vec<String>,
    packages: BTreeSet<String>,
    enabled: BTreeSet<String>,
    active: BTreeSet<String>,
    images: BTreeSet<String>,
    backend: String,
    pod_namespaces: Vec<String>,
    secret_names: Vec<String>,
    selinux: String,
    /// Each unit that `systemctl start` or `restart` ran, in order.
    runs: Vec<String>,
}

/// A `ShellExec` standing in for the node's package manager, systemd, podman and
/// account tools. `useradd` appends to the root's `etc/passwd`.
#[derive(Clone)]
struct FakeNode {
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

impl FakeNode {
    fn new(root: &Path, state: State) -> Self {
        FakeNode {
            root: root.to_path_buf(),
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    fn run(&self, cmd: &str, args: &[&str]) -> Result<String, String> {
        let mut s = self.state.lock().unwrap();
        s.calls.push([vec![cmd], args.to_vec()].concat().join(" "));
        let has = |set: &BTreeSet<String>, v: &str| set.contains(v);
        match (cmd, args) {
            ("dpkg-query", [_, _, p]) if has(&s.packages, p) => Ok("install ok installed".into()),
            ("rpm", ["-q", p]) if has(&s.packages, p) => Ok(format!("{p}-1.0")),
            ("apt-get", ["update"]) => Ok("".into()),
            (
                "env",
                [
                    "DEBIAN_FRONTEND=noninteractive",
                    "apt-get",
                    "install",
                    "-y",
                    pkgs @ ..,
                ],
            )
            | ("dnf", ["-y", "install", pkgs @ ..]) => {
                s.packages.extend(pkgs.iter().map(|p| p.to_string()));
                Ok("".into())
            }
            (
                "env",
                [
                    "DEBIAN_FRONTEND=noninteractive",
                    "apt-get",
                    "purge",
                    "-y",
                    p,
                ],
            ) => {
                s.packages.remove(*p);
                Ok("".into())
            }
            ("podman", _) if !has(&s.packages, "podman") => Err("podman: not found".into()),
            ("podman", ["--version"]) => Ok("podman version 5.2.1".into()),
            ("podman", ["info", ..]) => Ok(s.backend.clone()),
            ("podman", ["pod", "ps", ..]) => Ok(serde_json::to_string(
                &s.pod_namespaces
                    .iter()
                    .map(|name| {
                        serde_json::json!({
                            "Labels": {"skate.io/namespace": name}
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap()),
            ("podman", ["secret", "ls", ..]) => Ok(s.secret_names.join("\n")),
            ("podman", ["system", "reset", "-f"]) => {
                s.backend = "netavark".into();
                Ok("".into())
            }
            ("podman", ["image", "exists", i]) if has(&s.images, i) => Ok("".into()),
            ("podman", ["pull", i]) => {
                s.images.insert(i.to_string());
                Ok("".into())
            }
            ("groupadd", [.., name]) => {
                let group = self.root.join("etc/group");
                let mut c = fs::read_to_string(&group).unwrap();
                c.push_str(&format!("{name}:x:{}:\n", gid()));
                fs::write(group, c).unwrap();
                Ok("".into())
            }
            ("useradd", args) => {
                let name = args.last().unwrap();
                let flag = |f: &str| args.windows(2).find(|w| w[0] == f).map(|w| w[1]);
                let home = flag("--home-dir").unwrap_or("/");
                let shell = flag("--shell").unwrap_or("/usr/sbin/nologin");
                let passwd = self.root.join("etc/passwd");
                let mut c = fs::read_to_string(&passwd).unwrap();
                c.push_str(&format!("{name}:x:{}:{}::{home}:{shell}\n", uid(), gid()));
                fs::write(passwd, c).unwrap();
                Ok("".into())
            }
            ("systemctl", ["is-enabled", u]) if has(&s.enabled, u) => Ok("enabled".into()),
            ("systemctl", ["is-active", u]) if has(&s.active, u) => Ok("active".into()),
            ("systemctl", ["enable", u]) => {
                s.enabled.insert(u.to_string());
                Ok("".into())
            }
            ("systemctl", ["start" | "restart", u]) => {
                // a oneshot without RemainAfterExit is inactive once it has run
                if *u != "skate-routes.service" {
                    s.active.insert(u.to_string());
                }
                s.runs.push(u.to_string());
                Ok("".into())
            }
            ("systemctl", ["disable", "--now", u]) => {
                s.enabled.remove(*u);
                s.active.remove(*u);
                Ok("".into())
            }
            ("systemctl", ["daemon-reload"]) => Ok("".into()),
            ("getenforce", []) => Ok(s.selinux.clone()),
            ("setenforce", ["0"]) => {
                s.selinux = "Permissive".into();
                Ok("".into())
            }
            ("aa-teardown", []) => Ok("".into()),
            _ => Err(format!("exit status 1: {cmd} {}", args.join(" "))),
        }
    }
}

impl ShellExec for FakeNode {
    fn exec(
        &self,
        command: &str,
        args: &[&str],
        _: Option<String>,
    ) -> Result<String, Box<dyn Error>> {
        self.run(command, args).map_err(Into::into)
    }
    fn exec_stdout(
        &self,
        command: &str,
        args: &[&str],
        _: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        self.run(command, args).map(|_| ()).map_err(Into::into)
    }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}
fn gid() -> u32 {
    unsafe { libc::getegid() }
}

const EXISTING_SUBUID: &str = "ubuntu:100000:65536\n";

/// A root with the base files a fresh node has. `root` and `adm` map to the test's own
/// uid and gid so ownership can be set without privileges.
fn fresh_root(distribution: &Distribution) -> TempDir {
    let dir = TempDir::new();
    let w = |p: &str, c: &str| {
        let p = dir.path().join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, c).unwrap();
    };
    w(
        "etc/passwd",
        &format!("root:x:{}:{}::/root:/bin/sh\n", uid(), gid()),
    );
    w(
        "etc/group",
        &format!("root:x:{}:\nadm:x:{}:\n", gid(), gid()),
    );
    w("etc/subuid", EXISTING_SUBUID);
    w("etc/subgid", EXISTING_SUBUID);
    w(
        "etc/containers/registries.conf",
        "# registries\n#short-name-mode = \"enforcing\"\n",
    );
    if *distribution == Distribution::Fedora {
        w(
            "etc/selinux/config",
            "SELINUXTYPE=targeted\nSELINUX=enforcing\n",
        );
    }
    dir
}

fn fresh_state(distribution: &Distribution) -> State {
    let mut s = State {
        backend: "cni".into(),
        ..Default::default()
    };
    match distribution {
        Distribution::Fedora => {
            s.selinux = "Enforcing".into();
            s.enabled.insert("firewalld.service".into());
            s.active.insert("firewalld.service".into());
        }
        _ => {
            s.packages.insert("apparmor".into());
            s.enabled.insert("apparmor.service".into());
            s.active.insert("apparmor.service".into());
        }
    }
    s
}

fn spec(distribution: Distribution) -> NodeSpec {
    let node = Node {
        name: "node-1".into(),
        host: "10.0.0.1".into(),
        peer_host: "10.0.0.1".into(),
        subnet_cidr: "20.1.0.0/16".into(),
        ..Default::default()
    };
    let cluster = Cluster {
        name: "c".into(),
        admin_user: None,
        admin_key: None,
        default_user: None,
        default_key: None,
        deploy_keys: vec![],
        ingress: Default::default(),
        pinned_id_region: None,
        nodes: vec![
            node.clone(),
            Node {
                name: "node-2".into(),
                host: "10.0.0.2".into(),
                peer_host: "10.0.0.2".into(),
                subnet_cidr: "20.2.0.0/16".into(),
                ..Default::default()
            },
        ],
    };
    NodeSpec::generate(
        &cluster,
        &node,
        &Platform {
            arch: "x86_64".into(),
            distribution,
        },
    )
    .unwrap()
}

async fn run(
    root: &Path,
    node: &FakeNode,
    spec: &NodeSpec,
    dry_run: bool,
) -> anyhow::Result<Vec<StepResult>> {
    let mut host = Host::new(root, node, dry_run).quiet();
    let opts = SetupOptions {
        db_path: root.join("var/lib/skate/db.sqlite"),
    };
    setup(&mut host, spec, &opts).await?;
    Ok(host.results().to_vec())
}

/// Every file and directory under `root` with its mode and content.
fn tree(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let meta = fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(root).unwrap().to_path_buf();
            if meta.is_dir() {
                stack.push(p);
                out.insert(rel, (meta.mode(), vec![]));
            } else {
                out.insert(rel, (meta.mode(), fs::read(&p).unwrap()));
            }
        }
    }
    out
}

fn read_only(call: &str) -> bool {
    [
        "dpkg-query ",
        "rpm -q ",
        "systemctl is-enabled ",
        "systemctl is-active ",
        "podman --version",
        "podman info ",
        "podman pod ps ",
        "podman secret ls ",
        "podman image exists ",
        "getenforce",
    ]
    .iter()
    .any(|p| call.starts_with(p))
}

fn with(results: &[StepResult], outcome: Outcome) -> Vec<&StepResult> {
    results.iter().filter(|r| r.outcome == outcome).collect()
}

async fn converge_twice(distribution: Distribution) -> (TempDir, FakeNode) {
    let root = fresh_root(&distribution);
    let node = FakeNode::new(root.path(), fresh_state(&distribution));
    let spec = spec(distribution);

    let first = run(root.path(), &node, &spec, false).await.unwrap();
    assert!(!with(&first, Outcome::Changed).is_empty());
    assert!(
        with(&first, Outcome::Warning).is_empty(),
        "{:?}",
        with(&first, Outcome::Warning)
    );
    assert!(
        node.calls()
            .iter()
            .any(|c| c.starts_with("systemctl start "))
    );

    node.clear_calls();
    let before = tree(root.path());
    let second = run(root.path(), &node, &spec, false).await.unwrap();
    let not_unchanged: Vec<_> = second
        .iter()
        .filter(|r| r.outcome != Outcome::Unchanged)
        .collect();
    assert!(
        not_unchanged.is_empty(),
        "second run changed: {:?}",
        not_unchanged
    );
    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert!(mutating.is_empty(), "second run ran {:?}", mutating);
    assert_eq!(tree(root.path()), before);
    (root, node)
}

#[tokio::test]
async fn setup_ubuntu_converges_then_second_run_changes_nothing() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let r = root.path();
    assert_eq!(
        fs::read_to_string(r.join("var/lib/skate/peer_host")).unwrap(),
        ""
    );
    assert_eq!(
        fs::read_to_string(r.join("var/lib/skate/node_address")).unwrap(),
        "10.0.0.1"
    );

    let subuid = fs::read_to_string(r.join("etc/subuid")).unwrap();
    assert_eq!(
        subuid,
        format!("{EXISTING_SUBUID}containers:165536:1000000\n")
    );
    assert_eq!(fs::read_to_string(r.join("etc/subgid")).unwrap(), subuid);

    let policy = r.join("etc/skate/policy.yaml");
    assert_eq!(fs::metadata(&policy).unwrap().mode() & 0o7777, 0o644);
    assert_eq!(
        fs::metadata(r.join("etc/skate")).unwrap().mode() & 0o7777,
        0o755
    );
    crate::admission::load_node_policy(&policy).unwrap();

    for f in [
        "etc/containers/containers.conf",
        "etc/containers/networks/skate.json",
        "etc/containers/oci/hooks.d/skatelet-poststart.json",
        "etc/containers/oci/hooks.d/skatelet-poststop.json",
        "etc/systemd/resolved.conf.d/skate.conf",
        "etc/dnsmasq.d/skate.conf",
        "etc/rsyslog.d/10-skate.conf",
        "etc/logrotate.d/skate",
        "etc/keepalived/keepalived.conf",
        "etc/systemd/system/skate-routes.service",
        "etc/systemd/system/skate-routes.timer",
        "etc/systemd/system/skate-gateway.socket",
        "etc/systemd/system/skate-gateway@.service",
        "etc/systemd/system/skate-ipvsmon.service",
        "etc/systemd/system/skate-ipvsmon.timer",
        "etc/systemd/system/skate-dns.service",
        "home/skate-deploy/.ssh/authorized_keys",
        "var/log/skate.log",
        "var/lib/skate/ingress/letsencrypt_storage",
        "var/lib/skate/dns",
        "var/lib/rsyslog",
    ] {
        assert!(r.join(f).exists(), "{f} missing");
    }
    let registries =
        fs::read_to_string(r.join("etc/containers/registries.conf.d/99-skate.conf")).unwrap();
    // Ubuntu leaves short-name-mode alone
    assert_eq!(
        registries,
        "unqualified-search-registries = [\"docker.io\"]\n"
    );
    assert_eq!(
        fs::read_to_string(r.join("etc/containers/registries.conf")).unwrap(),
        "# registries\n#short-name-mode = \"enforcing\"\n"
    );

    let s = node.state.lock().unwrap();
    assert!(s.packages.contains("podman") && s.packages.contains("keepalived"));
    assert!(!s.packages.contains("apparmor"));
    assert!(!s.enabled.contains("apparmor.service"));
    for u in [
        "podman-restart.service",
        "keepalived.service",
        "skate-routes.timer",
        "skate-gateway.socket",
        "skate-ipvsmon.timer",
        "skate-dns.service",
    ] {
        assert!(s.enabled.contains(u) && s.active.contains(u), "{u}");
    }
    // a oneshot: enabled for boot, and run once by setup to add the routes now
    assert!(s.enabled.contains("skate-routes.service"));
    assert_eq!(
        s.runs
            .iter()
            .filter(|u| *u == "skate-routes.service")
            .count(),
        1
    );
    assert!(!s.enabled.contains("skate-ipvsmon.service"));
    assert!(!s.enabled.contains("skate-gateway@.service"));
    assert!(!s.active.contains("skate-gateway@.service"));
    assert_eq!(s.backend, "netavark");
    assert!(s.images.iter().any(|i| i.contains("coredns")));
    let passwd = fs::read_to_string(r.join("etc/passwd")).unwrap();
    assert!(passwd.contains("\ncontainers:") && passwd.contains("\nsyslog:"));
    assert!(passwd.contains("\nskate-deploy:x:"));
    assert!(passwd.contains(":/home/skate-deploy:/bin/sh\n"));
    let group = fs::read_to_string(r.join("etc/group")).unwrap();
    assert!(group.contains("\nskate-deploy:x:"));
    assert_eq!(
        fs::metadata(r.join("home/skate-deploy/.ssh"))
            .unwrap()
            .mode()
            & 0o7777,
        0o750
    );
    assert_eq!(
        fs::metadata(r.join("home/skate-deploy/.ssh/authorized_keys"))
            .unwrap()
            .mode()
            & 0o7777,
        0o640
    );
    let deploy_gid = group
        .lines()
        .find(|line| line.starts_with("skate-deploy:"))
        .unwrap()
        .split(':')
        .nth(2)
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let root_uid = fs::read_to_string(r.join("etc/passwd"))
        .unwrap()
        .lines()
        .find(|line| line.starts_with("root:"))
        .unwrap()
        .split(':')
        .nth(2)
        .unwrap()
        .parse::<u32>()
        .unwrap();
    for path in [
        r.join("home/skate-deploy/.ssh"),
        r.join("home/skate-deploy/.ssh/authorized_keys"),
    ] {
        let meta = fs::metadata(path).unwrap();
        assert_eq!(meta.uid(), root_uid);
        assert_eq!(meta.gid(), deploy_gid);
    }
}

#[tokio::test]
async fn setup_fedora_converges_then_second_run_changes_nothing() {
    let (root, node) = converge_twice(Distribution::Fedora).await;
    let r = root.path();
    assert_eq!(
        fs::read_to_string(r.join("etc/selinux/config")).unwrap(),
        "SELINUXTYPE=targeted\nSELINUX=permissive\n"
    );
    let registries =
        fs::read_to_string(r.join("etc/containers/registries.conf.d/99-skate.conf")).unwrap();
    assert_eq!(
        registries,
        "unqualified-search-registries = [\"docker.io\"]\nshort-name-mode = \"permissive\"\n"
    );
    let s = node.state.lock().unwrap();
    assert_eq!(s.selinux, "Permissive");
    assert!(!s.enabled.contains("firewalld.service") && !s.active.contains("firewalld.service"));
}

#[tokio::test]
async fn setup_peers_are_stored_once() {
    let (root, _node) = converge_twice(Distribution::Ubuntu).await;
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(root.path().join("var/lib/skate/db.sqlite")),
    )
    .await
    .unwrap();
    let peers = crate::skatelet::database::peer::list_peers(&db)
        .await
        .unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(
        (
            peers[0].node_name.as_str(),
            peers[0].host.as_str(),
            peers[0].subnet_cidr.as_str()
        ),
        ("node-2", "10.0.0.2", "20.2.0.0/16")
    );
}

#[tokio::test]
async fn setup_persists_dual_nic_peer_host_idempotently() {
    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let mut spec = spec(Distribution::Ubuntu);
    spec.host = "192.168.64.42".into();
    spec.peer_host = "192.168.104.1".into();

    run(root.path(), &node, &spec, false).await.unwrap();
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/skate/peer_host")).unwrap(),
        "192.168.104.1"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/skate/node_address")).unwrap(),
        "192.168.104.1"
    );

    node.clear_calls();
    let before = tree(root.path());
    let second = run(root.path(), &node, &spec, false).await.unwrap();
    assert!(second.iter().all(|r| r.outcome == Outcome::Unchanged));
    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert!(mutating.is_empty(), "second run ran {:?}", mutating);
    assert_eq!(tree(root.path()), before);
}

#[tokio::test]
async fn setup_dry_run_on_fresh_node_plans_and_touches_nothing() {
    for distribution in [Distribution::Ubuntu, Distribution::Fedora] {
        let root = fresh_root(&distribution);
        let node = FakeNode::new(root.path(), fresh_state(&distribution));
        let before = tree(root.path());

        let results = run(root.path(), &node, &spec(distribution), true)
            .await
            .unwrap();

        assert_eq!(tree(root.path()), before, "dry run modified the root");
        let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
        assert!(mutating.is_empty(), "dry run ran {:?}", mutating);
        assert!(with(&results, Outcome::Changed).is_empty());
        let planned: Vec<_> = with(&results, Outcome::Planned)
            .iter()
            .map(|r| format!("{}: {}", r.step, r.detail))
            .collect();
        for expect in [
            "packages: install podman keepalived zstd nftables",
            "node name: write /var/lib/skate/node_name (missing)",
            "peers: set peers: node-2",
            "namespaces: verify and activate the Namespace inventory",
            "units: enable skate-routes.service",
        ] {
            assert!(
                planned.iter().any(|p| p == expect),
                "{expect} not in {planned:#?}"
            );
        }
    }
}

#[tokio::test]
async fn setup_dry_run_after_converging_plans_nothing() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    node.clear_calls();
    let results = run(root.path(), &node, &spec(Distribution::Ubuntu), true)
        .await
        .unwrap();
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Unchanged),
        "{results:?}"
    );
}

#[tokio::test]
async fn setup_config_change_restarts_only_the_affected_service() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    node.clear_calls();
    let mut spec = spec(Distribution::Ubuntu);
    spec.keepalived_conf.push_str("# changed\n");

    let results = run(root.path(), &node, &spec, false).await.unwrap();

    let changed: Vec<_> = with(&results, Outcome::Changed)
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert_eq!(
        changed,
        vec![
            "write /etc/keepalived/keepalived.conf (content)".to_string(),
            "restart keepalived.service".to_string()
        ]
    );
    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert_eq!(mutating, vec!["systemctl restart keepalived.service"]);
}

#[tokio::test]
async fn setup_peer_change_runs_the_routes_oneshot_again() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    node.clear_calls();
    let mut spec = spec(Distribution::Ubuntu);
    spec.peers.push(crate::node_spec::Peer {
        node_name: "node-3".into(),
        host: "10.0.0.3".into(),
        subnet_cidr: "20.3.0.0/16".into(),
    });

    let results = run(root.path(), &node, &spec, false).await.unwrap();

    let changed: Vec<_> = with(&results, Outcome::Changed)
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert_eq!(
        changed,
        vec![
            "set peers: node-2, node-3".to_string(),
            "run skate-routes.service".to_string()
        ]
    );
    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert_eq!(mutating, vec!["systemctl restart skate-routes.service"]);
}

#[tokio::test]
async fn setup_upgrade_from_remain_after_exit_unit_runs_routes_and_starts_timer() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    // a node set up before the timer: the old unit file, and no timer
    let units = root.path().join("etc/systemd/system");
    fs::write(
        units.join("skate-routes.service"),
        "[Service]\nType=oneshot\nRemainAfterExit=yes\n",
    )
    .unwrap();
    fs::remove_file(units.join("skate-routes.timer")).unwrap();
    {
        let mut s = node.state.lock().unwrap();
        s.enabled.remove("skate-routes.timer");
        s.active.remove("skate-routes.timer");
    }
    node.clear_calls();

    run(root.path(), &node, &spec(Distribution::Ubuntu), false)
        .await
        .unwrap();

    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert_eq!(
        mutating,
        vec![
            "systemctl daemon-reload",
            "systemctl restart skate-routes.service",
            "systemctl enable skate-routes.timer",
            "systemctl start skate-routes.timer",
        ]
    );
    let s = node.state.lock().unwrap();
    assert!(s.enabled.contains("skate-routes.timer") && s.active.contains("skate-routes.timer"));
}

#[tokio::test]
async fn setup_removes_old_ingress_ranges() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let path = root.path().join("etc/skate/ingress.json");
    std::fs::write(&path, r#"{"defaultAllowSourceRanges":["0.0.0.0/0"]}"#).unwrap();
    let wanted = spec(Distribution::Ubuntu);
    run(root.path(), &node, &wanted, false).await.unwrap();
    assert_eq!(
        crate::ingress_access::IngressAccess::load(&path).unwrap(),
        wanted.ingress
    );
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("defaultAllowSourceRanges")
    );
}

#[tokio::test]
async fn setup_adopts_installed_custom_grants_and_preserves_them_on_peer_update() {
    let root = fresh_root(&Distribution::Ubuntu);
    let mut existing = fresh_state(&Distribution::Ubuntu);
    existing.packages.insert("podman".into());
    existing.backend = "netavark".into();
    existing.pod_namespaces = vec!["runtime-only".into()];
    existing.secret_names = vec!["account.secret-only".into(), "unqualified".into()];
    let node = FakeNode::new(root.path(), existing);
    let path = root.path().join("etc/skate/policy.yaml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut legacy = include_str!("../../resources/default-policy.yaml").to_string();
    legacy.push_str("  hp-test:\n    hostPath:\n      - prefix: /var/lib/skate-test\n");
    fs::write(&path, legacy).unwrap();

    let mut spec = spec(Distribution::Ubuntu);
    run(root.path(), &node, &spec, false).await.unwrap();
    let db = super::setup::open_db(&root.path().join("var/lib/skate/db.sqlite"))
        .await
        .unwrap();
    for name in ["default", "skate", "runtime-only", "secret-only"] {
        assert!(
            crate::skatelet::database::resource::get_resource(
                &db,
                &crate::skatelet::database::resource::ResourceType::Namespace,
                name,
                ""
            )
            .await
            .unwrap()
            .is_some(),
            "{name}"
        );
    }
    db.close().await;
    node.clear_calls();
    spec.peers.clear();
    run(root.path(), &node, &spec, false).await.unwrap();

    assert!(
        !node
            .calls()
            .iter()
            .any(|call| call.starts_with("podman pod ps") || call.starts_with("podman secret ls"))
    );
    let installed = fs::read_to_string(path).unwrap();
    let parsed = crate::admission::Policy::parse(&installed, "test").unwrap();
    assert_eq!(
        parsed.namespaces["hp-test"].host_path[0].prefix,
        "/var/lib/skate-test"
    );
}

/// A verified cluster inventory as `skate create node` sends it to a joining node.
fn join_inventory() -> Vec<crate::object_list_item::ObjectListItem> {
    [
        ("skate", None),
        ("default", None),
        ("empty", None),
        ("monitoring", Some("hostPID: true")),
    ]
    .into_iter()
    .map(|(name, grants)| {
        let mut ns = k8s_openapi::api::core::v1::Namespace::default();
        ns.metadata.name = Some(name.into());
        ns.metadata.generation = Some(2);
        if let Some(grants) = grants {
            ns.metadata.annotations =
                Some([(crate::namespaces::GRANTS.into(), grants.into())].into());
        }
        crate::object_list_item::ObjectListItem {
            resource_type: crate::skatelet::database::resource::ResourceType::Namespace,
            name: crate::util::NamespacedName::new(name, ""),
            generation: 2,
            manifest_hash: crate::namespaces::revision(&ns),
            manifest: Some(serde_yaml::to_value(ns).unwrap()),
            ..Default::default()
        }
    })
    .collect()
}

#[tokio::test]
async fn setup_join_installs_full_namespace_inventory_and_rejects_replacement() {
    use crate::skatelet::database::resource::{ResourceType, list_resources_by_type};

    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let mut wanted = spec(Distribution::Ubuntu);
    wanted.namespace_inventory = Some(join_inventory());

    run(root.path(), &node, &wanted, false).await.unwrap();
    let policy = root.path().join("etc/skate/policy.yaml");
    let installed = crate::admission::load_node_policy(&policy).unwrap();
    assert!(installed.namespaces["monitoring"].host_pid);
    let db = super::setup::open_db(&root.path().join("var/lib/skate/db.sqlite"))
        .await
        .unwrap();
    let resources = list_resources_by_type(&db, &ResourceType::Namespace)
        .await
        .unwrap();
    assert!(resources.iter().any(|r| r.name == "empty"));
    db.close().await;

    wanted
        .namespace_inventory
        .as_mut()
        .unwrap()
        .retain(|record| record.name.name != "monitoring");
    let error = run(root.path(), &node, &wanted, false).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("local namespace inventory differs")
    );
    assert!(
        crate::admission::load_node_policy(&policy)
            .unwrap()
            .namespaces["monitoring"]
            .host_pid
    );
}

#[tokio::test]
async fn setup_repairs_drifted_file_mode() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let policy = root.path().join("etc/skate/policy.yaml");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o666)).unwrap();
    node.clear_calls();

    let results = run(root.path(), &node, &spec(Distribution::Ubuntu), false)
        .await
        .unwrap();

    assert_eq!(fs::metadata(&policy).unwrap().mode() & 0o7777, 0o644);
    let changed: Vec<_> = with(&results, Outcome::Changed)
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert_eq!(
        changed,
        vec!["activated effective admission policy".to_string()]
    );
}

#[tokio::test]
async fn setup_invalid_spec_changes_nothing() {
    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let before = tree(root.path());
    let mut spec = spec(Distribution::Ubuntu);
    spec.skate_dirs.push("../../etc".into());

    let err = run(root.path(), &node, &spec, false).await.unwrap_err();

    assert!(format!("{err:#}").contains("skate_dirs"), "{err:#}");
    assert!(node.calls().is_empty());
    assert_eq!(tree(root.path()), before);
}

#[tokio::test]
async fn setup_old_podman_fails() {
    let root = fresh_root(&Distribution::Ubuntu);
    let mut state = fresh_state(&Distribution::Ubuntu);
    state.packages.insert("podman".into());
    let node = FakeNode::new(root.path(), state);
    let mut spec = spec(Distribution::Ubuntu);
    spec.packages.podman_version = ">=9.0.0".into();
    let err = run(root.path(), &node, &spec, false).await.unwrap_err();
    assert!(err.to_string().contains("below the minimum"), "{err:#}");
}

#[tokio::test]
async fn setup_deploy_keys_converges_and_removes_revoked_keys() {
    use crate::node_spec::DeployKey;

    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let mut spec = spec(Distribution::Ubuntu);
    spec.deploy.keys = vec![
        DeployKey {
            id: "ci".into(),
            public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA ci@host".into(),
        },
        DeployKey {
            id: "laptop".into(),
            public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAB laptop@host".into(),
        },
    ];

    run(root.path(), &node, &spec, false).await.unwrap();

    let ssh_dir = root.path().join("home/skate-deploy/.ssh");
    let auth_keys = ssh_dir.join("authorized_keys");
    assert_eq!(fs::metadata(&ssh_dir).unwrap().mode() & 0o7777, 0o750);
    assert_eq!(fs::metadata(&auth_keys).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(
        fs::read_to_string(&auth_keys).unwrap(),
        concat!(
            "restrict,command=\"/usr/local/bin/skatelet gateway-client --id ci\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA ci@host\n",
            "restrict,command=\"/usr/local/bin/skatelet gateway-client --id laptop\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAB laptop@host\n",
        )
    );

    // Second run with the same keys is unchanged.
    node.clear_calls();
    let second = run(root.path(), &node, &spec, false).await.unwrap();
    assert!(second.iter().all(|r| r.outcome == Outcome::Unchanged));

    // Removing a key from the spec removes it from authorized_keys.
    spec.deploy.keys.retain(|k| k.id != "ci");
    let third = run(root.path(), &node, &spec, false).await.unwrap();
    let changed: Vec<_> = with(&third, Outcome::Changed)
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert_eq!(
        changed,
        vec!["write /home/skate-deploy/.ssh/authorized_keys (content)".to_string()]
    );
    assert_eq!(
        fs::read_to_string(&auth_keys).unwrap(),
        "restrict,command=\"/usr/local/bin/skatelet gateway-client --id laptop\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAB laptop@host\n"
    );

    // Removing all keys leaves an empty file.
    spec.deploy.keys.clear();
    run(root.path(), &node, &spec, false).await.unwrap();
    assert_eq!(fs::read_to_string(&auth_keys).unwrap(), "");
}

fn pinned_spec() -> NodeSpec {
    let mut spec = spec(Distribution::Ubuntu);
    spec.pinned_id_region = Some(crate::storage::PinnedRegion {
        base: 102_400_000,
        size: 1_048_576,
    });
    spec
}

#[tokio::test]
async fn setup_appends_the_pinned_region_before_the_containers_range() {
    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let spec = pinned_spec();
    run(root.path(), &node, &spec, false).await.unwrap();
    let subuid = fs::read_to_string(root.path().join("etc/subuid")).unwrap();
    assert_eq!(
        subuid,
        format!("{EXISTING_SUBUID}skate-pinned:102400000:1048576\ncontainers:103448576:1000000\n")
    );
    assert_eq!(
        fs::read_to_string(root.path().join("etc/subgid")).unwrap(),
        subuid
    );
}

#[tokio::test]
async fn setup_leaves_an_existing_pinned_region_alone() {
    let root = fresh_root(&Distribution::Ubuntu);
    let existing =
        format!("{EXISTING_SUBUID}containers:165536:1000000\nskate-pinned:102400000:1048576\n");
    for f in ["etc/subuid", "etc/subgid"] {
        fs::write(root.path().join(f), &existing).unwrap();
    }
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let results = run(root.path(), &node, &pinned_spec(), false)
        .await
        .unwrap();
    assert!(
        with(&results, Outcome::Changed)
            .iter()
            .all(|r| !r.detail.contains("/etc/sub")),
        "{:?}",
        with(&results, Outcome::Changed)
    );
    assert_eq!(
        fs::read_to_string(root.path().join("etc/subuid")).unwrap(),
        existing
    );
}

#[tokio::test]
async fn setup_refuses_an_overlapping_entry_and_changes_nothing() {
    let root = fresh_root(&Distribution::Ubuntu);
    fs::write(
        root.path().join("etc/subgid"),
        format!("{EXISTING_SUBUID}backup:102500000:65536\n"),
    )
    .unwrap();
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let before = tree(root.path());

    let err = run(root.path(), &node, &pinned_spec(), false)
        .await
        .unwrap_err();

    let msg = format!("{err:#}");
    assert!(msg.contains("/etc/subgid"), "{msg}");
    assert!(msg.contains("backup:102500000:65536"), "{msg}");
    assert!(node.calls().is_empty(), "{:?}", node.calls());
    assert_eq!(tree(root.path()), before);
}

#[tokio::test]
async fn setup_moves_legacy_ipvsmon_units_to_the_shared_sync() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let r = root.path();
    let units = r.join("etc/systemd/system");
    let unit = |svc: &str, exec: &str| {
        fs::write(
            units.join(format!("skate-ipvsmon-{svc}.service")),
            format!("[Service]\nExecStart={exec}\n"),
        )
        .unwrap();
        fs::write(
            units.join(format!("skate-ipvsmon-{svc}.timer")),
            "[Timer]\n",
        )
        .unwrap();
    };
    unit(
        "web.default",
        "/usr/local/bin/skatelet ipvs sync web.default 10.30.0.5",
    );
    unit(
        "odd.default",
        "/usr/local/bin/skatelet ipvs sync odd.default nope",
    );

    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(r.join("var/lib/skate/db.sqlite")),
    )
    .await
    .unwrap();
    use crate::skatelet::database::resource::{
        Resource, ResourceType, get_resource, upsert_resource,
    };
    upsert_resource(
        &db,
        &Resource {
            name: "web".into(),
            namespace: "default".into(),
            resource_type: ResourceType::Service,
            manifest: serde_json::json!({"kind": "Service", "spec": {"ports": [{"port": 80}]}}),
            hash: "h1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    node.clear_calls();
    let results = run(r, &node, &spec(Distribution::Ubuntu), false)
        .await
        .unwrap();

    for f in [
        "skate-ipvsmon-web.default.service",
        "skate-ipvsmon-web.default.timer",
        "skate-ipvsmon-odd.default.service",
        "skate-ipvsmon-odd.default.timer",
    ] {
        assert!(!units.join(f).exists(), "{f} left behind");
    }
    assert!(units.join("skate-ipvsmon.service").exists());
    assert!(units.join("skate-ipvsmon.timer").exists());

    let web = get_resource(&db, &ResourceType::Service, "web", "default")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(web.manifest["spec"]["clusterIP"], "10.30.0.5");
    assert_eq!(web.hash, "h1");

    let warnings = with(&results, Outcome::Warning);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].detail.contains("odd.default"), "{warnings:?}");
    let calls = node.calls();
    assert!(calls.contains(&"systemctl disable --now skate-ipvsmon-web.default.timer".into()));
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("skate-ipvsmon.service") && c.contains("disable"))
    );

    // nothing left to move: the next run changes nothing
    let again = run(r, &node, &spec(Distribution::Ubuntu), false)
        .await
        .unwrap();
    assert!(
        again.iter().all(|r| r.outcome == Outcome::Unchanged),
        "{again:?}"
    );
}

#[tokio::test]
async fn ingress_metrics_wait_for_first_install_and_reject_an_old_image() {
    use crate::test_helpers::exec::RecordingExec;
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let mut wanted = spec(Distribution::Ubuntu);
    wanted.ingress = serde_json::from_str(
        r#"{"metrics":{"enabled":true,"allowSourceRanges":["127.0.0.1/32"]}}"#,
    )
    .unwrap();
    let opts = SetupOptions {
        db_path: root.path().join("var/lib/skate/db.sqlite"),
    };
    let mut host = Host::new(root.path(), &node, false).quiet();
    let conf = host.path("/var/lib/skate/ingress/nginx.conf");
    let policy = host.path(crate::ingress_access::PATH);
    let previous = std::fs::read(&policy).unwrap();
    std::fs::write(&conf, "events {}").unwrap();
    let old = RecordingExec::with_responses(&["old"]).fail_on("podman exec old");
    let err = super::setup_node(&mut host, &wanted, &opts, false, Box::new(old))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("ingress image 1.2.0"));
    assert_eq!(std::fs::read(&policy).unwrap(), previous);

    std::fs::remove_file(conf).unwrap();
    super::setup_node(
        &mut host,
        &wanted,
        &opts,
        false,
        Box::new(RecordingExec::default()),
    )
    .await
    .unwrap();
    let pending = host.path("/var/lib/skate/ingress/activation.pending");
    assert!(pending.exists());
    let exec = RecordingExec::with_responses(&["new", ""]);
    let db = super::setup::open_db(&opts.db_path).await.unwrap();
    let controller =
        crate::controllers::ingress::IngressController::under_root(db, Box::new(exec), root.path());
    controller.retry_pending().await.unwrap();
    assert!(!pending.exists());
    assert!(
        std::fs::read_to_string(host.path("/var/lib/skate/ingress/nginx.next"))
            .unwrap()
            .contains("listen 9145;")
    );
}

#[tokio::test]
async fn ingress_upgrade_requires_activation_but_peer_changes_can_defer_it() {
    use crate::skatelet::database::resource::{Resource, ResourceType, upsert_resource};
    use crate::test_helpers::exec::RecordingExec;
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    let wanted = spec(Distribution::Ubuntu);
    let opts = SetupOptions {
        db_path: root.path().join("var/lib/skate/db.sqlite"),
    };
    let db = super::setup::open_db(&opts.db_path).await.unwrap();
    let mut stored = Resource {
        name: "site".into(),
        namespace: "default".into(),
        resource_type: ResourceType::Ingress,
        manifest: serde_json::from_str(include_str!("../../../images/nginx-ingress/test/80.json"))
            .unwrap(),
        ..Default::default()
    };
    upsert_resource(&db, &stored).await.unwrap();
    let mut host = Host::new(root.path(), &node, false).quiet();
    let pending = root.path().join("var/lib/skate/ingress/activation.pending");
    let offline = || Box::new(RecordingExec::default());
    let err = super::setup_node(&mut host, &wanted, &opts, false, offline())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("node-1: ingress migration failed"));
    assert!(err.to_string().contains("may still be public"));
    super::setup_node(&mut host, &wanted, &opts, true, offline())
        .await
        .unwrap();
    assert!(pending.exists());
    assert!(
        host.results()
            .iter()
            .any(|r| r.outcome == Outcome::Warning && r.detail.contains("activation pending"))
    );
    for _ in 0..2 {
        let exec = RecordingExec::with_responses(&["container", ""]);
        super::setup_node(&mut host, &wanted, &opts, false, Box::new(exec.clone()))
            .await
            .unwrap();
        assert!(
            exec.calls()
                .last()
                .unwrap()
                .starts_with("podman exec -i container ")
        );
        assert!(!pending.exists());
    }
    stored.manifest["spec"]["rules"][0]["host"] = serde_json::json!("invalid host");
    upsert_resource(&db, &stored).await.unwrap();
    let err = super::setup_node(&mut host, &wanted, &opts, false, offline())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid ingress host"));
    super::setup_node(&mut host, &wanted, &opts, true, offline())
        .await
        .unwrap();
    assert!(pending.exists());
}

async fn namespace_records(root: &Path) -> Vec<crate::skatelet::database::resource::Resource> {
    use crate::skatelet::database::resource::{ResourceType, list_resources_by_type};
    let db = super::setup::open_db(&root.join("var/lib/skate/db.sqlite"))
        .await
        .unwrap();
    let records = list_resources_by_type(&db, &ResourceType::Namespace)
        .await
        .unwrap();
    db.close().await;
    records
}

// 4.1: the joining node activates the verified inventory before setup gives the
// deploy account access or starts the gateway. A later reconfigure without an
// inventory keeps the records and grants.
#[tokio::test]
async fn setup_join_activates_namespaces_before_deploy_access_and_reconfigure_keeps_them() {
    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let mut wanted = spec(Distribution::Ubuntu);
    wanted.namespace_inventory = Some(join_inventory());

    let results = run(root.path(), &node, &wanted, false).await.unwrap();
    let position = |step: &str| results.iter().position(|r| r.step == step);
    let activated = results
        .iter()
        .position(|r| {
            r.step == "namespaces"
                && r.outcome == Outcome::Changed
                && r.detail == "activated effective admission policy"
        })
        .expect("join activates the policy");
    let recorded = results
        .iter()
        .position(|r| r.step == "namespaces" && r.detail.contains("copied from the cluster"))
        .expect("join records the inventory");
    assert!(recorded < activated);
    for later in ["deploy", "units"] {
        let index = position(later).unwrap_or_else(|| panic!("no {later} step"));
        assert!(
            activated < index,
            "{later} ran before the namespaces were active"
        );
    }
    let records = namespace_records(root.path()).await;
    assert_eq!(
        records
            .iter()
            .map(|r| r.name.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["default", "empty", "monitoring", "skate"])
    );
    let policy = root.path().join("etc/skate/policy.yaml");
    let installed = fs::read(&policy).unwrap();

    wanted.namespace_inventory = None;
    wanted.peers.clear();
    let results = run(root.path(), &node, &wanted, false).await.unwrap();
    assert!(
        results
            .iter()
            .filter(|r| r.step == "namespaces")
            .all(|r| r.outcome == Outcome::Unchanged),
        "{results:?}"
    );
    assert_eq!(namespace_records(root.path()).await, records);
    assert_eq!(fs::read(&policy).unwrap(), installed);
    assert!(
        crate::admission::load_node_policy(&policy)
            .unwrap()
            .namespaces["monitoring"]
            .host_pid
    );
}

// 4.1: a join inventory that fails verification stops setup before the node gets any
// deploy access, so it cannot accept writes.
#[tokio::test]
async fn setup_join_with_unverified_inventory_gives_no_deploy_access() {
    let root = fresh_root(&Distribution::Ubuntu);
    let node = FakeNode::new(root.path(), fresh_state(&Distribution::Ubuntu));
    let mut wanted = spec(Distribution::Ubuntu);
    let mut inventory = join_inventory();
    inventory.retain(|item| item.name.name != "skate");
    wanted.namespace_inventory = Some(inventory);

    let error = run(root.path(), &node, &wanted, false).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("missing the system namespace"),
        "{error:#}"
    );
    let mutating: Vec<_> = node.calls().into_iter().filter(|c| !read_only(c)).collect();
    assert!(mutating.is_empty(), "{mutating:?}");
    assert!(!root.path().join("etc/skate/policy.yaml").exists());
    assert!(namespace_records(root.path()).await.is_empty());
}

// 4.2: an older client's spec version is refused before setup touches the installed
// namespaces or policy.
#[tokio::test]
async fn setup_refuses_an_older_spec_version_before_changing_the_policy() {
    let (root, node) = converge_twice(Distribution::Ubuntu).await;
    node.clear_calls();
    let before = tree(root.path());
    let mut old = spec(Distribution::Ubuntu);
    old.version = crate::node_spec::NODE_SPEC_VERSION - 1;

    let error = run(root.path(), &node, &old, false).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("unsupported node spec version"),
        "{error:#}"
    );
    assert!(node.calls().is_empty());
    assert_eq!(tree(root.path()), before);
}
