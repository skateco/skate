use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::util::{SkateLabels, lock_file, spawn_orphan_process};
use anyhow::anyhow;
use log::{debug, error, info, warn};
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::io::{BufReader, BufWriter};
use std::path::Path;

/// Per-call limit for `podman inspect`, which is slow when many pods start at once.
const PODMAN_INSPECT_TIMEOUT: &str = "5";
/// How many times, a second apart, `dns enable` checks a pod's containers: 5 minutes, the
/// time a StatefulSet readiness gate waits (statefulsets design D3, D6).
const ENABLE_POLLS: usize = 300;

/// Next to the dns directory: the address other nodes use to reach this node.
pub const NODE_ADDRESS_FILE: &str = "node_address";

pub struct DnsService<'a> {
    conf_path: String,
    execer: &'a Box<dyn ShellExec>,
}

impl<'a> DnsService<'a> {
    pub fn new(conf_path: &str, execer: &'a Box<dyn ShellExec>) -> Self {
        DnsService {
            conf_path: conf_path.to_string(),
            execer,
        }
    }

    fn lock<T>(&self, cb: Box<dyn FnOnce() -> Result<T, Box<dyn Error>>>) -> Result<T, SkateError> {
        let result = lock_file(&format!("{}/lock", self.conf_path), cb)?;
        Ok(result)
    }

    fn ensure_skatelet_dns_conf_dir(&self) {
        let conf_path = Path::new(&self.conf_path);

        fs::create_dir_all(conf_path).unwrap();
    }

    fn retry<T>(
        retries: u32,
        f: impl Fn() -> Result<T, (bool, Box<dyn Error>)>,
    ) -> Result<T, Box<dyn Error>> {
        for _ in 0..(retries - 1) {
            let result = f();
            match result {
                Ok(ok) => return Ok(ok),
                Err((cont, err)) => {
                    if !cont {
                        return Err(err);
                    }

                    warn!("retrying due to {}", err)
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        match f() {
            Ok(ok) => Ok(ok),
            Err((_, err)) => Err(err),
        }
    }

    pub fn add_misc_host(&self, ip: String, domain: String, tag: String) -> Result<(), SkateError> {
        self.ensure_skatelet_dns_conf_dir();
        let log_tag = "add_misc_host";

        info!("{} dns add for {} {} # {}", log_tag, domain, ip, tag);

        let addnhosts_path = Path::new(&self.conf_path).join("addnhosts");

        self.lock(Box::new(move || {
            // scope to make sure files closed after
            {
                debug!("{} updating hosts file", log_tag);
                // create or open
                let mut addhosts_file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(addnhosts_path)
                    .map_err(|e| anyhow!("failed to open addnhosts file: {}", e))?;

                // write with comment for now
                writeln!(addhosts_file, "{} {} # {}", ip, domain, tag)
                    .map_err(|e| anyhow!("failed to write host to file: {}", e))?;
            }

            Ok(())
        }))
    }

    pub fn add(&self, container_id: String, supplied_ip: Option<String>) -> Result<(), SkateError> {
        self.ensure_skatelet_dns_conf_dir();
        let log_tag = format!("{}::add", container_id);

        info!("{} dns add for {} {:?}", log_tag, container_id, supplied_ip);

        // TODO - store pod info in store, if no info, break retry loop
        let result = Self::retry(10, || {
            debug!("{} inspecting container {}", log_tag, container_id);
            let output = self
                .execer
                .exec(
                    "timeout",
                    &[
                        PODMAN_INSPECT_TIMEOUT,
                        "podman",
                        "inspect",
                        container_id.as_str(),
                    ],
                    None,
                )
                .map_err(|e| (true, e))?;
            let container_json: serde_json::Value = serde_json::from_str(&output)
                .map_err(|e| anyhow!("failed to parse podman inspect output: {}", e))
                .map_err(|e| (false, e.into()))?;
            // it's only the infra container that has the skate network
            // and ip
            let is_infra = container_json[0]["IsInfra"].as_bool().unwrap();
            if !is_infra {
                warn!("{} not infra container", log_tag);
                return Err((false, "not infra container".into()));
            }

            let ip = Self::pod_ip(&container_json[0], || self.node_address());

            let pod = container_json[0]["Pod"].as_str();
            if pod.is_none() {
                warn!("{} no pod found", log_tag);
                return Err((false, "no pod found".into()));
            }

            debug!("{} inspecting pod", log_tag);
            let output = self
                .execer
                .exec(
                    "timeout",
                    &[
                        PODMAN_INSPECT_TIMEOUT,
                        "podman",
                        "pod",
                        "inspect",
                        pod.unwrap(),
                    ],
                    None,
                )
                .map_err(|e| (true, e))?;
            let pod_json: serde_json::Value = serde_json::from_str(&output)
                .map_err(|e| anyhow!("failed to parse podman pod inspect output: {}", e))
                .map_err(|e| (false, e.into()))?;
            Ok((ip, pod_json))
        });

        let (extracted_ip, json) = match result {
            Ok((extracted_ip, json)) => (extracted_ip, json),
            Err(err) => {
                if err.to_string().ends_with("not infra container") {
                    return Ok(());
                }
                return Err(err.into());
            }
        };

        let ip = match supplied_ip {
            Some(ip) => Some(ip),
            None => extracted_ip,
        };

        if ip.is_none() {
            warn!("{} no ip supplied or found for network 'skate'", log_tag);
            return Ok(());
        }
        let ip = ip.unwrap();

        let json = if json.is_array() {
            json[0].clone()
        } else {
            json
        };

        let labels = json["Labels"].as_object().unwrap();
        let ns = labels[&SkateLabels::Namespace.to_string()]
            .as_str()
            .ok_or_else(|| anyhow!("missing {} label", SkateLabels::Namespace))?;
        let label = |l: SkateLabels| labels.get(&l.to_string()).and_then(|v| v.as_str());

        let Some(domains) = Self::record_names(ns, label) else {
            info!("not a daemonset, deployment or statefulset, skipping");
            return Ok(());
        };
        let addnhosts_path = Path::new(&self.conf_path).join("addnhosts");

        let container_id_cpy = container_id.clone();
        // Do stuff
        let result = self.lock(Box::new(move || {
            // scope to make sure files closed after
            {
                debug!("{} updating hosts file", log_tag);
                // create or open
                let mut addhosts_file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(addnhosts_path)
                    .map_err(|e| anyhow!("failed to open addnhosts file: {}", e))?;

                // write with comment for now
                for domain in &domains {
                    writeln!(addhosts_file, "#{} {} # {}", ip, domain, container_id_cpy)
                        .map_err(|e| anyhow!("failed to write host to file: {}", e))?;
                }
            }

            Ok(())
        }));

        if result.is_ok() {
            spawn_orphan_process("skatelet", ["dns", "enable", &container_id]);
        }
        result
    }

    /// The names a pod in namespace `ns` gets, from its labels (`label` reads one): its
    /// workload's `<app>.<ns>.pod.cluster.skate`, and for a StatefulSet pod also its own
    /// `<app>-<n>.<app>.<ns>.pod.cluster.skate` (statefulsets design D3). `None` for a pod
    /// of no DaemonSet, Deployment or StatefulSet.
    fn record_names<'l>(
        ns: &str,
        label: impl Fn(SkateLabels) -> Option<&'l str>,
    ) -> Option<Vec<String>> {
        if let Some(app) = label(SkateLabels::Statefulset) {
            let mut names = vec![format!("{}.{}.pod.cluster.skate", app, ns)];
            if let Some(n) = label(SkateLabels::Replica) {
                names.push(format!("{}-{}.{}.{}.pod.cluster.skate", app, n, app, ns));
            }
            return Some(names);
        }
        let app = label(SkateLabels::Daemonset).or_else(|| label(SkateLabels::Deployment))?;
        Some(vec![format!("{}.{}.pod.cluster.skate", app, ns)])
    }

    /// The address a pod's DNS record points at: its skate network address, or for a
    /// host-network pod the node's address, as in Kubernetes.
    fn pod_ip(container: &Value, node_address: impl FnOnce() -> Option<String>) -> Option<String> {
        Self::extract_skate_ip(container.clone()).or_else(|| {
            if container["HostConfig"]["NetworkMode"].as_str() == Some("host") {
                node_address()
            } else {
                None
            }
        })
    }

    fn node_address(&self) -> Option<String> {
        let path = Path::new(&self.conf_path).with_file_name(NODE_ADDRESS_FILE);
        let address = fs::read_to_string(&path).unwrap_or_default();
        let address = address.trim();
        if address.is_empty() {
            warn!("no node address in {}", path.display());
            return None;
        }
        Some(address.to_string())
    }

    fn extract_skate_ip(json: Value) -> Option<String> {
        json["NetworkSettings"]["Networks"]["skate"]["IPAddress"]
            .as_str()
            .filter(|ip| !ip.is_empty())
            .map(str::to_string)
    }

    pub fn wait_and_enable_healthy(&self, container_id: String) -> Result<(), SkateError> {
        let log_tag = format!("{}::enable", container_id);
        let pod = Self::retry(10, || {
            debug!("{} inspecting container {}", log_tag, container_id);
            let output = self
                .execer
                .exec(
                    "timeout",
                    &[
                        PODMAN_INSPECT_TIMEOUT,
                        "podman",
                        "inspect",
                        container_id.as_str(),
                    ],
                    None,
                )
                .map_err(|e| (true, e))?;
            let json: serde_json::Value = serde_json::from_str(&output)
                .map_err(|e| anyhow!("failed to parse podman inspect output: {}", e))
                .map_err(|e| (false, e.into()))?;
            match json[0]["Pod"].as_str() {
                Some(pod) => Ok(pod.to_string()),
                None => {
                    warn!("{} no pod found", log_tag);
                    Err((false, "no pod found".into()))
                }
            }
        })?;

        let output = Self::retry(10, || {
            debug!("{} inspecting pod", log_tag);
            self.execer
                .exec(
                    "timeout",
                    &[PODMAN_INSPECT_TIMEOUT, "podman", "pod", "inspect", &pod],
                    None,
                )
                .map_err(|e| (true, e))
        })?;
        let pod_json: serde_json::Value = serde_json::from_str(&output)
            .map_err(|e| anyhow!("failed to parse podman pod inspect output: {}", e))?;

        let pod_json = if pod_json.is_array() {
            pod_json[0].clone()
        } else {
            pod_json
        };

        let containers: Vec<_> = pod_json["Containers"]
            .as_array()
            .ok_or_else(|| anyhow!("no pod containers found"))?
            .iter()
            .map(|c| c["Id"].as_str().unwrap())
            .collect();

        if containers.is_empty() {
            warn!("{} no pod containers found", log_tag);
            return Ok(());
        }

        let containers_str = format!("{:?}", containers);
        let args = [
            vec![PODMAN_INSPECT_TIMEOUT, "podman", "inspect"],
            containers,
        ]
        .concat();

        let mut healthy = false;
        // as long as a readiness gate waits for the pod (statefulsets design D3, D6)
        for _ in 0..ENABLE_POLLS {
            debug!("{} inspecting all pod containers", log_tag);
            // a failed or timed out inspect just means not healthy yet
            let json = match self
                .execer
                .exec("timeout", &args, None)
                .map_err(|e| e.to_string())
                .and_then(|output| {
                    serde_json::from_str::<serde_json::Value>(&output).map_err(|e| e.to_string())
                }) {
                Ok(json) => json,
                Err(e) => {
                    warn!("{} inspecting pod containers failed: {}", log_tag, e);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            };

            // Check json for [*].State.Health.Status == "healthy"
            let statuses: Vec<&str> = json
                .as_array()
                .ok_or_else(|| anyhow!("no containers found while inspecting {}", containers_str))?
                .iter()
                .map(|c| {
                    // `Healthcheck` in podman before 4.3
                    c["State"]["Health"]["Status"]
                        .as_str()
                        .or(c["State"]["Healthcheck"]["Status"].as_str())
                        .unwrap_or(c["State"]["Status"].as_str().unwrap_or_else(|| {
                            error!("{} failed to find health status", log_tag);
                            "unknown"
                        }))
                })
                .collect();

            // without a health check, a container reports an empty health status, or
            // (older podman) none, so its state; `starting` and `unhealthy` wait
            if statuses
                .iter()
                .all(|c| matches!(*c, "healthy" | "" | "running"))
            {
                debug!("{} all containers healthy or no healthcheck", log_tag);
                healthy = true;
                break;
            };
            debug!(
                "{} not every container is healthy yet: {:?}",
                log_tag, statuses
            );
            std::thread::sleep(std::time::Duration::from_secs(1));
        }

        if !healthy {
            warn!(
                "{} timed out waiting for all containers to be healthy",
                log_tag
            );
            return Ok(());
        }

        let addnhosts_path = Path::new(&self.conf_path).join("addnhosts");
        let newaddnhosts_path = Path::new(&self.conf_path).join("addnhosts-new");

        self.lock(Box::new(move || {
            // scope to make sure files closed after
            {
                // create or open

                let addhosts_file = OpenOptions::new().read(true).open(addnhosts_path.clone());

                if addhosts_file.is_err() {
                    return Ok(());
                }
                let addhosts_file = addhosts_file?;

                let newaddhosts_file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(newaddnhosts_path.clone())?;

                let reader = BufReader::new(&addhosts_file);
                let mut writer = BufWriter::new(&newaddhosts_file);

                for line in reader.lines() {
                    let line = line?;
                    if line.ends_with(&container_id) {
                        debug!("{} enabling dns entry for {}", log_tag, container_id);
                        writeln!(writer, "{}", line.trim().trim_start_matches('#'))?;
                    } else {
                        writeln!(writer, "{}", line)?;
                    }
                }
            }
            debug!("{} replacing hosts file", log_tag);
            fs::rename(&newaddnhosts_path, &addnhosts_path)?;
            Ok(())
        }))
    }

    // remove prints the ip of any dns entry that the container or pod had
    pub fn remove(
        &self,
        container_id: Option<String>,
        pod_id: Option<String>,
    ) -> Result<(), SkateError> {
        let tag = {
            if let Some(id) = container_id {
                id
            } else if pod_id.is_some() {
                // get infra container
                let output =
                    self.execer
                        .exec("podman", &["pod", "inspect", &pod_id.unwrap()], None)?;
                let json: serde_json::Value = serde_json::from_str(&output)
                    .map_err(|e| anyhow!("failed to parse podman inspect output: {}", e))?;
                match infra_container_id(&json) {
                    Some(id) => id,
                    // a pod without an infra container has no DNS entry
                    None => return Ok(()),
                }
            } else {
                return Err(anyhow!("no container or pod id supplied").into());
            }
        };

        let log_tag = format!("{}::remove", tag);
        info!("{} removing dns entry for {}", log_tag, tag);
        self.ensure_skatelet_dns_conf_dir();
        let addnhosts_path = Path::new(&self.conf_path).join("addnhosts");
        let newaddnhosts_path = Path::new(&self.conf_path).join("addnhosts-new");

        // Do stuff
        self.lock(Box::new(move || {
            // scope to make sure files closed after
            {
                // create or open

                let addhosts_file = OpenOptions::new().read(true).open(addnhosts_path.clone());

                if addhosts_file.is_err() {
                    return Ok(());
                }
                let addhosts_file = addhosts_file?;

                let newaddhosts_file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(newaddnhosts_path.clone())?;

                let reader = BufReader::new(&addhosts_file);
                let mut writer = BufWriter::new(&newaddhosts_file);

                // a StatefulSet pod has two lines with the same address
                let mut printed = std::collections::HashSet::new();
                for line in reader.lines() {
                    let line = line?;
                    if !line.ends_with(&tag) {
                        writeln!(writer, "{}", line)?;
                    } else {
                        // ip is first column
                        let ip = line.split_whitespace().next().unwrap();
                        if printed.insert(ip.trim_start_matches('#').to_string()) {
                            println!("{}", ip);
                        }
                    }
                }
            }
            debug!("{} replacing hosts file", log_tag);
            fs::rename(&newaddnhosts_path, &addnhosts_path)?;
            Ok(())
        }))
    }

    pub fn reload(&self) -> Result<(), SkateError> {
        let id = self.execer.exec(
            "podman",
            &[
                "ps",
                "--filter",
                "label=skate.io/namespace=skate",
                "--filter",
                "label=skate.io/daemonset=coredns",
                "-q",
            ],
            None,
        )?;

        if id.is_empty() {
            return Err(anyhow!("no coredns container found").into());
        }

        // doesn't seem to work
        let _ = self
            .execer
            .exec("podman", &["kill", "--signal", "HUP", &id], None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::exec::RecordingExec;
    use crate::test_helpers::tempdir::TempDir;

    const ENTRY: &str = "#10.0.0.1 app.ns.pod.cluster.skate # C";

    fn container_json() -> &'static str {
        r#"[{"Pod":"P"}]"#
    }
    fn pod_json() -> &'static str {
        r#"{"Containers":[{"Id":"C"},{"Id":"D"}]}"#
    }
    fn health_json() -> &'static str {
        r#"[{"State":{"Status":"running"}},{"State":{"Status":"running"}}]"#
    }

    fn setup() -> TempDir {
        let dir = TempDir::new();
        fs::write(dir.path().join("addnhosts"), format!("{}\n", ENTRY)).unwrap();
        dir
    }

    fn run(dir: &TempDir, exec: &RecordingExec) -> Result<(), SkateError> {
        let boxed: Box<dyn ShellExec> = Box::new(exec.clone());
        DnsService::new(dir.path().to_str().unwrap(), &boxed).wait_and_enable_healthy("C".into())
    }

    fn hosts(dir: &TempDir) -> String {
        fs::read_to_string(dir.path().join("addnhosts")).unwrap()
    }

    #[test]
    fn enable_survives_a_timed_out_inspect() {
        let dir = setup();
        let exec = RecordingExec::with_responses(&[container_json(), pod_json(), health_json()])
            .fail_first("podman inspect C", 1);
        run(&dir, &exec).unwrap();
        assert_eq!(hosts(&dir).trim(), ENTRY.trim_start_matches('#'));
    }

    #[test]
    fn enable_keeps_polling_when_a_health_inspect_fails() {
        let dir = setup();
        let exec = RecordingExec::with_responses(&[container_json(), pod_json(), health_json()])
            .fail_first("podman inspect C D", 1);
        run(&dir, &exec).unwrap();
        assert_eq!(hosts(&dir).trim(), ENTRY.trim_start_matches('#'));
    }

    #[test]
    fn enable_waits_while_a_container_is_starting() {
        let dir = setup();
        let starting = r#"[{"State":{"Status":"running"}},{"State":{"Status":"running","Health":{"Status":"starting"}}}]"#;
        let healthy = r#"[{"State":{"Status":"running"}},{"State":{"Status":"running","Health":{"Status":"healthy"}}}]"#;
        let exec =
            RecordingExec::with_responses(&[container_json(), pod_json(), starting, healthy]);
        run(&dir, &exec).unwrap();
        let inspects = exec
            .calls()
            .iter()
            .filter(|c| c.ends_with("podman inspect C D"))
            .count();
        assert_eq!(inspects, 2, "enabled while starting: {:?}", exec.calls());
        assert_eq!(hosts(&dir).trim(), ENTRY.trim_start_matches('#'));
    }

    #[test]
    fn enable_and_remove_handle_both_lines_of_a_statefulset_pod() {
        let dir = TempDir::new();
        let lines = "#10.0.0.1 db.web.pod.cluster.skate # C\n#10.0.0.1 db-0.db.web.pod.cluster.skate # C\n#10.0.0.2 app.web.pod.cluster.skate # X\n";
        fs::write(dir.path().join("addnhosts"), lines).unwrap();
        let exec = RecordingExec::with_responses(&[container_json(), pod_json(), health_json()]);
        run(&dir, &exec).unwrap();
        assert_eq!(
            hosts(&dir),
            "10.0.0.1 db.web.pod.cluster.skate # C\n10.0.0.1 db-0.db.web.pod.cluster.skate # C\n#10.0.0.2 app.web.pod.cluster.skate # X\n"
        );
        let boxed: Box<dyn ShellExec> = Box::new(RecordingExec::default());
        DnsService::new(dir.path().to_str().unwrap(), &boxed)
            .remove(Some("C".into()), None)
            .unwrap();
        assert_eq!(hosts(&dir), "#10.0.0.2 app.web.pod.cluster.skate # X\n");
    }

    #[test]
    fn a_statefulset_pod_gets_its_own_name_and_its_workload_s() {
        let labels = |pairs: &'static [(&'static str, &'static str)]| {
            move |l: SkateLabels| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == l.to_string())
                    .map(|(_, v)| *v)
            }
        };
        assert_eq!(
            DnsService::record_names(
                "web",
                labels(&[("skate.io/statefulset", "db"), ("skate.io/replica", "1")])
            ),
            Some(vec![
                "db.web.pod.cluster.skate".to_string(),
                "db-1.db.web.pod.cluster.skate".to_string()
            ])
        );
        assert_eq!(
            DnsService::record_names("web", labels(&[("skate.io/deployment", "api")])),
            Some(vec!["api.web.pod.cluster.skate".to_string()])
        );
        assert_eq!(DnsService::record_names("web", labels(&[])), None);
    }

    #[test]
    fn enable_inspects_with_a_five_second_timeout() {
        let dir = setup();
        let exec = RecordingExec::with_responses(&[container_json(), pod_json(), health_json()]);
        run(&dir, &exec).unwrap();
        let calls = exec.calls();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|c| c.starts_with("timeout 5 podman ")));
    }

    fn infra(network_mode: &str, networks: serde_json::Value) -> Value {
        serde_json::json!({
            "HostConfig": {"NetworkMode": network_mode},
            "NetworkSettings": {"Networks": networks},
        })
    }

    // podman 4.9 and 5.8 print this for the infra container of a hostNetwork pod
    fn host_network() -> Value {
        infra(
            "host",
            serde_json::json!({"host": {"IPAddress": "", "NetworkID": "host", "Gateway": ""}}),
        )
    }

    #[test]
    fn a_pod_on_the_skate_network_uses_its_own_address() {
        let pod = infra(
            "bridge",
            serde_json::json!({"skate": {"IPAddress": "20.1.0.5"}}),
        );
        let ip = DnsService::pod_ip(&pod, || panic!("node address read"));
        assert_eq!(ip.as_deref(), Some("20.1.0.5"));
    }

    #[test]
    fn a_host_network_pod_uses_the_node_address() {
        let ip = DnsService::pod_ip(&host_network(), || Some("192.168.1.216".into()));
        assert_eq!(ip.as_deref(), Some("192.168.1.216"));
    }

    #[test]
    fn a_container_without_networks_gets_no_record() {
        let container = serde_json::json!({"HostConfig": {"NetworkMode": "none"}});
        assert_eq!(
            DnsService::pod_ip(&container, || panic!("node address read")),
            None
        );
    }

    #[test]
    fn a_pod_on_another_network_gets_no_record() {
        let pod = infra(
            "bridge",
            serde_json::json!({"podman": {"IPAddress": "10.88.0.2"}}),
        );
        assert_eq!(
            DnsService::pod_ip(&pod, || Some("192.168.1.216".into())),
            None
        );
    }

    #[test]
    fn node_address_is_read_next_to_the_dns_directory() {
        let dir = TempDir::new();
        let dns = dir.path().join("dns");
        let exec: Box<dyn ShellExec> = Box::new(RecordingExec::with_responses(&[]));
        let svc = DnsService::new(dns.to_str().unwrap(), &exec);
        assert_eq!(svc.node_address(), None);
        fs::write(dir.path().join(NODE_ADDRESS_FILE), "192.168.1.216\n").unwrap();
        assert_eq!(svc.node_address().as_deref(), Some("192.168.1.216"));
    }
}

/// The infra container of a pod from `podman pod inspect`, which prints an object (podman
/// 4) or a list of one (podman 5). `None` if the pod has none.
fn infra_container_id(inspected: &serde_json::Value) -> Option<String> {
    let pod = match inspected {
        serde_json::Value::Array(pods) => pods.first()?,
        pod => pod,
    };
    pod["InfraContainerID"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod infra_container_tests {
    use super::*;

    #[test]
    fn infra_container_id_reads_podman_4_and_5_output() {
        let pod = serde_json::json!({"InfraContainerID": "abc"});
        assert_eq!(infra_container_id(&pod).as_deref(), Some("abc"));
        let pods = serde_json::json!([{"InfraContainerID": "abc"}]);
        assert_eq!(infra_container_id(&pods).as_deref(), Some("abc"));
        let host_network = serde_json::json!([{"InfraContainerID": ""}]);
        assert_eq!(infra_container_id(&host_network), None);
    }
}
