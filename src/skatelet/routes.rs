use crate::controllers::service::SERVICE_VIP_CIDR;
use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::peer::{Peer, list_peers};
use chrono::{DateTime, Utc};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::net::ToSocketAddrs;
use std::path::Path;

/// The file in [`VAR_PATH`] that each `skatelet routes` run writes.
pub const ROUTES_STATUS_FILE: &str = "routes.status";

/// What one `skatelet routes` run found, as written to [`ROUTES_STATUS_FILE`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutesStatus {
    /// When the run wrote the file.
    pub updated_at: DateTime<Utc>,
    /// One entry for each peer.
    pub routes: Vec<RouteStatus>,
}

/// The route to one peer's pod subnet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteStatus {
    pub node_name: String,
    pub subnet_cidr: String,
    /// The peer's address, the route's gateway. Empty if the peer host did not resolve.
    pub via: String,
    /// Whether `ip route show` had the route after the run.
    pub present: bool,
    /// Why the run could not add or check the route.
    #[serde(default)]
    pub error: Option<String>,
}

/// The route status file as `skatelet system info` reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RoutesReport {
    /// No run wrote the file yet.
    Missing,
    /// The file exists, but the skatelet could not read or parse it.
    Unreadable { error: String },
    /// The file, and its age in seconds, measured with the node's clock.
    Present { status: RoutesStatus, age_secs: i64 },
}

impl RoutesStatus {
    /// The routes that were not present after the run.
    pub fn missing(&self) -> impl Iterator<Item = &RouteStatus> {
        self.routes.iter().filter(|r| !r.present)
    }
}

/// Reads the route status file at `path`, with its age at `now`.
pub fn read_routes_report(path: &Path, now: DateTime<Utc>) -> RoutesReport {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RoutesReport::Missing,
        Err(e) => {
            return RoutesReport::Unreadable {
                error: e.to_string(),
            };
        }
    };
    match serde_json::from_str::<RoutesStatus>(&content) {
        Ok(status) => RoutesReport::Present {
            age_secs: (now - status.updated_at).num_seconds(),
            status,
        },
        Err(e) => RoutesReport::Unreadable {
            error: e.to_string(),
        },
    }
}

/// Writes `status` to `path` through a temporary file and a rename, so a reader never
/// sees a partial file.
pub fn write_routes_status(path: &Path, status: &RoutesStatus) -> std::io::Result<()> {
    let tmp = path.with_extension("status.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(status)?.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Whether the routing table `table` (`ip -4 route show` output) has a route to
/// `subnet` through `via`.
fn route_present(table: &str, subnet: &str, via: &str) -> bool {
    table.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.first() == Some(&subnet) && fields.windows(2).any(|w| w == ["via", via])
    })
}

/// Adds or corrects the route to each peer's pod subnet, then checks the routing table.
/// `ip route replace` succeeds when the route already exists, so each run is safe.
fn apply_peer_routes(exec: &dyn ShellExec, peers: &[Peer]) -> Vec<RouteStatus> {
    let mut routes: Vec<RouteStatus> = peers
        .iter()
        .map(|peer| {
            let mut route = RouteStatus {
                node_name: peer.node_name.clone(),
                subnet_cidr: peer.subnet_cidr.clone(),
                via: String::new(),
                present: false,
                error: None,
            };
            match resolve_ip(&peer.host) {
                Ok(ip) => {
                    route.via = ip;
                    let args = ["route", "replace", &route.subnet_cidr, "via", &route.via];
                    log::debug!("ip {:?}", args);
                    if let Err(e) = exec.exec_stdout("ip", &args, None) {
                        log::error!("ip {:?}: {}", args, e);
                        route.error = Some(e.to_string());
                    }
                }
                Err(e) => {
                    log::error!("failed to resolve peer {}: {}", peer.host, e);
                    route.error = Some(format!("failed to resolve {}: {}", peer.host, e));
                }
            }
            route
        })
        .collect();

    if routes.is_empty() {
        return routes;
    }
    match exec.exec("ip", &["-4", "route", "show"], None) {
        Ok(table) => {
            for r in routes.iter_mut().filter(|r| !r.via.is_empty()) {
                r.present = route_present(&table, &r.subnet_cidr, &r.via);
            }
        }
        Err(e) => {
            log::error!("failed to read routes: {}", e);
            for r in routes.iter_mut() {
                r.error
                    .get_or_insert_with(|| format!("failed to read routes: {e}"));
            }
        }
    }
    routes
}

fn resolve_ip(host: &str) -> Result<String, String> {
    format!("{host}:22")
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .map(|a| a.ip().to_string())
        .ok_or_else(|| "no address".to_string())
}

pub trait RoutesDeps: With<dyn ShellExec> + WithDB {}

pub struct Routes<D: RoutesDeps> {
    pub deps: D,
}

#[derive(Clone, Debug, Args)]
pub struct RoutesArgs {}

impl<D: RoutesDeps> Routes<D> {
    pub async fn routes(&self, _args: RoutesArgs) -> Result<(), SkateError> {
        // list all peers
        let db = self.deps.get_db();
        let peers = list_peers(&db).await?;
        let exec: Box<dyn ShellExec> = self.deps.get();

        // Setup persists the node's peer address so this boot-time unit can find the
        // interface that owns it. Older specs have no address and simply skip this.
        let peer_host = fs::read_to_string(format!("{VAR_PATH}/peer_host")).unwrap_or_default();
        let peer_host = peer_host.trim();
        if !peer_host.is_empty()
            && let Ok(addrs) = exec.exec("ip", &["-o", "-4", "addr", "show"], None)
        {
            configure_service_vip_route(exec.as_ref(), peer_host, &addrs);
        }

        let routes = apply_peer_routes(exec.as_ref(), &peers);
        let status = RoutesStatus {
            updated_at: Utc::now(),
            routes,
        };
        let status_path = Path::new(VAR_PATH).join(ROUTES_STATUS_FILE);
        if let Err(e) = write_routes_status(&status_path, &status) {
            log::error!("failed to write {}: {}", status_path.display(), e);
        }

        Self::exec_or_log_err(exec.as_ref(), "modprobe", &["--", "ip_vs"]);
        Self::exec_or_log_err(exec.as_ref(), "modprobe", &["--", "ip_vs_rr"]);
        Self::exec_or_log_err(exec.as_ref(), "modprobe", &["--", "ip_vs_wrr"]);
        Self::exec_or_log_err(exec.as_ref(), "modprobe", &["--", "ip_vs_sh"]);
        Self::exec_or_log_err(exec.as_ref(), "sysctl", &["-w", "net.ipv4.ip_forward=1"]);
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["fs.inotify.max_user_instances=1280"],
        );
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["fs.inotify.max_user_watches=655360"],
        );
        // Virtual Server stuff
        // taken from https://github.com/kubernetes/kubernetes/blob/master/pkg/proxy/ipvs/proxier.go#L295
        Self::exec_or_log_err(exec.as_ref(), "sysctl", &["-w", "net.ipv4.vs.conntrack=1"]);

        // since we're using conntrac we need to increase the max so we dont exhaust it
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["-w", "net.nf_conntrack_max=512000"],
        );
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["-w", "net.ipv4.vs.conn_reuse_mode=0"],
        );
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["-w", "net.ipv4.vs.expire_nodest_conn=1"],
        );
        Self::exec_or_log_err(
            exec.as_ref(),
            "sysctl",
            &["-w", "net.ipv4.vs.expire_quiescent_template=1"],
        );

        // These are configurable in kube-proxy, should we allow it??
        // Self::exec_or_log_err(&exec,"sysctl", &["-w", "net.ipv4.all.arp_ignore=1"]);
        // Self::exec_or_log_err(&exec,"sysctl", &["-w", "net.ipv4.all.arp_announce=2"]);

        let sysctl = exec.exec_stdout("sysctl", &["-p"], None);
        // The ingress container may have been unavailable during deletion or setup.
        if let Err(e) = crate::controllers::ingress::IngressController::new(db, exec)
            .retry_pending()
            .await
        {
            log::warn!("ingress activation still pending: {e}");
        }
        sysctl?;
        Ok(())
    }

    fn exec_or_log_err(exec: &dyn ShellExec, cmd: &str, args: &[&str]) {
        log::debug!("{:?} {:?}", cmd, args);
        match exec.exec_stdout(cmd, args, None) {
            Ok(_) => (),
            Err(e) => log::error!("{:?}", e),
        }
    }
}

fn configure_service_vip_route(exec: &dyn ShellExec, peer_host: &str, addrs: &str) {
    // An empty marker means peer_host == host, so the default route already has
    // the expected source address on this single-NIC node.
    if peer_host.is_empty() {
        return;
    }
    if let Some((dev, _)) = interface_for_address(addrs, peer_host) {
        let args = [
            "route",
            "replace",
            SERVICE_VIP_CIDR,
            "dev",
            dev,
            "src",
            peer_host,
        ];
        if let Err(e) = exec.exec_stdout("ip", &args, None) {
            log::error!("{:?}", e);
        }
    }
}

fn interface_for_address<'a>(addrs: &'a str, address: &str) -> Option<(&'a str, &'a str)> {
    addrs.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let _index = fields.next()?;
        let dev = fields.next()?.split('@').next()?;
        let fields: Vec<_> = fields.collect();
        let inet = fields.iter().position(|f| *f == "inet")?;
        let cidr = fields.get(inet + 1)?;
        let ip = cidr.split('/').next()?;
        (ip == address).then_some((dev, ip))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::exec::RecordingExec;

    #[test]
    fn service_vip_route_uses_peer_interface_and_source() {
        let recording = RecordingExec::default();
        let exec: Box<dyn ShellExec> = Box::new(recording.clone());
        let addrs = "2: lima0    inet 192.168.64.42/24 brd 192.168.64.255 scope global lima0\n3: eth0    inet 192.168.104.1/24 brd 192.168.104.255 scope global eth0\n";

        configure_service_vip_route(exec.as_ref(), "192.168.104.1", addrs);

        assert_eq!(
            recording.calls(),
            vec!["ip route replace 10.30.0.0/16 dev eth0 src 192.168.104.1"]
        );
    }

    #[test]
    fn service_vip_route_is_skipped_for_single_nic_node() {
        let recording = RecordingExec::default();
        let exec: Box<dyn ShellExec> = Box::new(recording.clone());
        let addrs = "2: lima0 inet 192.168.64.42/24 scope global lima0\n";

        configure_service_vip_route(exec.as_ref(), "", addrs);
        assert!(recording.calls().is_empty());
        assert_eq!(
            interface_for_address(addrs, "192.168.64.42"),
            Some(("lima0", "192.168.64.42"))
        );
    }

    fn peer(name: &str, host: &str, subnet: &str) -> Peer {
        Peer {
            id: 0,
            node_name: name.to_string(),
            host: host.to_string(),
            subnet_cidr: subnet.to_string(),
            created_at: Default::default(),
            updated_at: Default::default(),
        }
    }

    const TABLE: &str = "default via 192.168.1.1 dev eth0 proto dhcp src 192.168.1.11 metric 100
20.1.0.0/16 dev podman1 proto kernel scope link src 20.1.0.1
20.2.0.0/16 via 192.168.1.12 dev eth0
20.3.0.0/16 via 192.168.1.99 dev eth0
";

    #[test]
    fn peer_routes_use_replace_so_reruns_do_not_fail() {
        let recording = RecordingExec::with_responses(&[TABLE]);
        let exec: Box<dyn ShellExec> = Box::new(recording.clone());
        let peers = [
            peer("n2", "192.168.1.12", "20.2.0.0/16"),
            peer("n3", "192.168.1.13", "20.3.0.0/16"),
        ];

        apply_peer_routes(exec.as_ref(), &peers);

        assert_eq!(
            recording.calls(),
            vec![
                "ip route replace 20.2.0.0/16 via 192.168.1.12",
                "ip route replace 20.3.0.0/16 via 192.168.1.13",
                "ip -4 route show",
            ]
        );
    }

    #[test]
    fn peer_routes_report_present_missing_and_wrong_gateway() {
        let exec: Box<dyn ShellExec> = Box::new(RecordingExec::with_responses(&[TABLE]));
        let peers = [
            peer("n2", "192.168.1.12", "20.2.0.0/16"),
            // the table has 20.3.0.0/16 through another gateway
            peer("n3", "192.168.1.13", "20.3.0.0/16"),
            peer("n4", "192.168.1.14", "20.4.0.0/16"),
        ];

        let routes = apply_peer_routes(exec.as_ref(), &peers);

        let present: Vec<_> = routes
            .iter()
            .map(|r| (r.node_name.as_str(), r.present))
            .collect();
        assert_eq!(present, vec![("n2", true), ("n3", false), ("n4", false)]);
        assert_eq!(routes[0].via, "192.168.1.12");
        assert!(routes.iter().all(|r| r.error.is_none()));
    }

    #[test]
    fn peer_routes_record_a_failed_table_read() {
        let exec: Box<dyn ShellExec> =
            Box::new(RecordingExec::default().fail_on("ip -4 route show"));
        let routes = apply_peer_routes(exec.as_ref(), &[peer("n2", "192.168.1.12", "20.2.0.0/16")]);
        assert!(!routes[0].present);
        assert!(
            routes[0]
                .error
                .as_deref()
                .unwrap()
                .contains("failed to read routes")
        );
    }

    #[test]
    fn no_peers_runs_no_route_commands() {
        let recording = RecordingExec::default();
        let exec: Box<dyn ShellExec> = Box::new(recording.clone());
        assert!(apply_peer_routes(exec.as_ref(), &[]).is_empty());
        assert!(recording.calls().is_empty());
    }

    #[test]
    fn route_present_matches_subnet_and_gateway_only() {
        assert!(route_present(TABLE, "20.2.0.0/16", "192.168.1.12"));
        assert!(!route_present(TABLE, "20.2.0.0/16", "192.168.1.13"));
        assert!(!route_present(TABLE, "20.1.0.0/16", "192.168.1.12"));
        assert!(!route_present("", "20.2.0.0/16", "192.168.1.12"));
    }

    fn status_at(updated_at: DateTime<Utc>) -> RoutesStatus {
        RoutesStatus {
            updated_at,
            routes: vec![RouteStatus {
                node_name: "n2".to_string(),
                subnet_cidr: "20.2.0.0/16".to_string(),
                via: "192.168.1.12".to_string(),
                present: true,
                error: None,
            }],
        }
    }

    #[test]
    fn status_file_is_written_atomically_and_read_back_with_its_age() {
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let path = dir.path().join(ROUTES_STATUS_FILE);
        let written: DateTime<Utc> = "2026-12-15T10:00:00Z".parse().unwrap();
        let status = status_at(written);

        write_routes_status(&path, &status).unwrap();

        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![ROUTES_STATUS_FILE],
            "temporary file left behind"
        );
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(json["updated_at"], "2026-12-15T10:00:00Z");
        assert_eq!(
            json["routes"][0],
            serde_json::json!({
                "node_name": "n2",
                "subnet_cidr": "20.2.0.0/16",
                "via": "192.168.1.12",
                "present": true,
                "error": null,
            })
        );

        let now = written + chrono::Duration::seconds(90);
        assert_eq!(
            read_routes_report(&path, now),
            RoutesReport::Present {
                status,
                age_secs: 90
            }
        );
    }

    #[test]
    fn missing_and_corrupt_status_files_are_reported() {
        let dir = crate::test_helpers::tempdir::TempDir::new();
        let path = dir.path().join(ROUTES_STATUS_FILE);
        assert_eq!(read_routes_report(&path, Utc::now()), RoutesReport::Missing);

        fs::write(&path, "{not json").unwrap();
        assert!(matches!(
            read_routes_report(&path, Utc::now()),
            RoutesReport::Unreadable { .. }
        ));
    }
}
