pub(crate) mod linux;

use crate::admission::{Policy, UsernsMode, admit_resource};
use crate::controllers::configmap::ConfigMapFiles;
use crate::exec::ShellExec;
use crate::storage::{
    CLAIM_LABEL, PINNED_REGION_USER, UID_BASE_LABEL, parse_volume_name, pinned_region_from_subid,
    pinned_userns_arg,
};
use crate::supported_resources::SupportedResources;
use anyhow::anyhow;
use chrono::{DateTime, Local};
#[cfg(target_family = "wasm")]
use deunicode::deunicode_char;
use fs2::FileExt;
use itertools::Itertools;
use k8s_openapi::Metadata;
use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use log::info;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt::{Display, Formatter};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::Path;
use strum_macros::{Display, EnumString};

pub const CHECKBOX_EMOJI: char = '✔';
pub const CROSS_EMOJI: char = '✖';
#[allow(unused)]
pub const EQUAL_EMOJI: char = '~';
#[allow(unused)]
pub const INFO_EMOJI: &str = "[i]";

#[derive(EnumString, Display)]
#[strum(serialize_all = "lowercase", prefix = "skate.io/")]
pub enum SkateLabels {
    Name,
    Namespace,
    Hash,
    Replica,
    Arch,
    Daemonset,
    Deployment,
    Statefulset,
    Nodename,
    Hostname,
    Cronjob,
    /// Hash of a workload's Pod template: an annotation on the workload, and a label on
    /// each Pod generated from it, so a Pod can be matched to the template that made it.
    #[strum(serialize = "template-hash")]
    TemplateHash,
}

#[doc(hidden)]
#[cfg(target_family = "wasm")]
#[wasm_bindgen(js_name = slugify)]
pub fn slugify_owned(s: String) -> String {
    _slugify(s.as_ref())
}

// avoid unnecessary monomorphizations
#[cfg(target_family = "wasm")]
fn _slugify(s: &str) -> String {
    let mut slug: Vec<u8> = Vec::with_capacity(s.len());
    // Starts with true to avoid leading -
    let mut prev_is_dash = true;
    {
        let mut push_char = |x: u8| {
            match x {
                b'a'..=b'z' | b'0'..=b'9' => {
                    prev_is_dash = false;
                    slug.push(x);
                }
                b'A'..=b'Z' => {
                    prev_is_dash = false;
                    // Manual lowercasing as Rust to_lowercase() is unicode
                    // aware and therefore much slower
                    slug.push(x - b'A' + b'a');
                }
                _ => {
                    if !prev_is_dash {
                        slug.push(b'-');
                        prev_is_dash = true;
                    }
                }
            }
        };

        for c in s.chars() {
            if c.is_ascii() {
                push_char(c as u8);
            } else {
                for &cx in deunicode_char(c).unwrap_or("-").as_bytes() {
                    push_char(cx);
                }
            }
        }
    }

    // It's not really unsafe in practice, we know we have ASCII
    let mut string = unsafe { String::from_utf8_unchecked(slug) };
    if string.ends_with('-') {
        string.pop();
    }
    // We likely reserved more space than needed.
    string.shrink_to_fit();
    string
}

pub fn hash_string<T>(obj: T) -> String
where
    T: Hash,
{
    let mut hasher = DefaultHasher::new();
    obj.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

pub fn calc_k8s_resource_hash(obj: impl Metadata<Ty = ObjectMeta> + Serialize + Clone) -> String {
    let mut obj = obj.clone();

    let mut labels = obj.metadata().labels.clone().unwrap_or_default();
    // remove stuff that changes regardless
    labels.remove(&SkateLabels::Hash.to_string());
    // derived from the template the pod came from: never a reason to restart it
    labels.remove(&SkateLabels::TemplateHash.to_string());
    obj.metadata_mut().generation = None;

    // sort labels
    labels = labels
        .into_iter()
        .sorted_by_key(|(k, _v)| k.clone())
        .collect();
    obj.metadata_mut().labels = Option::from(labels);

    let mut annotations = obj.metadata().annotations.clone().unwrap_or_default();

    // sort annotations
    annotations = annotations
        .into_iter()
        .sorted_by_key(|(k, _v)| k.clone())
        .collect();
    obj.metadata_mut().annotations = Option::from(annotations);

    let serialized = serde_yaml::to_string(&obj).unwrap();

    let mut hasher = DefaultHasher::new();
    serialized.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// Hash of a workload's Pod template, as stored (after fixup), for `skate.io/template-hash`.
pub fn pod_template_hash(template: &impl Serialize) -> String {
    hash_string(serde_yaml::to_string(template).unwrap_or_default())
}

/// Sets `skate.io/template-hash` to `hash` in `labels`.
pub fn set_template_hash_label(
    labels: &mut Option<std::collections::BTreeMap<String, String>>,
    hash: &str,
) {
    labels
        .get_or_insert_with(Default::default)
        .insert(SkateLabels::TemplateHash.to_string(), hash.to_string());
}

#[derive(Serialize, Default, Deserialize, Debug, Clone, Eq, Hash, PartialEq)]
pub struct NamespacedName {
    pub name: String,
    pub namespace: String,
}

impl From<&str> for NamespacedName {
    fn from(s: &str) -> Self {
        let parts: Vec<_> = s.split('.').collect();
        Self {
            name: parts.first().unwrap_or(&"").to_string(),
            namespace: parts.last().unwrap_or(&"").to_string(),
        }
    }
}

impl Display for NamespacedName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(format!("{}.{}", self.name, self.namespace).as_str())
    }
}

impl NamespacedName {
    pub fn new(name: &str, namespace: &str) -> Self {
        NamespacedName {
            name: name.to_string(),
            namespace: namespace.to_string(),
        }
    }
}

pub trait GetSkateLabels {
    fn namespaced_name(&self) -> NamespacedName;
    #[allow(unused)]
    fn hash(&self) -> String;
}

#[allow(unused)]
pub fn get_label_value(
    labels: &Option<std::collections::BTreeMap<String, String>>,
    key: &str,
) -> Option<String> {
    labels.as_ref().and_then(|l| l.get(key).cloned())
}

pub fn get_skate_label_value(
    labels: &Option<std::collections::BTreeMap<String, String>>,
    key: &SkateLabels,
) -> Option<String> {
    labels
        .as_ref()
        .and_then(|l| l.get(&key.to_string()).cloned())
}

impl GetSkateLabels for ObjectMeta {
    fn namespaced_name(&self) -> NamespacedName {
        let name = get_skate_label_value(&self.labels, &SkateLabels::Name);
        let ns = get_skate_label_value(&self.labels, &SkateLabels::Namespace);

        if name.is_none() {
            panic!("metadata missing skate.io/name label")
        }

        if ns.is_none() {
            panic!("metadata missing skate.io/namespace label")
        }

        NamespacedName::new(&name.unwrap(), &ns.unwrap())
    }

    fn hash(&self) -> String {
        get_skate_label_value(&self.labels, &SkateLabels::Hash).unwrap_or("".to_string())
    }
}

// returns name, namespace
pub fn metadata_name(obj: &impl Metadata<Ty = ObjectMeta>) -> NamespacedName {
    let m = obj.metadata();
    m.namespaced_name()
}

// hash_k8s_resource hashes a k8s resource and adds the hash to the labels, also returning it
pub fn hash_k8s_resource(obj: &mut (impl Metadata<Ty = ObjectMeta> + Serialize + Clone)) -> String {
    let hash = calc_k8s_resource_hash(obj.clone());

    let mut labels = obj.metadata().labels.clone().unwrap_or_default();
    labels.insert(SkateLabels::Hash.to_string(), hash.clone());
    obj.metadata_mut().labels = Option::from(labels);
    hash
}

// age returns the age of a resource in a human-readable format, with only the first segment of resolution (eg 2d1h4m  becomes 2d)
pub fn age(date_time: DateTime<Local>) -> String {
    match Local::now().signed_duration_since(date_time).to_std() {
        Ok(duration) => {
            if duration.as_secs() < 60 {
                return format!("{}s", duration.as_secs());
            }
            let minutes = duration.as_secs() / 60;
            if minutes < 60 {
                return format!("{}m", minutes);
            }
            let hours = duration.as_secs() / (60 * 60);
            if hours < 24 {
                return format!("{}h", hours);
            }

            let days = duration.as_secs() / (60 * 60 * 24);
            format!("{}d", days)
        }
        Err(_) => "".to_string(),
    }
}

/// Starts `cmd` detached from the caller. On a systemd host it runs as its own transient
/// unit: a plain child stays in the caller's cgroup, and when the caller belongs to a
/// service (a `skate-gateway@` connection, or the podman running an OCI hook for one)
/// systemd kills it the moment that unit stops, e.g. `skatelet dns add` from the
/// poststart hook of a pod applied through the gateway.
pub fn spawn_orphan_process<I, S>(cmd: &str, args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<_> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    // sd_booted(3): systemd is the init system
    if Path::new("/run/systemd/system").exists() {
        let started = orphan_command(cmd, &args, true)
            .status()
            .is_ok_and(|s| s.success());
        if started {
            return;
        }
    }
    // The fact that we don't have a `?` or `unrwap` here is intentional
    // This disowns the process, which is what we want.
    let _ = orphan_command(cmd, &args, false).spawn();
}

fn orphan_command(cmd: &str, args: &[OsString], systemd: bool) -> std::process::Command {
    let mut command = if systemd {
        let mut c = crate::exec::command("systemd-run");
        // --no-block: return once the unit is queued; --collect: no failed unit left behind
        c.args(["--no-block", "--collect", "--quiet", "--"])
            .arg(cmd);
        c
    } else {
        crate::exec::command(cmd)
    };
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}
pub fn lock_file<T>(
    file: &str,
    cb: Box<dyn FnOnce() -> Result<T, Box<dyn Error>>>,
) -> Result<T, Box<dyn Error>> {
    let lock_path = Path::new(file);
    let lock_file =
        File::create(lock_path).map_err(|e| anyhow!("failed to create/open lock file: {}", e))?;
    info!("waiting for lock on {}", lock_path.display());
    lock_file.lock_exclusive()?;
    info!("locked {}", lock_path.display());
    let result = cb();
    lock_file.unlock()?;
    info!("unlocked {}", lock_path.display());
    result
}

fn write_manifest_to_file(manifest: &str) -> Result<String, Box<dyn Error>> {
    let file_path = format!("/tmp/skate-{}.yaml", hash_string(manifest));
    let mut file = File::create(file_path.clone()).expect("failed to open file for manifests");
    file.write_all(manifest.as_ref())
        .expect("failed to write manifest to file");
    Ok(file_path)
}

/// Plays `object` with `podman play kube`. Admission runs first, so a rejected pod never
/// reaches podman, and picks the pod's `--userns` mode (design.md D1). Objects that start
/// no pod (eg a Secret) are played without `--userns`.
///
/// A pod mounting PVC volumes gets them created first, labelled with their PVC and UID
/// base, and runs in its PVC's pinned UID block unless it needs host identity
/// (openspec add-local-storage-class D1).
///
/// `configmaps` are the ConfigMaps the pod references, already resolved from its own
/// namespace; each is handed to podman with `--configmap` (openspec add-configmap D2).
pub fn apply_play(
    execer: &Box<dyn ShellExec>,
    policy: &Policy,
    object: &SupportedResources,
    configmaps: &[ConfigMap],
) -> Result<(), Box<dyn Error>> {
    apply_play_with_subuid(execer.as_ref(), policy, object, SUBUID_PATH, configmaps)
}

/// Where the ConfigMap files for a play are written, like the played manifest.
const CONFIGMAP_FILES_BASE: &str = "/tmp";

pub(crate) const SUBUID_PATH: &str = "/etc/subuid";

/// A PVC volume a pod mounts: (volume, namespace, claim).
type PvcVolume = (String, String, String);

/// A pod's UID base and the PVC volumes it mounts.
type PinnedVolumes = (u64, Vec<PvcVolume>);

/// The UID base and PVC volumes of a pod that mounts any, from its rewritten
/// `claimName`s and its `skate.io/uid-base` label.
fn pinned_volumes(object: &SupportedResources) -> Result<Option<PinnedVolumes>, Box<dyn Error>> {
    let SupportedResources::Pod(pod) = object else {
        return Ok(None);
    };
    let volumes: Vec<PvcVolume> = pod
        .spec
        .iter()
        .flat_map(|s| s.volumes.iter().flatten())
        .filter_map(|v| v.persistent_volume_claim.as_ref())
        .filter_map(|c| {
            let (ns, claim, _) = parse_volume_name(&c.claim_name)?;
            Some((c.claim_name.clone(), ns, claim))
        })
        .unique()
        .collect();
    if volumes.is_empty() {
        return Ok(None);
    }
    let base = pod
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(UID_BASE_LABEL))
        .ok_or_else(|| anyhow!("pod mounts PVC volumes but has no {} label", UID_BASE_LABEL))?;
    let base: u64 = base
        .parse()
        .map_err(|_| anyhow!("invalid {} label {:?}", UID_BASE_LABEL, base))?;
    Ok(Some((base, volumes)))
}

/// Creates each PVC volume that doesn't exist yet, labelled so `skatelet delete` finds
/// it and its UID base is visible on the node.
fn ensure_pvc_volumes(
    execer: &dyn ShellExec,
    base: u64,
    volumes: &[PvcVolume],
) -> Result<(), Box<dyn Error>> {
    for (volume, ns, claim) in volumes {
        if execer
            .exec("podman", &["volume", "exists", volume], None)
            .is_ok()
        {
            continue;
        }
        execer.exec(
            "podman",
            &[
                "volume",
                "create",
                "--label",
                &format!("{}={}", SkateLabels::Namespace, ns),
                "--label",
                &format!("{}={}", CLAIM_LABEL, claim),
                "--label",
                &format!("{}={}", UID_BASE_LABEL, base),
                volume,
            ],
            None,
        )?;
    }
    Ok(())
}

/// The `--userns` argument for playing `object` in mode `userns`, creating its PVC
/// volumes first. A pod mounting PVC volumes runs in its PVC's pinned UID block, which
/// must be one of this node's (read from `subuid_path`), unless it needs host identity.
/// Shared by `kube play` of a pod and by cron runs (openspec cronjob-pvcs D3).
pub(crate) fn pod_userns_arg(
    execer: &dyn ShellExec,
    userns: Option<UsernsMode>,
    object: &SupportedResources,
    subuid_path: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let pinned = pinned_volumes(object)?;
    let userns_arg = match (userns, &pinned) {
        (Some(UsernsMode::Auto), Some((base, _))) => {
            // the base comes from the manifest, so it must be one of skate's own blocks:
            // anything else could map container root onto a host account
            let subuid = std::fs::read_to_string(subuid_path).unwrap_or_default();
            let region = pinned_region_from_subid(&subuid).ok_or_else(|| {
                anyhow!(
                    "this node has no {} entry in {}: run `skate upgrade node` to use PVCs",
                    PINNED_REGION_USER,
                    subuid_path
                )
            })?;
            if !region.holds_block(*base) {
                return Err(anyhow!(
                    "UID base {} is not a block of this node's pinned ID region {}",
                    base,
                    region.entry()
                )
                .into());
            }
            Some(pinned_userns_arg(*base))
        }
        (Some(mode), _) => Some(mode.podman_arg().to_string()),
        (None, _) => None,
    };
    if let Some((base, volumes)) = &pinned {
        ensure_pvc_volumes(execer, *base, volumes)?;
    }
    Ok(userns_arg)
}

pub(crate) fn apply_play_with_subuid(
    execer: &dyn ShellExec,
    policy: &Policy,
    object: &SupportedResources,
    subuid_path: &str,
    configmaps: &[ConfigMap],
) -> Result<(), Box<dyn Error>> {
    let userns = admit_resource(policy, object)?;
    let userns_arg = pod_userns_arg(execer, userns, object, subuid_path)?;

    let file_path = write_manifest_to_file(&serde_yaml::to_string(object)?)?;
    // removed when dropped, after the play, whether it succeeded or not
    let configmap_files = ConfigMapFiles::write(Path::new(CONFIGMAP_FILES_BASE), configmaps)?;
    let configmap_args = configmap_files.args();

    let mut args = vec!["play", "kube", &file_path, "--start"];
    if let Some(userns) = userns_arg.as_deref() {
        args.push(userns);
    }
    if !object.host_network() {
        args.push("--network=skate")
    }
    args.extend(configmap_args.iter().map(String::as_str));

    let (program, args) = play_command(&args, execer.under_systemd());
    let result = execer.exec(program, &args, None)?;

    if !result.is_empty() {
        println!("{}", result);
    }
    Ok(())
}

/// The command that plays a manifest. Under systemd, podman runs in its own transient
/// scope so everything it starts outlives the caller's unit: fuse-overlayfs (rootful
/// podman on fuse storage, e.g. sind) and conmon would otherwise stay in the caller's
/// cgroup, and a gateway connection is a short-lived unit whose cgroup systemd kills
/// when it ends, taking the containers' filesystems with it (design D8).
fn play_command<'a>(podman_args: &[&'a str], systemd: bool) -> (&'static str, Vec<&'a str>) {
    if systemd {
        let mut args = vec!["--scope", "--quiet", "--collect", "--", "podman"];
        args.extend_from_slice(podman_args);
        ("systemd-run", args)
    } else {
        ("podman", podman_args.to_vec())
    }
}

pub fn version(long: bool) -> String {
    let tag = crate::build::TAG;
    let short_version = if tag.is_empty() {
        crate::build::COMMIT_HASH
    } else {
        tag
    };

    if !long {
        return short_version.to_string();
    }
    format!(
        r#"{}
branch:{}
commit_hash:{}
build_time:{}"#,
        short_version,
        crate::build::BRANCH,
        crate::build::COMMIT_HASH,
        crate::build::BUILD_TIME
    )
}

pub fn tabled_display_option<T>(o: &Option<T>) -> String
where
    T: Display,
{
    match o {
        Some(s) => format!("{}", s),
        None => "-".to_string(),
    }
}

pub static RE_CIDR: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^([0-9]{1,3}\.){3}[0-9]{1,3}($|/(16|24))").unwrap());
pub static RE_IP: Lazy<Regex> = Lazy::new(|| Regex::new(r"^([0-9]{1,3}\.){3}[0-9]{1,3}$").unwrap());
pub static RE_HOST_SEGMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[0-9a-z\-_]+$").unwrap());

pub enum ImageTagFormat {
    None,
    Digest(String),
    Tag(String),
}
impl ImageTagFormat {
    pub fn to_suffix(&self) -> String {
        match self {
            ImageTagFormat::None => "".to_string(),
            ImageTagFormat::Digest(digest) => format!("@{digest}"),
            ImageTagFormat::Tag(tag) => format!(":{tag}"),
        }
    }
}
/// Splits a container image string into its base image and tag/digest.
pub fn split_container_image(image: &str) -> (String, ImageTagFormat) {
    if image.contains('@') {
        let (image, digest) = image.split_once('@').unwrap();
        let digest = digest.to_string();
        (image.to_string(), ImageTagFormat::Digest(digest))
    } else if image.contains(':') {
        let (image, tag) = image.split_once(':').unwrap();
        let tag = tag.to_string();
        (image.to_string(), ImageTagFormat::Tag(tag))
    } else {
        (image.to_string(), ImageTagFormat::None)
    }
}

pub trait VecInto<D> {
    #[allow(unused)]
    fn vec_into(self) -> Vec<D>;
}

impl<E, D> VecInto<D> for Vec<E>
where
    D: From<E>,
{
    fn vec_into(self) -> Vec<D> {
        self.into_iter().map(std::convert::Into::into).collect()
    }
}

pub trait TryVecInto<D> {
    type Error;
    fn try_vec_into(self) -> Result<Vec<D>, Self::Error>;
}

impl<E, D, E2> TryVecInto<D> for Vec<E>
where
    D: TryFrom<E, Error = E2>,
{
    type Error = E2;
    fn try_vec_into(self) -> Result<Vec<D>, Self::Error> {
        self.into_iter().map(TryFrom::try_from).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::util::{SkateLabels, age, get_label_value, orphan_command, play_command};
    use chrono::{Duration, Local};
    use std::ffi::OsString;

    #[test]
    fn play_runs_in_its_own_scope_under_systemd() {
        let podman = ["play", "kube", "/tmp/x.yaml", "--start"];
        let (program, args) = play_command(&podman, true);
        assert_eq!(program, "systemd-run");
        assert_eq!(
            args,
            vec![
                "--scope",
                "--quiet",
                "--collect",
                "--",
                "podman",
                "play",
                "kube",
                "/tmp/x.yaml",
                "--start"
            ]
        );
        let (program, args) = play_command(&podman, false);
        assert_eq!(program, "podman");
        assert_eq!(args, podman.to_vec());
    }

    #[test]
    fn orphan_runs_as_its_own_systemd_unit() {
        // Regression: spawned directly from a poststart hook under skate-gateway@, `skatelet
        // dns add` shared the gateway's cgroup and was killed when the connection ended,
        // so gateway-applied pods never got DNS entries.
        let args = [
            OsString::from("dns"),
            OsString::from("add"),
            OsString::from("id"),
        ];
        let c = orphan_command("skatelet", &args, true);
        assert_eq!(c.get_program(), "systemd-run");
        let argv: Vec<_> = c.get_args().collect();
        assert_eq!(
            argv,
            [
                "--no-block",
                "--collect",
                "--quiet",
                "--",
                "skatelet",
                "dns",
                "add",
                "id"
            ]
        );

        let c = orphan_command("skatelet", &args, false);
        assert_eq!(c.get_program(), "skatelet");
        assert_eq!(c.get_args().collect::<Vec<_>>(), ["dns", "add", "id"]);
    }

    #[test]
    fn test_age() {
        let conditions = &[
            (Local::now(), "0s"),
            (Local::now() - Duration::seconds(20), "20s"),
            (Local::now() - Duration::minutes(20), "20m"),
            (Local::now() - Duration::minutes(20 * 60), "20h"),
            (Local::now() - Duration::minutes(20 * 60 * 24), "20d"),
        ];

        for (input, expect) in conditions {
            let output = age(*input);
            assert_eq!(output, *expect, "input: {}", input);
        }
    }

    #[test]
    fn test_get_label_value() {
        let labels = std::collections::BTreeMap::from([
            ("skate.io/name".to_string(), "test".to_string()),
            ("skate.io/namespace".to_string(), "default".to_string()),
        ]);
        let name = get_label_value(&Some(labels), "skate.io/name");
        assert_eq!(name, Some("test".to_string()));
    }

    #[test]
    fn test_skate_labels_serialize() {
        assert_eq!("skate.io/name", SkateLabels::Name.to_string());
        assert_eq!("skate.io/daemonset", SkateLabels::Daemonset.to_string());
        assert_eq!("skate.io/statefulset", SkateLabels::Statefulset.to_string());
        assert_eq!(
            "skate.io/template-hash",
            SkateLabels::TemplateHash.to_string()
        );
    }

    #[test]
    fn template_hash_label_does_not_change_the_resource_hash() {
        use k8s_openapi::api::core::v1::Pod;
        let mut pod = Pod::default();
        pod.metadata.name = Some("p".to_string());
        use crate::util::{calc_k8s_resource_hash, set_template_hash_label};
        let before = calc_k8s_resource_hash(pod.clone());
        set_template_hash_label(&mut pod.metadata.labels, "abc");
        assert_eq!(before, calc_k8s_resource_hash(pod));
    }

    mod apply_play {
        use crate::admission::Policy;
        use crate::exec::ShellExec;
        use crate::supported_resources::SupportedResources;
        use crate::test_helpers::exec::RecordingExec;
        use crate::util::{apply_play, apply_play_with_subuid};
        use k8s_openapi::api::core::v1::{Pod, Secret};

        const POLICY: &str = "/etc/skate/policy.yaml";

        /// A pod in namespace `web`, `spec` (YAML) appended to its spec.
        fn pod(spec: &str) -> SupportedResources {
            let yaml = format!(
                r#"
apiVersion: v1
kind: Pod
metadata:
  name: app.web
  namespace: web
  labels:
    skate.io/name: app
    skate.io/namespace: web
spec:
  containers:
  - name: app
    image: busybox
{}
"#,
                spec
            );
            SupportedResources::Pod(serde_yaml::from_str::<Pod>(&yaml).unwrap())
        }

        fn host_path_pod(read_only: bool) -> SupportedResources {
            pod(&format!(
                r#"
    volumeMounts:
    - {{name: data, mountPath: /data, readOnly: {}}}
  volumes:
  - {{name: data, hostPath: {{path: /var/lib/skate-test/data}}}}
"#,
                read_only
            ))
        }

        fn web_policy(grant: &str) -> Policy {
            Policy::parse(
                &format!("version: 1\nnamespaces:\n  web:\n{}\n", grant),
                POLICY,
            )
            .unwrap()
        }

        /// The single podman call apply_play made, without the generated manifest path.
        fn play(policy: &Policy, object: &SupportedResources) -> Vec<String> {
            let exec = RecordingExec::default();
            let execer: Box<dyn ShellExec> = Box::new(exec.clone());
            apply_play(&execer, policy, object, &[]).unwrap();
            let calls = exec.podman_calls();
            assert_eq!(calls.len(), 1, "{:?}", calls);
            calls[0]
                .split(' ')
                .filter(|a| !a.starts_with("/tmp/skate-"))
                .map(String::from)
                .collect()
        }

        #[test]
        fn ungranted_pod_plays_with_userns_auto() {
            assert_eq!(
                play(&Policy::defaults_only(POLICY), &pod("")),
                [
                    "podman",
                    "play",
                    "kube",
                    "--start",
                    "--userns=auto",
                    "--network=skate"
                ]
            );
        }

        #[test]
        fn read_only_host_path_grant_plays_with_userns_auto() {
            let policy = web_policy(
                "    hostPath:\n    - prefix: /var/lib/skate-test\n      readOnly: true",
            );
            let args = play(&policy, &host_path_pod(true));
            assert!(args.contains(&"--userns=auto".to_string()), "{:?}", args);
            assert!(!args.contains(&"--userns=host".to_string()), "{:?}", args);
        }

        #[test]
        fn read_write_host_path_grant_plays_with_userns_host() {
            let policy = web_policy("    hostPath:\n    - prefix: /var/lib/skate-test");
            let args = play(&policy, &host_path_pod(false));
            assert!(args.contains(&"--userns=host".to_string()), "{:?}", args);
            assert!(!args.contains(&"--userns=auto".to_string()), "{:?}", args);
            // a read-only mount under the same read-write grant keeps isolation
            let args = play(&policy, &host_path_pod(true));
            assert!(args.contains(&"--userns=auto".to_string()), "{:?}", args);
        }

        #[test]
        fn host_network_grant_plays_with_userns_host() {
            let policy = web_policy("    hostNetwork: true");
            assert_eq!(
                play(&policy, &pod("  hostNetwork: true")),
                ["podman", "play", "kube", "--start", "--userns=host"]
            );
        }

        #[test]
        fn rejected_pod_is_never_played() {
            let exec = RecordingExec::default();
            let execer: Box<dyn ShellExec> = Box::new(exec.clone());
            let r = apply_play(
                &execer,
                &Policy::defaults_only(POLICY),
                &pod("  hostNetwork: true"),
                &[],
            );
            assert!(r.is_err());
            assert!(exec.podman_calls().is_empty());
        }

        /// A pod mounting PVC `data` of `web` as volume `skate-web_data`, with `extra`
        /// appended to its spec.
        fn pvc_pod(base: &str, extra: &str) -> SupportedResources {
            let SupportedResources::Pod(mut p) = pod(&format!(
                "    volumeMounts:\n    - {{name: data, mountPath: /data}}\n  volumes:\n  - {{name: data, persistentVolumeClaim: {{claimName: skate-web_data}}}}\n{}",
                extra
            )) else {
                unreachable!()
            };
            p.metadata
                .labels
                .as_mut()
                .unwrap()
                .insert("skate.io/uid-base".into(), base.into());
            SupportedResources::Pod(p)
        }

        /// Plays `object` on a node whose /etc/subuid is `subuid`, returning every podman
        /// call (manifest path dropped) or the error.
        fn play_on_node(
            policy: &Policy,
            object: &SupportedResources,
            subuid: &str,
            exec: RecordingExec,
        ) -> Result<Vec<String>, String> {
            let dir = crate::test_helpers::tempdir::TempDir::new();
            let path = dir.path().join("subuid");
            std::fs::write(&path, subuid).unwrap();
            let execer: Box<dyn ShellExec> = Box::new(exec.clone());
            apply_play_with_subuid(execer.as_ref(), policy, object, path.to_str().unwrap(), &[])
                .map_err(|e| e.to_string())?;
            Ok(exec
                .podman_calls()
                .into_iter()
                .map(|c| {
                    c.split(' ')
                        .filter(|a| !a.starts_with("/tmp/skate-"))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect())
        }

        const NODE_SUBUID: &str = "containers:165536:1000000\nskate-pinned:102400000:1048576\n";

        #[test]
        fn pvc_pod_plays_in_its_pinned_block_and_creates_its_volume() {
            // `volume exists` fails: the volume is new
            let exec = RecordingExec::default().fail_on("podman volume exists");
            let calls = play_on_node(
                &Policy::defaults_only(POLICY),
                &pvc_pod("102401024", ""),
                NODE_SUBUID,
                exec,
            )
            .unwrap();
            assert_eq!(
                calls,
                [
                    "podman volume exists skate-web_data",
                    "podman volume create --label skate.io/namespace=web --label skate.io/claim=data --label skate.io/uid-base=102401024 skate-web_data",
                    "podman play kube --start --userns=auto:uidmapping=0:102401024:1024,gidmapping=0:102401024:1024 --network=skate",
                ]
            );
        }

        #[test]
        fn existing_pvc_volume_is_reused() {
            let calls = play_on_node(
                &Policy::defaults_only(POLICY),
                &pvc_pod("102400000", ""),
                NODE_SUBUID,
                RecordingExec::default(),
            )
            .unwrap();
            assert_eq!(calls.len(), 2, "{:?}", calls);
            assert_eq!(calls[0], "podman volume exists skate-web_data");
        }

        #[test]
        fn host_identity_pvc_pod_keeps_userns_host() {
            let policy = web_policy("    hostNetwork: true");
            let calls = play_on_node(
                &policy,
                &pvc_pod("102400000", "  hostNetwork: true\n"),
                // host pods don't need the region
                "",
                RecordingExec::default(),
            )
            .unwrap();
            assert!(
                calls.last().unwrap().contains(" --userns=host"),
                "{:?}",
                calls
            );
            assert!(!calls.last().unwrap().contains("uidmapping"), "{:?}", calls);
        }

        #[test]
        fn pod_without_pvc_keeps_userns_auto() {
            // a bare (pre-PVC) claim and no uid-base label
            let p = pod("  volumes:\n  - {name: data, persistentVolumeClaim: {claimName: data}}\n");
            let calls = play_on_node(
                &Policy::defaults_only(POLICY),
                &p,
                NODE_SUBUID,
                RecordingExec::default(),
            )
            .unwrap();
            assert_eq!(
                calls,
                ["podman play kube --start --userns=auto --network=skate"]
            );
        }

        #[test]
        fn uid_base_outside_the_pinned_region_is_refused() {
            for base in ["0", "165536", "102400001", "103448576", "x"] {
                let exec = RecordingExec::default();
                let err = play_on_node(
                    &Policy::defaults_only(POLICY),
                    &pvc_pod(base, ""),
                    NODE_SUBUID,
                    exec.clone(),
                )
                .unwrap_err();
                assert!(err.contains(base), "{base}: {err}");
                assert!(exec.podman_calls().is_empty(), "{:?}", exec.podman_calls());
            }
        }

        #[test]
        fn pvc_pod_on_a_node_without_the_region_is_refused() {
            let err = play_on_node(
                &Policy::defaults_only(POLICY),
                &pvc_pod("102400000", ""),
                "containers:165536:1000000\n",
                RecordingExec::default(),
            )
            .unwrap_err();
            assert!(err.contains("skate upgrade node"), "{err}");
        }

        #[test]
        fn secret_plays_without_userns() {
            let secret: Secret = serde_yaml::from_str(
                r#"
apiVersion: v1
kind: Secret
metadata:
  name: creds.web
  namespace: web
data:
  password: aHVudGVyMg==
"#,
            )
            .unwrap();
            let args = play(
                &Policy::defaults_only(POLICY),
                &SupportedResources::Secret(secret),
            );
            assert_eq!(
                args,
                ["podman", "play", "kube", "--start", "--network=skate"]
            );
        }
    }
}
