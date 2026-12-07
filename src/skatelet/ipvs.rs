use crate::deps::{With, WithDB};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::VAR_PATH;
use crate::skatelet::database::resource::{Resource, ResourceType, list_resources_by_type};
use crate::util::NamespacedName;
use crate::validation::parse_fqn;
use anyhow::anyhow;
use clap::{Args, Subcommand};
use handlebars::Handlebars;
use itertools::Itertools;
use k8s_openapi::api::core::v1::Service;
use log::{error, info};
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::fs;
use std::fs::OpenOptions;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::prelude::*;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};

const TERMINATED_MAX_AGE: i64 = 300; // seconds
const CLEANUP_INTERVAL: i64 = 30; //seconds

#[derive(Clone, Debug, Subcommand)]
pub enum Commands {
    #[command(about = "synchronise every service's ips with keepalived")]
    SyncAll,
    #[command(about = "disable a service's target ips")]
    DisableIp(DisableIpArgs),
}

#[derive(Debug, Args)]
pub struct IpvsArgs {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Debug, Args)]
pub struct DisableIpArgs {
    host: String,
    ips: Vec<String>,
}

pub trait IPVSDeps: With<dyn ShellExec> + WithDB {}

pub struct IPVS<D: IPVSDeps> {
    pub deps: D,
}

/// Where the sync keeps keepalived configs and its per-service state.
pub(crate) struct IpvsPaths {
    pub keepalived_dir: PathBuf,
    pub run_dir: PathBuf,
}

impl Default for IpvsPaths {
    fn default() -> Self {
        IpvsPaths {
            keepalived_dir: Path::new(VAR_PATH).join("keepalived"),
            run_dir: PathBuf::from("/run"),
        }
    }
}

/// A host:port's addresses as the node's resolver returns them.
fn resolve(domain: &str) -> HashSet<String> {
    domain
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip().to_string()).collect())
        .unwrap_or_default()
}

impl<D: IPVSDeps> IPVS<D> {
    pub async fn ipvs(&self, args: IpvsArgs) -> Result<(), SkateError> {
        match args.command {
            Commands::SyncAll => {
                let execer = With::<dyn ShellExec>::get(&self.deps);
                sync_all(
                    &self.deps.get_db(),
                    execer.as_ref(),
                    &IpvsPaths::default(),
                    &resolve,
                )
                .await
            }
            Commands::DisableIp(args) => {
                // args.host is the fqn of the deployment, and ends up in a file name
                let name = parse_fqn("deployment", &args.host)?;
                IpvsPaths::default().terminated_add(&name.to_string(), &args.ips)
            }
        }
    }
}

/// Syncs every Service in the db with keepalived, removes the configs of Services that
/// are gone, and reloads keepalived once if anything changed. A Service that can't be
/// synced is logged and skipped so it can't hold up the others.
pub(crate) async fn sync_all(
    db: &SqlitePool,
    execer: &dyn ShellExec,
    paths: &IpvsPaths,
    resolve: &dyn Fn(&str) -> HashSet<String>,
) -> Result<(), SkateError> {
    let services = list_resources_by_type(db, &ResourceType::Service).await?;
    let mut changed = false;
    let mut known = HashSet::new();
    for record in &services {
        let name = NamespacedName::new(&record.name, &record.namespace);
        known.insert(format!("{}.conf", name));
        match sync_service(paths, &name, record, resolve) {
            Ok(c) => changed |= c,
            Err(e) => error!("failed to sync service {}: {}", name, e),
        }
    }
    changed |= remove_orphan_confs(paths, &known)?;
    if changed {
        execer.exec("systemctl", &["reload", "keepalived"], None)?;
    }
    Ok(())
}

/// Removes keepalived configs named like a service (`<name>.<namespace>.conf`) that
/// aren't in `known`. Returns whether any were removed.
fn remove_orphan_confs(paths: &IpvsPaths, known: &HashSet<String>) -> Result<bool, SkateError> {
    let mut removed = false;
    let entries = match fs::read_dir(&paths.keepalived_dir) {
        Ok(e) => e,
        Err(_) => return Ok(false),
    };
    for entry in entries {
        let file_name = entry?.file_name().to_string_lossy().to_string();
        let Some(stem) = file_name.strip_suffix(".conf") else {
            continue;
        };
        if parse_fqn("service", stem).is_err() || known.contains(&file_name) {
            continue;
        }
        info!("removing keepalived config of deleted service {}", stem);
        fs::remove_file(paths.keepalived_dir.join(&file_name))?;
        removed = true;
    }
    Ok(removed)
}

/// Rewrites one Service's keepalived config if its backends changed. Returns whether it did.
fn sync_service(
    paths: &IpvsPaths,
    svc_name: &NamespacedName,
    record: &Resource,
    resolve: &dyn Fn(&str) -> HashSet<String>,
) -> Result<bool, SkateError> {
    let out = paths.keepalived_dir.join(format!("{}.conf", svc_name));
    let mut manifest: Service = serde_json::from_value(record.manifest.clone())?;

    let spec = manifest.spec.clone().unwrap_or_default();
    let host = spec
        .cluster_ip
        .clone()
        .filter(|ip| !ip.is_empty())
        .ok_or_else(|| anyhow!("service has no clusterIP"))?;
    let name = spec
        .selector
        .unwrap_or_default()
        .get("app.kubernetes.io/name")
        .unwrap_or(&"".to_string())
        .clone();
    if name.is_empty() {
        return Err(anyhow!("service selector app.kubernetes.io/name is required").into());
    }
    let ns = manifest
        .metadata
        .namespace
        .clone()
        .unwrap_or("default".to_string());
    let fqn = NamespacedName {
        name,
        namespace: ns.clone(),
    };

    let cleaned = paths.cleanup(&fqn.to_string());

    manifest.metadata.namespace = Some(ns);

    // 80 is just to have a port, could be anything
    let domain = format!("{}.pod.cluster.skate:80", fqn);
    // get all pod ips from dns <args.service_name>.cluster.skate
    info!("looking up ips for {}", &domain);
    let addrs = resolve(&domain);

    let terminating = paths.terminated_list(&fqn.to_string())?;

    // the hash is kept per service (several services can share a selector)
    let something_changed = paths.hash_changed(&addrs, &terminating, &svc_name.to_string())?
        || cleaned
        || !out.exists();
    if !something_changed {
        info!("no changes detected: {:?}", &addrs.into_iter().sorted());
        return Ok(false);
    }

    info!(
        "changes detected, rewriting keepalived config for {} -> {:?}",
        svc_name, &addrs
    );
    // check the old ADD ips in the cache file (remove those with a DEL line)
    let last_result = paths.lastresult_list(&fqn.to_string())?;
    paths.lastresult_save(
        &fqn.to_string(),
        &addrs.iter().cloned().collect::<Vec<String>>(),
    )?;
    // remove deleted items that are in the latest result
    let deleted = terminating
        .iter()
        .filter(|&i| !addrs.contains(i))
        .cloned()
        .collect::<Vec<String>>();

    // find those that are now missing, add those to the cache file under DEL
    let missing_now: Vec<_> = last_result.difference(&addrs).cloned().collect();
    paths.terminated_add(&fqn.to_string(), &missing_now)?;

    let new: Vec<_> = addrs.difference(&last_result).cloned().collect();
    info!("added: {:?}", new);
    info!("deleted: {:?}", missing_now);

    // append newly missing to deleted list
    let deleted = [deleted, missing_now].concat();

    // rewrite keepalived include file
    let mut handlebars = Handlebars::new();
    handlebars.set_strict_mode(true);

    handlebars
        .register_template_string(
            "keepalived",
            include_str!("../resources/keepalived-service.conf"),
        )
        .map_err(|e| anyhow!(e).context("failed to load keepalived file"))?;

    fs::create_dir_all(&paths.keepalived_dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&out)?;
    handlebars.render_to_write(
        "keepalived",
        &json!({
            "host": host,
            "manifest": manifest,
            "target_ips": addrs,
            "deleted_ips": deleted,
        }),
        file,
    )?;
    Ok(true)
}

impl IpvsPaths {
    fn hash_changed(
        &self,
        addrs: &HashSet<String>,
        terminating: &HashSet<String>,
        service_name: &str,
    ) -> Result<bool, SkateError> {
        let mut addrs_hasher = DefaultHasher::new();
        let addrs: Vec<_> = addrs.iter().cloned().sorted().collect();
        addrs.hash(&mut addrs_hasher);

        let mut terminating_hasher = DefaultHasher::new();
        let deleted: Vec<_> = terminating.iter().cloned().sorted().collect();
        deleted.hash(&mut terminating_hasher);

        let new_hash = format!(
            "{:x}|{:x}",
            addrs_hasher.finish(),
            terminating_hasher.finish()
        );
        let hash_file_name = self.run_file(service_name, "hash");

        let old_hash = fs::read_to_string(&hash_file_name).unwrap_or_default();

        let changed = old_hash != new_hash;
        if changed {
            fs::write(&hash_file_name, new_hash)?;
        }
        Ok(changed)
    }

    fn cleanup(&self, service_name: &str) -> bool {
        let cleanup_file = self.run_file(service_name, "cleanup");
        let now = chrono::Utc::now().timestamp();
        let last_run = fs::read_to_string(&cleanup_file)
            .unwrap_or_default()
            .parse::<i64>()
            .unwrap_or_default();
        if now - last_run > CLEANUP_INTERVAL {
            let changed = self
                .cleanup_terminated_list(service_name)
                .unwrap_or_else(|e| {
                    info!("failed to clean up terminated list: {}", e);
                    false
                });

            if let Err(e) = fs::write(cleanup_file, format!("{}", now)) {
                info!("failed to write cleanup file: {}", e);
            };
            return changed;
        }
        false
    }

    fn run_file(&self, service_name: &str, kind: &str) -> PathBuf {
        self.run_dir
            .join(format!("skatelet-ipvsmon-{}.{}", service_name, kind))
    }

    fn lastresult_save(&self, service_name: &str, ips: &[String]) -> Result<(), SkateError> {
        fs::write(self.run_file(service_name, "lastresult"), ips.join("\n"))?;
        Ok(())
    }
    fn lastresult_list(&self, service_name: &str) -> Result<HashSet<String>, SkateError> {
        let contents = match fs::read_to_string(self.run_file(service_name, "lastresult")) {
            Ok(contents) => contents,
            Err(_) => return Ok(HashSet::new()),
        };

        Ok(contents.lines().map(|i| i.to_string()).collect())
    }

    fn terminated_add(&self, service_name: &str, ips: &Vec<String>) -> Result<(), SkateError> {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.run_file(service_name, "terminated"))?;
        for ip in ips {
            file.write_all(format!("{} {}\n", ip, chrono::Utc::now().timestamp()).as_bytes())?;
        }
        Ok(())
    }

    fn terminated_list(&self, service_name: &str) -> Result<HashSet<String>, SkateError> {
        let now = chrono::Utc::now().timestamp();

        let contents = match fs::read_to_string(self.run_file(service_name, "terminated")) {
            Ok(contents) => contents,
            Err(_) => return Ok(HashSet::new()),
        };

        let mut deleted = HashSet::new();

        for line in contents.lines().sorted().rev() {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() != 2 {
                continue;
            }
            let ip = parts[0];
            let ts = parts[1];

            if now - ts.parse::<i64>().map_err(|e| anyhow!(e))? > TERMINATED_MAX_AGE {
                continue;
            }

            if deleted.contains(ip) {
                continue;
            }
            deleted.insert(ip.to_string());
        }

        Ok(deleted)
    }
    // TODO - remove straight away if ipvs active + inactive conns = 0
    fn cleanup_terminated_list(&self, service_name: &str) -> Result<bool, SkateError> {
        info!("cleaning up terminated list for {}", service_name);
        let contents = match fs::read_to_string(self.run_file(service_name, "terminated")) {
            Ok(contents) => contents,
            Err(_) => return Ok(false),
        };

        let mut new_contents = String::new();
        // want DEL lines first

        let now = chrono::Utc::now().timestamp();

        let mut keep_set = HashSet::new();

        let mut changed = false;

        for line in contents.lines().sorted().rev() {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() != 2 {
                continue;
            }
            let ip = parts[0];
            let ts = parts[1].parse::<i64>().map_err(|e| anyhow!(e))?;

            if keep_set.contains(ip) {
                changed = true;
                continue;
            }
            // terminated less than 5 minutes ago
            if now - ts < TERMINATED_MAX_AGE {
                info!(
                    "keeping {} since it was terminated {} seconds ago ( < {} seconds ago )",
                    ip,
                    now - ts,
                    TERMINATED_MAX_AGE,
                );
                keep_set.insert(ip);
                new_contents.push_str(line);
                new_contents.push('\n');
                continue;
            }

            changed = true
        }

        if changed {
            fs::write(self.run_file(service_name, "terminated"), new_contents)?;
        }

        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Commands,
    }

    use crate::skatelet::database::resource::upsert_resource;
    use crate::test_helpers::deps::test_db;
    use crate::test_helpers::exec::RecordingExec;
    use crate::test_helpers::tempdir::TempDir;

    fn paths(dir: &TempDir) -> IpvsPaths {
        IpvsPaths {
            keepalived_dir: dir.path().join("keepalived"),
            run_dir: dir.path().join("run"),
        }
    }

    async fn store_service(db: &SqlitePool, name: &str, cluster_ip: Option<&str>, selector: bool) {
        let mut spec = serde_json::json!({"ports": [{"port": 80}]});
        if let Some(ip) = cluster_ip {
            spec["clusterIP"] = ip.into();
        }
        if selector {
            spec["selector"] = serde_json::json!({"app.kubernetes.io/name": name});
        }
        let record = Resource {
            name: name.to_string(),
            namespace: "web".to_string(),
            resource_type: ResourceType::Service,
            manifest: serde_json::json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": name, "namespace": "web"},
                "spec": spec,
            }),
            ..Default::default()
        };
        upsert_resource(db, &record).await.unwrap();
    }

    fn reloads(exec: &RecordingExec) -> usize {
        exec.calls()
            .iter()
            .filter(|c| *c == "systemctl reload keepalived")
            .count()
    }

    #[tokio::test]
    async fn sync_all_reloads_once_and_only_on_change() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "a", Some("10.30.0.2"), true).await;
        store_service(&db, "b", Some("10.30.0.3"), true).await;
        let ips = |_: &str| HashSet::from(["20.1.0.5".to_string()]);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
        let conf = std::fs::read_to_string(p.keepalived_dir.join("a.web.conf")).unwrap();
        assert!(conf.contains("virtual_server 10.30.0.2 80"), "{conf}");
        assert!(conf.contains("real_server 20.1.0.5 80"), "{conf}");
        assert!(p.keepalived_dir.join("b.web.conf").exists());

        // nothing changed: no reload
        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &ips).await.unwrap();
        assert_eq!(reloads(&exec), 0, "{:?}", exec.calls());

        // one service's backends change: one reload
        let exec = RecordingExec::default();
        let changed = |d: &str| match d.starts_with("a.web") {
            true => HashSet::from(["20.1.0.6".to_string()]),
            false => HashSet::from(["20.1.0.5".to_string()]),
        };
        sync_all(&db, &exec, &p, &changed).await.unwrap();
        assert_eq!(reloads(&exec), 1, "{:?}", exec.calls());
    }

    #[tokio::test]
    async fn sync_all_skips_a_bad_service_and_syncs_the_rest() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        store_service(&db, "noip", None, true).await;
        store_service(&db, "nosel", Some("10.30.0.4"), false).await;
        store_service(&db, "good", Some("10.30.0.5"), true).await;

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert!(p.keepalived_dir.join("good.web.conf").exists());
        assert!(!p.keepalived_dir.join("noip.web.conf").exists());
        assert!(!p.keepalived_dir.join("nosel.web.conf").exists());
        assert_eq!(reloads(&exec), 1);
    }

    #[tokio::test]
    async fn sync_all_removes_configs_of_deleted_services() {
        let db = test_db().await;
        let dir = TempDir::new();
        let p = paths(&dir);
        std::fs::create_dir_all(&p.run_dir).unwrap();
        std::fs::create_dir_all(&p.keepalived_dir).unwrap();
        for f in ["gone.web.conf", "service-ips", "keepalived.conf"] {
            std::fs::write(p.keepalived_dir.join(f), "x").unwrap();
        }

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert!(!p.keepalived_dir.join("gone.web.conf").exists());
        assert!(p.keepalived_dir.join("service-ips").exists());
        assert!(p.keepalived_dir.join("keepalived.conf").exists());
        assert_eq!(reloads(&exec), 1);

        let exec = RecordingExec::default();
        sync_all(&db, &exec, &p, &|_| HashSet::new()).await.unwrap();
        assert_eq!(reloads(&exec), 0);
    }

    #[test]
    fn sync_all_parses() {
        let cli = Cli::try_parse_from(["ipvs", "sync-all"]).unwrap();
        assert!(matches!(cli.command, Commands::SyncAll));
        assert!(Cli::try_parse_from(["ipvs", "sync", "web.default", "10.30.0.2"]).is_err());
    }

    #[test]
    fn sync_service_names_must_be_valid() {
        for bad in [
            "web",
            "../../etc/passwd.default",
            "web.default/../../x",
            "web\n.default",
            "a.b.default",
        ] {
            assert!(parse_fqn("service", bad).is_err(), "{:?}", bad);
        }
    }
}
