use crate::admission::Policy;
use crate::exec::ShellExec;
use crate::skatelet::database::resource::{self, ResourceType};
use crate::supported_resources::SupportedResources;
use crate::util::apply_play;
use crate::util::{SkateLabels, get_skate_label_value};
use anyhow::anyhow;
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use sqlx::SqlitePool;
use std::error::Error;

/// Whether a pod was applied directly rather than generated from a workload.
pub fn is_standalone_pod(pod: &Pod) -> bool {
    [
        SkateLabels::Deployment,
        SkateLabels::Statefulset,
        SkateLabels::Daemonset,
        SkateLabels::Cronjob,
    ]
    .iter()
    .all(|l| get_skate_label_value(&pod.metadata.labels, l).is_none())
}

/// The name and namespace a pod record is stored under: its unqualified `skate.io/name`
/// (falling back to `metadata.name` without the `.<namespace>` suffix) and namespace.
fn record_name(pod: &Pod) -> (String, String) {
    let ns = get_skate_label_value(&pod.metadata.labels, &SkateLabels::Namespace)
        .or(pod.metadata.namespace.clone())
        .unwrap_or_default();
    let name =
        get_skate_label_value(&pod.metadata.labels, &SkateLabels::Name).unwrap_or_else(|| {
            let name = pod.metadata.name.clone().unwrap_or_default();
            name.strip_suffix(&format!(".{ns}"))
                .map(str::to_string)
                .unwrap_or(name)
        });
    (name, ns)
}

/// Stores a directly applied pod's manifest so `skate get pods` can find its original.
/// Pods generated from workloads are not stored: their workload is. The `nodeselector/*`
/// and `requests/*`
/// labels the scheduler adds after hashing are dropped, so the record is the hashed pod.
pub async fn store_standalone_pod(db: &SqlitePool, pod: &Pod) -> Result<(), Box<dyn Error>> {
    if !is_standalone_pod(pod) {
        return Ok(());
    }
    let mut pod = pod.clone();
    if let Some(labels) = pod.metadata.labels.as_mut() {
        labels.retain(|k, _| {
            !k.starts_with("nodeselector/")
                && !k.starts_with(crate::spec::node_helpers::REQUESTS_LABEL_PREFIX)
        });
    }
    let (name, namespace) = record_name(&pod);
    let hash = get_skate_label_value(&pod.metadata.labels, &SkateLabels::Hash).unwrap_or_default();
    let object = resource::Resource {
        name,
        namespace,
        resource_type: ResourceType::Pod,
        manifest: serde_json::to_value(&pod)?,
        hash,
        generation: pod.metadata.generation.unwrap_or(1).max(1),
        ..Default::default()
    };
    resource::upsert_resource(db, &object).await?;
    Ok(())
}

/// Removes a deleted pod's stored manifest, if it has one.
pub async fn forget_pod(db: &SqlitePool, pod: &Pod) -> Result<(), Box<dyn Error>> {
    let (name, namespace) = record_name(pod);
    resource::delete_resource(db, &ResourceType::Pod, &name, &namespace).await?;
    Ok(())
}

/// How many pods (and, in a namespace delete, resources) a node removes at once.
pub const DELETE_CONCURRENCY: usize = 8;

pub struct PodController {
    execer: Box<dyn ShellExec>,
}

impl PodController {
    pub fn new(execer: Box<dyn ShellExec>) -> Self {
        PodController { execer }
    }

    /// Plays the pod, handing podman the `configmaps` it references (resolved from its
    /// namespace by the caller).
    pub fn apply(
        &self,
        pod: &Pod,
        policy: &Policy,
        configmaps: &[ConfigMap],
    ) -> Result<(), Box<dyn Error>> {
        apply_play(
            &self.execer,
            policy,
            &SupportedResources::Pod(pod.clone()),
            configmaps,
        )
    }

    pub fn delete(&self, pod: &Pod, grace_period: Option<usize>) -> Result<(), Box<dyn Error>> {
        let name = pod.metadata.name.as_ref().unwrap();
        self.delete_podman_pod(name, grace_period)
    }

    pub fn delete_podman_pods(
        &self,
        ids: Vec<&str>,
        grace_period: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        // Up to DELETE_CONCURRENCY at once: each pod's removal is a dozen podman
        // commands, mostly waiting, so one at a time is slow for big workloads.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failures = std::sync::Mutex::new(vec![]);
        std::thread::scope(|scope| {
            for _ in 0..DELETE_CONCURRENCY.min(ids.len()) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(id) = ids.get(i) else { break };
                        if let Err(e) = self.delete_podman_pod(id, grace_period) {
                            failures.lock().unwrap().push(e.to_string());
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();

        if !failures.is_empty() {
            let mut err = anyhow!("failures when removing pods");
            err = failures.iter().fold(err, |a, b| a.context(b.clone()));
            return Err(err.into());
        }
        Ok(())
    }

    fn delete_podman_pod(
        &self,
        id: &str,
        grace_period: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        if id.is_empty() {
            return Err(anyhow!("no metadata.name found").into());
        }

        // Remove the pod's DNS address and disable it from its owning deployment's
        // IPVS set before removing the pod. All commands use fixed argv.
        let pod_name = id;
        // Best effort: a failed DNS cleanup mustn't stop the pod being removed (it would
        // then block its own replacement).
        let ips = match self
            .execer
            .exec("skatelet", &["dns", "remove", "--pod-id", pod_name], None)
        {
            Ok(ips) => ips,
            Err(e) => {
                eprintln!("warning: dns cleanup failed: {e}");
                String::new()
            }
        };
        let labels = self.execer.exec(
            "podman",
            &[
                "pod",
                "inspect",
                pod_name,
                "--format={{index .Labels \"skate.io/deployment\"}}",
            ],
            None,
        )?;
        if !labels.trim().is_empty() && labels.trim() != "<no value>" {
            let namespace = self.execer.exec(
                "podman",
                &[
                    "pod",
                    "inspect",
                    pod_name,
                    "--format={{index .Labels \"skate.io/namespace\"}}",
                ],
                None,
            )?;
            // labels come from the pod, so validate before they reach argv or a unit name
            crate::validation::validate_namespaced_name(labels.trim(), namespace.trim())?;
            let deployment = format!("{}.{}", labels.trim(), namespace.trim());
            let ips: Vec<_> = ips.split_whitespace().collect();
            // A deployment needn't have a Service of the same name, and then there's no
            // keepalived config: nothing to clean up, and nothing to warn about.
            let conf = format!(
                "{}/keepalived/{}.conf",
                crate::skatelet::VAR_PATH,
                deployment
            );
            let has_service = || self.execer.exec("test", &["-f", &conf], None).is_ok();
            if !ips.is_empty() && has_service() {
                // Best effort, like the DNS cleanup: failing here would leave the pod running.
                let mut argv = vec!["ipvs", "disable-ip", &deployment];
                argv.extend(ips);
                let disabled = self.execer.exec("skatelet", &argv, None).and_then(|_| {
                    self.execer.exec(
                        "systemctl",
                        &["start", crate::controllers::service::IPVSMON_UNIT],
                        None,
                    )
                });
                if let Err(e) = disabled {
                    eprintln!("warning: ipvs cleanup failed: {e}");
                }
            }
        }

        let grace = grace_period.unwrap_or(10);

        let grace_str = format!("{}", grace);
        println!("gracefully stopping {}", id);

        let containers = self.execer.exec(
            "podman",
            &[
                "pod",
                "inspect",
                id,
                "--format={{range.Containers}}{{.Id}} {{end}}",
            ],
            None,
        )?;
        let containers = containers.split_ascii_whitespace().collect();

        let _ = self
            .execer
            .exec("podman", &["pod", "kill", "--signal", "SIGTERM", id], None);

        let args = [vec![&grace_str, "podman", "wait"], containers].concat();
        let result = self.execer.exec("timeout", &args, None);

        if result.is_err() {
            log::debug!("waiting for {} to stop: {}", id, result.unwrap_err());
            eprintln!("warning: didn't stop within {grace}s, so it was killed");
        }

        println!("removing {}", id);

        let rm_cmd = [vec!["pod", "rm", "--force"], vec![&id]].concat();

        let output = match self.execer.exec("podman", &rm_cmd, None) {
            Ok(output) => output,
            // podman 4.9 can remove the pod and then fail on its cgroup, when systemd has
            // already collected the empty pod slice ("Unit machine-libpod_pod_<id>.slice not
            // loaded"). The pod is gone, so that is not a failed delete.
            Err(e)
                if self
                    .execer
                    .exec("podman", &["pod", "exists", id], None)
                    .is_err() =>
            {
                log::debug!("{} removed, ignoring: {}", id, e);
                String::new()
            }
            Err(e) => return Err(e),
        };

        if !output.is_empty() {
            println!("{}", output);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::exec::RecordingExec;

    #[test]
    fn workload_pods_are_not_standalone() {
        let pod = |label: &str| -> Pod {
            serde_yaml::from_str(&format!(
                "apiVersion: v1\nkind: Pod\nmetadata: {{name: p.web, labels: {{{label}}}}}\n"
            ))
            .unwrap()
        };
        assert!(is_standalone_pod(&pod("app: x")));
        for label in [
            "skate.io/statefulset: db",
            "skate.io/deployment: db",
            "skate.io/daemonset: db",
            "skate.io/cronjob: db",
        ] {
            assert!(!is_standalone_pod(&pod(label)), "{label}");
        }
    }

    #[test]
    fn failed_dns_cleanup_does_not_stop_the_pod_delete() {
        let execer = RecordingExec::with_responses(&[]).fail_on("skatelet dns remove");
        PodController::new(Box::new(execer.clone()))
            .delete_podman_pod("dms-coredns-node-1.skate", None)
            .unwrap();
        let calls = execer.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("podman pod stop")
                || c.starts_with("podman pod rm")
                || c.starts_with("podman pod kill")),
            "{calls:?}"
        );
    }

    #[test]
    fn deleting_deployment_pod_disables_ips_and_starts_sync_without_shell() {
        let execer =
            RecordingExec::with_responses(&["10.0.0.4\n", "web", "default", "", "", "", ""]);
        PodController::new(Box::new(execer.clone()))
            .delete_podman_pod("pod-id", None)
            .unwrap();
        let calls = execer.calls();
        assert!(calls.contains(&"skatelet dns remove --pod-id pod-id".into()));
        assert!(calls.contains(&"skatelet ipvs disable-ip web.default 10.0.0.4".into()));
        assert!(calls.contains(&"systemctl start skate-ipvsmon.service".into()));
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("sh -c") || c.contains("ExecStart"))
        );
    }

    // A deployment needn't have a Service of the same name, and then there is no
    // keepalived config: the IPVS cleanup is skipped and the pod is still removed.
    #[test]
    fn deployment_pod_without_a_service_skips_ipvs_cleanup() {
        let execer = RecordingExec::with_responses(&["10.0.0.4\n", "web", "default"])
            .fail_on("test -f /var/lib/skate/keepalived/web.default.conf");
        PodController::new(Box::new(execer.clone()))
            .delete_podman_pod("pod-id", None)
            .unwrap();
        let calls = execer.calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("skatelet ipvs") || c.starts_with("systemctl start")),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("podman pod rm")),
            "{calls:?}"
        );
    }

    // If the cleanup itself fails, the pod must still be removed.
    #[test]
    fn deployment_pod_with_failed_ipvs_cleanup_is_still_deleted() {
        for failing in [
            "systemctl start skate-ipvsmon.service",
            "skatelet ipvs disable-ip web.default",
        ] {
            let execer =
                RecordingExec::with_responses(&["10.0.0.4\n", "web", "default", "", "", "", ""])
                    .fail_on(failing);
            PodController::new(Box::new(execer.clone()))
                .delete_podman_pod("pod-id", None)
                .unwrap_or_else(|e| panic!("{failing}: {e}"));
            let calls = execer.calls();
            assert!(
                calls.iter().any(|c| c.starts_with("podman pod rm")),
                "{failing}: {calls:?}"
            );
        }
    }

    #[test]
    fn pod_gone_after_failed_rm_is_deleted() {
        // podman 4.9: `pod rm` removes the pod, then fails because systemd already collected
        // its slice; `pod exists` then fails too, since the pod is gone.
        let execer = RecordingExec::default()
            .fail_on("podman pod rm --force pod-id")
            .fail_on("podman pod exists pod-id");
        PodController::new(Box::new(execer.clone()))
            .delete_podman_pod("pod-id", None)
            .unwrap();
        assert!(
            execer
                .calls()
                .contains(&"podman pod exists pod-id".to_string())
        );
    }

    #[test]
    fn failed_rm_of_a_pod_that_still_exists_is_an_error() {
        let execer = RecordingExec::default().fail_on("podman pod rm --force pod-id");
        assert!(
            PodController::new(Box::new(execer))
                .delete_podman_pod("pod-id", None)
                .is_err()
        );
    }
    #[test]
    fn a_workloads_pods_are_removed_up_to_8_at_once() {
        use crate::test_helpers::exec::InFlight;
        let in_flight = InFlight::default();
        let execer = RecordingExec::default().slow_on(
            "podman pod rm",
            std::time::Duration::from_millis(50),
            in_flight.clone(),
        );
        let ids: Vec<String> = (0..20).map(|i| format!("pod-{i}")).collect();
        PodController::new(Box::new(execer.clone()))
            .delete_podman_pods(ids.iter().map(String::as_str).collect(), None)
            .unwrap();
        assert_eq!(in_flight.max(), 8);
        let removed = execer
            .calls()
            .iter()
            .filter(|c| c.starts_with("podman pod rm"))
            .count();
        assert_eq!(removed, 20);
    }
}
