use clap::{Args, Subcommand};

use crate::controllers::cronjob::CronjobController;
use crate::deps::{With, WithDB, WithPolicy};
use crate::errors::SkateError;
use crate::exec::ShellExec;
use crate::validation::validate_namespaced_name;

#[derive(Debug, Args, Clone)]
pub struct CreateArgs {
    #[arg(long, short, global = true, long_help = "Namespace of the resource.", default_value_t = String::from("default")
    )]
    namespace: String,
    #[command(subcommand)]
    command: CreateCommand,
}

impl CreateArgs {
    /// Arguments for `skatelet create --namespace <namespace> job ...`.
    pub(crate) fn job(namespace: &str, job: JobArgs) -> Self {
        CreateArgs {
            namespace: namespace.to_string(),
            command: CreateCommand::Job(job),
        }
    }
}

#[derive(Debug, Args, Clone)]
pub struct JobArgs {
    #[arg(
        long,
        long_help("The name of the resource to create a Job from (only cronjob is supported).")
    )]
    pub from: String,
    pub name: String,
    #[arg(short, long, long_help("Wait for the job to complete."))]
    pub wait: bool,
}
#[derive(Debug, Clone, Subcommand)]
pub enum CreateCommand {
    Job(JobArgs),
}

pub trait CreateDeps: With<dyn ShellExec> + WithDB + WithPolicy {}

pub async fn create<D: CreateDeps>(deps: D, main_args: CreateArgs) -> Result<(), SkateError> {
    match main_args.command.clone() {
        CreateCommand::Job(args) => create_job(deps, main_args, args).await,
    }
}

pub async fn create_job<D: CreateDeps>(
    deps: D,
    create_args: CreateArgs,
    args: JobArgs,
) -> Result<(), SkateError> {
    let from = args.from.clone();
    let (from_type, from_name) = from.split_once("/").ok_or("invalid --from".to_string())?;
    validate_namespaced_name(from_name, &create_args.namespace)?;
    validate_namespaced_name(&args.name, &create_args.namespace)?;
    if from_type == "cronjob" {
        create_job_cronjob(deps, create_args, args, from_name).await
    } else {
        Err("only cronjob is supported".to_string().into())
    }
}

pub async fn create_job_cronjob<D: CreateDeps>(
    deps: D,
    create_args: CreateArgs,
    args: JobArgs,
    from_name: &str,
) -> Result<(), SkateError> {
    // the pod.yaml is already in the store, so we can just run that

    let execer = With::<dyn ShellExec>::get(&deps);
    let policy = deps.get_policy(&create_args.namespace).await?;

    let ctrl = CronjobController::new(deps.get_db(), execer);

    ctrl.run(
        from_name,
        &args.name,
        &create_args.namespace,
        args.wait,
        &policy,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::Policy;
    use crate::skatelet::database::resource::{Resource, ResourceType, upsert_resource};
    use crate::supported_resources::SupportedResources;
    use crate::test_helpers::deps::TestDeps;

    impl CreateDeps for TestDeps {}

    fn cronjob(security_context: &str) -> String {
        format!(
            r#"
apiVersion: batch/v1
kind: CronJob
metadata:
  name: backup
  namespace: web
spec:
  schedule: "* * * * *"
  jobTemplate:
    spec:
      template:
        spec:
          containers:
          - name: c
            image: busybox
            securityContext: {}
"#,
            security_context
        )
    }

    /// Stores the cronjob directly, as if it had been applied under a laxer policy.
    async fn store(deps: &TestDeps, yaml: &str) {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let SupportedResources::CronJob(c) =
            SupportedResources::try_from(&v).unwrap().fixup().unwrap()
        else {
            panic!("not a cronjob")
        };
        upsert_resource(
            &deps.db,
            &Resource {
                name: "backup".to_string(),
                namespace: "web".to_string(),
                resource_type: ResourceType::CronJob,
                manifest: serde_json::to_value(&c).unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    fn args() -> CreateArgs {
        CreateArgs {
            namespace: "web".to_string(),
            command: CreateCommand::Job(JobArgs {
                from: "cronjob/backup".to_string(),
                name: "backup".to_string(),
                wait: false,
            }),
        }
    }

    fn no_grants() -> Policy {
        Policy::defaults_only("/etc/skate/policy.yaml")
    }

    #[tokio::test]
    async fn rejected_job_never_reaches_podman() {
        let deps = TestDeps::new(Some(no_grants())).await;
        store(&deps, &cronjob("{privileged: true}")).await;
        let err = create(deps.clone(), args()).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("privileged"), "{}", msg);
        assert!(msg.contains("/etc/skate/policy.yaml"), "{}", msg);
        assert!(deps.exec.calls().is_empty(), "{:?}", deps.exec.calls());
    }

    #[tokio::test]
    async fn admitted_job_is_played() {
        let deps = TestDeps::new(Some(no_grants())).await;
        store(&deps, &cronjob("{}")).await;
        create(deps.clone(), args()).await.unwrap();
        let calls = deps.exec.podman_calls();
        assert_eq!(
            calls,
            vec!["podman kube play --replace --userns=auto --network skate -".to_string()]
        );
    }

    /// The pod a run plays, as given to `podman kube play` on stdin.
    fn played_pod(deps: &TestDeps) -> k8s_openapi::api::core::v1::Pod {
        let stdins = deps.exec.stdins();
        let yaml = stdins.last().cloned().flatten().expect("no pod played");
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[tokio::test]
    async fn a_manual_job_runs_under_its_own_name() {
        let deps = TestDeps::new(Some(no_grants())).await;
        store(&deps, &cronjob("{}")).await;
        let mut manual = args();
        let CreateCommand::Job(job) = &mut manual.command;
        job.name = "backup-manual".to_string();
        create(deps.clone(), manual).await.unwrap();
        let pod = played_pod(&deps);
        assert_eq!(pod.metadata.name.as_deref(), Some("crn-backup-manual.web"));
        // still found as the cronjob's pod
        assert_eq!(pod.metadata.labels.unwrap()["skate.io/cronjob"], "backup");
    }

    #[tokio::test]
    async fn a_scheduled_job_runs_under_the_cronjob_name() {
        let deps = TestDeps::new(Some(no_grants())).await;
        store(&deps, &cronjob("{}")).await;
        create(deps.clone(), args()).await.unwrap();
        assert_eq!(
            played_pod(&deps).metadata.name.as_deref(),
            Some("crn-backup.web")
        );
    }
}
