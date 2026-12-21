use crate::admission::policy::{Grants, POLICY_PATH, Policy};
use crate::namespaces::{self, Action, Mutation};
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::{
    Resource, ResourceType, delete_resource, get_resource, list_resources_by_type, upsert_resource,
};
use anyhow::{Context, Result, bail, ensure};
use k8s_openapi::api::core::v1::Namespace;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::namespaces::GRANTS;
const PROTECTED: &str = "skate.io/protected";
const DELETING: &str = "skate.io/deleting";
const PENDING: &str = "skate.io/pending";
const FINALIZING: &str = "skate.io/finalizing";

fn policy_path() -> &'static Path {
    Path::new(POLICY_PATH)
}

/// The lock is independent of the effective file, whose inode changes at activation.
/// Hold it only for short reads and writes of the policy, never while workloads start.
async fn policy_lock(path: &Path, write: bool) -> Result<File> {
    let path = path.with_extension("lock");
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .create(write)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening namespace policy lock {}", path.display()))?;
    verify_file(&file)?;
    acquire(file, write, "locking namespace policy").await
}

/// Admissions and cleanup in a namespace hold this lock shared until they finish.
/// Deletion holds it exclusively, so it never runs alongside work in that namespace.
/// Grant changes and setup do not take it, so slow deploys cannot block them.
async fn namespace_lock(path: &Path, name: &str, write: bool) -> Result<File> {
    crate::validation::dns1123_label("namespace name", name)?;
    let dir = path.with_file_name("namespace-locks");
    use std::os::unix::fs::DirBuilderExt;
    if let Err(error) = std::fs::DirBuilder::new().mode(0o755).create(&dir)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error).with_context(|| format!("creating {}", dir.display()));
    }
    let metadata = std::fs::symlink_metadata(&dir)?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o022 == 0,
        "namespace lock directory has unsafe permissions"
    );
    let path = dir.join(format!("{name}.lock"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening namespace lock {}", path.display()))?;
    verify_file(&file)?;
    acquire(file, write, "locking namespace").await
}

async fn acquire(file: File, write: bool, what: &'static str) -> Result<File> {
    let start = tokio::time::Instant::now();
    loop {
        let acquired = if write {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        match acquired {
            Ok(()) => return Ok(file),
            Err(error)
                if error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                    && start.elapsed() < Duration::from_secs(30) =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error).context(what),
        }
    }
}

fn verify_file(file: &File) -> Result<()> {
    let metadata = file.metadata()?;
    #[cfg(test)]
    let owner = unsafe { libc::geteuid() };
    #[cfg(not(test))]
    let owner = 0;
    ensure!(
        metadata.is_file() && metadata.uid() == owner && metadata.mode() & 0o022 == 0,
        "namespace policy file has unsafe ownership or permissions"
    );
    Ok(())
}

fn read_policy(path: &Path) -> Result<Option<String>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("opening namespace policy"),
    };
    verify_file(&file)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(Some(contents))
}

fn digest(contents: &str) -> String {
    format!("{:x}", Sha256::digest(contents))
}

#[derive(sqlx::FromRow)]
struct Activation {
    revision: String,
    pending: bool,
    pending_name: Option<String>,
}

async fn state(db: &mut SqliteConnection) -> Result<Option<Activation>> {
    Ok(
        sqlx::query_as("SELECT revision, pending, pending_name FROM namespace_policy WHERE id = 1")
            .fetch_optional(db)
            .await?,
    )
}

async fn set_pending(db: &mut SqliteConnection, revision: &str, name: Option<&str>) -> Result<()> {
    sqlx::query(
        "INSERT INTO namespace_policy (id, revision, pending, pending_name) VALUES (1, ?, 1, ?)
         ON CONFLICT (id) DO UPDATE SET revision = excluded.revision, pending = 1, pending_name = excluded.pending_name",
    )
    .bind(revision)
    .bind(name)
    .execute(db)
    .await?;
    Ok(())
}

fn namespace(name: &str, grants: Option<&Grants>) -> Result<Namespace> {
    let annotations = grants
        .map(|grants| -> Result<_> {
            Ok(BTreeMap::from([(
                GRANTS.to_string(),
                serde_yaml::to_string(grants)?,
            )]))
        })
        .transpose()?;
    let namespace = Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            generation: Some(1),
            annotations,
            ..Default::default()
        },
        ..Default::default()
    };
    namespaces::validate(&namespace)?;
    Ok(namespace)
}

fn flag(namespace: &Namespace, key: &str) -> bool {
    namespace
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(key))
        .is_some_and(|value| value == "true")
}

fn flags_removed(namespace: &mut Namespace) {
    if let Some(annotations) = namespace.metadata.annotations.as_mut() {
        for key in [PROTECTED, DELETING, PENDING, FINALIZING] {
            annotations.remove(key);
        }
        if annotations.is_empty() {
            namespace.metadata.annotations = None;
        }
    }
}

fn set_flag(namespace: &mut Namespace, key: &str) {
    namespace
        .metadata
        .annotations
        .get_or_insert_with(BTreeMap::new)
        .insert(key.to_string(), "true".to_string());
}

fn decode(record: &Resource) -> Result<Namespace> {
    let namespace = serde_json::from_value::<Namespace>(record.manifest.clone())
        .context("invalid stored namespace manifest")?;
    let mut manifest = namespace.clone();
    flags_removed(&mut manifest);
    namespaces::validate(&manifest).context("invalid stored namespace")?;
    ensure!(
        record.namespace.is_empty()
            && manifest.metadata.name.as_deref() == Some(record.name.as_str())
            && manifest.metadata.generation == Some(record.generation)
            && namespaces::revision(&manifest) == record.hash,
        "stored namespace {} does not match its revision",
        record.name
    );
    Ok(namespace)
}

async fn store(db: &mut SqliteConnection, namespace: &Namespace) -> Result<()> {
    let mut manifest = namespace.clone();
    flags_removed(&mut manifest);
    namespaces::validate(&manifest)?;
    let record = Resource {
        resource_type: ResourceType::Namespace,
        name: manifest
            .metadata
            .name
            .clone()
            .context("missing namespace name")?,
        namespace: String::new(),
        hash: namespaces::revision(&manifest),
        manifest: serde_json::to_value(namespace)?,
        generation: manifest
            .metadata
            .generation
            .context("missing namespace generation")?,
        ..Default::default()
    };
    ensure!(
        record.generation > 0,
        "namespace generation must be positive"
    );
    upsert_resource(db, &record).await?;
    Ok(())
}

fn compile(records: &[Resource], path: &Path) -> Result<Policy> {
    let mut policy = Policy::embedded_default(&path.display().to_string());
    for record in records {
        let namespace = decode(record)?;
        if flag(&namespace, FINALIZING) {
            continue;
        }
        if let Some(grants) = namespaces::grants(&namespace)? {
            policy.namespaces.insert(record.name.clone(), grants);
        }
    }
    policy.validate()?;
    Ok(policy)
}

fn verify_active(path: &Path, activation: Option<&Activation>, policy: &Policy) -> Result<()> {
    let Some(Activation {
        revision,
        pending: false,
        ..
    }) = activation
    else {
        bail!("namespace policy activation is pending or has not been initialized");
    };
    let expected = serde_yaml::to_string(policy)?;
    let actual = read_policy(path)?.context("namespace policy file is missing")?;
    ensure!(
        actual == expected && digest(&actual) == *revision,
        "namespace policy file does not match the approved revision"
    );
    Ok(())
}

struct StagedPolicy(PathBuf);

impl StagedPolicy {
    fn new(path: &Path, content: &str) -> Result<Self> {
        let staged_path = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&staged_path)?;
        let staged = Self(staged_path);
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(staged)
    }

    async fn activate(self, db: &SqlitePool, path: &Path, content: &str) -> Result<()> {
        fs::rename(&self.0, path).context("installing the approved namespace policy")?;
        File::open(
            path.parent()
                .context("namespace policy has no parent directory")?,
        )?
        .sync_all()?;
        ensure!(
            read_policy(path)?.as_deref() == Some(content),
            "installed namespace policy failed verification"
        );
        let mut tx = db.begin().await?;
        let completed = sqlx::query(
            "UPDATE namespace_policy SET pending = 0, pending_name = NULL WHERE id = 1 AND revision = ?"
        )
            .bind(digest(content))
            .execute(&mut *tx)
            .await?;
        ensure!(
            completed.rows_affected() == 1,
            "approved namespace policy revision changed during activation"
        );
        let records = list_resources_by_type(&mut *tx, &ResourceType::Namespace).await?;
        for record in records {
            if flag(&decode(&record)?, FINALIZING) {
                delete_resource(&mut *tx, &ResourceType::Namespace, &record.name, "").await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

impl Drop for StagedPolicy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn commit_policy(
    db: &SqlitePool,
    mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    path: &Path,
    policy: &Policy,
    name: Option<&str>,
) -> Result<()> {
    let content = serde_yaml::to_string(policy)?;
    let staged = StagedPolicy::new(path, &content)?;
    set_pending(&mut tx, &digest(&content), name).await?;
    tx.commit().await?;
    staged.activate(db, path, &content).await
}

/// Read-only check for a setup dry run: true when setup would change nothing.
/// A join inventory always needs verification, so it is never converged here.
pub(crate) async fn setup_converged(
    db: &SqlitePool,
    path: &Path,
    inventory: Option<&[ObjectListItem]>,
) -> Result<bool> {
    if inventory.is_some() {
        return Ok(false);
    }
    let mut conn = db.acquire().await?;
    let Some(activation) = state(&mut conn).await? else {
        return Ok(false);
    };
    let records = list_resources_by_type(&mut *conn, &ResourceType::Namespace).await?;
    let policy = compile(&records, path)?;
    Ok(verify_active(path, Some(&activation), &policy).is_ok())
}

/// What the first setup stored: from a join inventory or from the legacy node state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Adoption {
    pub namespaces: usize,
    pub granted: usize,
    pub joined: bool,
}

impl std::fmt::Display for Adoption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source = if self.joined {
            "copied from the cluster inventory"
        } else {
            "adopted from the legacy node state"
        };
        write!(
            f,
            "{} namespaces, {} with grants, {source}",
            self.namespaces, self.granted
        )
    }
}

/// Returns the adoption on the first setup of a node, and None on later runs.
pub(crate) async fn setup_at(
    db: &SqlitePool,
    path: &Path,
    inventory: Option<&[ObjectListItem]>,
    workload_names: &[String],
) -> Result<Option<Adoption>> {
    let mut adoption = None;
    let _lock = policy_lock(path, true).await?;
    let mut tx = db.begin().await?;
    let activation = state(&mut tx).await?;
    let existing = list_resources_by_type(&mut *tx, &ResourceType::Namespace).await?;
    if let Some(inventory) = inventory {
        let mut transferred = BTreeMap::new();
        for item in inventory {
            ensure!(
                item.resource_type == ResourceType::Namespace && item.name.namespace.is_empty(),
                "invalid namespace inventory item"
            );
            let mut manifest: Namespace = serde_yaml::from_value(
                item.manifest
                    .clone()
                    .context("missing namespace inventory manifest")?,
            )?;
            let protected = flag(&manifest, PROTECTED);
            ensure!(
                !flag(&manifest, DELETING) && !flag(&manifest, PENDING),
                "cannot join with deleting or pending namespaces"
            );
            flags_removed(&mut manifest);
            namespaces::validate(&manifest)?;
            ensure!(
                manifest.metadata.name.as_deref() == Some(item.name.name.as_str())
                    && manifest.metadata.generation == Some(item.generation)
                    && namespaces::revision(&manifest) == item.manifest_hash
                    && (!protected
                        || item.name.name == "skate"
                        || namespaces::grants(&manifest)?.is_some()),
                "namespace inventory revision mismatch for {}",
                item.name.name
            );
            ensure!(
                transferred
                    .insert(item.name.name.clone(), manifest)
                    .is_none(),
                "duplicate namespace inventory item"
            );
        }
        ensure!(
            transferred.contains_key("skate"),
            "namespace inventory is missing the system namespace"
        );
        if activation.is_some() {
            ensure!(
                existing.len() == transferred.len(),
                "local namespace inventory differs from the cluster"
            );
            for record in &existing {
                let manifest = decode(record)?;
                ensure!(
                    !flag(&manifest, DELETING)
                        && transferred
                            .get(&record.name)
                            .is_some_and(|other| namespaces::revision(other) == record.hash
                                && other.metadata.generation == Some(record.generation)),
                    "local namespace {} differs from the cluster",
                    record.name
                );
            }
        } else {
            for (name, value) in legacy_grants(path)? {
                ensure!(
                    transferred
                        .get(&name)
                        .map(namespaces::grants)
                        .transpose()?
                        .flatten()
                        == namespaces::grants(&value)?,
                    "local legacy namespace {} differs from the cluster",
                    name
                );
            }
            for manifest in transferred.values() {
                store(&mut tx, manifest).await?;
            }
            adoption = Some(Adoption {
                namespaces: transferred.len(),
                granted: count_granted(transferred.values())?,
                joined: true,
            });
        }
    } else if activation.is_none() {
        let local: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT namespace FROM resources WHERE namespace <> ''
             AND resource_type NOT IN ('namespace', 'ingressclass', 'storageclass', 'clusterissuer', 'node')",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut names = BTreeSet::from(["skate".to_string(), "default".to_string()]);
        names.extend(local);
        names.extend(
            workload_names
                .iter()
                .filter(|name| !name.is_empty())
                .cloned(),
        );
        let mut manifests = legacy_grants(path)?;
        for name in names {
            if !manifests.contains_key(&name) {
                manifests.insert(name.clone(), namespace(&name, None)?);
            }
        }
        for manifest in manifests.values() {
            store(&mut tx, manifest).await?;
        }
        adoption = Some(Adoption {
            namespaces: manifests.len(),
            granted: count_granted(manifests.values())?,
            joined: false,
        });
    }

    let records = list_resources_by_type(&mut *tx, &ResourceType::Namespace).await?;
    let policy = compile(&records, path)?;
    if verify_active(path, activation.as_ref(), &policy).is_ok() {
        // An active, verified policy means an earlier setup stored the records.
        return Ok(adoption);
    }
    let pending_name = activation
        .as_ref()
        .and_then(|state| state.pending_name.as_deref());
    commit_policy(db, tx, path, &policy, pending_name).await?;
    Ok(adoption)
}

fn count_granted<'a>(manifests: impl Iterator<Item = &'a Namespace>) -> Result<usize> {
    let mut granted = 0;
    for manifest in manifests {
        if namespaces::grants(manifest)?.is_some() {
            granted += 1;
        }
    }
    Ok(granted)
}

fn legacy_grants(path: &Path) -> Result<BTreeMap<String, Namespace>> {
    let Some(contents) = read_policy(path)? else {
        return Ok(BTreeMap::new());
    };
    // Value deserialization also rejects duplicate mapping keys in legacy policy.
    let _: serde_yaml::Value = serde_yaml::from_str(&contents).context("invalid legacy policy")?;
    let mut legacy = Policy::parse(&contents, &path.display().to_string())?;
    ensure!(
        legacy.defaults == Grants::default(),
        "legacy default grants cannot be represented by a Namespace"
    );
    // Upgrades take system grants from the installed skatelet version.
    legacy.namespaces.remove("skate");
    legacy
        .namespaces
        .into_iter()
        .map(|(name, grants)| {
            let manifest = namespace(&name, Some(&grants))?;
            Ok((name, manifest))
        })
        .collect()
}

pub(crate) async fn migration_pending(db: &SqlitePool) -> Result<bool> {
    Ok(state(&mut *db.acquire().await?).await?.is_none())
}

pub(crate) async fn mutate(db: &SqlitePool, request: &Mutation, admin: bool) -> Result<()> {
    mutate_at(db, policy_path(), request, admin).await
}

async fn mutate_at(db: &SqlitePool, path: &Path, request: &Mutation, admin: bool) -> Result<()> {
    crate::validation::dns1123_label("namespace name", &request.name)?;
    ensure!(request.name != "skate", "the skate namespace is reserved");
    // Deletion waits for admissions and cleanup in this namespace. Take this lock
    // before the policy lock, in the same order as admission, to avoid a deadlock.
    let _namespace_lock = match request.action {
        Action::MarkDeleting | Action::Finalize => {
            Some(namespace_lock(path, &request.name, true).await?)
        }
        Action::Apply(_) => None,
    };
    let _lock = policy_lock(path, true).await?;
    let mut tx = db.begin().await?;
    let activation = state(&mut tx).await?;
    ensure!(
        activation.is_some(),
        "namespace storage requires node setup"
    );
    let records = list_resources_by_type(&mut *tx, &ResourceType::Namespace).await?;
    let old_policy = compile(&records, path)?;
    let policy_verified = verify_active(path, activation.as_ref(), &old_policy).is_ok();
    let pending_name = activation
        .as_ref()
        .and_then(|state| state.pending_name.as_deref());
    let is_pending = pending_name == Some(request.name.as_str());
    let record = records.iter().find(|record| record.name == request.name);
    let old = record.map(decode).transpose()?;
    let old_grants = old.as_ref().map(namespaces::grants).transpose()?.flatten();
    let deleting = old.as_ref().is_some_and(|old| flag(old, DELETING));

    let actual = record.map(|r| (r.generation, r.hash.clone()));
    let mut next = match &request.action {
        Action::Apply(manifest) => {
            namespaces::validate(manifest)?;
            ensure!(
                manifest.metadata.name.as_deref() == Some(request.name.as_str()),
                "namespace manifest name differs from the requested name"
            );
            let new_grants = namespaces::grants(manifest)?;
            ensure!(
                admin || (new_grants.is_none() && old_grants.is_none()),
                "namespace grants require administrator authorization"
            );
            ensure!(!deleting, "namespace {} is being deleted", request.name);

            let revision = namespaces::revision(manifest);
            let generation = manifest
                .metadata
                .generation
                .context("missing namespace generation")?;
            if !admin
                && request.expected.is_none()
                && actual == Some((generation, revision.clone()))
            {
                ensure!(
                    !is_pending,
                    "namespace policy requires administrator recovery"
                );
                return Ok(());
            }
            ensure!(
                actual == request.expected,
                "namespace {} has changed since refresh",
                request.name
            );
            if let Some(record) = record {
                ensure!(
                    (generation == record.generation && revision == record.hash)
                        || generation > record.generation,
                    "namespace generation must advance when the record changes"
                );
                if generation == record.generation
                    && revision == record.hash
                    && (policy_verified || (!is_pending && old_grants.is_none() && !admin))
                {
                    return Ok(());
                }
            }
            Some(manifest.clone())
        }
        Action::MarkDeleting => {
            ensure!(
                admin || old_grants.is_none(),
                "deleting a granted namespace requires administrator authorization"
            );
            ensure!(
                actual == request.expected,
                "namespace {} has changed since refresh",
                request.name
            );
            let mut manifest = old.context("namespace does not exist")?;
            if deleting && (policy_verified || (!is_pending && old_grants.is_none() && !admin)) {
                return Ok(());
            }
            set_flag(&mut manifest, DELETING);
            Some(manifest)
        }
        Action::Finalize => {
            ensure!(
                admin || old_grants.is_none(),
                "deleting a granted namespace requires administrator authorization"
            );
            ensure!(
                actual == request.expected,
                "namespace {} has changed since refresh",
                request.name
            );
            if record.is_none() {
                return Ok(());
            }
            ensure!(
                deleting,
                "namespace must be marked deleting before finalization"
            );
            let contents: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM resources WHERE namespace = ?
                 AND resource_type NOT IN ('namespace', 'ingressclass', 'storageclass', 'clusterissuer', 'node')",
            )
            .bind(&request.name)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(
                contents == 0,
                "namespace {} still contains resources",
                request.name
            );
            if old_grants.is_some() {
                let mut manifest = old.context("missing namespace deletion state")?;
                set_flag(&mut manifest, FINALIZING);
                Some(manifest)
            } else {
                None
            }
        }
    };
    let finalizing = next
        .as_ref()
        .is_some_and(|manifest| flag(manifest, FINALIZING));
    let new_grants = next.as_ref().map(namespaces::grants).transpose()?.flatten();
    let requires_activation = finalizing
        || old_grants != new_grants
        || (!policy_verified
            && (is_pending || old_grants.is_some() || admin && pending_name.is_none()));
    ensure!(
        !requires_activation || admin,
        "namespace policy requires administrator recovery"
    );
    ensure!(
        !requires_activation || pending_name.is_none_or(|name| name == request.name),
        "namespace policy requires administrator recovery for another namespace"
    );

    match &mut next {
        Some(manifest) => store(&mut tx, manifest).await?,
        None => delete_resource(&mut *tx, &ResourceType::Namespace, &request.name, "").await?,
    }

    if !requires_activation {
        tx.commit().await?;
        return Ok(());
    }

    let records = list_resources_by_type(&mut *tx, &ResourceType::Namespace).await?;
    let policy = compile(&records, path)?;
    commit_policy(db, tx, path, &policy, Some(&request.name)).await
}

pub(crate) async fn inventory(db: &SqlitePool, admin: bool) -> Result<Vec<ObjectListItem>> {
    inventory_at(db, policy_path(), admin).await
}

async fn inventory_at(db: &SqlitePool, path: &Path, admin: bool) -> Result<Vec<ObjectListItem>> {
    if migration_pending(db).await? {
        #[cfg(test)]
        return Ok(Vec::new());
        #[cfg(not(test))]
        bail!("namespace storage requires node setup");
    }
    let _lock = policy_lock(path, false).await?;
    let mut connection = db.acquire().await?;
    let records = list_resources_by_type(&mut *connection, &ResourceType::Namespace).await?;
    let activation = state(&mut connection).await?;
    let policy = compile(&records, path)?;
    let pending = verify_active(path, activation.as_ref(), &policy).is_err();
    records
        .into_iter()
        .map(|record| {
            let mut namespace = decode(&record)?;
            let protected = record.name == "skate" || namespaces::grants(&namespace)?.is_some();
            let deleting = flag(&namespace, DELETING);
            flags_removed(&mut namespace);
            if protected && !admin {
                namespace = Namespace {
                    metadata: ObjectMeta {
                        name: namespace.metadata.name,
                        generation: namespace.metadata.generation,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                set_flag(&mut namespace, PROTECTED);
            }
            if pending
                && (protected
                    || activation
                        .as_ref()
                        .and_then(|state| state.pending_name.as_deref())
                        == Some(record.name.as_str()))
            {
                set_flag(&mut namespace, PENDING);
            }
            if deleting {
                set_flag(&mut namespace, DELETING);
            }
            let mut item =
                ObjectListItem::try_from(record).map_err(|error| anyhow::anyhow!("{error}"))?;
            item.manifest = Some(serde_yaml::to_value(namespace)?);
            Ok(item)
        })
        .collect()
}

async fn live_record(db: &SqlitePool, name: &str) -> Result<Resource> {
    let record = get_resource(db, &ResourceType::Namespace, name, "")
        .await?
        .with_context(|| format!("namespace {name} has not been prepared"))?;
    ensure!(
        !flag(&decode(&record)?, DELETING),
        "namespace {name} is being deleted"
    );
    Ok(record)
}

pub(crate) async fn check_live(db: &SqlitePool, name: &str) -> Result<Option<PolicyLease>> {
    #[cfg(test)]
    if migration_pending(db).await? {
        // Existing controller tests use in-memory databases without node setup.
        return Ok(None);
    }
    load_for_admission(db, name).await.map(Some)
}

pub(crate) async fn check_cleanup(db: &SqlitePool, name: &str, admin: bool) -> Result<()> {
    let _lock = lock_cleanup(db, name, admin).await?;
    Ok(())
}

pub(crate) async fn lock_cleanup(db: &SqlitePool, name: &str, admin: bool) -> Result<File> {
    lock_cleanup_at(db, policy_path(), name, admin).await
}

async fn lock_cleanup_at(db: &SqlitePool, path: &Path, name: &str, admin: bool) -> Result<File> {
    ensure!(name != "skate", "the skate namespace is reserved");
    let lock = namespace_lock(path, name, false).await?;
    let _policy = policy_lock(path, false).await?;
    let record = get_resource(db, &ResourceType::Namespace, name, "")
        .await?
        .with_context(|| format!("namespace {name} has not been prepared"))?;
    let namespace = decode(&record)?;
    ensure!(
        admin || namespaces::grants(&namespace)?.is_none(),
        "deleting a granted namespace requires administrator authorization"
    );
    ensure!(
        flag(&namespace, DELETING),
        "namespace must be marked deleting before cleanup"
    );
    Ok(lock)
}

/// Keep the verified policy and the shared namespace lock through admission and
/// workload creation. The policy lock is not held, so grant changes can proceed.
pub struct PolicyLease {
    policy: Policy,
    _lock: Option<File>,
}

impl std::ops::Deref for PolicyLease {
    type Target = Policy;

    fn deref(&self) -> &Policy {
        &self.policy
    }
}

#[cfg(test)]
impl From<Policy> for PolicyLease {
    fn from(policy: Policy) -> Self {
        Self {
            policy,
            _lock: None,
        }
    }
}

pub(crate) async fn load_for_admission(db: &SqlitePool, name: &str) -> Result<PolicyLease> {
    load_at(db, policy_path(), name).await
}

async fn load_at(db: &SqlitePool, path: &Path, name: &str) -> Result<PolicyLease> {
    let lock = namespace_lock(path, name, false).await?;
    // Released when this function returns, before any workload starts.
    let _policy = policy_lock(path, false).await?;
    let record = live_record(db, name).await?;
    let mut connection = db.acquire().await?;
    let activation = state(&mut connection).await?;
    let records = list_resources_by_type(&mut *connection, &ResourceType::Namespace).await?;
    let mut policy = compile(&records, path)?;
    if let Err(error) = verify_active(path, activation.as_ref(), &policy) {
        let affected = activation
            .as_ref()
            .and_then(|state| state.pending_name.as_deref())
            == Some(name);
        if activation.is_none()
            || affected
            || name == "skate"
            || namespaces::grants(&decode(&record)?)?.is_some()
        {
            return Err(error);
        }
        policy = Policy::defaults_only("unverified node policy");
    }
    Ok(PolicyLease {
        policy,
        _lock: Some(lock),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{deps::test_db, tempdir::TempDir};
    use k8s_openapi::api::core::v1::Pod;
    use sqlx::sqlite::SqliteConnectOptions;
    use std::os::unix::fs::PermissionsExt;

    fn apply(manifest: Namespace, expected: Option<(i64, String)>) -> Mutation {
        Mutation {
            name: manifest.metadata.name.clone().unwrap(),
            expected,
            action: Action::Apply(manifest),
        }
    }

    fn privileged(name: &str) -> Namespace {
        namespace(
            name,
            Some(&Grants {
                host_network: true,
                ..Default::default()
            }),
        )
        .unwrap()
    }

    fn host_network_pod() -> Pod {
        serde_yaml::from_str(
            "spec:\n  hostNetwork: true\n  containers: [{name: app, image: busybox}]",
        )
        .unwrap()
    }

    async fn assert_admitted(db: &SqlitePool, path: &Path) {
        let policy = load_at(db, path, "monitoring").await.unwrap();
        crate::admission::admit_pod(&policy, "monitoring", &host_network_pod()).unwrap();
    }

    async fn record(db: &SqlitePool, name: &str) -> Resource {
        get_resource(db, &ResourceType::Namespace, name, "")
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn plain_namespaces_survive_restart_without_touching_policy() {
        let dir = TempDir::new();
        let db_path = dir.path().join("db.sqlite");
        let policy = dir.path().join("policy.yaml");
        let options = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true);
        let db = SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        setup_at(&db, &policy, None, &[]).await.unwrap();

        let inode = fs::metadata(&policy).unwrap().ino();
        let request = apply(namespace("empty", None).unwrap(), None);
        mutate_at(&db, &policy, &request, false).await.unwrap();
        let first = record(&db, "empty").await;
        mutate_at(&db, &policy, &request, false).await.unwrap();
        assert_eq!(record(&db, "empty").await, first);
        db.close().await;

        let db = SqlitePool::connect_with(options).await.unwrap();
        setup_at(&db, &policy, None, &[]).await.unwrap();
        let names: BTreeSet<_> = inventory_at(&db, &policy, false)
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.name.name)
            .collect();
        assert_eq!(
            names,
            BTreeSet::from(["default".into(), "empty".into(), "skate".into()])
        );
        assert_eq!(fs::metadata(&policy).unwrap().ino(), inode);
        assert!(
            crate::skatelet::database::resource::list_resources_by_namespace(&db, "empty")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn grants_are_admin_only_redacted_on_deploy_and_revoked_for_future_admission() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();

        let mut granted = privileged("monitoring");
        granted
            .metadata
            .annotations
            .as_mut()
            .unwrap()
            .insert("history".into(), "hostNetwork: true".into());
        let request = apply(granted, None);
        assert!(mutate_at(&db, &path, &request, false).await.is_err());
        mutate_at(&db, &path, &request, true).await.unwrap();
        assert_admitted(&db, &path).await;

        let mut deploy = inventory_at(&db, &path, false).await.unwrap();
        let report = deploy.remove(
            deploy
                .iter()
                .position(|item| item.name.name == "monitoring")
                .unwrap(),
        );
        assert!(namespaces::protected(&report));
        let manifest = serde_yaml::to_string(&report.manifest).unwrap();
        assert!(!manifest.contains("hostNetwork"));
        assert!(!manifest.contains("history"));

        let report = inventory_at(&db, &path, true)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.name.name == "monitoring")
            .unwrap();
        let manifest = serde_yaml::from_value::<Namespace>(report.manifest.unwrap()).unwrap();
        namespaces::validate(&manifest).unwrap();
        assert!(namespaces::grants(&manifest).unwrap().unwrap().host_network);

        let previous = record(&db, "monitoring").await;
        let mut revoked = namespace("monitoring", None).unwrap();
        revoked.metadata.generation = Some(2);
        let request = apply(revoked, Some((previous.generation, previous.hash.clone())));
        assert!(mutate_at(&db, &path, &request, false).await.is_err());
        let stale = Mutation {
            expected: Some((9, previous.hash)),
            ..request.clone()
        };
        assert!(mutate_at(&db, &path, &stale, true).await.is_err());
        mutate_at(&db, &path, &request, true).await.unwrap();
        let policy = load_at(&db, &path, "monitoring").await.unwrap();
        assert!(crate::admission::admit_pod(&policy, "monitoring", &host_network_pod()).is_err());
    }

    #[tokio::test]
    async fn admission_lease_blocks_deletion_but_not_grant_changes() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();
        mutate_at(&db, &path, &apply(privileged("monitoring"), None), true)
            .await
            .unwrap();
        // A slow deploy keeps its lease while the controller starts workloads.
        let lease = load_at(&db, &path, "monitoring").await.unwrap();

        let previous = record(&db, "monitoring").await;
        let mut revoked = namespace("monitoring", None).unwrap();
        revoked.metadata.generation = Some(2);
        let request = apply(revoked, Some((previous.generation, previous.hash)));
        tokio::time::timeout(
            Duration::from_secs(5),
            mutate_at(&db, &path, &request, true),
        )
        .await
        .expect("revocation must not wait for admissions")
        .unwrap();
        assert!(
            crate::admission::admit_pod(
                &load_at(&db, &path, "default").await.unwrap(),
                "monitoring",
                &host_network_pod()
            )
            .is_err()
        );

        let current = record(&db, "monitoring").await;
        let delete = Mutation {
            name: "monitoring".into(),
            expected: Some((current.generation, current.hash)),
            action: Action::MarkDeleting,
        };
        let (db2, path2) = (db.clone(), path.clone());
        let task = tokio::spawn(async move { mutate_at(&db2, &path2, &delete, true).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "deletion must wait for the admission lease"
        );
        drop(lease);
        task.await.unwrap().unwrap();
        assert!(load_at(&db, &path, "monitoring").await.is_err());
    }

    #[tokio::test]
    async fn cleanup_needs_the_deleting_mark_and_admin_for_grants() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();
        mutate_at(
            &db,
            &path,
            &apply(namespace("web", None).unwrap(), None),
            false,
        )
        .await
        .unwrap();
        mutate_at(&db, &path, &apply(privileged("monitoring"), None), true)
            .await
            .unwrap();

        let error = |result: Result<File>| format!("{:#}", result.unwrap_err());
        assert!(error(lock_cleanup_at(&db, &path, "skate", true).await).contains("reserved"));
        assert!(
            error(lock_cleanup_at(&db, &path, "absent", true).await).contains("not been prepared")
        );
        for (name, admin) in [("web", false), ("web", true), ("monitoring", true)] {
            let message = error(lock_cleanup_at(&db, &path, name, admin).await);
            assert!(message.contains("marked deleting"), "{name}: {message}");
        }
        assert!(
            error(lock_cleanup_at(&db, &path, "monitoring", false).await)
                .contains("requires administrator authorization")
        );

        for (name, admin) in [("web", false), ("monitoring", true)] {
            let current = record(&db, name).await;
            let mark = Mutation {
                name: name.into(),
                expected: Some((current.generation, current.hash)),
                action: Action::MarkDeleting,
            };
            mutate_at(&db, &path, &mark, admin).await.unwrap();
        }
        lock_cleanup_at(&db, &path, "web", false).await.unwrap();
        lock_cleanup_at(&db, &path, "monitoring", true)
            .await
            .unwrap();
        assert!(
            error(lock_cleanup_at(&db, &path, "monitoring", false).await)
                .contains("requires administrator authorization")
        );
    }

    #[tokio::test]
    async fn staging_failure_rolls_back_migration_and_namespace_records() {
        let db = test_db().await;
        let dir = TempDir::new();
        // The lock filename fits, but the staged filename exceeds NAME_MAX.
        let path = dir.path().join(format!("{}.yaml", "p".repeat(243)));
        assert!(setup_at(&db, &path, None, &[]).await.is_err());
        assert!(migration_pending(&db).await.unwrap());
        assert!(
            list_resources_by_type(&db, &ResourceType::Namespace)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn activation_retries_from_committed_state_after_rename_failure() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let request = apply(privileged("monitoring"), None);
        assert!(
            mutate_at(&db, &path, &request, true)
                .await
                .unwrap_err()
                .to_string()
                .contains("installing")
        );
        assert!(load_at(&db, &path, "monitoring").await.is_err());
        assert!(
            inventory_at(&db, &path, true)
                .await
                .unwrap()
                .into_iter()
                .any(|item| item.name.name == "monitoring" && namespaces::pending(&item))
        );
        let safe = load_at(&db, &path, "default").await.unwrap();
        assert!(safe.namespaces.is_empty());
        drop(safe);

        fs::remove_dir(&path).unwrap();
        let previous = record(&db, "monitoring").await;
        let retry = Mutation {
            expected: Some((previous.generation, previous.hash)),
            ..request
        };
        mutate_at(&db, &path, &retry, true).await.unwrap();
        assert_admitted(&db, &path).await;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(load_at(&db, &path, "monitoring").await.is_err());
        setup_at(&db, &path, None, &[]).await.unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o644);
        assert_admitted(&db, &path).await;
    }

    #[tokio::test]
    async fn deletion_preserves_protection_until_cleanup_and_activation_finish() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();
        mutate_at(&db, &path, &apply(privileged("monitoring"), None), true)
            .await
            .unwrap();

        let item = record(&db, "monitoring").await;
        let mut deletion = Mutation {
            name: item.name,
            expected: Some((item.generation, item.hash)),
            action: Action::MarkDeleting,
        };
        assert!(mutate_at(&db, &path, &deletion, false).await.is_err());
        mutate_at(&db, &path, &deletion, true).await.unwrap();
        assert!(load_at(&db, &path, "monitoring").await.is_err());

        let contents = Resource {
            name: "settings".into(),
            namespace: "monitoring".into(),
            resource_type: ResourceType::ConfigMap,
            ..Default::default()
        };
        upsert_resource(&db, &contents).await.unwrap();
        deletion.action = Action::Finalize;
        assert!(mutate_at(&db, &path, &deletion, true).await.is_err());
        delete_resource(
            &db,
            &contents.resource_type,
            &contents.name,
            &contents.namespace,
        )
        .await
        .unwrap();

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(mutate_at(&db, &path, &deletion, true).await.is_err());
        let record = record(&db, "monitoring").await;
        assert!(flag(&decode(&record).unwrap(), FINALIZING));
        assert!(
            mutate_at(
                &db,
                &path,
                &apply(namespace("monitoring", None).unwrap(), None),
                false
            )
            .await
            .is_err()
        );

        fs::remove_dir(&path).unwrap();
        mutate_at(&db, &path, &deletion, true).await.unwrap();
        mutate_at(
            &db,
            &path,
            &apply(namespace("monitoring", None).unwrap(), None),
            false,
        )
        .await
        .unwrap();
        assert!(
            !load_at(&db, &path, "monitoring")
                .await
                .unwrap()
                .grants_for("monitoring")
                .host_network
        );
    }

    #[tokio::test]
    async fn migration_is_transactional_and_never_reimports_legacy_grants() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        let invalid = "version: 1\ndefaults: {hostNetwork: true}\n";
        fs::write(&path, invalid).unwrap();
        assert!(setup_at(&db, &path, None, &[]).await.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        assert!(migration_pending(&db).await.unwrap());

        let legacy = "version: 1\nnamespaces: {monitoring: {hostNetwork: true}}\n";
        fs::write(&path, legacy).unwrap();
        let adoption = setup_at(&db, &path, None, &["runtime".into()])
            .await
            .unwrap();
        // default, monitoring, runtime and skate; only monitoring has grants.
        assert_eq!(
            adoption,
            Some(Adoption {
                namespaces: 4,
                granted: 1,
                joined: false
            })
        );
        assert_admitted(&db, &path).await;
        let _runtime = record(&db, "runtime").await;
        let previous = record(&db, "monitoring").await;
        let mut revoked = namespace("monitoring", None).unwrap();
        revoked.metadata.generation = Some(2);
        mutate_at(
            &db,
            &path,
            &apply(revoked, Some((previous.generation, previous.hash))),
            true,
        )
        .await
        .unwrap();

        fs::write(&path, legacy).unwrap();
        assert_eq!(setup_at(&db, &path, None, &[]).await.unwrap(), None);
        assert!(
            !load_at(&db, &path, "monitoring")
                .await
                .unwrap()
                .grants_for("monitoring")
                .host_network
        );
    }

    fn node_state(name: &str, resources: Vec<ObjectListItem>) -> crate::state::state::NodeState {
        crate::state::state::NodeState {
            node_name: name.into(),
            status: crate::state::state::NodeStatus::Healthy,
            message: None,
            host_info: Some(crate::node_client::HostInfo {
                node_name: name.into(),
                system_info: Some(crate::skatelet::SystemInfo {
                    resources,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }
    }

    async fn deploy_refresh(
        nodes: &[(&str, &SqlitePool, &Path)],
    ) -> crate::state::state::ClusterState {
        let mut state = crate::state::state::ClusterState {
            cluster_name: "test".into(),
            ..Default::default()
        };
        for (name, db, path) in nodes {
            let rows = inventory_at(db, path, false).await.unwrap();
            state.nodes.push(node_state(name, rows));
        }
        state
    }

    fn catalogued(state: &crate::state::state::ClusterState) -> BTreeSet<String> {
        state
            .catalogue(None, &[ResourceType::Namespace], None, None)
            .into_iter()
            .map(|item| {
                assert_eq!(item.nodes.len(), state.nodes.len(), "{}", item.object.name);
                assert!(item.conflict.is_empty(), "{}", item.object.name);
                item.object.name.name.clone()
            })
            .collect()
    }

    // 1.2: refreshed node inventories put every stored Namespace in the catalogue, also
    // empty ones and ones whose last resource was deleted. Divergent copies are not merged.
    #[tokio::test]
    async fn catalogue_lists_empty_and_emptied_namespaces_and_refuses_divergent_copies() {
        let (db1, db2) = (test_db().await, test_db().await);
        let (dir1, dir2) = (TempDir::new(), TempDir::new());
        let path1 = dir1.path().join("policy.yaml");
        let path2 = dir2.path().join("policy.yaml");
        for (db, path) in [(&db1, &path1), (&db2, &path2)] {
            setup_at(db, path, None, &[]).await.unwrap();
            for name in ["empty", "web"] {
                mutate_at(
                    db,
                    path,
                    &apply(namespace(name, None).unwrap(), None),
                    false,
                )
                .await
                .unwrap();
            }
            let contents = Resource {
                name: "settings".into(),
                namespace: "web".into(),
                resource_type: ResourceType::ConfigMap,
                ..Default::default()
            };
            upsert_resource(db, &contents).await.unwrap();
            delete_resource(
                db,
                &contents.resource_type,
                &contents.name,
                &contents.namespace,
            )
            .await
            .unwrap();
        }

        let state = deploy_refresh(&[("node-1", &db1, &path1), ("node-2", &db2, &path2)]).await;
        assert_eq!(
            catalogued(&state),
            BTreeSet::from(["default", "empty", "skate", "web"].map(String::from))
        );
        namespaces::verify_inventory(&state, None).unwrap();

        // node-2 alone gets a newer, granted copy of web.
        let previous = record(&db2, "web").await;
        let mut granted = privileged("web");
        granted.metadata.generation = Some(2);
        mutate_at(
            &db2,
            &path2,
            &apply(granted, Some((previous.generation, previous.hash))),
            true,
        )
        .await
        .unwrap();

        let state = deploy_refresh(&[("node-1", &db1, &path1), ("node-2", &db2, &path2)]).await;
        // No copy wins by generation or timestamp: web is withheld, the others stay.
        assert_eq!(
            catalogued(&state),
            BTreeSet::from(["default", "empty", "skate"].map(String::from))
        );
        let error = namespaces::verify_inventory(&state, Some("web"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Namespace web differs"), "{error}");
        assert!(error.contains("node-2"), "{error}");
        namespaces::verify_inventory(&state, Some("empty")).unwrap();
    }

    fn inventory_item(name: &str, grants: Option<&str>) -> ObjectListItem {
        let mut ns = Namespace::default();
        ns.metadata.name = Some(name.into());
        ns.metadata.generation = Some(2);
        if let Some(grants) = grants {
            ns.metadata.annotations = Some([(GRANTS.into(), grants.into())].into());
        }
        ObjectListItem {
            resource_type: ResourceType::Namespace,
            name: crate::util::NamespacedName::new(name, ""),
            generation: 2,
            manifest_hash: namespaces::revision(&ns),
            manifest: Some(serde_yaml::to_value(ns).unwrap()),
            ..Default::default()
        }
    }

    // 4.1: a joining node refuses writes until setup has stored and activated the
    // verified inventory in one run.
    #[tokio::test]
    async fn join_refuses_writes_until_setup_installs_and_activates_the_inventory() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");

        let plain = apply(namespace("web", None).unwrap(), None);
        for admin in [false, true] {
            let error = mutate_at(&db, &path, &plain, admin).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("namespace storage requires node setup"),
                "{error}"
            );
        }
        assert!(load_at(&db, &path, "monitoring").await.is_err());
        assert!(
            list_resources_by_type(&db, &ResourceType::Namespace)
                .await
                .unwrap()
                .is_empty()
        );

        let inventory = vec![
            inventory_item("skate", None),
            inventory_item("default", None),
            inventory_item("empty", None),
            inventory_item("monitoring", Some("hostNetwork: true")),
        ];
        let adoption = setup_at(&db, &path, Some(&inventory), &["ignored".into()])
            .await
            .unwrap();
        assert_eq!(
            adoption,
            Some(Adoption {
                namespaces: 4,
                granted: 1,
                joined: true
            })
        );
        assert!(!migration_pending(&db).await.unwrap());
        let activation = state(&mut *db.acquire().await.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!activation.pending);
        for item in &inventory {
            let stored = record(&db, &item.name.name).await;
            assert_eq!(stored.generation, item.generation);
            assert_eq!(stored.hash, item.manifest_hash);
        }
        assert!(
            get_resource(&db, &ResourceType::Namespace, "ignored", "")
                .await
                .unwrap()
                .is_none()
        );
        assert_admitted(&db, &path).await;
        mutate_at(&db, &path, &plain, false).await.unwrap();
    }

    // 4.1: setup that runs again without an inventory (peer change, reconfigure) keeps
    // the local records and the grants an admin added after the first setup.
    #[tokio::test]
    async fn reconfigure_preserves_local_records_and_admin_grants() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        setup_at(&db, &path, None, &[]).await.unwrap();
        mutate_at(&db, &path, &apply(privileged("monitoring"), None), true)
            .await
            .unwrap();
        mutate_at(
            &db,
            &path,
            &apply(namespace("empty", None).unwrap(), None),
            false,
        )
        .await
        .unwrap();
        let before = list_resources_by_type(&db, &ResourceType::Namespace)
            .await
            .unwrap();
        let policy = fs::read_to_string(&path).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();

        assert_eq!(
            setup_at(&db, &path, None, &["late".into()]).await.unwrap(),
            None
        );
        assert_eq!(
            list_resources_by_type(&db, &ResourceType::Namespace)
                .await
                .unwrap(),
            before
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), policy);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_admitted(&db, &path).await;
    }

    // 4.2: a crash after the records commit and before the file rename leaves a pending
    // activation and the legacy file. The next setup completes the activation from the
    // stored records and never reads the legacy grants again.
    #[tokio::test]
    async fn setup_completes_interrupted_activation_without_reimporting_legacy_grants() {
        let db = test_db().await;
        let dir = TempDir::new();
        let path = dir.path().join("policy.yaml");
        let legacy = "version: 1\nnamespaces: {monitoring: {hostNetwork: true}}\n";
        fs::write(&path, legacy).unwrap();
        assert!(setup_at(&db, &path, None, &[]).await.unwrap().is_some());
        let installed = fs::read_to_string(&path).unwrap();
        let records = list_resources_by_type(&db, &ResourceType::Namespace)
            .await
            .unwrap();

        sqlx::query("UPDATE namespace_policy SET pending = 1 WHERE id = 1")
            .execute(&db)
            .await
            .unwrap();
        fs::write(
            &path,
            "version: 1\nnamespaces: {monitoring: {hostNetwork: true}, late: {hostPID: true}}\n",
        )
        .unwrap();
        assert!(!setup_converged(&db, &path, None).await.unwrap());
        assert!(!migration_pending(&db).await.unwrap());
        assert!(load_at(&db, &path, "monitoring").await.is_err());

        assert_eq!(
            setup_at(&db, &path, None, &["other".into()]).await.unwrap(),
            None
        );
        let activation = state(&mut *db.acquire().await.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!activation.pending);
        assert!(activation.pending_name.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), installed);
        assert_eq!(
            list_resources_by_type(&db, &ResourceType::Namespace)
                .await
                .unwrap(),
            records
        );
        assert!(setup_converged(&db, &path, None).await.unwrap());
        assert_admitted(&db, &path).await;
        assert!(
            !load_at(&db, &path, "default")
                .await
                .unwrap()
                .grants_for("late")
                .host_pid
        );
    }
}
