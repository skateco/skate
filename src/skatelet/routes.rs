use crate::controllers::service::SERVICE_VIP_CIDR;
use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::peer::list_peers;
use clap::Args;
use std::fs;
use std::net::ToSocketAddrs;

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

        for peer in peers {
            let ip = format!("{}:22", peer.host)
                .to_socket_addrs()
                .unwrap()
                .next()
                .unwrap()
                .ip()
                .to_string();
            Self::exec_or_log_err(
                exec.as_ref(),
                "ip",
                &["route", "add", &peer.subnet_cidr, "via", &ip],
            );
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

        exec.exec_stdout("sysctl", &["-p"], None)?;
        Ok(())
    }

    fn exec_or_log_err(exec: &dyn ShellExec, cmd: &str, args: &[&str]) {
        log::info!("{:?} {:?}", cmd, args);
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
}
