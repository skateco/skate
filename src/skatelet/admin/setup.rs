//! `skatelet admin setup`: converges a node to a [`NodeSpec`].
//!
//! Ported from the per-step `sudo` shell commands `skate create node` used to send.
//! Each step checks the node first and changes it only on a difference, so a second
//! run with the same spec changes nothing and restarts nothing.

use super::host::{Host, Outcome, Restart};
use crate::node_spec::{
    DEPLOY_GROUP, DEPLOY_USER, NodeSpec, PackageManager, validate_podman_version_req,
};
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::peer::{Peer, delete_peers, list_peers, upsert_peer};
use crate::skatelet::database::resource::{ResourceType, get_resource, upsert_resource};
use crate::skatelet::services::dns::NODE_ADDRESS_FILE;
use crate::storage::pinned_region_entry;
use anyhow::{Context, anyhow};
use regex::Regex;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Acquire, SqlitePool};
use std::path::PathBuf;

const ROOT: (&str, &str) = ("root", "root");

/// Where peers are stored. Defaults to the skatelet database under the host root.
pub struct SetupOptions {
    pub db_path: PathBuf,
}

pub async fn setup(h: &mut Host<'_>, spec: &NodeSpec, opts: &SetupOptions) -> anyhow::Result<()> {
    spec.validate().context("invalid node spec")?;
    // refuse before changing anything (spec: "leaves the node unchanged")
    check_pinned_region(h, spec)?;

    setup_namespaces(h, spec, opts).await?;
    packages(h, spec)?;
    // before the `containers` range, so on a fresh node that range starts above it
    pinned_region(h, spec)?;
    userns(h, spec)?;
    for d in &spec.skate_dirs {
        h.ensure_dir("skate dirs", &format!("{VAR_PATH}/{d}"), None, None)?;
    }
    rsyslog(h, spec)?;
    if h.ensure_file(
        "keepalived",
        "/etc/keepalived/keepalived.conf",
        spec.keepalived_conf.as_bytes(),
        0o644,
        ROOT,
    )? {
        h.needs_restart("keepalived.service", Restart::Required);
    }
    if h.ensure_file(
        "peer host",
        "/var/lib/skate/peer_host",
        if spec.host == spec.peer_host {
            b""
        } else {
            spec.peer_host.as_bytes()
        },
        0o644,
        ROOT,
    )? {
        h.needs_restart("skate-routes.service", Restart::Required);
    }
    h.ensure_file(
        "node address",
        &format!("{VAR_PATH}/{NODE_ADDRESS_FILE}"),
        spec.node_address().as_bytes(),
        0o644,
        ROOT,
    )?;
    // the gateway's volume import accepts only moves planned to this node by name
    h.ensure_file(
        "node name",
        &format!("{VAR_PATH}/{}", crate::skatelet::gateway::NODE_NAME_FILE),
        spec.node_name.as_bytes(),
        0o644,
        ROOT,
    )?;
    containers(h, spec)?;
    peers(h, spec, opts).await?;
    images(h, spec)?;
    kernel_security(h, spec)?;
    dns(h, spec)?;
    h.ensure_file(
        "ingress",
        crate::ingress_access::PATH,
        &serde_json::to_vec(&spec.ingress)?,
        0o644,
        ROOT,
    )?;
    deploy(h, spec)?;
    legacy_ipvsmon(h, opts).await?;
    units(h, spec)?;
    restarts(h)?;
    Ok(())
}

fn package_installed(h: &Host, manager: &PackageManager, package: &str) -> bool {
    match manager {
        PackageManager::Apt => h
            .query("dpkg-query", &["-W", "-f=${Status}", package])
            .is_some_and(|s| s == "install ok installed"),
        PackageManager::Dnf | PackageManager::None => h.query("rpm", &["-q", package]).is_some(),
    }
}

fn packages(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let manager = &spec.packages.manager;
    let missing: Vec<&str> = spec
        .packages
        .install
        .iter()
        .filter(|p| !package_installed(h, manager, p))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        h.unchanged("packages", spec.packages.install.join(" "));
    } else {
        let manager = manager.clone();
        h.change(
            "packages",
            format!("install {}", missing.join(" ")),
            |h| match manager {
                PackageManager::Apt => {
                    h.run("apt-get", &["update"])?;
                    let mut args =
                        vec!["DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y"];
                    args.extend(&missing);
                    h.run("env", &args)
                }
                PackageManager::Dnf => {
                    let mut args = vec!["-y", "install"];
                    args.extend(&missing);
                    h.run("dnf", &args)
                }
                PackageManager::None => Err(anyhow!("no package manager")),
            },
        )?;
    }

    match h.query("podman", &["--version"]) {
        Some(out) => {
            let version = out.split_whitespace().last().unwrap_or_default();
            validate_podman_version_req(version, &spec.packages.podman_version)?;
        }
        // in a dry run podman may not be installed yet
        None if h.dry_run() => {}
        None => {
            return Err(anyhow!(
                "podman not installed, see https://podman.io/docs/installation"
            ));
        }
    }
    Ok(())
}

/// Creates a system group if missing.
fn ensure_group(h: &mut Host, step: &str, group: &str) -> anyhow::Result<()> {
    if h.gid(group).is_some() {
        h.unchanged(step, format!("group {group}"));
        return Ok(());
    }
    h.change(step, format!("create group {group}"), |h| {
        h.run("groupadd", &["--system", group])
    })
}

/// Creates a system account without a home or login shell.
fn ensure_user(h: &mut Host, step: &str, user: &str, group: Option<&str>) -> anyhow::Result<()> {
    if h.uid(user).is_some() {
        h.unchanged(step, format!("user {user}"));
        return Ok(());
    }
    h.change(step, format!("create user {user}"), |h| {
        let mut args = vec![
            "--system",
            "--no-create-home",
            "--shell",
            "/usr/sbin/nologin",
        ];
        if let Some(g) = group {
            args.extend(["--gid", g]);
        }
        args.push(user);
        h.run("useradd", &args)
    })
}

/// Ensures the userns user exists and owns a subuid and subgid range for podman's
/// `--userns=auto` (design.md D1).
fn userns(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let user = &spec.userns.user;
    ensure_user(h, "userns", user, None)?;
    for file in ["/etc/subuid", "/etc/subgid"] {
        h.ensure_edit("userns", file, |existing| {
            let existing = existing.unwrap_or_default();
            let entry = userns_range_entry(existing, user, spec.userns.range_size)?;
            let sep = if existing.is_empty() || existing.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            Some(format!("{existing}{sep}{entry}\n"))
        })?;
    }
    Ok(())
}

const SUBID_FILES: [&str; 2] = ["/etc/subuid", "/etc/subgid"];

/// Fails, naming the entry, if an existing subuid or subgid entry overlaps the cluster's
/// pinned ID region.
fn check_pinned_region(h: &Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let Some(region) = &spec.pinned_id_region else {
        return Ok(());
    };
    for file in SUBID_FILES {
        let existing = match std::fs::read_to_string(h.path(file)) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(anyhow!(e).context(format!("failed to read {file}"))),
        };
        pinned_region_entry(&existing, region).map_err(|e| anyhow!("{file}: {e}"))?;
    }
    Ok(())
}

/// Reserves the cluster's pinned ID region (`skate-pinned:<base>:<size>`) in
/// `/etc/subuid` and `/etc/subgid`, so no other allocator hands its IDs out (design D2).
/// Podman doesn't need the entry: pinned pods map their block explicitly.
fn pinned_region(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let Some(region) = spec.pinned_id_region else {
        return Ok(());
    };
    for file in SUBID_FILES {
        h.ensure_edit("pinned ids", file, |existing| {
            let existing = existing.unwrap_or_default();
            // overlaps were refused by check_pinned_region
            let entry = pinned_region_entry(existing, &region).ok().flatten()?;
            let sep = if existing.is_empty() || existing.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            Some(format!("{existing}{sep}{entry}\n"))
        })?;
    }
    Ok(())
}

/// The line to append to an `/etc/subuid` or `/etc/subgid` file (`existing`) so that
/// `user` owns at least `size` IDs, or `None` if it already does. The new range starts
/// above every existing range, so it overlaps none of them.
///
/// Lines are `name:start:count`; blank lines, comments and malformed lines are skipped.
pub fn userns_range_entry(existing: &str, user: &str, size: u64) -> Option<String> {
    // the start podman's own useradd setup uses on most distros
    const FIRST_ID: u64 = 100_000;

    let ranges: Vec<(&str, u64, u64)> = existing
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split(':');
            let (name, start, count) = (f.next()?, f.next()?, f.next()?);
            Some((name, start.parse().ok()?, count.parse().ok()?))
        })
        .collect();

    if ranges
        .iter()
        .any(|(name, _, count)| *name == user && *count >= size)
    {
        return None;
    }

    let start = ranges
        .iter()
        .map(|(_, start, count)| start.saturating_add(*count))
        .fold(FIRST_ID, u64::max);
    Some(format!("{user}:{start}:{size}"))
}

fn rsyslog(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let owner = (spec.rsyslog.user.as_str(), spec.rsyslog.group.as_str());
    ensure_user(h, "rsyslog", owner.0, Some(owner.1))?;
    let mut changed = h.ensure_file(
        "rsyslog",
        "/etc/rsyslog.d/10-skate.conf",
        spec.rsyslog.config.as_bytes(),
        0o644,
        owner,
    )?;
    changed |= h.ensure_file_exists("rsyslog", "/var/log/skate.log", owner)?;
    // read by logrotate's own timer, rsyslog doesn't need a restart. logrotate ignores
    // files that root doesn't own
    h.ensure_file(
        "rsyslog",
        "/etc/logrotate.d/skate",
        spec.rsyslog.logrotate.as_bytes(),
        0o644,
        ROOT,
    )?;
    // particularly important for fedora
    changed |= h.ensure_dir("rsyslog", "/var/lib/rsyslog", None, Some(owner))?;
    if changed {
        h.needs_restart("rsyslog.service", Restart::Required);
    }
    Ok(())
}

fn containers(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let c = &spec.containers;
    h.ensure_file(
        "containers",
        "/etc/containers/containers.conf",
        c.containers_conf.as_bytes(),
        0o644,
        ROOT,
    )?;

    match h.query("podman", &["info", "--format", "{{.Host.NetworkBackend}}"]) {
        Some(b) if b == c.network_backend => {
            h.unchanged("containers", format!("network backend {b}"))
        }
        Some(b) => {
            // changing the network backend needs a reset
            h.change(
                "containers",
                format!(
                    "reset podman (network backend {} -> {})",
                    b, c.network_backend
                ),
                |h| h.run("podman", &["system", "reset", "-f"]),
            )?;
        }
        None if h.dry_run() => {}
        None => return Err(anyhow!("failed to read podman's network backend")),
    }

    let network = serde_json::to_string_pretty(&spec.network.config)? + "\n";
    h.ensure_file(
        "network",
        &format!("/etc/containers/networks/{}.json", spec.network.name),
        network.as_bytes(),
        0o644,
        ROOT,
    )?;

    for hook in &spec.oci_hooks {
        h.ensure_file(
            "oci hooks",
            &format!("/etc/containers/oci/hooks.d/{}.json", hook.name),
            serde_json::to_string(&hook.hook)?.as_bytes(),
            0o644,
            ROOT,
        )?;
    }

    h.ensure_dir(
        "registries",
        "/etc/containers/registries.conf.d",
        Some(0o755),
        Some(ROOT),
    )?;
    h.ensure_file(
        "registries",
        REGISTRIES_DROP_IN,
        registries_drop_in(
            &c.unqualified_search_registries,
            c.short_name_mode.as_deref(),
        )
        .as_bytes(),
        0o644,
        ROOT,
    )?;
    Ok(())
}

/// Loaded after the distribution's drop-ins (Fedora's `00-vendor.conf` sets both keys),
/// which override `/etc/containers/registries.conf`.
const REGISTRIES_DROP_IN: &str = "/etc/containers/registries.conf.d/99-skate.conf";

fn registries_drop_in(registries: &[String], short_name_mode: Option<&str>) -> String {
    let mut out = String::new();
    if !registries.is_empty() {
        let list = registries
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("unqualified-search-registries = [{list}]\n"));
    }
    if let Some(mode) = short_name_mode {
        out.push_str(&format!("short-name-mode = \"{mode}\"\n"));
    }
    out
}

async fn peers(h: &mut Host<'_>, spec: &NodeSpec, opts: &SetupOptions) -> anyhow::Result<()> {
    let mut want: Vec<(String, String, String)> = spec
        .peers
        .iter()
        .map(|p| (p.node_name.clone(), p.host.clone(), p.subnet_cidr.clone()))
        .collect();
    want.sort();

    let current = read_peers(&opts.db_path, h.dry_run()).await?;
    if current == want {
        h.unchanged("peers", format!("{} peers", want.len()));
        return Ok(());
    }
    let detail = format!(
        "set peers: {}",
        want.iter()
            .map(|p| p.0.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if h.dry_run() {
        h.record("peers", Outcome::Planned, detail);
    } else {
        write_peers(&opts.db_path, &want).await?;
        h.record("peers", Outcome::Changed, detail);
    }
    // the unit runs `skatelet routes`, which adds routes to the peers
    h.needs_restart("skate-routes.service", Restart::Required);
    Ok(())
}

async fn read_peers(
    db_path: &PathBuf,
    dry_run: bool,
) -> anyhow::Result<Vec<(String, String, String)>> {
    if dry_run {
        // read only: never create the database or run migrations
        if !db_path.exists() {
            return Ok(vec![]);
        }
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .read_only(true);
        let db = SqlitePool::connect_with(opts).await?;
        let peers = list_peers(&db).await.unwrap_or_default();
        db.close().await;
        return Ok(sorted(peers));
    }
    let db = open_db(db_path).await?;
    let peers = list_peers(&db).await?;
    db.close().await;
    Ok(sorted(peers))
}

fn sorted(peers: Vec<Peer>) -> Vec<(String, String, String)> {
    let mut v: Vec<_> = peers
        .into_iter()
        .map(|p| (p.node_name, p.host, p.subnet_cidr))
        .collect();
    v.sort();
    v
}

pub(super) async fn open_db(db_path: &PathBuf) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true);
    let db = SqlitePool::connect_with(opts)
        .await
        .with_context(|| format!("failed to open {}", db_path.display()))?;
    sqlx::migrate!("./migrations").run(&db).await?;
    Ok(db)
}

async fn write_peers(db_path: &PathBuf, peers: &[(String, String, String)]) -> anyhow::Result<()> {
    let db = open_db(db_path).await?;
    let mut tx = db.begin().await?;
    delete_peers(tx.acquire().await?).await?;
    for (node_name, host, subnet_cidr) in peers {
        let peer = Peer {
            id: 0,
            node_name: node_name.clone(),
            host: host.clone(),
            subnet_cidr: subnet_cidr.clone(),
            created_at: Default::default(),
            updated_at: Default::default(),
        };
        upsert_peer(tx.acquire().await?, &peer).await?;
    }
    tx.commit().await?;
    db.close().await;
    Ok(())
}

fn images(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    for image in &spec.images {
        if h.query("podman", &["image", "exists", image]).is_some() {
            h.unchanged("images", image.as_str());
        } else {
            h.change("images", format!("pull {image}"), |h| {
                h.run("podman", &["pull", image])
            })?;
        }
    }
    Ok(())
}

fn kernel_security(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    for unit in &spec.disable_units {
        let enabled = h.query("systemctl", &["is-enabled", unit]).as_deref() == Some("enabled");
        let active = h.query("systemctl", &["is-active", unit]).as_deref() == Some("active");
        if enabled || active {
            h.change("disable units", format!("stop and disable {unit}"), |h| {
                h.run("systemctl", &["disable", "--now", unit])
            })?;
        } else {
            h.unchanged("disable units", unit.as_str());
        }
    }

    if spec.kernel_security.purge_apparmor {
        if package_installed(h, &PackageManager::Apt, "apparmor") {
            h.change_best_effort("apparmor", "tear down and purge apparmor", |h| {
                // fails if apparmor isn't loaded; the purge is what matters
                let _ = h.run("aa-teardown", &[]);
                h.run(
                    "env",
                    &[
                        "DEBIAN_FRONTEND=noninteractive",
                        "apt-get",
                        "purge",
                        "-y",
                        "apparmor",
                    ],
                )
            });
        } else {
            h.unchanged("apparmor", "not installed");
        }
    }

    if spec.kernel_security.selinux_permissive {
        match h.query("getenforce", &[]).as_deref() {
            Some("Enforcing") => {
                h.change_best_effort("selinux", "setenforce 0", |h| h.run("setenforce", &["0"]))
            }
            Some(mode) => h.unchanged("selinux", format!("mode {mode}")),
            None => h.unchanged("selinux", "not available"),
        }
        if h.path("/etc/selinux/config").exists() {
            let re = Regex::new(r"(?m)^SELINUX=.*$").unwrap();
            h.ensure_edit("selinux", "/etc/selinux/config", |current| {
                current.map(|c| re.replace_all(c, "SELINUX=permissive").into_owned())
            })?;
        }
    }
    Ok(())
}

fn dns(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    if h.ensure_file(
        "dns",
        "/etc/systemd/resolved.conf.d/skate.conf",
        spec.dns.resolved_dropin.as_bytes(),
        0o644,
        ROOT,
    )? {
        h.needs_restart("systemd-resolved.service", Restart::BestEffort);
    }
    if h.ensure_file(
        "dns",
        "/etc/dnsmasq.d/skate.conf",
        spec.dns.dnsmasq_dropin.as_bytes(),
        0o644,
        ROOT,
    )? {
        h.needs_restart("dnsmasq.service", Restart::BestEffort);
    }
    Ok(())
}

/// Migrate and activate the namespace inventory before starting the gateway.
async fn setup_namespaces(
    h: &mut Host<'_>,
    spec: &NodeSpec,
    opts: &SetupOptions,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let policy = h.path(crate::admission::POLICY_PATH);
    let status = || -> Option<_> {
        let metadata = std::fs::symlink_metadata(&policy).ok()?;
        metadata
            .is_file()
            .then(|| (metadata.mode(), metadata.uid(), std::fs::read(&policy).ok()))
    };
    if h.dry_run() {
        if dry_run_converged(&policy, spec, opts).await {
            h.unchanged("namespaces", "effective admission policy verified");
        } else {
            h.record(
                "namespaces",
                Outcome::Planned,
                "verify and activate the Namespace inventory",
            );
        }
        return Ok(());
    }

    let previous = status();
    h.ensure_dir("namespaces", "/etc/skate", Some(0o755), Some(ROOT))?;
    if let Some(parent) = opts.db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let db = open_db(&opts.db_path).await?;
    let workload_names = if crate::skatelet::namespaces::migration_pending(&db).await?
        && h.query("podman", &["--version"]).is_some()
    {
        workload_namespaces(h)?
    } else {
        vec![]
    };
    let result = crate::skatelet::namespaces::setup_at(
        &db,
        &policy,
        spec.namespace_inventory.as_deref(),
        &workload_names,
    )
    .await;
    db.close().await;
    if let Some(adoption) = result? {
        h.record(
            "namespaces",
            Outcome::Changed,
            format!("recorded {adoption}"),
        );
    }
    if status() == previous {
        h.unchanged("namespaces", "effective admission policy verified");
    } else {
        h.record(
            "namespaces",
            Outcome::Changed,
            "activated effective admission policy",
        );
    }
    Ok(())
}

/// Opens an existing database read-only. A missing database, a pending migration
/// or any read error means setup still has work to do.
async fn dry_run_converged(policy: &std::path::Path, spec: &NodeSpec, opts: &SetupOptions) -> bool {
    let options = SqliteConnectOptions::new()
        .filename(&opts.db_path)
        .read_only(true);
    let Ok(db) = SqlitePool::connect_with(options).await else {
        return false;
    };
    let pending = sqlx::migrate!("./migrations")
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or_default();
    let applied: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&db)
            .await
            .unwrap_or(None);
    let result = applied == Some(pending)
        && crate::skatelet::namespaces::setup_converged(
            &db,
            policy,
            spec.namespace_inventory.as_deref(),
        )
        .await
        .unwrap_or(false);
    db.close().await;
    result
}

fn workload_namespaces(h: &Host<'_>) -> anyhow::Result<Vec<String>> {
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct RuntimePod {
        #[serde(rename = "Labels")]
        labels: BTreeMap<String, String>,
    }

    let pods = h
        .query(
            "podman",
            &[
                "pod",
                "ps",
                "--filter",
                "label=skate.io/namespace",
                "--format",
                "json",
            ],
        )
        .context("could not list existing Podman pods for namespace migration")?;
    let pods: Option<Vec<RuntimePod>> =
        serde_json::from_str(if pods.is_empty() { "null" } else { &pods })
            .context("could not read Podman pod labels for namespace migration")?;
    let secrets = h
        .query("podman", &["secret", "ls", "--format", "{{.Name}}"])
        .context("could not list existing Podman secrets for namespace migration")?;

    let mut names: Vec<_> = pods
        .into_iter()
        .flatten()
        .filter_map(|pod| pod.labels.get("skate.io/namespace").cloned())
        .collect();
    names.extend(secrets.lines().filter_map(|fqn| {
        crate::validation::parse_fqn("secret", fqn)
            .ok()
            .map(|name| name.namespace)
    }));
    Ok(names)
}

/// Converges the `skate-deploy` group and user, and writes `~skate-deploy/.ssh/authorized_keys`
/// with forced-command lines owned by `root:skate-deploy` so the deploy account cannot alter
/// its own keys.
fn deploy(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let user = spec.deploy.user.as_deref().unwrap_or(DEPLOY_USER);
    let group = spec.deploy.group.as_deref().unwrap_or(DEPLOY_GROUP);
    ensure_group(h, "deploy", group)?;

    if h.uid(user).is_some() {
        h.unchanged("deploy", format!("user {user}"));
    } else {
        let home = format!("/home/{user}");
        // sshd runs forced commands through the user's login shell, so /usr/sbin/nologin
        // would reject every deploy connection. Use /bin/sh and rely on `restrict` plus
        // the forced command in authorized_keys for lockdown.
        h.change("deploy", format!("create user {user}"), |h| {
            h.run(
                "useradd",
                &[
                    "--system",
                    "--create-home",
                    "--home-dir",
                    &home,
                    "--gid",
                    group,
                    "--password",
                    "!",
                    "--shell",
                    "/bin/sh",
                    user,
                ],
            )
        })?;
    }

    let home = h
        .home_dir(user)
        .filter(|d| d != "/")
        .unwrap_or_else(|| format!("/home/{user}"));
    h.ensure_dir("deploy", &home, Some(0o750), Some(("root", group)))?;
    let ssh_dir = format!("{home}/.ssh");
    h.ensure_dir("deploy", &ssh_dir, Some(0o750), Some(("root", group)))?;

    let mut authorized_keys = String::new();
    for k in &spec.deploy.keys {
        authorized_keys.push_str(&format!(
            "restrict,command=\"/usr/local/bin/skatelet gateway-client --id {}\" {}\n",
            k.id, k.public_key
        ));
    }
    h.ensure_file(
        "deploy",
        &format!("{ssh_dir}/authorized_keys"),
        authorized_keys.as_bytes(),
        0o640,
        ("root", group),
    )?;
    Ok(())
}

/// A per-service ipvsmon unit from before the shared sync: the service and the VIP its
/// `ExecStart=... ipvs sync <svc> <ip>` gave it, if that could be read.
struct LegacyIpvsmon {
    service: String,
    ip: Option<String>,
}

fn legacy_ipvsmon_units(h: &Host) -> Vec<LegacyIpvsmon> {
    let Ok(entries) = std::fs::read_dir(h.path("/etc/systemd/system")) else {
        return vec![];
    };
    let mut units: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().to_string();
            let service = file
                .strip_prefix("skate-ipvsmon-")?
                .strip_suffix(".service")?
                .to_string();
            let content = std::fs::read_to_string(e.path()).unwrap_or_default();
            let ip = content
                .lines()
                .find_map(|l| l.strip_prefix("ExecStart="))
                .and_then(|cmd| match cmd.split_whitespace().collect::<Vec<_>>()[..] {
                    [_, "ipvs", "sync", svc, ip] if svc == service => Some(ip.to_string()),
                    _ => None,
                })
                .filter(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok());
            Some(LegacyIpvsmon { service, ip })
        })
        .collect();
    units.sort_by(|a, b| a.service.cmp(&b.service));
    units
}

/// Moves services from their own `skate-ipvsmon-<svc>` units to the shared sync: their
/// VIP goes into the stored service's `spec.clusterIP` (unless it has one), then the
/// units are stopped and removed.
async fn legacy_ipvsmon(h: &mut Host<'_>, opts: &SetupOptions) -> anyhow::Result<()> {
    let legacy = legacy_ipvsmon_units(h);
    if legacy.is_empty() {
        return Ok(());
    }
    let db = match h.dry_run() {
        true => None,
        false => Some(open_db(&opts.db_path).await?),
    };
    for unit in &legacy {
        let svc = &unit.service;
        match (&unit.ip, &db) {
            (Some(ip), Some(db)) => keep_vip(db, svc, ip).await?,
            (None, _) => h.record(
                "ipvsmon",
                Outcome::Warning,
                format!(
                    "no ip in skate-ipvsmon-{svc}.service; {svc} gets a new one on its next apply"
                ),
            ),
            _ => {}
        }
        let detail = match &unit.ip {
            Some(ip) => format!("move {svc} ({ip}) to the shared sync"),
            None => format!("remove skate-ipvsmon-{svc}"),
        };
        h.change("ipvsmon", detail, |h| {
            for u in [
                format!("skate-ipvsmon-{svc}.timer"),
                format!("skate-ipvsmon-{svc}.service"),
            ] {
                // the unit may already be stopped, disabled or gone
                let _ = h.run("systemctl", &["disable", "--now", &u]);
                let path = h.path(&format!("/etc/systemd/system/{u}"));
                if path.exists() {
                    std::fs::remove_file(&path)
                        .with_context(|| format!("failed to remove {}", path.display()))?;
                }
            }
            Ok(())
        })?;
    }
    if let Some(db) = db {
        db.close().await;
    }
    h.change("ipvsmon", "systemctl daemon-reload", |h| {
        h.run("systemctl", &["daemon-reload"])
    })
}

/// Sets a stored service's `spec.clusterIP` to `ip` unless it already has one.
async fn keep_vip(db: &SqlitePool, svc: &str, ip: &str) -> anyhow::Result<()> {
    let Ok(name) = crate::validation::parse_fqn("service", svc) else {
        return Ok(());
    };
    let Some(mut record) =
        get_resource(db, &ResourceType::Service, &name.name, &name.namespace).await?
    else {
        return Ok(());
    };
    if record.manifest["spec"]["clusterIP"].as_str().is_some() {
        return Ok(());
    }
    record.manifest["spec"]["clusterIP"] = ip.into();
    upsert_resource(db, &record).await?;
    Ok(())
}

fn units(h: &mut Host, spec: &NodeSpec) -> anyhow::Result<()> {
    let mut reload = false;
    for unit in &spec.units {
        if let Some(content) = &unit.content
            && h.ensure_file(
                "units",
                &format!("/etc/systemd/system/{}", unit.name),
                content.as_bytes(),
                0o644,
                ROOT,
            )?
        {
            reload = true;
            h.needs_restart(&unit.name, Restart::Required);
        }
    }
    if reload {
        h.change("units", "systemctl daemon-reload", |h| {
            h.run("systemctl", &["daemon-reload"])
        })?;
    }

    for unit in &spec.units {
        let name = unit.name.as_str();
        if unit.enable {
            if h.query("systemctl", &["is-enabled", name]).as_deref() == Some("enabled") {
                h.unchanged("units", format!("{name} enabled"));
            } else {
                h.change("units", format!("enable {name}"), |h| {
                    h.run("systemctl", &["enable", name])
                })?;
            }
        }
        let restart = h.take_restart(name);
        if unit.start {
            if h.query("systemctl", &["is-active", name]).as_deref() != Some("active") {
                h.change("units", format!("start {name}"), |h| {
                    h.run("systemctl", &["start", name])
                })?;
            } else if restart.is_some() {
                h.change("units", format!("restart {name}"), |h| {
                    h.run("systemctl", &["restart", name])
                })?;
            } else {
                h.unchanged("units", format!("{name} active"));
            }
        } else if unit.enable && restart.is_some() {
            // a oneshot such as skate-routes.service: run it again with its new inputs
            h.change("units", format!("run {name}"), |h| {
                h.run("systemctl", &["restart", name])
            })?;
        }
    }
    Ok(())
}

fn restarts(h: &mut Host) -> anyhow::Result<()> {
    for (unit, how) in h.take_restarts() {
        let detail = format!("restart {unit}");
        match how {
            Restart::Required => h.change("restart", detail, |h| {
                h.run("systemctl", &["restart", &unit])
            })?,
            Restart::BestEffort => h.change_best_effort("restart", detail, |h| {
                h.run("systemctl", &["restart", &unit])
            }),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userns_range_allocated_above_existing_ranges() {
        // Ubuntu default user plus a lima user
        let existing = "ubuntu:100000:65536\nlima:165536:65536\n";
        assert_eq!(
            userns_range_entry(existing, "containers", 1_000_000),
            Some("containers:231072:1000000".to_string())
        );
    }

    #[test]
    fn userns_range_allocated_above_out_of_order_ranges() {
        let existing = "# comment\n\nlima:524288:65536\nubuntu:100000:65536\nbad line\nx:y:z\n";
        assert_eq!(
            userns_range_entry(existing, "containers", 1_000_000),
            Some("containers:589824:1000000".to_string())
        );
    }

    #[test]
    fn userns_range_on_empty_file_starts_at_100000() {
        assert_eq!(
            userns_range_entry("", "containers", 1_000_000),
            Some("containers:100000:1000000".to_string())
        );
    }

    #[test]
    fn userns_range_existing_sufficient_range_kept() {
        let existing = "ubuntu:100000:65536\ncontainers:200000:1000000\n";
        assert_eq!(userns_range_entry(existing, "containers", 1_000_000), None);
        // a larger range is also fine
        let existing = "containers:200000:2000000\n";
        assert_eq!(userns_range_entry(existing, "containers", 1_000_000), None);
    }

    #[test]
    fn userns_range_too_small_existing_range_extended() {
        let existing = "ubuntu:100000:65536\ncontainers:165536:65536\n";
        assert_eq!(
            userns_range_entry(existing, "containers", 1_000_000),
            Some("containers:231072:1000000".to_string())
        );
    }

    #[test]
    fn registries_drop_in_sets_search_and_short_name_mode() {
        assert_eq!(
            registries_drop_in(&["docker.io".into(), "quay.io".into()], Some("permissive")),
            "unqualified-search-registries = [\"docker.io\", \"quay.io\"]\nshort-name-mode = \"permissive\"\n"
        );
        assert_eq!(
            registries_drop_in(&["docker.io".into()], None),
            "unqualified-search-registries = [\"docker.io\"]\n"
        );
    }
}
