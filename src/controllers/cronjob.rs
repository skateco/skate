use crate::admission::{Policy, admit_pod, admit_resource, cronjob_pod};
use crate::controllers::configmap::{ConfigMapFiles, resolve_configmaps};
use crate::cron::cron_to_systemd;
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::skatelet::database::resource;
use crate::skatelet::database::resource::get_resource;
use crate::supported_resources::SupportedResources;
use crate::template;
use crate::util::{NamespacedName, SkateLabels, get_skate_label_value, metadata_name};
use anyhow::anyhow;
use k8s_openapi::api::batch::v1::CronJob;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::Path;

/// Where a run's ConfigMap files are written (openspec add-configmap D2).
const CONFIGMAP_FILES_BASE: &str = "/tmp";

pub struct CronjobController {
    // TODO - get the pod spec from the db
    db: SqlitePool,
    execer: Box<dyn ShellExec>,
}

impl CronjobController {
    pub fn new(db: SqlitePool, execer: Box<dyn ShellExec>) -> Self {
        CronjobController { db, execer }
    }

    pub async fn apply(&self, cron_job: &CronJob, policy: &Policy) -> Result<(), Box<dyn Error>> {
        // admit the job's pod before storing anything or writing units
        admit_resource(policy, &SupportedResources::CronJob(cron_job.clone()))?;

        let ns_name = metadata_name(cron_job);

        let hash = get_skate_label_value(&cron_job.metadata.labels, &SkateLabels::Hash)
            .unwrap_or("".to_string());
        let generation = cron_job.metadata.generation.unwrap_or_default();

        let object = resource::Resource {
            name: ns_name.name.clone(),
            namespace: ns_name.namespace.clone(),
            resource_type: resource::ResourceType::CronJob,
            manifest: serde_json::to_value(cron_job)?,
            hash: hash.clone(),
            generation,
            ..Default::default()
        };
        resource::upsert_resource(&self.db, &object).await?;

        let spec = cron_job.spec.clone().unwrap_or_default();
        let timezone = spec.time_zone.unwrap_or_default();

        let systemd_timer_schedule = cron_to_systemd(&spec.schedule, &timezone)?;

        self.run(&ns_name.name, &ns_name.namespace, true, policy)
            .await?;

        let unit_name = format!("skate-cronjob-{}", &ns_name.to_string());

        ////////////////////////////////////////////////////
        // template cron-pod.service to /var/lib/state/store/cronjob/<name>/systemd.service
        ////////////////////////////////////////////////////

        let output = render_cron_unit(&ns_name, &unit_name)?;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(format!("/etc/systemd/system/{}.service", &unit_name))?;
        file.write_all(output.as_bytes())?;

        ////////////////////////////////////////////////////
        // template cron-pod.timer to /var/lib/state/store/cronjob/<name>/systemd.timer
        ////////////////////////////////////////////////////

        let output = render_cron_timer(&ns_name, &unit_name, &systemd_timer_schedule)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(format!("/etc/systemd/system/{}.timer", &unit_name))?;
        file.write_all(output.as_bytes())?;

        self.execer.exec("systemctl", &["daemon-reload"], None)?;
        self.execer.exec(
            "systemctl",
            &["enable", &format!("{}.timer", &unit_name)],
            None,
        )?;
        self.execer.exec(
            "systemctl",
            &["start", &format!("{}.timer", &unit_name)],
            None,
        )?;
        let _ = self
            .execer
            .exec("systemctl", &["reset-failed", &unit_name], None);

        Ok(())
    }

    // TODO - warn about failures
    pub async fn delete(&self, cron: &CronJob) -> Result<(), Box<dyn Error>> {
        let ns_name = metadata_name(cron);
        let unit_name = format!("skate-cronjob-{}", &ns_name.to_string());
        // systemctl stop skate-cronjob-{}
        let _ = self.execer.exec("systemctl", &["stop", &unit_name], None);

        // systemctl disable skate-cronjob-{}
        let _ = self
            .execer
            .exec("systemctl", &["disable", &unit_name], None);
        // rm /etc/systemd/system/skate-cronjob-{}.service
        let _ = self.execer.exec(
            "rm",
            &[&format!(
                "/etc/systemd/system/skate-cronjob-{}.service",
                &ns_name.to_string()
            )],
            None,
        );
        let _ = self.execer.exec(
            "rm",
            &[&format!(
                "/etc/systemd/system/skate-cronjob-{}.timer",
                &ns_name.to_string()
            )],
            None,
        );
        // systemctl daemon-reload
        let _ = self.execer.exec("systemctl", &["daemon-reload"], None)?;
        // systemctl reset-failed
        let _ = self.execer.exec("systemctl", &["reset-failed"], None)?;

        resource::delete_resource(
            &self.db,
            &resource::ResourceType::CronJob,
            &ns_name.name,
            &ns_name.namespace,
        )
        .await?;

        Ok(())
    }

    /// Runs a job from the stored cronjob. The pod is admitted again here, since the policy
    /// may have changed since the cronjob was applied.
    pub async fn run(
        &self,
        name: &str,
        ns: &str,
        wait: bool,
        policy: &Policy,
    ) -> Result<(), SkateError> {
        let resource = get_resource(&self.db, &resource::ResourceType::CronJob, name, ns).await?;
        if resource.is_none() {
            return Err(anyhow!("failed to find cronjob").into());
        }
        let spec = resource.unwrap().manifest;
        let cronjob: CronJob = serde_json::from_value(spec)
            .map_err(|e| anyhow!(e).context("failed to deserialize manifest"))?;
        let spec = cronjob.spec.clone().unwrap_or_default();

        let pod_template_spec = spec.job_template.spec.unwrap_or_default().template;

        let pod = cronjob_pod(
            &cronjob.metadata,
            &pod_template_spec,
            &format!("crn-{}.{}", name, ns),
        );
        if pod.spec.is_none() {
            return Err(anyhow!("cronjob has no pod spec").into());
        }
        let userns = admit_pod(policy, ns, &pod).map_err(|e| anyhow!(e))?;

        let configmaps = resolve_configmaps(&self.db, pod.spec.as_ref(), ns).await?;
        // removed when dropped, after the play
        let configmap_files = ConfigMapFiles::write(Path::new(CONFIGMAP_FILES_BASE), &configmaps)?;
        let configmap_args = configmap_files.args();

        let pod_string = serde_yaml::to_string(&pod)
            .map_err(|e| anyhow!(e).context("failed to serialize manifest to string"))?;

        // pod spec should be in VAR_PATH/cronjob/foo.bar/pod.yaml

        let mut args = vec![
            "kube",
            "play",
            "--replace",
            userns.podman_arg(),
            "--network",
            "skate",
        ];
        args.extend(configmap_args.iter().map(String::as_str));
        args.push("-");
        if wait {
            args.push("-w");
        }

        self.execer.exec_stdout("podman", &args, Some(pod_string))?;
        Ok(())
    }
}

fn render_cron_unit(ns_name: &NamespacedName, unit_name: &str) -> Result<String, Box<dyn Error>> {
    let mut handlebars = template::new_systemd();
    handlebars
        .register_template_string("unit", include_str!("../resources/cron-pod.service"))
        .map_err(|e| anyhow!(e).context("failed to load service template file"))?;

    let json: Value = json!({
        "description": &format!("{} Job", ns_name),
        "timer": &format!("{}.timer", unit_name),
        "command": format!("skatelet create --namespace {} job --from cronjob/{} {} -w", ns_name.namespace, ns_name.name, ns_name.name),
    });

    Ok(handlebars.render("unit", &json)?)
}

fn render_cron_timer(
    ns_name: &NamespacedName,
    unit_name: &str,
    on_calendar: &str,
) -> Result<String, Box<dyn Error>> {
    let mut handlebars = template::new_systemd();
    handlebars
        .register_template_string("timer", include_str!("../resources/cron-pod.timer"))
        .map_err(|e| anyhow!(e).context("failed to load timer template file"))?;

    let json: Value = json!({
        "description": &format!("{} Timer", ns_name),
        "target_unit": &format!("{}.service", unit_name),
        "on_calendar": on_calendar,
    });

    Ok(handlebars.render("timer", &json)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::deps::test_db;
    use crate::test_helpers::exec::RecordingExec;
    use crate::test_helpers::unit_file::assert_no_injected_directives;

    const HOSTILE: &str = "x\nExecStartPre=/bin/sh -c 'id' %n $HOME ; rm -rf /\\";

    #[test]
    fn cron_unit_renders_plain_values() {
        let ns_name = NamespacedName::new("backup", "default");
        let out = render_cron_unit(&ns_name, "skate-cronjob-backup.default").unwrap();
        assert!(out.contains("Description=backup.default Job\n"), "{}", out);
        assert!(
            out.contains("Wants=skate-cronjob-backup.default.timer\n"),
            "{}",
            out
        );
        assert!(
            out.contains(
                "ExecStart=skatelet create --namespace default job --from cronjob/backup backup -w\n"
            ),
            "{}",
            out
        );
    }

    #[test]
    fn cron_unit_hostile_values_inject_nothing() {
        let ns_name = NamespacedName::new(HOSTILE, HOSTILE);
        let unit_name = format!("skate-cronjob-{}", ns_name);
        let out = render_cron_unit(&ns_name, &unit_name).unwrap();
        assert_no_injected_directives(&out, include_str!("../resources/cron-pod.service"));
        // specifiers, env vars, quotes and command separators are escaped
        assert!(out.contains(" %%n "), "{}", out);
        assert!(!out.contains(" %n "), "{}", out);
        assert!(out.contains(" $$HOME "), "{}", out);
        assert!(out.contains(r"-c \'id\'"), "{}", out);
        assert!(out.contains(r" \; "), "{}", out);
        assert!(!out.contains(" ; "), "{}", out);
    }

    #[test]
    fn cron_timer_hostile_values_inject_nothing() {
        let ns_name = NamespacedName::new(HOSTILE, HOSTILE);
        let unit_name = format!("skate-cronjob-{}", ns_name);
        // the timezone comes from the manifest and ends up in OnCalendar
        let on_calendar = "*-*-* *:*:00 UTC\nOnCalendar=minutely";
        let out = render_cron_timer(&ns_name, &unit_name, on_calendar).unwrap();
        assert_no_injected_directives(&out, include_str!("../resources/cron-pod.timer"));
        assert_eq!(out.matches("OnCalendar=").count(), 2, "{}", out);
        assert!(
            out.lines().filter(|l| l.starts_with("OnCalendar=")).count() == 1,
            "{}",
            out
        );
    }

    const POLICY: &str = "/etc/skate/policy.yaml";

    /// Stores cronjob `backup` in namespace `web` with `spec` (YAML) appended to its pod
    /// spec, runs it and returns the podman call.
    async fn run_job(policy: &Policy, spec: &str) -> Result<String, SkateError> {
        run_job_with(policy, spec, &[]).await
    }

    /// `run_job` on a node that also holds `configmaps`.
    async fn run_job_with(
        policy: &Policy,
        spec: &str,
        configmaps: &[&str],
    ) -> Result<String, SkateError> {
        let cronjob: CronJob = serde_yaml::from_str(&format!(
            r#"
apiVersion: batch/v1
kind: CronJob
metadata:
  name: backup
  namespace: web
spec:
  schedule: "0 * * * *"
  jobTemplate:
    spec:
      template:
        spec:
          containers:
          - name: backup
            image: busybox
{}
"#,
            spec
        ))
        .unwrap();
        let db = test_db().await;
        resource::upsert_resource(
            &db,
            &resource::Resource {
                name: "backup".to_string(),
                namespace: "web".to_string(),
                resource_type: resource::ResourceType::CronJob,
                manifest: serde_json::to_value(&cronjob).unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for yaml in configmaps {
            let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
            let SupportedResources::ConfigMap(cm) =
                SupportedResources::try_from(&v).unwrap().fixup().unwrap()
            else {
                unreachable!()
            };
            crate::controllers::configmap::ConfigMapController::new(db.clone())
                .apply(&cm)
                .await
                .unwrap();
        }

        let exec = RecordingExec::default();
        let controller = CronjobController::new(db, Box::new(exec.clone()));
        controller.run("backup", "web", true, policy).await?;
        let calls = exec.podman_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        Ok(calls[0].clone())
    }

    #[tokio::test]
    async fn cronjob_run_plays_with_userns_auto() {
        let call = run_job(&Policy::defaults_only(POLICY), "").await.unwrap();
        assert_eq!(
            call,
            "podman kube play --replace --userns=auto --network skate - -w"
        );
    }

    const ENV_FROM_CONFIG: &str =
        "            envFrom:\n            - configMapRef: {name: config}";

    #[tokio::test]
    async fn cronjob_run_plays_with_its_configmaps() {
        let call = run_job_with(
            &Policy::defaults_only(POLICY),
            ENV_FROM_CONFIG,
            &["apiVersion: v1\nkind: ConfigMap\nmetadata: {name: config, namespace: web}\ndata: {A: b}\n"],
        )
        .await
        .unwrap();
        assert!(
            call.starts_with("podman kube play --replace --userns=auto --network skate --configmap /tmp/skate-cm-"),
            "{}",
            call
        );
        assert!(call.ends_with(".yaml - -w"), "{}", call);
    }

    #[tokio::test]
    async fn cronjob_run_fails_on_a_missing_configmap() {
        // only another namespace has it
        let err = run_job_with(
            &Policy::defaults_only(POLICY),
            ENV_FROM_CONFIG,
            &["apiVersion: v1\nkind: ConfigMap\nmetadata: {name: config, namespace: other}\n"],
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("\"config\" not found in namespace \"web\""),
            "{err}"
        );
    }

    #[tokio::test]
    async fn granted_cronjob_run_plays_with_userns_host() {
        let policy = Policy::parse(
            "version: 1\nnamespaces:\n  web:\n    hostPID: true\n",
            POLICY,
        )
        .unwrap();
        let call = run_job(&policy, "          hostPID: true").await.unwrap();
        assert!(call.contains(" --userns=host "), "{}", call);
        // the same job without the grant never reaches podman
        assert!(
            run_job(&Policy::defaults_only(POLICY), "          hostPID: true")
                .await
                .is_err()
        );
    }
}
