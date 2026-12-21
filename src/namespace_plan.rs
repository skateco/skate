use crate::admin_session::ClusterAdmin;
use crate::errors::SkateError;
use crate::namespaces::{self, Action, Mutation};
use crate::node_client::NodeClients;
use crate::object_list_item::ObjectListItem;
use crate::skatelet::database::resource::ResourceType;
use crate::state::state::ClusterState;
use crate::supported_resources::SupportedResources;
use crate::write_lease::LeaseWatch;
use anyhow::{Context, anyhow, bail, ensure};
use futures::StreamExt;
use k8s_openapi::api::core::v1::Namespace;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::{BTreeMap, BTreeSet};

type Records = BTreeMap<String, ObjectListItem>;

pub(crate) struct Inventory {
    peers: BTreeMap<String, Records>,
    errors: Vec<String>,
}

fn index(records: Vec<ObjectListItem>) -> anyhow::Result<Records> {
    let mut by_name = BTreeMap::new();
    for row in records {
        ensure!(
            row.resource_type == ResourceType::Namespace
                && row.name.namespace.is_empty()
                && !row.name.name.is_empty()
                && row.generation > 0
                && !row.manifest_hash.is_empty()
                && row.manifest.is_some(),
            "invalid Namespace inventory record"
        );
        let name = row.name.name.clone();
        ensure!(
            by_name.insert(name.clone(), row).is_none(),
            "duplicate Namespace {name} in inventory"
        );
    }
    Ok(by_name)
}

impl Inventory {
    /// Query each configured node, including nodes that cannot host workloads.
    /// This versioned request also checks support for the Namespace mutation protocol.
    pub(crate) async fn read(conns: &NodeClients, state: &ClusterState) -> Self {
        let reads = futures::stream::iter(state.nodes.iter().map(|node| async move {
            let name = &node.node_name;
            let result = async {
                let conn = conns.find(name).context("no connection")?;
                index(conn.namespace_inventory(None).await?)
            }
            .await
            .with_context(|| format!("{name}: failed to read Namespace inventory"));
            (name.clone(), result)
        }))
        .buffer_unordered(crate::gateway_session::NODE_CONCURRENCY)
        .collect::<BTreeMap<_, _>>()
        .await;

        let mut inventory = Self {
            peers: BTreeMap::new(),
            errors: Vec::new(),
        };
        for (name, result) in reads {
            match result {
                Ok(records) => {
                    inventory.peers.insert(name, records);
                }
                Err(error) => inventory.errors.push(format!("{error:#}")),
            }
        }
        inventory
    }

    pub(crate) fn require_complete(&self) -> anyhow::Result<()> {
        ensure!(self.errors.is_empty(), "{}", self.errors.join("\n"));
        ensure!(
            !self.peers.is_empty(),
            "no configured nodes reported a Namespace inventory"
        );
        Ok(())
    }

    pub(crate) fn populate_state(&self, state: &mut ClusterState) {
        for node in &mut state.nodes {
            if let Some(info) = node
                .host_info
                .as_mut()
                .and_then(|host| host.system_info.as_mut())
            {
                info.resources
                    .retain(|row| row.resource_type != ResourceType::Namespace);
                if let Some(records) = self.peers.get(&node.node_name) {
                    info.resources.extend(records.values().cloned());
                }
            }
        }
    }

    fn copies<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = (&'a str, Option<&'a ObjectListItem>)> {
        self.peers
            .iter()
            .map(move |(node, records)| (node.as_str(), records.get(name)))
    }

    fn report_copies(&self, name: &str) -> String {
        self.copies(name)
            .map(|(node, copy)| match copy {
                Some(row) => {
                    let protection = if namespaces::protected(row) {
                        "protected"
                    } else {
                        "plain"
                    };
                    let phase = if namespaces::deleting(row) {
                        "deleting"
                    } else if namespaces::pending(row) {
                        "pending activation"
                    } else {
                        "active"
                    };
                    format!(
                        "{node}: generation {}, revision {}, {protection}, {phase}",
                        row.generation, row.manifest_hash
                    )
                }
                None => format!("{node}: missing"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn expected(row: &ObjectListItem) -> (i64, String) {
    (row.generation, row.manifest_hash.clone())
}

fn same_observation(left: Option<&ObjectListItem>, right: Option<&ObjectListItem>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.generation == b.generation
                && a.manifest_hash == b.manifest_hash
                && namespaces::protected(a) == namespaces::protected(b)
                && namespaces::pending(a) == namespaces::pending(b)
                && namespaces::deleting(a) == namespaces::deleting(b)
        }
        _ => false,
    }
}

fn empty_manifest(name: &str) -> Namespace {
    Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn manifest(row: &ObjectListItem) -> anyhow::Result<Namespace> {
    let document = row.manifest.clone().context("missing Namespace manifest")?;
    let ns: Namespace =
        serde_yaml::from_value(document).map_err(|_| anyhow!("invalid Namespace manifest"))?;
    ensure!(
        ns.metadata.name.as_deref() == Some(row.name.name.as_str())
            && ns.metadata.namespace.as_deref().is_none_or(str::is_empty),
        "Namespace manifest does not match the stored key"
    );
    ensure!(
        namespaces::revision(&ns) == row.manifest_hash,
        "Namespace manifest does not match the stored revision"
    );
    Ok(ns)
}

#[derive(Default)]
pub(crate) struct Stage {
    pub objects: Vec<SupportedResources>,
    pub blocked: BTreeSet<String>,
    pub errors: Vec<SkateError>,
}

pub(crate) fn finish(
    mut errors: Vec<SkateError>,
    scheduled: Result<(), SkateError>,
) -> Result<(), SkateError> {
    if let Err(error) = scheduled {
        errors.push(error);
    }
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.pop().unwrap()),
        _ => Err(SkateError::Multi(errors)),
    }
}

pub(crate) fn validate_explicit(objects: &[SupportedResources]) -> anyhow::Result<()> {
    let mut seen = BTreeMap::new();
    for object in objects {
        let SupportedResources::Namespace(ns) = object else {
            continue;
        };
        let name = object.name().name;
        let revision = namespaces::revision(ns);
        if let Some(previous) = seen.insert(name.clone(), revision.clone()) {
            ensure!(
                previous == revision,
                "ambiguous definitions for Namespace {name}"
            );
        }
    }
    Ok(())
}

pub(crate) async fn prepare(
    conns: &NodeClients,
    inventory: &Inventory,
    objects: Vec<SupportedResources>,
    admin: ClusterAdmin<'_>,
    lease: Option<&LeaseWatch>,
    dry_run: bool,
) -> Stage {
    let mut stage = Stage::default();
    let mut targets = Vec::new();
    let mut names = BTreeSet::new();
    // Complete explicit documents take precedence even when a dependent appeared first.
    for object in objects {
        let name = object.name().name;
        if let SupportedResources::Namespace(ns) = object {
            if names.insert(name.clone()) {
                targets.push((name, Some(ns)));
            }
        } else {
            stage.objects.push(object);
        }
    }
    for object in &stage.objects {
        let name = object.name().namespace;
        if !name.is_empty() && names.insert(name.clone()) {
            targets.push((name, None));
        }
    }
    for (name, explicit) in targets {
        if let Err(error) =
            prepare_one(conns, inventory, &name, explicit, admin, lease, dry_run).await
        {
            stage.blocked.insert(name.clone());
            stage
                .errors
                .push(anyhow!("Namespace {name}: {error:#}").into());
        }
    }
    stage.objects.retain(|object| {
        let name = object.name();
        if stage.blocked.contains(&name.namespace) {
            eprintln!(
                "Skipping {object} {name} because Namespace {} preparation failed",
                name.namespace
            );
            false
        } else {
            true
        }
    });
    stage
}

async fn prepare_one(
    conns: &NodeClients,
    inventory: &Inventory,
    name: &str,
    explicit: Option<Namespace>,
    admin: ClusterAdmin<'_>,
    lease: Option<&LeaseWatch>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let incomplete = inventory.require_complete().err();
    let mut copies = inventory.copies(name).filter_map(|(_, row)| row);
    let first = copies.next();
    let differs = copies.any(|row| !same_observation(first, Some(row)));
    let missing = inventory.copies(name).any(|(_, row)| row.is_none());
    let protected = inventory
        .copies(name)
        .any(|(_, row)| row.is_some_and(namespaces::protected));
    let deleting = inventory
        .copies(name)
        .any(|(_, row)| row.is_some_and(namespaces::deleting));
    let pending = inventory
        .copies(name)
        .any(|(_, row)| row.is_some_and(namespaces::pending));
    ensure!(
        !deleting,
        "deletion is in progress\n{}",
        inventory.report_copies(name)
    );
    let repair = differs || pending || (protected && missing);
    if let Some(error) = incomplete {
        // Reuse a record that is synchronized and active on every reachable node,
        // without a write. Creation, repair, grant changes and explicit Namespace
        // documents need every configured node.
        ensure!(
            explicit.is_none()
                && first.is_some()
                && !missing
                && !repair
                && (name != "skate" || protected),
            "{error:#}"
        );
        return Ok(());
    }
    if name == "skate" {
        ensure!(explicit.is_none(), "the system Namespace cannot be changed");
        ensure!(
            first.is_some() && protected && !repair && !missing,
            "the system Namespace needs repair through node setup\n{}",
            inventory.report_copies(name)
        );
        return Ok(());
    }

    let explicit_request = explicit.is_some();
    let desired = match explicit {
        Some(ns) => ns,
        None if repair => bail!(
            "copies disagree or activation is pending. Reapply the reviewed Namespace with admin access\n{}",
            inventory.report_copies(name)
        ),
        None if !missing => return Ok(()),
        None => match first {
            Some(row) => manifest(row)?,
            None => empty_manifest(name),
        },
    };
    let grant = namespaces::grants(&desired)?.is_some();
    let revision = namespaces::revision(&desired);
    let all_match = !missing
        && !repair
        && first.is_some_and(|row| {
            row.manifest_hash == revision && namespaces::protected(row) == grant
        });
    if all_match {
        println!("Namespace {name} unchanged");
        return Ok(());
    }

    let privileged = grant || protected || repair;
    let generation = if let Some(row) = first.filter(|row| {
        !repair && row.manifest_hash == revision && namespaces::protected(row) == grant
    }) {
        row.generation
    } else {
        inventory
            .copies(name)
            .filter_map(|(_, row)| row.map(|row| row.generation))
            .max()
            .unwrap_or_default()
            .checked_add(1)
            .context("Namespace generation overflow")?
    };

    let operation = if repair {
        "repair"
    } else if protected && !grant {
        "revoke grants for"
    } else if grant {
        "apply grants for"
    } else if first.is_none() {
        "create"
    } else if !explicit_request {
        "complete replication of"
    } else {
        "update"
    };
    if dry_run {
        println!(
            "Would {operation} Namespace {name}{}",
            if privileged {
                " using admin access"
            } else {
                ""
            }
        );
        if repair {
            println!("{}", inventory.report_copies(name));
        }
        return Ok(());
    }
    if repair {
        println!(
            "Repairing Namespace {name} at generation {generation}\n{}",
            inventory.report_copies(name)
        );
    } else {
        println!("Preparing to {operation} Namespace {name}");
    }

    let lease = lease.context("Namespace mutations require the cluster write lease")?;
    let admin = privileged.then_some(admin);
    if let Some(admin) = admin {
        // Authenticate on every node and recheck the observations before writing any copy.
        let mut failures = Vec::new();
        for (node, copy) in inventory.copies(name) {
            let conn = conns
                .find(node)
                .with_context(|| format!("{node}: no connection"))?;
            match conn.namespace_inventory(Some(admin)).await.and_then(index) {
                Ok(records) => {
                    let observed = records.get(name);
                    if !same_observation(copy, observed) {
                        failures.push(format!("{node}: record changed during admin preflight"));
                    } else if let Some(observed) = observed
                        && manifest(observed).is_err()
                    {
                        failures.push(format!(
                            "{node}: admin manifest did not match the observed revision"
                        ));
                    }
                }
                Err(error) => failures.push(format!("{node}: admin preflight failed: {error:#}")),
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
    }

    let mut desired = desired;
    desired.metadata.generation = Some(generation);
    let mut failures = Vec::new();
    for (node, copy) in inventory.copies(name) {
        if let Err(error) = lease.check() {
            failures.push(error);
            break;
        }
        if copy.is_some_and(|row| {
            row.generation == generation
                && row.manifest_hash == revision
                && namespaces::protected(row) == grant
                && !namespaces::pending(row)
        }) {
            continue;
        }
        let conn = conns
            .find(node)
            .with_context(|| format!("{node}: no connection"))?;
        let mutation = Mutation {
            name: name.to_string(),
            expected: copy.map(expected),
            action: Action::Apply(desired.clone()),
        };
        if let Err(error) = conn.mutate_namespace(admin, &mutation).await {
            failures.push(format!("{node}: {operation} failed: {error:#}"));
        }
    }
    // Acknowledgements alone do not prove all replicas reached an active revision.
    for (node, _) in inventory.copies(name) {
        let conn = conns
            .find(node)
            .with_context(|| format!("{node}: no connection"))?;
        match conn.namespace_inventory(admin).await.and_then(index) {
            Ok(records) => {
                if !records.get(name).is_some_and(|row| {
                    row.generation == generation
                        && row.manifest_hash == revision
                        && namespaces::protected(row) == grant
                        && !namespaces::pending(row)
                        && !namespaces::deleting(row)
                }) {
                    failures.push(format!(
                        "{node}: expected active revision {revision} at generation {generation}"
                    ));
                }
            }
            Err(error) => failures.push(format!("{node}: could not verify activation: {error:#}")),
        }
    }
    if let Err(error) = lease.check() {
        failures.push(error);
    }
    ensure!(
        failures.is_empty(),
        "incomplete Namespace activation\n{}",
        failures.join("\n")
    );
    println!("Namespace {name} replicated at generation {generation}");
    Ok(())
}
