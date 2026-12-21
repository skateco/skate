use crate::admin_session::AdminSession;
use crate::api::manifest::to_manifest;
use crate::apply::{Apply, ApplyDeps, resources_from_document};
use crate::config::Config;
use crate::errors::SkateError;
use crate::node_client::SecretValues;
use crate::refresh::Refresh;
use crate::skate::ConfigFileArgs;
use crate::skatelet::database::resource::ResourceType;
use crate::skatelet::protocol::InfoScope;
use crate::skatelet::system::REDACTED_SECRET_VALUE;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::util::NamespacedName;
use crate::validation::validate_resource_names;
use anyhow::anyhow;
use clap::Args;
use futures::FutureExt;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::signal::unix::{Signal, SignalKind, signal};

const HEADER: &str = "# Please edit the object below. Lines beginning with a '#' will be ignored,\n# and an empty file will abort the edit. If an error occurs while saving this file will be\n# reopened with the relevant failures.\n#\n";

const MODIFIED: &str = "the object has been modified; please apply your changes to the latest version and try again. Run `skate edit` again to edit the latest version.";

#[derive(Debug, Clone, Args)]
pub struct EditArgs {
    #[command(flatten)]
    pub config: ConfigFileArgs,
    #[arg(
        long,
        short,
        long_help = "Namespace of the resource. Defaults to `default`."
    )]
    pub namespace: Option<String>,
    #[arg(help = "The kind of the resource, or `<kind>/<name>`")]
    pub resource: String,
    #[arg(help = "The name of the resource")]
    pub name: Option<String>,
}

pub trait Editor: Send + Sync {
    fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>>;
}

/// Runs `$KUBE_EDITOR`, then `$EDITOR`, then `vi`.
pub struct EnvEditor;

impl Editor for EnvEditor {
    fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        let editor = ["KUBE_EDITOR", "EDITOR"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "vi".to_string());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{} \"$1\"", editor))
            .arg("sh")
            .arg(path)
            .status()?;
        if !status.success() {
            return Err(anyhow!("editor `{}` exited with {}", editor, status).into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Target {
    kind: ResourceType,
    namespace: String,
    name: String,
}

/// The kind names `skate get` and `skate delete` take, plus kubectl's short names.
fn parse_kind(kind: &str) -> Option<ResourceType> {
    let kind = kind.to_lowercase();
    let kind = match kind.as_str() {
        "deploy" => "deployment",
        "ds" => "daemonset",
        "svc" => "service",
        "cj" => "cronjob",
        "ing" | "ingresses" => "ingress",
        k => k,
    };
    ResourceType::from_str(kind).ok()
}

impl Target {
    fn from_args(args: &EditArgs) -> Result<Self, SkateError> {
        let (kind, name) = match (args.resource.split_once('/'), &args.name) {
            (Some((kind, name)), None) => (kind, name.to_string()),
            (None, Some(name)) => (args.resource.as_str(), name.clone()),
            (Some(_), Some(_)) => {
                return Err(anyhow!("give either `<kind>/<name>` or `<kind> <name>`").into());
            }
            (None, None) => return Err(anyhow!("a resource name is needed").into()),
        };
        let kind = parse_kind(kind).ok_or_else(|| anyhow!("unknown resource kind `{}`", kind))?;
        if kind == ResourceType::Namespace && (args.namespace.is_some() || name == "skate") {
            return Err(anyhow!(
                "Namespace is cluster-scoped and the system record cannot be edited"
            )
            .into());
        }
        if kind == ResourceType::Node {
            return Err(anyhow!("`skate edit` does not support {}s", kind).into());
        }
        let namespace = args.namespace.clone().unwrap_or_else(|| {
            match kind {
                ResourceType::Namespace => "",
                ResourceType::IngressClass
                | ResourceType::StorageClass
                | ResourceType::ClusterIssuer => "skate",
                _ => "default",
            }
            .to_string()
        });
        if name.is_empty() {
            return Err(anyhow!("a resource name is needed").into());
        }
        Ok(Target {
            kind,
            namespace,
            name,
        })
    }

    fn id(&self) -> NamespacedName {
        NamespacedName::new(&self.name, &self.namespace)
    }
}

/// The resource as the user applied it, and the manifest the editor shows for it.
#[derive(Clone)]
struct Editable {
    id: NamespacedName,
    resource: SupportedResources,
    shown: serde_yaml::Value,
}

impl Editable {
    fn new(stored: SupportedResources) -> Result<Self, SkateError> {
        let id = stored.name();
        let mut resource = stored.unfixup();
        let meta = resource.metadata_mut();
        meta.uid = None;
        meta.resource_version = None;
        meta.creation_timestamp = None;
        meta.deletion_timestamp = None;
        meta.managed_fields = None;
        meta.self_link = None;
        meta.generation = None;
        let shown = match &resource {
            SupportedResources::Secret(s) => {
                if is_redacted(s) {
                    return Err(redacted_error(&id, None));
                }
                SupportedResources::Secret(secret_as_data(s.clone()))
            }
            r => r.clone(),
        };
        let mut shown = to_manifest(&shown)?;
        if let serde_yaml::Value::Mapping(m) = &mut shown {
            m.remove("status");
        }
        Ok(Editable {
            id,
            resource,
            shown,
        })
    }

    fn text(&self) -> Result<String, SkateError> {
        Ok(serde_yaml::to_string(&self.shown)?)
    }

    /// Gives back the Secret values as the user applied them when the editor left them
    /// as shown, so an unchanged `data` round-trips exactly.
    fn restore_secret_values(&self, edited: &mut SupportedResources) {
        let (SupportedResources::Secret(stored), SupportedResources::Secret(edited)) =
            (&self.resource, edited)
        else {
            return;
        };
        if edited.string_data.is_none() && edited.data == secret_as_data(stored.clone()).data {
            edited.data = stored.data.clone();
            edited.string_data = stored.string_data.clone();
        }
    }
}

fn is_redacted(secret: &Secret) -> bool {
    let marker = REDACTED_SECRET_VALUE.as_bytes();
    secret
        .string_data
        .iter()
        .flatten()
        .any(|(_, v)| v.as_bytes() == marker)
        || secret
            .data
            .iter()
            .flatten()
            .any(|(_, v)| v.0.as_slice() == marker)
}

fn redacted_error(id: &NamespacedName, node: Option<&str>) -> SkateError {
    let source = node.map(|n| format!(" on node {n}")).unwrap_or_default();
    anyhow!(
        "the values of Secret {id} could not be read: a value of the copy{source} is exactly `{REDACTED_SECRET_VALUE}`, \
the text skate puts in place of a hidden value. skate does not edit the Secret, because it cannot tell a hidden value from a real one"
    )
    .into()
}

/// Fails if any node's copy of the Secret came back with hidden values.
fn check_secret_copies(state: &ClusterState, target: &Target) -> Result<(), SkateError> {
    let id = target.id();
    for node in &state.nodes {
        let Some(si) = node.host_info.as_ref().and_then(|h| h.system_info.as_ref()) else {
            continue;
        };
        for object in si
            .resources
            .iter()
            .filter(|o| o.resource_type == ResourceType::Secret && o.name == id)
        {
            if let Ok(SupportedResources::Secret(s)) = SupportedResources::try_from(object)
                && is_redacted(&s)
            {
                return Err(redacted_error(&id, Some(&node.node_name)));
            }
        }
    }
    Ok(())
}

/// What tells two reads of the resource apart: the copy the catalogue picks, by its
/// manifest hash and generation.
fn fingerprint(state: &ClusterState, target: &Target) -> Option<(String, i64)> {
    state
        .quiet_catalogue(
            std::slice::from_ref(&target.kind),
            Some(&target.namespace),
            Some(&target.name),
        )
        .first()
        .map(|i| (i.object.manifest_hash.clone(), i.object.generation))
}

/// Moves every `stringData` value into `data`, as `kubectl edit` shows a Secret.
fn secret_as_data(mut secret: Secret) -> Secret {
    if let Some(string_data) = secret.string_data.take() {
        let data = secret.data.get_or_insert_default();
        for (k, v) in string_data {
            data.insert(k, ByteString(v.into_bytes()));
        }
    }
    secret
}

/// The file without its `#` comment lines.
fn strip_comments(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| format!("{l}\n"))
        .collect()
}

fn with_error(body: &str, error: &str) -> String {
    let error = error.strip_prefix("Error: ").unwrap_or(error);
    let lines: String = error.lines().map(|l| format!("# {l}\n")).collect();
    format!("{HEADER}# The edit failed:\n{lines}#\n{body}")
}

enum Step {
    Cancelled,
    GiveUp,
    Apply(Box<SupportedResources>),
    Retry(String),
}

/// What to do with the file the editor left. `failed` is the body of the last attempt
/// that failed.
fn review(editable: &Editable, text: &str, failed: Option<&str>) -> Step {
    let body = strip_comments(text);
    if body.trim().is_empty() {
        return Step::Cancelled;
    }
    if failed == Some(body.as_str()) {
        return Step::GiveUp;
    }
    match parse(editable, &body) {
        Ok(None) => Step::Cancelled,
        Ok(Some(r)) => Step::Apply(Box::new(r)),
        Err(e) => Step::Retry(e),
    }
}

fn parse(editable: &Editable, body: &str) -> Result<Option<SupportedResources>, String> {
    let docs: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(body)
        .map(serde::Deserialize::deserialize)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("the file is not valid YAML: {e}"))?;
    let docs: Vec<_> = docs.into_iter().filter(|d| !d.is_null()).collect();
    let [doc] = docs.as_slice() else {
        return Err("the file must hold exactly one resource".to_string());
    };
    if *doc == editable.shown {
        return Ok(None);
    }
    if !matches!(doc, serde_yaml::Value::Mapping(_)) {
        return Err("the resource must be a mapping".to_string());
    }
    let mut resources = resources_from_document(doc).map_err(|e| e.to_string())?;
    if resources.len() != 1 {
        return Err("the file must hold exactly one resource".to_string());
    }
    let mut edited = resources.remove(0);
    editable.restore_secret_values(&mut edited);
    let fixed = edited.clone().fixup().map_err(|e| e.to_string())?;
    let (want, got): (ResourceType, ResourceType) = ((&editable.resource).into(), (&fixed).into());
    if want != got || fixed.name() != editable.id {
        return Err(format!(
            "the kind, name and namespace can't change: want {} {}, got {} {}",
            want,
            editable.id,
            got,
            fixed.name()
        ));
    }
    validate_resource_names(&fixed).map_err(|e| format!("{}: {}", fixed.name(), e))?;
    Ok(Some(edited))
}

/// A file only the user can read, in a directory only the user can open. The directory
/// is removed on drop unless kept. A file that holds Secret values is never kept.
struct EditFile {
    dir: PathBuf,
    path: PathBuf,
    keep: bool,
    secret: bool,
}

impl EditFile {
    fn create(text: &str, secret: bool) -> Result<Self, SkateError> {
        let dir =
            std::env::temp_dir().join(format!("skate-edit-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let file_guard = EditFile {
            path: dir.join("edit.yaml"),
            dir,
            keep: false,
            secret,
        };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file_guard.path)?;
        file.write_all(text.as_bytes())?;
        Ok(file_guard)
    }

    fn write(&self, text: &str) -> Result<(), SkateError> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        Ok(file.write_all(text.as_bytes())?)
    }

    fn read(&self) -> Result<String, SkateError> {
        let meta = fs::symlink_metadata(&self.path)?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if !meta.file_type().is_file() || meta.uid() != uid {
            return Err(anyhow!(
                "{} is no longer a regular file owned by you",
                self.path.display()
            )
            .into());
        }
        let mut text = String::new();
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?
            .read_to_string(&mut text)?;
        Ok(text)
    }

    /// Keeps the file and names it in the error, unless it holds Secret values.
    fn keep(&mut self, reason: &str) -> SkateError {
        if self.secret {
            return anyhow!("{reason} The edit file held Secret values, so it was removed.").into();
        }
        self.keep = true;
        anyhow!(
            "{reason} A copy of your changes is in {}",
            self.path.display()
        )
        .into()
    }
}

impl Drop for EditFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// The signals that end an edit while the file exists.
struct Signals {
    int: Signal,
    term: Signal,
    hup: Signal,
}

impl Signals {
    fn new() -> Result<Self, SkateError> {
        Ok(Signals {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    /// The first signal that ends the edit. SIGINT is left to the editor while it runs,
    /// as `git` does, so Ctrl-C in the editor does not end the edit.
    async fn ending(&mut self, editor_runs: bool) -> &'static str {
        loop {
            tokio::select! {
                _ = self.term.recv() => return "SIGTERM",
                _ = self.hup.recv() => return "SIGHUP",
                _ = self.int.recv() => if !editor_runs { return "SIGINT" },
            }
        }
    }

    fn forget_editor_interrupts(&mut self) {
        while let Some(Some(())) = self.int.recv().now_or_never() {}
    }
}

const MAY_HAVE_APPLIED: &str =
    "An earlier apply may have partly succeeded; check the resource with `skate get`.";

fn interrupted(signal: &str, applied: bool) -> SkateError {
    let note = if applied { MAY_HAVE_APPLIED } else { "" };
    anyhow!("Edit interrupted by {signal}, the edit file was removed. {note}").into()
}

pub struct Edit<D: ApplyDeps> {
    pub deps: D,
    pub editor: Arc<dyn Editor>,
}

impl<D: ApplyDeps> Edit<D> {
    pub async fn edit(&self, args: EditArgs) -> Result<(), SkateError> {
        self.edit_with(args, Arc::new(AdminSession::for_cli()))
            .await
    }

    async fn edit_with(
        &self,
        args: EditArgs,
        session: Arc<AdminSession>,
    ) -> Result<(), SkateError> {
        let target = Target::from_args(&args)?;
        let config = Config::load(Some(args.config.skateconfig.clone()))?;
        let context = args.config.context.clone();
        let state = self
            .state(&config, context.clone(), &target, &session)
            .await?;
        if target.kind == ResourceType::Secret {
            check_secret_copies(&state, &target)?;
        }
        let editable = Editable::new(find(&state, &target)?)?;
        let expected = fingerprint(&state, &target);
        drop(state);

        let mut signals = Signals::new()?;
        let mut file = EditFile::create(
            &format!("{HEADER}{}", editable.text()?),
            matches!(target.kind, ResourceType::Secret | ResourceType::Namespace),
        )?;
        let mut failed: Option<String> = None;
        let mut applied = false;
        loop {
            let edited = tokio::select! {
                r = self.run_editor(&file.path) => r,
                s = signals.ending(true) => return Err(interrupted(s, applied)),
            };
            signals.forget_editor_interrupts();
            if let Err(e) = edited {
                let reason = format!("the editor failed: {e}.");
                return Err(match failed {
                    Some(_) => file.keep(&reason),
                    None => anyhow!("{reason}").into(),
                });
            }
            let text = file.read()?;
            let resource = match review(&editable, &text, failed.as_deref()) {
                Step::Cancelled if applied => {
                    return Err(anyhow!("Edit cancelled. {MAY_HAVE_APPLIED}").into());
                }
                Step::Cancelled => {
                    println!("Edit cancelled, no changes made.");
                    return Ok(());
                }
                Step::GiveUp => {
                    let note = if applied { MAY_HAVE_APPLIED } else { "" };
                    return Err(file.keep(&format!(
                        "Edit cancelled, no valid changes were saved. {note}"
                    )));
                }
                Step::Retry(error) => {
                    let body = strip_comments(&text);
                    file.write(&with_error(&body, &error))?;
                    failed = Some(body);
                    continue;
                }
                Step::Apply(resource) => *resource,
            };
            let reached = AtomicBool::new(false);
            let unchanged = |state: &ClusterState| {
                if target.kind == ResourceType::Namespace
                    && crate::namespaces::verify_inventory(state, Some(&target.name)).is_err()
                {
                    return Err(anyhow!(MODIFIED).into());
                }
                if fingerprint(state, &target) != expected {
                    return Err(anyhow!(MODIFIED).into());
                }
                reached.store(true, Ordering::SeqCst);
                Ok(())
            };
            let result = tokio::select! {
                r = Apply::<D>::apply_checked_with_admin(
                    &self.deps,
                    &config,
                    context.clone(),
                    vec![resource],
                    false,
                    Some(&unchanged),
                    session.clone(),
                ) => r,
                s = signals.ending(false) => {
                    return Err(interrupted(s, applied || reached.load(Ordering::SeqCst)));
                }
            };
            applied |= reached.load(Ordering::SeqCst);
            match result {
                Ok(()) => {
                    println!("{}/{} edited", target.kind, target.name);
                    return Ok(());
                }
                Err(e) => {
                    let body = strip_comments(&text);
                    file.write(&with_error(&body, &e.to_string()))?;
                    failed = Some(body);
                }
            }
        }
    }

    async fn run_editor(&self, path: &Path) -> Result<(), String> {
        let editor = self.editor.clone();
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || editor.edit(&path).map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())?
    }

    /// The cluster state holding `target`. Secret values only come over the admin path.
    async fn state(
        &self,
        config: &Config,
        context: Option<String>,
        target: &Target,
        session: &AdminSession,
    ) -> Result<ClusterState, SkateError> {
        if target.kind == ResourceType::Namespace {
            let cluster = config.active_cluster(context)?;
            let (conns, errors) = self.deps.get().cluster_connect(cluster).await;
            if let Some(errors) = errors {
                return Err(anyhow!("Cannot verify Namespace copies: {errors}").into());
            }
            let conns = conns.ok_or_else(|| anyhow!("no connected nodes"))?;
            let mut state = Refresh::<D>::refreshed_state(
                &cluster.name,
                &conns,
                config,
                &InfoScope::of(&[ResourceType::Namespace]),
            )
            .await?;
            crate::namespaces::verify_inventory(&state, Some(&target.name))?;
            if state
                .nodes
                .iter()
                .filter_map(|n| n.system_info())
                .flat_map(|i| &i.resources)
                .any(|r| {
                    r.resource_type == ResourceType::Namespace
                        && r.name.name == target.name
                        && crate::namespaces::protected(r)
                })
            {
                crate::get::namespace::full_inventory(
                    &mut state,
                    &conns,
                    session.cluster(&cluster.name),
                )
                .await?;
                crate::namespaces::verify_inventory(&state, Some(&target.name))?;
            }
            return Ok(state);
        }
        if target.kind != ResourceType::Secret {
            let refreshed = crate::api::refreshed_state(
                &self.deps,
                config,
                context,
                &InfoScope::of(std::slice::from_ref(&target.kind)),
            )
            .await?;
            if let Some(errors) = refreshed.connect_errors {
                eprintln!("{}", errors)
            }
            return refreshed
                .state
                .ok_or_else(|| anyhow!("failed to connect to any node").into());
        }
        let cluster = config.active_cluster(context)?;
        let (conns, errors) = self.deps.get().cluster_connect_admin(cluster).await;
        if let Some(errors) = errors {
            eprintln!("{}", errors)
        }
        let conns = conns.ok_or_else(|| anyhow!("failed to connect to any node"))?;
        Refresh::<D>::refreshed_state_with_secret_values(
            &cluster.name,
            &conns,
            config,
            SecretValues::Include(session.cluster(&cluster.name)),
        )
        .await
    }
}

fn find(state: &ClusterState, target: &Target) -> Result<SupportedResources, SkateError> {
    let items = state.catalogue(
        None,
        std::slice::from_ref(&target.kind),
        Some(&target.namespace),
        Some(&target.name),
    );
    let item = items.first().ok_or_else(|| {
        anyhow!(
            "{} {} not found in namespace {}",
            target.kind,
            target.name,
            target.namespace
        )
    })?;
    SupportedResources::try_from(item.object).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::cli_cluster::{Nodes, config_args};
    use crate::test_helpers::objects::{node_state, stored_record};
    use crate::test_helpers::ssh_mocks::MockNodeClient;
    use crate::test_helpers::tempdir::TempDir;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    const SECRET: &str = "apiVersion: v1\nkind: Secret\nmetadata: {name: db, namespace: web}\ntype: Opaque\nstringData: {password: hunter2}\ndata: {token: c2VjcmV0}\n";
    const DEPLOYMENT: &str = "apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: api, namespace: web}\nspec:\n  selector: {matchLabels: {app: api}}\n  template:\n    metadata: {labels: {app: api}}\n    spec:\n      containers: [{name: app, image: busybox}]\n";

    type EditStep = Box<dyn Fn(&str) -> String + Send>;

    /// Edits the file with each function in turn, and records what each one saw.
    #[derive(Clone, Default)]
    struct Scripted {
        steps: Arc<Mutex<Vec<EditStep>>>,
        seen: Arc<Mutex<Vec<(String, u32, PathBuf)>>>,
    }

    impl Scripted {
        fn new(steps: Vec<EditStep>) -> Self {
            Scripted {
                steps: Arc::new(Mutex::new(steps)),
                seen: Default::default(),
            }
        }
        fn seen(&self) -> Vec<(String, u32, PathBuf)> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Editor for Scripted {
        fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>> {
            let text = fs::read_to_string(path)?;
            let mode = fs::metadata(path)?.permissions().mode() & 0o777;
            let dir_mode = fs::metadata(path.parent().unwrap())?.permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "the directory must be private");
            self.seen
                .lock()
                .unwrap()
                .push((text.clone(), mode, path.to_path_buf()));
            let mut steps = self.steps.lock().unwrap();
            assert!(!steps.is_empty(), "the editor opened too often");
            let step = steps.remove(0);
            fs::write(path, step(&text))?;
            Ok(())
        }
    }

    fn node_with(records: &[&str]) -> MockNodeClient {
        let mut host = node_state("n1").host_info.unwrap();
        host.system_info.as_mut().unwrap().resources =
            records.iter().map(|r| stored_record(r, |_| {})).collect();
        MockNodeClient::new("n1").with_host_info(host)
    }

    fn args(dir: &TempDir, resource: &str, name: Option<&str>) -> EditArgs {
        EditArgs {
            config: config_args(dir, None),
            namespace: Some("web".to_string()),
            resource: resource.to_string(),
            name: name.map(str::to_string),
        }
    }

    async fn run(
        node: MockNodeClient,
        editor: Scripted,
        args: EditArgs,
    ) -> (Result<(), SkateError>, Vec<(String, String)>) {
        let n2 = MockNodeClient::new("n2").with_host_info(node_state("n2").host_info.unwrap());
        let nodes = Nodes::new(vec![node.clone(), n2.clone()]);
        let edit = Edit {
            deps: nodes,
            editor: Arc::new(editor),
        };
        let res = edit
            .edit_with(
                args,
                Arc::new(AdminSession::with_password(Some("pw".to_string().into()))),
            )
            .await;
        (res, [node.calls(), n2.calls()].concat())
    }

    fn applied(calls: &[(String, String)]) -> Vec<String> {
        calls
            .iter()
            .filter(|(op, _)| op == "apply_resource")
            .map(|(_, m)| m.clone())
            .collect()
    }

    #[test]
    fn edit_class_preserves_policy_and_cluster_scope() {
        let dir = TempDir::new();
        let mut input = args(&dir, "ingressclass/vpn", None);
        input.namespace = None;
        let target = Target::from_args(&input).unwrap();
        assert_eq!(target.namespace, "skate");
        let row = crate::test_helpers::objects::stored_record(
            include_str!("../examples/ingress-class.yaml"),
            |_| {},
        );
        let editable = Editable::new(SupportedResources::try_from(&row).unwrap()).unwrap();
        let text = editable.text().unwrap();
        assert!(!text.contains("namespace:"));
        assert!(text.contains("skate.io/allow-source-ranges"));
        assert!(parse(&editable, &text).unwrap().is_none());
        assert!(parse(&editable, &text.replace("10.13.13.0/24", "bad")).is_err());
        assert!(
            parse(&editable, &text.replace("10.13.13.0/24", "10.3.0.0/16"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn target_parses_both_forms_and_defaults() {
        let dir = TempDir::new();
        for kind in ["deploy", "deployment", "deployments", "Deployment"] {
            let t = Target::from_args(&args(&dir, &format!("{kind}/api"), None)).unwrap();
            assert_eq!((t.kind, t.name.as_str()), (ResourceType::Deployment, "api"));
        }
        for (kind, want) in [
            ("secrets", ResourceType::Secret),
            ("sts", ResourceType::StatefulSet),
            ("configmaps", ResourceType::ConfigMap),
            ("pvcs", ResourceType::PersistentVolumeClaim),
            ("persistentvolumeclaim", ResourceType::PersistentVolumeClaim),
            ("ds", ResourceType::DaemonSet),
            ("svc", ResourceType::Service),
        ] {
            assert_eq!(
                Target::from_args(&args(&dir, kind, Some("x")))
                    .unwrap()
                    .kind,
                want
            );
        }
        assert!(Target::from_args(&args(&dir, "nope", Some("x"))).is_err());
        let t = Target::from_args(&args(&dir, "cm", Some("conf"))).unwrap();
        assert_eq!(
            (t.kind, t.namespace.as_str()),
            (ResourceType::ConfigMap, "web")
        );
        let mut a = args(&dir, "storageclass", Some("fast"));
        a.namespace = None;
        assert_eq!(Target::from_args(&a).unwrap().namespace, "skate");
        a.resource = "secret".into();
        assert_eq!(Target::from_args(&a).unwrap().namespace, "default");
        assert!(Target::from_args(&args(&dir, "node", Some("n1"))).is_err());
        assert!(Target::from_args(&args(&dir, "secret/a", Some("b"))).is_err());
        assert!(Target::from_args(&args(&dir, "secret", None)).is_err());
    }

    #[test]
    fn edit_command_parses() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            edit: EditArgs,
        }
        let cli = Cli::try_parse_from(["edit", "deployment", "api", "-n", "web"]).unwrap();
        assert_eq!(cli.edit.resource, "deployment");
        assert_eq!(cli.edit.name.as_deref(), Some("api"));
        assert_eq!(cli.edit.namespace.as_deref(), Some("web"));
    }

    #[test]
    fn shown_secret_has_real_values_in_data_and_no_skate_metadata() {
        let stored = SupportedResources::try_from(&stored_record(SECRET, |_| {})).unwrap();
        let editable = Editable::new(stored).unwrap();
        let text = editable.text().unwrap();
        assert!(text.contains("password: aHVudGVyMg=="), "{text}");
        assert!(text.contains("token: c2VjcmV0"), "{text}");
        assert!(!text.contains("stringData"), "{text}");
        assert!(!text.contains("skate.io"), "{text}");
        assert!(!text.contains("generation"), "{text}");
        assert!(text.contains("name: db\n"), "{text}");
    }

    #[test]
    fn unchanged_secret_data_keeps_its_applied_form() {
        let stored = SupportedResources::try_from(&stored_record(SECRET, |_| {})).unwrap();
        let editable = Editable::new(stored).unwrap();
        let edited = editable
            .text()
            .unwrap()
            .replace("type: Opaque", "type: Other");
        let Step::Apply(r) = review(&editable, &edited, None) else {
            panic!("expected an apply")
        };
        let SupportedResources::Secret(s) = *r else {
            panic!("expected a secret")
        };
        assert_eq!(
            serde_yaml::to_string(&s.string_data).unwrap(),
            "password: hunter2\n"
        );
        assert_eq!(serde_yaml::to_string(&s.data).unwrap(), "token: c2VjcmV0\n");
        assert_eq!(s.type_.as_deref(), Some("Other"));
    }

    #[test]
    fn changed_secret_data_is_applied_as_edited() {
        let stored = SupportedResources::try_from(&stored_record(SECRET, |_| {})).unwrap();
        let editable = Editable::new(stored).unwrap();
        let edited = editable
            .text()
            .unwrap()
            .replace("aHVudGVyMg==", "aHVudGVyMw==");
        let Step::Apply(r) = review(&editable, &edited, None) else {
            panic!("expected an apply")
        };
        let SupportedResources::Secret(s) = *r else {
            panic!("expected a secret")
        };
        assert_eq!(s.string_data, None);
        assert_eq!(s.data.unwrap()["password"].0, b"hunter3");
    }

    #[test]
    fn redacted_secret_is_never_shown() {
        let stored = SupportedResources::try_from(&stored_record(SECRET, |_| {})).unwrap();
        let SupportedResources::Secret(s) = stored else {
            unreachable!()
        };
        let redacted = crate::skatelet::system::redact_secret_values(s, false);
        let err = Editable::new(SupportedResources::Secret(redacted))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("could not be read"), "{err}");
        assert!(err.contains("exactly `<redacted>`"), "{err}");
        assert!(err.contains("hidden value"), "{err}");
    }

    #[test]
    fn review_decides_what_to_do() {
        let stored = SupportedResources::try_from(&stored_record(DEPLOYMENT, |_| {})).unwrap();
        let editable = Editable::new(stored).unwrap();
        let text = format!("{HEADER}{}", editable.text().unwrap());
        assert!(matches!(review(&editable, &text, None), Step::Cancelled));
        assert!(matches!(
            review(&editable, "# only\n\n", None),
            Step::Cancelled
        ));
        // reformatting is no change
        let flow = serde_json::to_string(&editable.shown).unwrap();
        assert!(matches!(review(&editable, &flow, None), Step::Cancelled));

        let renamed = text.replace("name: api\n", "name: other\n");
        assert!(
            matches!(review(&editable, &renamed, None), Step::Retry(e) if e.contains("can't change"))
        );
        assert!(
            matches!(review(&editable, "a: [", None), Step::Retry(e) if e.contains("not valid YAML"))
        );
        let two = format!(
            "{}---\n{}",
            editable.text().unwrap(),
            editable.text().unwrap()
        );
        assert!(
            matches!(review(&editable, &two, None), Step::Retry(e) if e.contains("exactly one"))
        );
        let bad = text.replace("namespace: web", "namespace: Web");
        assert!(matches!(review(&editable, &bad, None), Step::Retry(_)));

        let failed = strip_comments("a: [");
        let again = with_error(&failed, "Error: nope");
        assert!(again.contains("# nope\n"), "{again}");
        assert!(matches!(
            review(&editable, &again, Some(&failed)),
            Step::GiveUp
        ));
    }

    #[tokio::test]
    async fn no_change_cancels_and_applies_nothing() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![Box::new(|t| t.to_string())]);
        let (res, calls) = run(
            node_with(&[DEPLOYMENT]),
            editor.clone(),
            args(&dir, "deployment", Some("api")),
        )
        .await;
        res.unwrap();
        assert!(applied(&calls).is_empty(), "{calls:?}");
        assert!(!calls.iter().any(|(op, _)| op == "take_write_lease"));
        let seen = editor.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, 0o600);
        assert!(seen[0].0.starts_with(HEADER));
        assert!(seen[0].0.contains("image: busybox"));
        assert!(
            !seen[0].2.parent().unwrap().exists(),
            "the directory must be removed"
        );
    }

    #[tokio::test]
    async fn an_edit_is_applied_like_skate_apply() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![Box::new(|t| t.replace("busybox", "nginx"))]);
        let (res, calls) = run(
            node_with(&[DEPLOYMENT]),
            editor.clone(),
            args(&dir, "deployment/api", None),
        )
        .await;
        res.unwrap();
        let ops: Vec<_> = calls.iter().map(|(op, _)| op.as_str()).collect();
        assert!(ops.contains(&"take_write_lease"), "{ops:?}");
        assert!(
            applied(&calls).iter().any(|m| m.contains("image: nginx")),
            "{calls:?}"
        );
        assert!(!editor.seen()[0].2.exists());
    }

    #[tokio::test]
    async fn secret_values_come_over_the_admin_path_and_round_trip() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![Box::new(|t| {
            assert!(t.contains("password: aHVudGVyMg=="), "{t}");
            t.replace("type: Opaque", "type: Other")
        })]);
        let (res, calls) = run(
            node_with(&[SECRET]),
            editor.clone(),
            args(&dir, "secret", Some("db")),
        )
        .await;
        res.unwrap();
        assert!(calls[0].1.starts_with("Include"), "{calls:?}");
        let manifests = applied(&calls);
        assert_eq!(manifests.len(), 2, "{calls:?}");
        for m in manifests {
            assert!(m.contains("password: hunter2"), "{m}");
            assert!(m.contains("token: c2VjcmV0"), "{m}");
        }
        assert!(!editor.seen()[0].2.exists());
    }

    #[tokio::test]
    async fn a_failed_apply_reopens_the_file_with_the_error() {
        let dir = TempDir::new();
        let node = node_with(&[DEPLOYMENT]).rejecting_apply("image: nginx");
        let editor = Scripted::new(vec![
            Box::new(|t| t.replace("busybox", "nginx")),
            Box::new(|t| {
                assert!(t.contains("# The edit failed:"), "{t}");
                assert!(t.contains("admission denied"), "{t}");
                t.to_string()
            }),
        ]);
        let (res, _) = run(node, editor.clone(), args(&dir, "deployment", Some("api"))).await;
        let err = res.unwrap_err().to_string();
        let path = editor.seen()[0].2.clone();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(path.exists(), "a copy of the changes is kept");
        assert!(fs::read_to_string(&path).unwrap().contains("image: nginx"));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn a_missing_resource_opens_no_editor() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![]);
        let (res, _) = run(
            node_with(&[DEPLOYMENT]),
            editor.clone(),
            args(&dir, "deployment", Some("nope")),
        )
        .await;
        assert!(res.unwrap_err().to_string().contains("not found"));
        assert!(editor.seen().is_empty());
    }

    fn calls_of(calls: &[(String, String)], op: &str) -> Vec<String> {
        calls
            .iter()
            .filter(|(o, _)| o == op)
            .map(|(_, a)| a.clone())
            .collect()
    }

    fn keep_out(path: &Path) {
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn every_node_reads_the_secret_with_its_values() {
        let dir = TempDir::new();
        let n1 = node_with(&[SECRET]);
        let n2 = MockNodeClient::new("n2").with_host_info(node_state("n2").host_info.unwrap());
        let nodes = Nodes::new(vec![n1.clone(), n2.clone()]);
        let editor = Scripted::new(vec![Box::new(|t| t.replace("type: Opaque", "type: Other"))]);
        let edit = Edit {
            deps: nodes,
            editor: Arc::new(editor),
        };
        edit.edit_with(
            args(&dir, "secret", Some("db")),
            Arc::new(AdminSession::with_password(Some("pw".to_string().into()))),
        )
        .await
        .unwrap();
        for node in [n1, n2] {
            let calls = node.calls();
            let lease = calls
                .iter()
                .position(|(op, _)| op == "take_write_lease")
                .unwrap();
            let fetches = calls_of(&calls[..lease], "get_node_system_info");
            assert!(!fetches.is_empty(), "{calls:?}");
            assert!(
                fetches.iter().all(|f| f.starts_with("Include")),
                "{calls:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_removed_secret_key_is_removed() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![Box::new(|t| {
            t.lines()
                .filter(|l| !l.contains("token:"))
                .map(|l| format!("{l}\n"))
                .collect()
        })]);
        let (res, calls) = run(
            node_with(&[SECRET]),
            editor,
            args(&dir, "secret", Some("db")),
        )
        .await;
        res.unwrap();
        let manifests = applied(&calls);
        assert!(!manifests.is_empty(), "{calls:?}");
        for m in manifests {
            assert!(!m.contains("token"), "{m}");
            assert!(m.contains("aHVudGVyMg==") || m.contains("hunter2"), "{m}");
        }
    }

    #[tokio::test]
    async fn added_string_data_merges_with_unchanged_data() {
        let dir = TempDir::new();
        let editor = Scripted::new(vec![Box::new(|t| {
            format!("{t}stringData:\n  extra: more\n")
        })]);
        let (res, calls) = run(
            node_with(&[SECRET]),
            editor,
            args(&dir, "secret", Some("db")),
        )
        .await;
        res.unwrap();
        let manifests = applied(&calls);
        assert!(!manifests.is_empty(), "{calls:?}");
        for m in manifests {
            assert!(m.contains("extra: more"), "{m}");
            assert!(m.contains("token: c2VjcmV0"), "{m}");
            assert!(m.contains("password: aHVudGVyMg=="), "{m}");
        }
    }

    #[tokio::test]
    async fn a_redacted_copy_on_a_later_node_aborts() {
        let dir = TempDir::new();
        let n1 = node_with(&[SECRET]);
        let redacted = {
            let mut item = stored_record(SECRET, |_| {});
            let SupportedResources::Secret(s) = SupportedResources::try_from(&item).unwrap() else {
                unreachable!()
            };
            let s = crate::skatelet::system::redact_secret_values(s, false);
            item.manifest = Some(to_manifest(&SupportedResources::Secret(s)).unwrap());
            item
        };
        let mut host = node_state("n2").host_info.unwrap();
        host.system_info.as_mut().unwrap().resources = vec![redacted];
        let n2 = MockNodeClient::new("n2").with_host_info(host);
        let editor = Scripted::new(vec![]);
        let edit = Edit {
            deps: Nodes::new(vec![n1.clone(), n2.clone()]),
            editor: Arc::new(editor.clone()),
        };
        let err = edit
            .edit_with(
                args(&dir, "secret", Some("db")),
                Arc::new(AdminSession::with_password(Some("pw".to_string().into()))),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("on node n2"), "{err}");
        assert!(editor.seen().is_empty());
        assert!(applied(&[n1.calls(), n2.calls()].concat()).is_empty());
    }

    #[tokio::test]
    async fn a_resource_changed_while_editing_is_not_applied() {
        let dir = TempDir::new();
        let changed = DEPLOYMENT.replace("image: busybox", "image: redis");
        let mut later = node_state("n1").host_info.unwrap();
        later.system_info.as_mut().unwrap().resources =
            vec![stored_record(&changed, |m| m.generation = Some(2))];
        let node = node_with(&[DEPLOYMENT]).then_host_info(later);
        let editor = Scripted::new(vec![
            Box::new(|t| t.replace("busybox", "nginx")),
            Box::new(|t| {
                assert!(t.contains("# the object has been modified"), "{t}");
                assert!(t.contains("image: nginx"), "{t}");
                t.to_string()
            }),
        ]);
        let (res, calls) = run(node, editor.clone(), args(&dir, "deployment", Some("api"))).await;
        let err = res.unwrap_err().to_string();
        assert!(applied(&calls).is_empty(), "{calls:?}");
        assert!(!err.contains("may have partly succeeded"), "{err}");
        keep_out(&editor.seen()[0].2);
    }

    #[tokio::test]
    async fn skate_apply_has_no_precondition() {
        let dir = TempDir::new();
        let mut later = node_state("n1").host_info.unwrap();
        later.system_info.as_mut().unwrap().resources = vec![stored_record(
            &DEPLOYMENT.replace("busybox", "redis"),
            |m| m.generation = Some(2),
        )];
        let node = node_with(&[DEPLOYMENT]).then_host_info(later);
        let n2 = MockNodeClient::new("n2").with_host_info(node_state("n2").host_info.unwrap());
        let nodes = Nodes::new(vec![node.clone(), n2]);
        let resource = SupportedResources::try_from(
            &serde_yaml::from_str::<serde_yaml::Value>(&DEPLOYMENT.replace("busybox", "nginx"))
                .unwrap(),
        )
        .unwrap();
        let config = Config::load(Some(config_args(&dir, None).skateconfig)).unwrap();
        Apply::apply_supported_resources(&nodes, &config, None, vec![resource], false)
            .await
            .unwrap();
        assert!(!applied(&node.calls()).is_empty());
    }

    #[tokio::test]
    async fn a_revert_after_a_failed_apply_does_not_claim_no_changes() {
        for revert in [
            Box::new(|t: &str| t.replace("nginx", "busybox")) as EditStep,
            Box::new(|_: &str| String::new()),
        ] {
            let dir = TempDir::new();
            let node = node_with(&[DEPLOYMENT]).rejecting_apply("image: nginx");
            let editor = Scripted::new(vec![Box::new(|t| t.replace("busybox", "nginx")), revert]);
            let (res, calls) =
                run(node, editor.clone(), args(&dir, "deployment", Some("api"))).await;
            assert!(!applied(&calls).is_empty(), "{calls:?}");
            let err = res.unwrap_err().to_string();
            assert!(err.contains("may have partly succeeded"), "{err}");
            assert!(!editor.seen()[0].2.parent().unwrap().exists());
        }
    }

    #[tokio::test]
    async fn an_editor_failure_after_a_failed_apply_keeps_the_file() {
        struct FailSecond(Scripted);
        impl Editor for FailSecond {
            fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>> {
                if !self.0.seen().is_empty() {
                    return Err("boom".into());
                }
                self.0.edit(path)
            }
        }
        let dir = TempDir::new();
        let node = node_with(&[DEPLOYMENT]).rejecting_apply("image: nginx");
        let scripted = Scripted::new(vec![Box::new(|t| t.replace("busybox", "nginx"))]);
        let edit = Edit {
            deps: Nodes::new(vec![node]),
            editor: Arc::new(FailSecond(scripted.clone())),
        };
        let err = edit
            .edit_with(
                args(&dir, "deployment", Some("api")),
                Arc::new(AdminSession::with_password(None)),
            )
            .await
            .unwrap_err()
            .to_string();
        let path = scripted.seen()[0].2.clone();
        assert!(err.contains("boom"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(fs::read_to_string(&path).unwrap().contains("image: nginx"));
        keep_out(&path);
    }

    #[tokio::test]
    async fn errors_never_hold_secret_values() {
        let dir = TempDir::new();
        let node = node_with(&[SECRET]).rejecting_apply("type: Other");
        let editor = Scripted::new(vec![
            Box::new(|t| {
                t.replace("type: Opaque", "type: Other")
                    .replace("aHVudGVyMg==", "aHVudGVyMw==")
            }),
            Box::new(|t| t.to_string()),
        ]);
        let (res, _) = run(node, editor.clone(), args(&dir, "secret", Some("db"))).await;
        let err = res.unwrap_err().to_string();
        for value in ["hunter", "aHVudGVy", "c2VjcmV0"] {
            assert!(!err.contains(value), "{err}");
        }
        let path = editor.seen()[0].2.clone();
        assert!(
            err.contains("held Secret values, so it was removed"),
            "{err}"
        );
        assert!(!err.contains(&path.display().to_string()), "{err}");
        assert!(
            !path.parent().unwrap().exists(),
            "a Secret edit file is never kept"
        );
    }

    #[tokio::test]
    async fn a_symlinked_edit_file_is_not_read() {
        let dir = TempDir::new();
        let target = dir.path().join("elsewhere.yaml");
        fs::write(&target, DEPLOYMENT.replace("busybox", "nginx")).unwrap();
        struct Swap(PathBuf, Arc<Mutex<Option<PathBuf>>>);
        impl Editor for Swap {
            fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>> {
                *self.1.lock().unwrap() = Some(path.to_path_buf());
                fs::remove_file(path)?;
                std::os::unix::fs::symlink(&self.0, path)?;
                Ok(())
            }
        }
        let seen = Arc::new(Mutex::new(None));
        let node = node_with(&[DEPLOYMENT]);
        let edit = Edit {
            deps: Nodes::new(vec![node.clone()]),
            editor: Arc::new(Swap(target, seen.clone())),
        };
        let err = edit
            .edit_with(
                args(&dir, "deployment", Some("api")),
                Arc::new(AdminSession::with_password(None)),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no longer a regular file"), "{err}");
        assert!(applied(&node.calls()).is_empty());
        assert!(
            !seen
                .lock()
                .unwrap()
                .clone()
                .unwrap()
                .parent()
                .unwrap()
                .exists()
        );
    }

    #[tokio::test]
    async fn cancelling_the_edit_removes_the_file() {
        struct Waiting {
            opened: Mutex<std::sync::mpsc::Sender<PathBuf>>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl Editor for Waiting {
            fn edit(&self, path: &Path) -> Result<(), Box<dyn Error>> {
                self.opened.lock().unwrap().send(path.to_path_buf())?;
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10));
                Ok(())
            }
        }
        let dir = TempDir::new();
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let edit = Edit {
            deps: Nodes::new(vec![node_with(&[SECRET])]),
            editor: Arc::new(Waiting {
                opened: Mutex::new(opened_tx),
                release: Mutex::new(release_rx),
            }),
        };
        let session = AdminSession::with_password(Some("pw".to_string().into()));
        let mut fut = Box::pin(edit.edit_with(args(&dir, "secret", Some("db")), Arc::new(session)));
        let path = loop {
            tokio::select! {
                r = &mut fut => panic!("the edit ended early: {:?}", r.err()),
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                    if let Ok(p) = opened.try_recv() { break p }
                }
            }
        };
        assert!(fs::read_to_string(&path).unwrap().contains("aHVudGVyMg=="));
        drop(fut);
        assert!(
            !path.parent().unwrap().exists(),
            "the directory must be removed"
        );
        release.send(()).unwrap();
    }

    fn namespace_v(generation: i64, team: &str) -> k8s_openapi::api::core::v1::Namespace {
        serde_yaml::from_str(&format!(
            "apiVersion: v1\nkind: Namespace\nmetadata: {{name: web, generation: {generation}, labels: {{team: {team}}}}}\n"
        ))
        .unwrap()
    }

    /// Spec "Concurrent edit": a Namespace record that changed on the nodes between
    /// the read for the editor and the write, by generation or only by content, fails
    /// the edit and sends no Namespace mutation or apply.
    #[tokio::test]
    async fn a_namespace_changed_while_editing_is_not_written() {
        use crate::test_helpers::ssh_mocks::namespace_record;
        for later in [namespace_v(2, "b"), namespace_v(1, "b")] {
            let dir = TempDir::new();
            let read = namespace_record(&namespace_v(1, "a"));
            let changed = namespace_record(&later);
            assert_ne!(
                (&read.manifest_hash, read.generation),
                (&changed.manifest_hash, changed.generation)
            );
            let node = |name: &str| {
                let mut host = node_state(name).host_info.unwrap();
                host.system_info.as_mut().unwrap().resources = vec![read.clone()];
                MockNodeClient::new(name)
                    .with_host_info(host)
                    .with_namespaces(vec![changed.clone()])
            };
            let (n1, n2) = (node("n1"), node("n2"));
            let editor = Scripted::new(vec![
                Box::new(|t| {
                    assert!(t.contains("team: a"), "{t}");
                    t.replace("team: a", "team: c")
                }),
                Box::new(|t| {
                    assert!(t.contains("# the object has been modified"), "{t}");
                    t.to_string()
                }),
            ]);
            let edit = Edit {
                deps: Nodes::new(vec![n1.clone(), n2.clone()]),
                editor: Arc::new(editor.clone()),
            };
            let mut input = args(&dir, "namespace/web", None);
            input.namespace = None;
            let res = edit
                .edit_with(
                    input,
                    Arc::new(AdminSession::with_password(Some("pw".to_string().into()))),
                )
                .await;
            let calls = [n1.calls(), n2.calls()].concat();
            assert!(res.is_err(), "{calls:?}");
            assert!(calls_of(&calls, "mutate_namespace").is_empty(), "{calls:?}");
            assert!(applied(&calls).is_empty(), "{calls:?}");
            for n in [&n1, &n2] {
                let rows = crate::node_client::NodeClient::namespace_inventory(n, None)
                    .await
                    .unwrap();
                assert_eq!(rows, vec![changed.clone()], "the newer change is kept");
            }
            keep_out(&editor.seen()[0].2);
        }
    }
}
