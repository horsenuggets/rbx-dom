use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::{self, Write as _},
    fs,
    io::{Read, Write as _},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context};
use clap::Parser;
use rbx_dom_weak::{Instance as DomInstance, WeakDom};
use rbx_reflection::{DefaultCaptureStatus, ReflectionDatabase};
use rbx_types::{ContentType, Ref, Variant};
use roblox_install::RobloxStudio;
use serde::{Deserialize, Serialize};
use tempfile::{tempdir, Builder, NamedTempFile};

use crate::{
    api_dump::{Dump, DumpClassMember, FunctionReturnType, Security, Tag, ValueCategory},
    defaults::{
        apply_selected_defaults, default_instances, is_selected_default, is_session_marker,
        SESSION_MARKER_NAME,
    },
};

use super::{
    check_cancelled,
    dump::{ensure_output_absent, DumpSubcommand},
    studio_application_path, studio_plugins_directory, Cancellation, OwnedChild, CANCELLATION,
    POLL_INTERVAL,
};

const PLUGIN_SOURCE: &str = include_str!("../../plugin.lua");
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const SAVE_TIMEOUT: Duration = Duration::from_secs(180);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_HEADERS: usize = 8192;
// Class metadata only, never instance properties. Bound both the wire envelope and records.
const MAX_BODY: usize = 1024 * 1024;
const MAX_CLASSES: usize = 4096;
const MAX_CLASS_NAME: usize = 128;
const MAX_CAPABILITIES: usize = 128;
const MAX_CAPABILITY_NAME: usize = 128;
const RESPONSE_ROUTE: &str = "/defaults-ready";
const NATIVE_ROUTE: &str = "/defaults-selected";

/// Generate a place file with eligible serialized classes and their default properties.
#[derive(Debug, Parser)]
pub struct DefaultsPlaceSubcommand {
    /// The path of an API dump that came from the dump command.
    #[clap(long)]
    pub api_dump: PathBuf,
    /// Override Studio's persisted PluginsDir with an existing absolute directory.
    #[clap(long)]
    pub studio_plugins_dir: Option<PathBuf>,
    /// Capture only the bounded selected-root pilot, without generating a database.
    #[clap(long)]
    pub construction_pilot: bool,
    /// Output .rbxm for the selected pilot, or .rbxlx for the legacy place workflow.
    pub output: PathBuf,
}

impl DefaultsPlaceSubcommand {
    pub fn run(&self) -> anyhow::Result<StudioInfo> {
        check_cancelled()?;
        ensure_output_absent(&self.output)?;
        let studio_install =
            RobloxStudio::locate().context("Could not locate Roblox Studio install")?;
        let plugins_directory =
            studio_plugins_directory(&studio_install, self.studio_plugins_dir.as_deref())?;
        self.run_with_studio(&studio_install, &plugins_directory)
    }

    pub(super) fn run_with_studio(
        &self,
        studio_install: &RobloxStudio,
        plugins_directory: &Path,
    ) -> anyhow::Result<StudioInfo> {
        let extension = if self.construction_pilot {
            "rbxm"
        } else {
            "rbxlx"
        };
        ensure!(
            self.output.extension().unwrap_or_default() == extension,
            "The output path must have a .{extension} extension",
        );

        check_cancelled()?;
        ensure_output_absent(&self.output)?;
        if self.construction_pilot {
            ensure_output_absent(&self.output.with_extension("construction.json"))?;
        }
        let contents = fs::read(&self.api_dump).context("Could not read API dump")?;

        // Retain the same selected installation for the independent dump and both fixture
        // stages. Class-name coverage alone cannot authenticate members, inheritance or enums.
        let application = studio_application_path(studio_install)?;
        // Keep the staged dump, Studio lock files and fixtures in an owned directory.
        let temp_dir = tempdir()?;
        let fresh_dump_path = temp_dir.path().join("fresh-api-dump.json");
        DumpSubcommand {
            output: fresh_dump_path.clone(),
        }
        .run_with_studio(studio_install)?;
        let fresh = fs::read(&fresh_dump_path).context("Could not read fresh API dump")?;
        let dump = validate_dump_agreement(&contents, &fresh)?;
        let preflight =
            probe_class_metadata(temp_dir.path(), &dump, &application, plugins_directory)?;
        let session = FixtureSession::new();
        let temp_place_path = temp_dir.path().join(&session.fixture);

        if self.construction_pilot {
            return run_construction_pilot(
                &temp_place_path,
                &self.output,
                &dump,
                &session,
                &preflight,
                &application,
                plugins_directory,
            );
        }

        generate_place_with_all_classes(&temp_place_path, &dump, &session, &preflight)?;
        let original = fs::read(&temp_place_path)?;
        let manifest = FixtureManifest::from_original(&original, &dump)?;
        let (studio_info, saved) = save_place_in_studio(
            &temp_place_path,
            &original,
            &manifest,
            &session,
            &preflight,
            &application,
            plugins_directory,
        )?;

        // Write the validated snapshot, not a later, potentially changed file.
        publish_native_save(&saved, &self.output)?;

        Ok(studio_info)
    }
}

fn publish_native_save(saved: &[u8], output: &Path) -> anyhow::Result<()> {
    check_cancelled()?;
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = Builder::new()
        .prefix("rbx-dom-defaults-")
        .suffix(".rbxlx")
        .tempfile_in(parent)?;
    staged.write_all(saved)?;
    staged.flush()?;
    staged.as_file().sync_all()?;
    check_cancelled()?;
    staged
        .persist_noclobber(output)
        .context("Could not publish native defaults place")?;
    Ok(())
}

fn validate_dump_agreement(supplied: &[u8], fresh: &[u8]) -> anyhow::Result<Dump> {
    ensure!(
        supplied == fresh,
        "Supplied API dump does not exactly match the fresh dump from the selected Studio",
    );
    serde_json::from_slice(fresh).context("Invalid fresh API dump")
}

struct FixtureSession {
    nonce: String,
    fixture: String,
}

impl FixtureSession {
    fn new() -> Self {
        let nonce = Ref::new().to_string();
        let fixture = format!("rbx-dom-defaults-{nonce}.rbxlx");
        Self { nonce, fixture }
    }
}

// This first fixture authors only the known marker, never an API-dump class population.
// Its response is public class metadata. It is closed and reaped without requesting Save.
fn probe_class_metadata(
    directory: &Path,
    dump: &Dump,
    application: &Path,
    plugins_directory: &Path,
) -> anyhow::Result<ClassMetadata> {
    let names: Vec<_> = dump
        .classes
        .iter()
        .map(|class| class.name.as_str())
        .collect();
    validate_expected_names(&names)?;
    let session = FixtureSession::new();
    let path = directory.join(&session.fixture);
    fs::write(&path, metadata_probe_xml(&session))?;
    println!("Launching a metadata-only class preflight. Do not save this fixture.");
    let (metadata, child) = probe_fixture(&path, &session, application, plugins_directory, &names)?;
    // No full fixture can be constructed until this owned process and plugin are gone.
    drop(child);
    metadata.validate_coverage(dump)?;
    Ok(metadata)
}

fn probe_fixture(
    path: &Path,
    session: &FixtureSession,
    application: &Path,
    plugins_directory: &Path,
    expected_names: &[&str],
) -> anyhow::Result<(ClassMetadata, OwnedChild)> {
    check_cancelled()?;
    let plugin_injector = PluginInjector::start(plugins_directory, session, expected_names)?;
    check_cancelled()?;
    let mut studio_process = OwnedChild(
        Command::new(application)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .arg(path)
            .spawn()?,
    );

    println!(
        "Launched Studio process {} for owned fixture \"{}\". Awaiting marker authentication.",
        studio_process.0.id(),
        path.display(),
    );
    std::io::stdout().flush()?;
    // The nonce authenticates the fixture marker, not the responding PID or file path.
    // A dedicated Studio process opening this owned path remains a handoff assumption.
    let metadata = plugin_injector.wait_for_response(session, &mut studio_process)?;
    Ok((metadata, studio_process))
}

fn save_place_in_studio(
    path: &Path,
    original: &[u8],
    manifest: &FixtureManifest,
    session: &FixtureSession,
    preflight: &ClassMetadata,
    application: &Path,
    plugins_directory: &Path,
) -> anyhow::Result<(StudioInfo, Vec<u8>)> {
    let names: Vec<_> = preflight
        .classes
        .keys()
        .chain(preflight.unavailable.iter())
        .map(String::as_str)
        .collect();
    let (metadata, mut studio_process) =
        probe_fixture(path, session, application, plugins_directory, &names)?;
    preflight.validate_agreement(&metadata)?;
    let studio_info = StudioInfo {
        version: metadata.version,
        metadata,
        selected_capture: None,
    };
    println!(
        "Authenticated marker for fixture \"{}\". Waiting on owned Studio process {}. \
         Save this exact local file \
         using Studio's native Save within {} seconds. No keyboard input will be sent.",
        path.display(),
        studio_process.0.id(),
        SAVE_TIMEOUT.as_secs(),
    );
    std::io::stdout().flush()?;

    let deadline = Instant::now() + SAVE_TIMEOUT;
    let mut last_error = String::from("The fixture has not changed");
    loop {
        studio_process.ensure_running()?;
        CANCELLATION.check_before(
            deadline,
            &format!(
                "Timed out waiting for a valid native save of \"{}\". {}.",
                path.display(),
                last_error,
            ),
        )?;
        // Poll only this file. Directory events and unrelated modifications are not evidence
        // of a save, and native saves may replace the file rather than modifying its inode.
        match read_native_save(path) {
            Ok(saved) => match validate_native_save(original, &saved, manifest, session) {
                Ok(true) => {
                    studio_process.ensure_running()?;
                    return Ok((studio_info, saved));
                }
                Ok(false) => {}
                Err(error) => {
                    let message = error.to_string();
                    if message != last_error {
                        eprintln!("Rejected native save. {message}.");
                    }
                    last_error = message;
                }
            },
            Err(error) => last_error = error.to_string(),
        }
        thread::sleep(POLL_INTERVAL);
    }
}

const MAX_CONSTRUCTION_NODES: usize = 1024;
const MAX_CONSTRUCTION_DEPTH: usize = 64;
const MAX_INSTANCE_NAME: usize = 512;
const MAX_NATIVE_SAVE_BYTES: u64 = 64 * 1024 * 1024;

fn read_native_save(path: &Path) -> anyhow::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Native save is not a regular file");
    ensure!(
        metadata.len() <= MAX_NATIVE_SAVE_BYTES,
        "Native save exceeds its byte limit"
    );
    let mut saved = Vec::new();
    file.take(MAX_NATIVE_SAVE_BYTES + 1)
        .read_to_end(&mut saved)?;
    ensure!(
        saved.len() as u64 <= MAX_NATIVE_SAVE_BYTES,
        "Native save exceeds its byte limit"
    );
    Ok(saved)
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ConstructionOperation {
    New,
    Service,
}

#[derive(Debug, Serialize)]
struct ConstructionRequest {
    class: &'static str,
    operation: ConstructionOperation,
    name: &'static str,
    parent: usize,
}

// Signature evidence only. Native public permits remain the sole operation authority.
// Only from_dump may construct this proof; there is no deserializer or default fallback.
#[derive(Debug, Serialize)]
struct SerializationContract {
    owner: String,
    method: String,
    input: String,
    output: String,
    yields: bool,
}

impl SerializationContract {
    fn from_dump(dump: &Dump) -> anyhow::Result<Self> {
        let mut owners = dump
            .classes
            .iter()
            .filter(|class| class.name == "SerializationService");
        let owner = owners
            .next()
            .context("Missing SerializationService API class")?;
        ensure!(
            owners.next().is_none(),
            "Duplicate SerializationService API class"
        );
        let mut methods = owner.members.iter().filter_map(|member| match member {
            DumpClassMember::Function {
                name,
                tags,
                parameters,
                return_type,
            } if name == "SerializeInstancesAsync" => Some((name, tags, parameters, return_type)),
            _ => None,
        });
        let (method, tags, parameters, return_type) = methods
            .next()
            .context("Missing directly declared SerializeInstancesAsync API function")?;
        ensure!(
            methods.next().is_none(),
            "Duplicate SerializeInstancesAsync API function"
        );
        let yields = tags
            .iter()
            .any(|tag| matches!(tag, Tag::Regular(name) if name == "Yields"));
        ensure!(yields, "SerializeInstancesAsync has no explicit Yields tag");
        let parameters = parameters
            .as_ref()
            .context("SerializeInstancesAsync has no explicit parameters")?;
        let output = match return_type
            .as_ref()
            .context("SerializeInstancesAsync has no explicit return type")?
        {
            FunctionReturnType::Single(output) => output,
            FunctionReturnType::Multiple(outputs) => bail!(
                "SerializeInstancesAsync declares {} tuple returns instead of a single buffer",
                outputs.len()
            ),
        };
        ensure!(
            parameters.len() == 1,
            "SerializeInstancesAsync must have exactly one parameter"
        );
        let input = &parameters[0];
        ensure!(
            input.name == "inputInstances"
                && input.ty.category == "DataType"
                && input.ty.name == "Instances"
                && output.category == "DataType"
                && output.name == "buffer",
            "SerializeInstancesAsync does not have the required Instances to buffer signature"
        );
        Ok(Self {
            owner: owner.name.clone(),
            method: method.clone(),
            input: input.ty.name.clone(),
            output: output.name.clone(),
            yields,
        })
    }
}

fn material_content_properties(dump: &Dump) -> anyhow::Result<Vec<String>> {
    let mut classes = dump
        .classes
        .iter()
        .filter(|class| class.name == "MaterialVariant");
    let class = classes
        .next()
        .context("Missing MaterialVariant API class")?;
    ensure!(
        classes.next().is_none(),
        "Duplicate MaterialVariant API class"
    );
    let mut enums = dump
        .enums
        .iter()
        .filter(|item| item.name == "ContentSourceType");
    let source_type = enums.next().context("Missing ContentSourceType API enum")?;
    ensure!(
        enums.next().is_none(),
        "Duplicate ContentSourceType API enum"
    );
    ensure!(
        source_type
            .items
            .iter()
            .filter(|item| item.name == "None")
            .count()
            == 1,
        "ContentSourceType must define exactly one None item",
    );
    let mut properties = BTreeSet::new();
    for member in &class.members {
        let DumpClassMember::Property(property) = member else {
            continue;
        };
        if property.value_type.name != "Content" {
            continue;
        }
        ensure!(
            matches!(property.value_type.category, ValueCategory::DataType),
            "MaterialVariant Content property has an unexpected API category",
        );
        if !property.serialization.can_save {
            continue;
        }
        if !property.serialization.can_load
            || !matches!(
                property.security.read,
                Security::None | Security::PluginSecurity
            )
            || property
                .tags
                .iter()
                .any(|tag| matches!(tag, Tag::Regular(name) if name == "NotScriptable"))
        {
            continue;
        }
        ensure!(
            bounded_api_identifier(&property.name, MAX_CLASS_NAME)
                && properties.insert(property.name.clone()),
            "MaterialVariant Content property is invalid or duplicated",
        );
    }
    ensure!(
        !properties.is_empty() && properties.len() <= 32,
        "MaterialVariant Content property count exceeds the supported proof bounds",
    );
    Ok(properties.into_iter().collect())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct EmptyContentObservation {
    target_id: usize,
    property: String,
    source_type: String,
}

fn validate_empty_content_observations(
    evidence: &ConstructionEvidence,
    properties: &[String],
) -> anyhow::Result<()> {
    ensure!(
        evidence.empty_contents.len() <= properties.len(),
        "Empty Content evidence exceeds its authorized property count",
    );
    let mut observed = BTreeSet::new();
    for observation in &evidence.empty_contents {
        ensure!(
            observation.source_type == "None"
                && properties.contains(&observation.property)
                && observed.insert(observation.property.as_str()),
            "Empty Content evidence has an unsupported kind or unproved property",
        );
        ensure!(
            evidence.outcomes.iter().any(|outcome| {
                outcome.class == "MaterialVariant" && outcome.target_id == observation.target_id
            }),
            "Empty Content evidence does not identify the selected MaterialVariant",
        );
    }
    Ok(())
}

fn pilot_plan(
    metadata: &ClassMetadata,
    contract: &SerializationContract,
) -> anyhow::Result<Vec<ConstructionRequest>> {
    ensure!(
        metadata.permits_operation("ReplicatedStorage", &ConstructionOperation::Service)
            && metadata.permits_operation("StringValue", &ConstructionOperation::New),
        "Class metadata does not authorize the construction pilot marker",
    );
    ensure!(
        metadata.permits_selected_serialization(contract),
        "Public metadata does not authorize the selected native serialization API",
    );
    let plan = vec![
        ConstructionRequest {
            class: "Part",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_Part",
            parent: 0,
        },
        ConstructionRequest {
            class: "Model",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_Model",
            parent: 0,
        },
        ConstructionRequest {
            class: "StringValue",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_StringValue",
            parent: 0,
        },
        ConstructionRequest {
            class: "ParticleEmitter",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_ParticleEmitter",
            parent: 1,
        },
        ConstructionRequest {
            class: "ModuleScript",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_ModuleScript",
            parent: 0,
        },
        ConstructionRequest {
            class: "MaterialVariant",
            operation: ConstructionOperation::New,
            name: "RbxDomCapture_MaterialVariant",
            parent: 0,
        },
    ];
    for request in &plan {
        ensure!(
            metadata.permits_operation(request.class, &request.operation),
            "Public metadata does not authorize the selected pilot operation for class \"{}\"",
            request.class,
        );
    }
    Ok(plan)
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ConstructionNode {
    id: usize,
    parent: usize,
    class: String,
    name: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConstructionOutcome {
    class: String,
    operation: ConstructionOperation,
    name: String,
    parent_id: usize,
    target_id: usize,
    existed: bool,
    status: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConstructionEvidence {
    before: Vec<ConstructionNode>,
    after: Vec<ConstructionNode>,
    frozen: Vec<ConstructionNode>,
    outcomes: Vec<ConstructionOutcome>,
    empty_contents: Vec<EmptyContentObservation>,
}

impl ConstructionEvidence {
    fn validate(
        &self,
        plan: &[ConstructionRequest],
        dump: &Dump,
    ) -> anyhow::Result<FixtureInstance> {
        construction_inventory(&self.before, dump)?;
        ensure!(
            self.before.len() == 1,
            "Selected construction began with an existing selected identity"
        );
        let after = construction_inventory(&self.after, dump)?;
        let frozen = construction_inventory(&self.frozen, dump)?;
        ensure!(
            after == frozen && self.after == self.frozen,
            "Construction closure changed before ORIGINAL was frozen",
        );
        // Existing identities cannot be removed, renamed, substituted or moved during
        // construction. Incidental additions remain inventory, never capture authority.
        for node in &self.before {
            ensure!(
                self.frozen.iter().any(|observed| observed == node),
                "Construction changed a pre-existing fixture identity",
            );
        }
        ensure!(
            self.outcomes.len() == plan.len(),
            "Construction outcomes do not cover the selected plan",
        );
        let mut target_ids = HashSet::new();
        for (index, (request, outcome)) in plan.iter().zip(&self.outcomes).enumerate() {
            let parent_id = if request.parent == 0 {
                1
            } else {
                ensure!(
                    request.parent <= index,
                    "Construction parent is not established"
                );
                self.outcomes[request.parent - 1].target_id
            };
            ensure!(
                outcome.status == "accepted"
                    && outcome.class == request.class
                    && outcome.operation == request.operation
                    && outcome.name == request.name
                    && outcome.parent_id == parent_id
                    && target_ids.insert(outcome.target_id),
                "Construction outcome rejected, substituted or duplicated a planned target",
            );
            let target = self
                .frozen
                .iter()
                .find(|node| node.id == outcome.target_id)
                .context("Construction target is missing from frozen inventory")?;
            ensure!(
                target.class == request.class
                    && target.name == request.name
                    && target.parent == parent_id,
                "Construction target does not match its requested class, name and parent",
            );
            let existed = self.before.iter().any(|node| node.id == target.id);
            ensure!(
                existed == outcome.existed
                    && (request.operation == ConstructionOperation::Service || !existed),
                "Constructor success was confused with pre-existing service retrieval",
            );
            // Every path segment must identify exactly one saved structural identity.
            let mut cursor = target;
            while cursor.parent != 0 {
                ensure!(
                    self.frozen
                        .iter()
                        .filter(|node| {
                            node.parent == cursor.parent
                                && node.class == cursor.class
                                && node.name == cursor.name
                        })
                        .count()
                        == 1,
                    "Construction target has an ambiguous fixture ownership path",
                );
                cursor = self
                    .frozen
                    .iter()
                    .find(|node| node.id == cursor.parent)
                    .unwrap();
            }
        }
        let roots: HashSet<_> = plan
            .iter()
            .zip(&self.outcomes)
            .filter(|(request, _)| request.parent == 0)
            .map(|(_, outcome)| outcome.target_id)
            .collect();
        ensure!(
            self.frozen
                .iter()
                .filter(|node| node.parent == 1)
                .all(|node| roots.contains(&node.id)),
            "Selected inventory contains an unauthorized root"
        );
        Ok(frozen)
    }
}

fn construction_inventory(
    nodes: &[ConstructionNode],
    dump: &Dump,
) -> anyhow::Result<FixtureInstance> {
    ensure!(
        !nodes.is_empty() && nodes.len() <= MAX_CONSTRUCTION_NODES,
        "Construction inventory exceeds its node bound",
    );
    let classes: HashSet<_> = dump
        .classes
        .iter()
        .map(|class| class.name.as_str())
        .collect();
    let mut known = HashSet::new();
    let mut depths = BTreeMap::new();
    for node in nodes {
        ensure!(
            node.id > 0
                && node.id <= MAX_CONSTRUCTION_NODES
                && known.insert(node.id)
                && bounded_api_identifier(&node.class, MAX_CLASS_NAME)
                && node.name.len() <= MAX_INSTANCE_NAME,
            "Construction inventory has malformed or duplicate identities",
        );
        if node.id == 1 {
            ensure!(
                known.len() == 1
                    && node.parent == 0
                    && node.class == "DataModel"
                    && node.name == "DataModel",
                "Construction inventory has an invalid root",
            );
            depths.insert(node.id, 0);
        } else {
            let depth = depths
                .get(&node.parent)
                .context("Construction parent is absent or cyclic")?
                + 1;
            ensure!(
                classes.contains(node.class.as_str()) && depth <= MAX_CONSTRUCTION_DEPTH,
                "Construction inventory contains an unknown class or excessive depth",
            );
            depths.insert(node.id, depth);
        }
    }
    ensure!(nodes[0].id == 1, "Construction inventory has no root");
    fn subtree(id: usize, nodes: &[ConstructionNode]) -> FixtureInstance {
        let node = nodes.iter().find(|node| node.id == id).unwrap();
        let mut children: Vec<_> = nodes
            .iter()
            .filter(|child| child.parent == id)
            .map(|child| subtree(child.id, nodes))
            .collect();
        children.sort_unstable();
        FixtureInstance {
            class: node.class.clone(),
            name: node.name.clone(),
            children,
        }
    }
    Ok(subtree(1, nodes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FrozenResponse {
    session: String,
    fixture: String,
    version: [u32; 4],
    stage: String,
    empty_contents: Vec<EmptyContentObservation>,
}

fn validate_frozen_response(
    body: &[u8],
    session: &FixtureSession,
    version: [u32; 4],
    empty_contents: &[EmptyContentObservation],
) -> anyhow::Result<()> {
    let response: FrozenResponse = serde_json::from_slice(body)?;
    ensure!(
        response.session == session.nonce
            && response.fixture == session.fixture
            && response.version == version
            && response.stage == "frozen"
            && response.empty_contents == empty_contents,
        "Frozen construction guard refused the fixture or observed structural drift",
    );
    Ok(())
}

fn run_construction_pilot(
    path: &Path,
    output: &Path,
    dump: &Dump,
    session: &FixtureSession,
    preflight: &ClassMetadata,
    application: &Path,
    plugins_directory: &Path,
) -> anyhow::Result<StudioInfo> {
    // dump was independently byte-verified against the selected installation. Refuse
    // incomplete signature evidence before planning, writing or launching this fixture.
    let contract = SerializationContract::from_dump(dump)?;
    let content_properties = material_content_properties(dump)?;
    let evidence_path = output.with_extension("construction.json");
    ensure_output_absent(&evidence_path)?;
    let plan = pilot_plan(preflight, &contract)?;
    fs::write(path, metadata_probe_xml(session))?;
    let original = fs::read(path)?;
    let names: Vec<_> = preflight
        .classes
        .keys()
        .chain(preflight.unavailable.iter())
        .map(String::as_str)
        .collect();
    let injector = PluginInjector::start_with_plan(
        plugins_directory,
        session,
        &names,
        Some(&plan),
        Some(&contract),
        Some(&content_properties),
    )?;
    check_cancelled()?;
    let mut child = OwnedChild(
        Command::new(application)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .arg(path)
            .spawn()?,
    );
    println!(
        "Launched Studio process {} for owned construction pilot \"{}\".",
        child.0.id(),
        path.display()
    );
    std::io::stdout().flush()?;
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut stream = accept_plugin_request(&injector.listener, &mut child, deadline)?;
    let (metadata, manifest) = read_plugin_request(
        &mut stream,
        deadline,
        RESPONSE_ROUTE,
        MAX_BODY,
        |_, body| {
            prepare_selected_capture(
                &body,
                &original,
                &plan,
                &contract,
                &content_properties,
                dump,
                session,
                preflight,
                &evidence_path,
            )
        },
    )?;
    // The response is written only after validation and exclusive ORIGINAL publication.
    println!(
        "Frozen ORIGINAL for owned selected pilot \"{}\" in process {}. Evidence file \"{}\". Awaiting native bytes without saving the document.",
        path.display(), child.0.id(), evidence_path.display(),
    );
    std::io::stdout().flush()?;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    let mut stream = accept_plugin_request(&injector.listener, &mut child, deadline)?;
    let (saved, tree) = read_plugin_request(
        &mut stream,
        deadline,
        NATIVE_ROUTE,
        MAX_NATIVE_SAVE_BYTES as usize,
        |headers, body| {
            validate_native_headers(headers, session)?;
            let tree = validate_selected_native(&body, &manifest)?;
            Ok(((body, tree), Vec::new()))
        },
    )?;
    // Sequential PostAsync requests ensure each guard is freshly produced after the
    // previous acknowledgement, rather than queued before native receipt/validation.
    for _ in 0..2 {
        let mut stream = accept_plugin_request(&injector.listener, &mut child, deadline)?;
        read_plugin_message(&mut stream, deadline, |body| {
            validate_frozen_response(body, session, metadata.version, &manifest.empty_contents)
        })?;
    }
    child.ensure_running()?;
    publish_native_save(&saved, output)?;
    Ok(StudioInfo {
        version: metadata.version,
        metadata,
        selected_capture: Some(SelectedCapture { tree, manifest }),
    })
}

fn accept_plugin_request(
    listener: &TcpListener,
    child: &mut OwnedChild,
    deadline: Instant,
) -> anyhow::Result<TcpStream> {
    loop {
        child.ensure_running()?;
        CANCELLATION.check_before(
            deadline,
            "Timed out waiting for the selected capture plugin",
        )?;
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => return Ok(stream),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

// Keep both independently validated inputs explicit at the acknowledgement boundary.
#[allow(clippy::too_many_arguments)]
fn prepare_selected_capture(
    body: &[u8],
    original: &[u8],
    plan: &[ConstructionRequest],
    contract: &SerializationContract,
    content_properties: &[String],
    dump: &Dump,
    session: &FixtureSession,
    preflight: &ClassMetadata,
    evidence_path: &Path,
) -> anyhow::Result<((ClassMetadata, FixtureManifest), Vec<u8>)> {
    let mut response: PluginResponse = serde_json::from_slice(body)?;
    ensure!(
        response.session == session.nonce
            && response.fixture == session.fixture
            && response.stage == "selected-constructed",
        "Construction response does not match the selected stage and fixture"
    );
    let evidence = response
        .construction
        .take()
        .context("Missing selected construction evidence")?;
    let metadata = ClassMetadata::from_response(response)?;
    preflight.validate_agreement(&metadata)?;
    ensure!(
        metadata.permits_selected_serialization(contract),
        "Public metadata does not authorize the proven selected serialization contract"
    );
    let inventory = evidence.validate(plan, dump)?;
    ensure!(
        content_properties == material_content_properties(dump)?,
        "Content properties do not match the selected API evidence",
    );
    validate_empty_content_observations(&evidence, content_properties)?;
    let mut manifest = FixtureManifest::from_original(original, dump)?;
    manifest.empty_contents = evidence.empty_contents.clone();
    manifest.inventory = inventory;
    manifest.classes = plan
        .iter()
        .map(|request| request.class.to_owned())
        .collect();
    for outcome in &evidence.outcomes {
        let mut path = Vec::new();
        let mut id = outcome.target_id;
        while id != 1 {
            let node = evidence.frozen.iter().find(|node| node.id == id).unwrap();
            path.push((node.class.clone(), node.name.clone()));
            id = node.parent;
        }
        path.reverse();
        ensure!(
            manifest
                .target_paths
                .insert(outcome.class.clone(), path)
                .is_none(),
            "Selected plan duplicates a target class"
        );
    }
    let envelope: serde_json::Value = serde_json::from_slice(body)?;
    let evidence_bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "plan": plan, "serializationContract": contract,
        "contentProperties": content_properties, "original": envelope,
    }))?;
    let instruction = serde_json::to_vec(&serde_json::json!({
        "action": "serialize-selected", "session": session.nonce, "fixture": session.fixture,
    }))?;
    // Never acknowledge merely parsed evidence. A publication failure leaves the plugin
    // without an instruction, and no later response can replace this frozen ORIGINAL.
    publish_native_save(&evidence_bytes, evidence_path)?;
    Ok(((metadata, manifest), instruction))
}

fn validate_native_headers(
    headers: &BTreeMap<String, String>,
    session: &FixtureSession,
) -> anyhow::Result<()> {
    for (name, expected) in [
        ("content-type", "application/octet-stream"),
        ("x-rbx-dom-session", session.nonce.as_str()),
        ("x-rbx-dom-fixture", session.fixture.as_str()),
        ("x-rbx-dom-stage", "selected-native"),
    ] {
        ensure!(
            headers.get(name).is_some_and(|value| value == expected),
            "Native payload does not match the authenticated selected session"
        );
    }
    Ok(())
}

fn validate_selected_native(saved: &[u8], manifest: &FixtureManifest) -> anyhow::Result<WeakDom> {
    ensure!(
        !saved.is_empty() && saved.len() as u64 <= MAX_NATIVE_SAVE_BYTES,
        "Native selected payload exceeds its byte bounds"
    );
    let tree = rbx_binary::Deserializer::new()
        .limits(rbx_binary::DecodeLimits {
            max_instances: MAX_CONSTRUCTION_NODES - 1,
            max_depth: MAX_CONSTRUCTION_DEPTH,
            max_chunk_bytes: MAX_NATIVE_SAVE_BYTES as usize,
            max_total_bytes: MAX_NATIVE_SAVE_BYTES as usize,
        })
        .reject_unresolved_references(true)
        .deserialize(saved)
        .context("Native selected payload is not supported bounded binary data")?;
    ensure!(
        !manifest.target_paths.is_empty(),
        "Selected capture is missing its authorized target manifest",
    );
    validate_native_tree(&tree, manifest)?;
    Ok(tree)
}

// Canonical subtrees retain class/name/parent multiplicities, including children of
// duplicate parents. Referents and sibling order can change during native serialization.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FixtureInstance {
    class: String,
    name: String,
    children: Vec<Self>,
}

impl FixtureInstance {
    fn inventory(tree: &WeakDom, instance: &DomInstance) -> Self {
        let mut children: Vec<_> = instance
            .children()
            .iter()
            .map(|referent| Self::inventory(tree, tree.get_by_ref(*referent).unwrap()))
            .collect();
        children.sort_unstable();
        Self {
            class: instance.class.to_string(),
            name: instance.name.clone(),
            children,
        }
    }
}

#[derive(Debug)]
struct FixtureManifest {
    inventory: FixtureInstance,
    classes: HashSet<String>,
    source_classes: HashSet<String>,
    target_paths: BTreeMap<String, Vec<(String, String)>>,
    empty_contents: Vec<EmptyContentObservation>,
}

impl FixtureManifest {
    fn from_original(original: &[u8], dump: &Dump) -> anyhow::Result<Self> {
        let options = rbx_xml::DecodeOptions::new()
            .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown)
            .reject_unresolved_references(true)
            .instance_limits(MAX_CONSTRUCTION_NODES - 1, MAX_CONSTRUCTION_DEPTH);
        let tree = rbx_xml::from_reader(original, options)
            .context("Generated fixture is not valid XML")?;
        // Derive inheritance from this capture's API dump, not a stale reflection database
        // or a permissive list of classes that might acquire a Source property.
        let mut source_classes = HashSet::from([String::from("LuaSourceContainer")]);
        loop {
            let previous_len = source_classes.len();
            for class in &dump.classes {
                if source_classes.contains(&class.superclass) {
                    source_classes.insert(class.name.clone());
                }
            }
            if source_classes.len() == previous_len {
                break;
            }
        }
        Ok(Self {
            inventory: FixtureInstance::inventory(&tree, tree.root()),
            classes: default_instances(&tree)
                .map(|instance| instance.class.to_string())
                .collect(),
            source_classes,
            target_paths: BTreeMap::new(),
            empty_contents: Vec::new(),
        })
    }

    fn capture_instances<'a>(&self, tree: &'a WeakDom) -> anyhow::Result<Vec<&'a DomInstance>> {
        if self.target_paths.is_empty() {
            return Ok(default_instances(tree).collect());
        }
        ensure!(
            self.target_paths.len() == self.classes.len()
                && self
                    .target_paths
                    .keys()
                    .all(|class| self.classes.contains(class)),
            "Selected target manifest does not match its authorized classes",
        );
        self.target_paths
            .iter()
            .map(|(target_class, path)| {
                ensure!(!path.is_empty(), "Selected target path is empty");
                let mut current = tree.root();
                for (class, name) in path {
                    let mut matches = current
                        .children()
                        .iter()
                        .filter_map(|referent| tree.get_by_ref(*referent))
                        .filter(|instance| {
                            instance.class.as_str() == class && instance.name == *name
                        });
                    current = matches.next().context("Selected target path is missing")?;
                    ensure!(
                        matches.next().is_none(),
                        "Selected target path is ambiguous"
                    );
                }
                ensure!(
                    current.class.as_str() == target_class,
                    "Selected target path resolves to the wrong class",
                );
                Ok(current)
            })
            .collect()
    }

    fn empty_content_defaults(&self, tree: &WeakDom) -> anyhow::Result<HashSet<(Ref, String)>> {
        let instances = self.capture_instances(tree)?;
        let mut allowed = HashSet::new();
        for observation in &self.empty_contents {
            let target = instances
                .iter()
                .find(|instance| instance.class == "MaterialVariant")
                .context("Empty Content evidence has no selected MaterialVariant")?;
            ensure!(
                observation.source_type == "None"
                    && matches!(
                        target.properties.get(&observation.property.as_str().into()),
                        Some(Variant::Content(value)) if matches!(value.value(), ContentType::None)
                    )
                    && allowed.insert((target.referent(), observation.property.clone())),
                "Native Content does not match its original empty-value evidence",
            );
        }
        Ok(allowed)
    }

    fn inventory_mismatch_summary(&self, observed: &FixtureInstance) -> String {
        const MAX_CATEGORIES: usize = 12;
        let mut census = BTreeMap::<_, [usize; 2]>::new();
        for (index, inventory) in [&self.inventory, observed].into_iter().enumerate() {
            let mut pending = vec![(inventory, "no-parent", true)];
            while let Some((instance, parent_class, is_root)) = pending.pop() {
                // Only original manifest classes and the known DOM root may be disclosed.
                // Redact before counting, so unknown class identities cannot leak either.
                let class = if self.classes.contains(&instance.class)
                    || (is_root && instance.class == "DataModel")
                {
                    instance.class.as_str()
                } else {
                    "unlisted-class"
                };
                let name_category = if instance.name == SESSION_MARKER_NAME {
                    "exact-session-marker"
                } else if instance.name == instance.class {
                    "class-named"
                } else {
                    "other-name"
                };
                let key = (class.to_owned(), parent_class.to_owned(), name_category);
                census.entry(key).or_default()[index] += 1;
                pending.extend(instance.children.iter().map(|child| (child, class, false)));
            }
        }

        let differences: Vec<_> = census
            .into_iter()
            .filter(|(_, [expected, observed])| expected != observed)
            .collect();
        if differences.is_empty() {
            return String::from(
                "Tree differs but category census is identical. \
                 Coarse diagnostics are not validation",
            );
        }

        let mut summary = format!(
            "Category census has {} differing {}. ",
            differences.len(),
            if differences.len() == 1 {
                "category"
            } else {
                "categories"
            },
        );
        for ((class, parent, name), [expected, observed]) in differences.iter().take(MAX_CATEGORIES)
        {
            write!(
                summary,
                "Class \"{class}\", immediate parent class \"{parent}\", \
                 name category \"{name}\" expected {expected}, observed {observed}; ",
            )
            .unwrap();
        }
        write!(
            summary,
            "Omitted category count {}. Coarse diagnostics are not validation",
            differences.len().saturating_sub(MAX_CATEGORIES),
        )
        .unwrap();
        summary
    }
}

// Structural integrity and population are necessary, not an oracle for scalar defaults.
// Arbitrary scalar edits remain undetectable without an independent engine oracle.
fn validate_native_save(
    original: &[u8],
    saved: &[u8],
    manifest: &FixtureManifest,
    session: &FixtureSession,
) -> anyhow::Result<bool> {
    ensure!(
        saved.len() as u64 <= MAX_NATIVE_SAVE_BYTES,
        "Native save exceeds its byte limit"
    );
    if original == saved {
        return Ok(false);
    }

    let options = rbx_xml::DecodeOptions::new()
        .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown)
        .reject_unresolved_references(true)
        .instance_limits(MAX_CONSTRUCTION_NODES - 1, MAX_CONSTRUCTION_DEPTH);
    let tree = rbx_xml::from_reader(saved, options).context("Native save is not valid XML")?;
    let storage = tree
        .root()
        .children()
        .iter()
        .filter_map(|referent| tree.get_by_ref(*referent))
        .find(|instance| instance.class == "ReplicatedStorage")
        .context("Native save is missing ReplicatedStorage")?;
    let markers: Vec<_> = storage
        .children()
        .iter()
        .filter_map(|referent| tree.get_by_ref(*referent))
        .filter(|instance| instance.name == SESSION_MARKER_NAME)
        .collect();
    ensure!(
        markers.len() == 1
            && is_session_marker(markers[0])
            && markers[0].properties.get(&"Value".into())
                == Some(&Variant::String(session.nonce.clone())),
        "Native save lost or changed its session marker",
    );

    validate_native_tree(&tree, manifest)?;
    Ok(true)
}

fn validate_native_tree(tree: &WeakDom, manifest: &FixtureManifest) -> anyhow::Result<()> {
    manifest.empty_content_defaults(tree)?;
    let inventory = FixtureInstance::inventory(tree, tree.root());
    ensure!(
        inventory == manifest.inventory,
        "Native save changed the owned fixture inventory (class, name, parent, or multiplicity). \
         Engine-created objects require independent evidence before they can be allowed. {}",
        manifest.inventory_mismatch_summary(&inventory),
    );
    for instance in tree.descendants() {
        if let Some(source) = instance.properties.get(&"Source".into()) {
            ensure!(
                manifest.source_classes.contains(instance.class.as_str())
                    && matches!(source, Variant::String(value) if value.is_empty()),
                "Native save has unexpected Source on class {:?}",
                instance.class.as_str(),
            );
        }
    }

    // A construction manifest selects exact authorized targets. Legacy speculative
    // fixtures still use the same first-per-class BFS as their collector.
    let populated: HashSet<_> = manifest
        .capture_instances(tree)?
        .into_iter()
        .filter(|instance| {
            instance.properties.iter().any(|(name, value)| {
                if manifest.target_paths.is_empty() {
                    name != "Name" && !matches!(value, Variant::Ref(_))
                } else {
                    is_selected_default(name.as_str(), value)
                }
            })
        })
        .map(|instance| instance.class.to_string())
        .collect();
    let mut missing: Vec<_> = manifest
        .classes
        .difference(&populated)
        .map(|class| class.as_str())
        .collect();
    missing.sort_unstable();
    ensure!(
        !manifest.classes.is_empty() && missing.is_empty(),
        "Native save is missing populated class defaults for {:?}",
        missing,
    );
    Ok(())
}

fn metadata_probe_xml(session: &FixtureSession) -> String {
    let mut storage = Instance::new("ReplicatedStorage");
    storage.add_child(session_marker(session));
    format!("<roblox version=\"4\">{storage}</roblox>\n")
}

fn session_marker(session: &FixtureSession) -> Instance<'_> {
    let mut marker = Instance::new("StringValue");
    // Only a fixed identifier and a random hexadecimal Ref enter this XML.
    marker.name = SESSION_MARKER_NAME;
    marker.properties = Some(format!("<string name=\"Value\">{}</string>", session.nonce));
    marker
}

fn generate_place_with_all_classes(
    path: &Path,
    dump: &Dump,
    session: &FixtureSession,
    metadata: &ClassMetadata,
) -> anyhow::Result<()> {
    ensure!(
        metadata.eligible("ReplicatedStorage") && metadata.eligible("StringValue"),
        "Class metadata does not permit the required fixture marker",
    );
    let mut place_contents = String::new();

    writeln!(place_contents, "<roblox version=\"4\">").unwrap();

    for class in &dump.classes {
        if !metadata.eligible(&class.name) {
            continue;
        }
        let mut instance = Instance::new(&class.name);

        match &*class.name {
            // These classes can't be put into place files by default.
            "DebuggerWatch" | "DebuggerBreakpoint" | "AdvancedDragger" | "Dragger"
            | "ScriptDebugger" | "PackageLink" | "Ad" | "AdPortal" | "AdGui"
            | "InternalSyncItem" | "AuroraScript" => continue,

            // Settings singletons cannot be put into a DataModel. This changed
            // in release 653 and 657.
            "DebugSettings" | "GameSettings" | "LuaSettings" | "NetworkSettings"
            | "PhysicsSettings" | "RenderSettings" | "Studio" | "TaskScheduler"
            | "UserGameSettings" => continue,

            // This class will cause studio to crash on close.
            "VoiceSource" => continue,

            // These classes have specific parenting restrictions handled elsewhere.
            "Terrain"
            | "Attachment"
            | "Animator"
            | "StarterPlayerScripts"
            | "StarterCharacterScripts"
            | "Bone"
            | "BaseWrap"
            | "WrapLayer"
            | "WrapTarget"
            | "WrapDeformer" => continue,

            "ReplicatedStorage" => instance.add_child(session_marker(session)),
            "StarterPlayer" => {
                for child in ["StarterPlayerScripts", "StarterCharacterScripts"] {
                    metadata.add_eligible_child(&mut instance, child);
                }
            }
            "Workspace" => metadata.add_eligible_child(&mut instance, "Terrain"),
            "Part" => {
                for child in ["Attachment", "Bone"] {
                    metadata.add_eligible_child(&mut instance, child);
                }
            }
            "Humanoid" => metadata.add_eligible_child(&mut instance, "Animator"),
            "MeshPart" => {
                // BaseWrap is abstract, not a service-provided role. Never author it.
                for child in ["WrapLayer", "WrapTarget", "WrapDeformer"] {
                    metadata.add_eligible_child(&mut instance, child);
                }
            }

            _ => {}
        }

        write!(place_contents, "{instance}").unwrap();
    }

    writeln!(place_contents, "</roblox>").unwrap();

    fs::write(path, place_contents)?;

    Ok(())
}

struct Instance<'a> {
    class_name: &'a str,
    name: &'a str,
    children: Vec<Instance<'a>>,
    properties: Option<String>,
}

impl<'a> Instance<'a> {
    fn new(class_name: &'a str) -> Self {
        Self {
            class_name,
            name: class_name,
            children: Vec::new(),
            properties: None,
        }
    }

    fn add_child(&mut self, child: Instance<'a>) {
        self.children.push(child);
    }
}

impl fmt::Display for Instance<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "<Item class=\"{}\" referent=\"{}\">",
            self.class_name,
            Ref::new(),
        )?;

        // Explicit names avoid guessing constructor-specific engine names for unnamed XML.
        // rbx_xml decodes Name into Instance.name, not the collected default properties.
        writeln!(
            f,
            "<Properties><string name=\"Name\">{}</string>",
            self.name,
        )?;
        if let Some(properties) = &self.properties {
            writeln!(f, "{properties}")?;
        }
        writeln!(f, "</Properties>")?;

        for child in &self.children {
            write!(f, "{child}")?;
        }

        writeln!(f, "</Item>")?;

        Ok(())
    }
}

struct PluginInjector {
    listener: TcpListener,
    // NamedTempFile creates exclusively and removes only this owned file on every exit.
    _plugin: NamedTempFile,
}

#[derive(Debug)]
pub struct StudioInfo {
    pub version: [u32; 4],
    pub(super) metadata: ClassMetadata,
    // Only the fresh pilot can produce this handoff, after both post-byte guards and
    // publication. Neither StudioInfo nor SelectedCapture can adopt a path or sidecar.
    selected_capture: Option<SelectedCapture>,
}

#[derive(Debug)]
struct SelectedCapture {
    tree: WeakDom,
    manifest: FixtureManifest,
}

impl StudioInfo {
    pub(super) fn apply_selected_defaults(
        &self,
        database: &mut ReflectionDatabase,
    ) -> anyhow::Result<()> {
        let capture = self
            .selected_capture
            .as_ref()
            .context("Generation requires a fresh accepted selected capture")?;
        ensure!(
            !capture.manifest.target_paths.is_empty(),
            "Selected capture is missing its authorized target manifest",
        );
        // Resolve and validate every exact identity before changing any database class.
        // Incidental descendants remain inventory only, even when their class matches.
        validate_native_tree(&capture.tree, &capture.manifest)?;
        let instances = capture.manifest.capture_instances(&capture.tree)?;
        let empty_contents = capture.manifest.empty_content_defaults(&capture.tree)?;
        apply_selected_defaults(database, &instances, &empty_contents)
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ClassRecord {
    name: String,
    serialized: Option<bool>,
    constructible: bool,
    #[serde(rename = "newRequirements")]
    new_requirements: Vec<String>,
    service: bool,
    #[serde(rename = "serviceRequirements")]
    service_requirements: Vec<String>,
}

impl ClassRecord {
    fn publicly_permitted(&self) -> bool {
        (self.constructible && public_requirements(&self.new_requirements))
            || (self.service && public_requirements(&self.service_requirements))
    }
}

// Deliberately limited to documented ordinary construction/API categories. This is not
// the complement of today's elevated capabilities; unknown future names stay ineligible.
// See https://create.roblox.com/docs/reference/engine/enums/SecurityCapability.md.
const PUBLIC_CAPABILITIES: &[&str] = &[
    "Animation",
    "Audio",
    "Avatar",
    "AvatarAppearance",
    "AvatarBehavior",
    "Basic",
    "CSG",
    "Chat",
    "CreateInstances",
    "DataStore",
    "Environment",
    "Input",
    "LegacySound",
    "Material",
    "Network",
    "Physics",
    "Players",
    "RemoteEvent",
    "UI",
];

fn public_requirements(requirements: &[String]) -> bool {
    requirements
        .iter()
        .all(|name| PUBLIC_CAPABILITIES.contains(&name.as_str()))
}

fn bounded_api_identifier(name: &str, max_length: usize) -> bool {
    !name.is_empty()
        && name.len() <= max_length
        && name.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphabetic() || byte == b'_' || (index != 0 && byte.is_ascii_digit())
        })
}

fn validate_requirements(present: bool, requirements: &mut [String]) -> anyhow::Result<()> {
    ensure!(
        requirements.len() <= MAX_CAPABILITIES && (present || requirements.is_empty()),
        "Plugin permit requirements exceed bounds or describe an absent permit",
    );
    ensure!(
        requirements
            .iter()
            .all(|name| bounded_api_identifier(name, MAX_CAPABILITY_NAME)),
        "Plugin capability name is not a bounded API identifier",
    );
    // Requirements are sets. Normalize order for two-stage equality without losing members.
    requirements.sort_unstable();
    ensure!(
        requirements.windows(2).all(|names| names[0] != names[1]),
        "Plugin permit requirements contain duplicate capability names",
    );
    Ok(())
}

fn validate_expected_names(names: &[&str]) -> anyhow::Result<()> {
    ensure!(
        !names.is_empty() && names.len() <= MAX_CLASSES,
        "Expected class count is outside the supported bounds",
    );
    let mut seen = HashSet::new();
    ensure!(
        names
            .iter()
            .all(|name| bounded_api_identifier(name, MAX_CLASS_NAME) && seen.insert(*name)),
        "Expected class names must be unique bounded API identifiers",
    );
    Ok(())
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SerializationRecord {
    available: bool,
    callable: bool,
    requirements: Vec<String>,
    can_yield: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginResponse {
    stage: String,
    construction: Option<ConstructionEvidence>,
    serialization: SerializationRecord,
    classes: Vec<ClassRecord>,
    unavailable: Vec<String>,
    fixture: String,
    session: String,
    version: [u32; 4],
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ClassMetadata {
    version: [u32; 4],
    classes: BTreeMap<String, ClassRecord>,
    unavailable: BTreeSet<String>,
    serialization: SerializationRecord,
}

impl ClassMetadata {
    fn from_response(response: PluginResponse) -> anyhow::Result<Self> {
        ensure!(
            response.classes.len() + response.unavailable.len() > 0
                && response.classes.len() + response.unavailable.len() <= MAX_CLASSES,
            "Plugin class count is outside the supported bounds",
        );
        let mut classes = BTreeMap::new();
        for mut class in response.classes {
            ensure!(
                bounded_api_identifier(&class.name, MAX_CLASS_NAME),
                "Plugin class name is not a bounded API identifier",
            );
            validate_requirements(class.constructible, &mut class.new_requirements)?;
            validate_requirements(class.service, &mut class.service_requirements)?;
            ensure!(
                !classes.contains_key(&class.name),
                "Plugin response has duplicate class records",
            );
            classes.insert(class.name.clone(), class);
        }
        let mut unavailable = BTreeSet::new();
        for name in response.unavailable {
            ensure!(
                bounded_api_identifier(&name, MAX_CLASS_NAME)
                    && !classes.contains_key(&name)
                    && unavailable.insert(name),
                "Plugin response has malformed, duplicate or inconsistent unavailable classes",
            );
        }
        Ok(Self {
            version: response.version,
            classes,
            unavailable,
            serialization: {
                let mut record = response.serialization;
                validate_requirements(record.callable, &mut record.requirements)?;
                ensure!(
                    record.available || (!record.callable && record.can_yield != Some(true)),
                    "Unavailable serialization metadata describes an operational permit"
                );
                record
            },
        })
    }

    // Classification is evidence about metadata availability, not about native defaults.
    // Only collection from the validated snapshot can later promote a class to Captured.
    pub(super) fn initialize_default_capture(&self, database: &mut ReflectionDatabase<'_>) {
        for (name, class) in &mut database.classes {
            class.default_capture = if self.unavailable.contains(*name) {
                DefaultCaptureStatus::MetadataUnavailable
            } else {
                DefaultCaptureStatus::Withheld
            };
        }
    }

    fn validate_coverage(&self, dump: &Dump) -> anyhow::Result<()> {
        let names: HashSet<_> = dump
            .classes
            .iter()
            .map(|class| class.name.as_str())
            .collect();
        validate_expected_names(
            &dump
                .classes
                .iter()
                .map(|class| class.name.as_str())
                .collect::<Vec<_>>(),
        )?;
        if names.len() != self.classes.len() + self.unavailable.len()
            || !names
                .iter()
                .all(|name| self.classes.contains_key(*name) || self.unavailable.contains(*name))
        {
            let mut missing: Vec<_> = names
                .iter()
                .copied()
                .filter(|name| {
                    !self.classes.contains_key(*name) && !self.unavailable.contains(*name)
                })
                .collect();
            missing.sort_unstable();
            let extra: Vec<_> = self
                .classes
                .keys()
                .chain(self.unavailable.iter())
                .filter(|name| !names.contains(name.as_str()))
                .collect();
            // Only bounded public API identifiers enter this diagnostic, never instance data.
            let missing_sample: Vec<_> = missing
                .iter()
                .filter(|name| bounded_api_identifier(name, MAX_CLASS_NAME))
                .take(12)
                .collect();
            let extra_sample: Vec<_> = extra.iter().take(12).collect();
            bail!(
                "Plugin class classifications do not exactly cover the API dump. \
                 Dump records {}, unique classes {}, classified classes {}, \
                 missing {} (first bounded names {:?}), extra {} (first names {:?})",
                dump.classes.len(),
                names.len(),
                self.classes.len() + self.unavailable.len(),
                missing.len(),
                missing_sample,
                extra.len(),
                extra_sample,
            );
        }
        Ok(())
    }

    fn validate_agreement(&self, observed: &Self) -> anyhow::Result<()> {
        ensure!(
            self.version == observed.version,
            "Defaults fixture Studio version disagrees with the metadata preflight",
        );
        ensure!(
            self.classes == observed.classes
                && self.unavailable == observed.unavailable
                && self.serialization == observed.serialization,
            "Defaults fixture class metadata disagrees with the metadata preflight",
        );
        Ok(())
    }

    fn permits_selected_serialization(&self, contract: &SerializationContract) -> bool {
        // This exception authorizes one explicit control API, never construction.
        let permitted = |requirements: &[String]| {
            requirements.iter().all(|name| {
                name == "PluginOrOpenCloud" || PUBLIC_CAPABILITIES.contains(&name.as_str())
            })
        };
        self.classes
            .get(&contract.owner)
            .is_some_and(|class| class.service && permitted(&class.service_requirements))
            && self.serialization.available
            && self.serialization.callable
            // Unknown native yield metadata is not false. It needs affirmative dump
            // signature proof and still cannot supply any missing native permission.
            && contract.yields
            && self.serialization.can_yield != Some(false)
            && permitted(&self.serialization.requirements)
    }

    fn permits_operation(&self, name: &str, operation: &ConstructionOperation) -> bool {
        self.classes.get(name).is_some_and(|class| {
            class.serialized == Some(true)
                && match operation {
                    ConstructionOperation::New => {
                        class.constructible && public_requirements(&class.new_requirements)
                    }
                    ConstructionOperation::Service => {
                        class.service && public_requirements(&class.service_requirements)
                    }
                }
        })
    }

    fn eligible(&self, name: &str) -> bool {
        self.classes
            .get(name)
            .is_some_and(|class| class.serialized == Some(true) && class.publicly_permitted())
    }

    fn add_eligible_child<'a>(&self, parent: &mut Instance<'a>, name: &'a str) {
        // These serialized parent-provided roles may bypass ordinary construction only
        // when both New and GetService permits are absent, never when either is restricted.
        let service_role = matches!(
            (parent.class_name, name),
            ("Workspace", "Terrain")
                | (
                    "StarterPlayer",
                    "StarterPlayerScripts" | "StarterCharacterScripts"
                )
        );
        if self.eligible(parent.class_name)
            && self.classes.get(name).is_some_and(|class| {
                class.serialized == Some(true)
                    && (class.publicly_permitted()
                        || (service_role && !class.constructible && !class.service))
            })
        {
            parent.add_child(Instance::new(name));
        }
    }
}

impl PluginInjector {
    fn start(
        plugins_path: &Path,
        session: &FixtureSession,
        expected_names: &[&str],
    ) -> anyhow::Result<Self> {
        Self::start_with_plan(plugins_path, session, expected_names, None, None, None)
    }

    fn start_with_plan(
        plugins_path: &Path,
        session: &FixtureSession,
        expected_names: &[&str],
        plan: Option<&[ConstructionRequest]>,
        contract: Option<&SerializationContract>,
        content_properties: Option<&[String]>,
    ) -> anyhow::Result<Self> {
        ensure!(
            plan.is_some() == contract.is_some(),
            "Selected construction plan and serialization proof must be supplied together"
        );
        validate_expected_names(expected_names)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let endpoint = format!("http://{}{RESPONSE_ROUTE}", listener.local_addr()?);
        let source = match plan {
            Some(plan) => plugin_source_for(
                &endpoint,
                session,
                expected_names,
                Some(plan),
                contract,
                content_properties,
            ),
            None => plugin_source(&endpoint, session, expected_names),
        }?;
        let mut plugin = Builder::new()
            .prefix("RbxDomDefaultsPlace-")
            .suffix(".lua")
            .tempfile_in(plugins_path)
            .context("Could not exclusively create the temporary Studio plugin")?;
        plugin.write_all(source.as_bytes())?;
        plugin.flush()?;
        Ok(Self {
            listener,
            _plugin: plugin,
        })
    }

    fn wait_for_response(
        &self,
        session: &FixtureSession,
        child: &mut OwnedChild,
    ) -> anyhow::Result<ClassMetadata> {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            child.ensure_running()?;
            CANCELLATION.check_before(deadline, "Timed out authenticating the fixture plugin")?;
            match self.listener.accept() {
                Ok((mut stream, peer)) => {
                    if !peer.ip().is_loopback() {
                        continue;
                    }
                    // Unlike an unbounded HTTP body reader, both headers and body have an
                    // absolute time/size limit. A stalled local client cannot hold this open.
                    if let Ok(info) = read_plugin_response(&mut stream, session, deadline) {
                        child.ensure_running()?;
                        return Ok(info);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(POLL_INTERVAL);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn plugin_source(
    endpoint: &str,
    session: &FixtureSession,
    expected_names: &[&str],
) -> anyhow::Result<String> {
    plugin_source_for(endpoint, session, expected_names, None, None, None)
}

fn plugin_source_for(
    endpoint: &str,
    session: &FixtureSession,
    expected_names: &[&str],
    plan: Option<&[ConstructionRequest]>,
    contract: Option<&SerializationContract>,
    content_properties: Option<&[String]>,
) -> anyhow::Result<String> {
    ensure!(
        plan.is_some() == contract.is_some(),
        "Selected construction plan and serialization proof must be supplied together"
    );
    let material_count = plan
        .unwrap_or_default()
        .iter()
        .filter(|request| request.class == "MaterialVariant")
        .count();
    ensure!(
        material_count <= 1 && (material_count == 1) == content_properties.is_some(),
        "MaterialVariant selection requires its exact Content property proof",
    );
    if let Some(properties) = content_properties {
        let unique: BTreeSet<_> = properties.iter().collect();
        ensure!(
            !properties.is_empty()
                && properties.len() <= 32
                && unique.len() == properties.len()
                && properties
                    .iter()
                    .all(|name| bounded_api_identifier(name, MAX_CLASS_NAME)),
            "MaterialVariant Content properties are invalid or outside their proof bounds",
        );
    }
    // Encode every UTF-8 byte as a fixed-width Luau escape. JSON escaping is not a Luau
    // string literal contract, especially for control characters and Unicode escapes.
    fn literal(value: &str) -> String {
        let mut result = String::from("\"");
        for byte in value.bytes() {
            write!(result, "\\{byte:03}").unwrap();
        }
        result.push('"');
        result
    }

    let serialization_contract = match contract {
        Some(contract) => format!(
            "{{owner={},method={},input={},output={},yields=true}}",
            literal(&contract.owner),
            literal(&contract.method),
            literal(&contract.input),
            literal(&contract.output),
        ),
        None => String::from("nil"),
    };
    let operations = plan
        .unwrap_or_default()
        .iter()
        .map(|request| {
            format!(
                "{{class={},operation={},name={},parent={}}}",
                literal(request.class),
                literal(match request.operation {
                    ConstructionOperation::New => "new",
                    ConstructionOperation::Service => "service",
                }),
                literal(request.name),
                request.parent
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let content_properties = content_properties
        .unwrap_or_default()
        .iter()
        .map(|name| literal(name))
        .collect::<Vec<_>>()
        .join(",");
    let capabilities = PUBLIC_CAPABILITIES
        .iter()
        .map(|name| literal(name))
        .collect::<Vec<_>>()
        .join(",");
    let mode = literal(if plan.is_some() {
        "selected"
    } else {
        "metadata"
    });
    let native_endpoint = literal(&format!(
        "{}{NATIVE_ROUTE}",
        endpoint.trim_end_matches(RESPONSE_ROUTE)
    ));
    let save_timeout = SAVE_TIMEOUT.as_secs();
    Ok(format!(
        "local MODE = {mode}\nlocal CONSTRUCTION_PLAN = {{{operations}}}\n\
         local SERIALIZATION_CONTRACT = {serialization_contract}\n\
         local CONTENT_PROPERTIES = {{{content_properties}}}\n\
         local PUBLIC_CAPABILITIES = {{{capabilities}}}\nlocal SAVE_TIMEOUT = {save_timeout}\n\
         local MAX_CONSTRUCTION_NODES = {MAX_CONSTRUCTION_NODES}\n\
         local MAX_CONSTRUCTION_DEPTH = {MAX_CONSTRUCTION_DEPTH}\n\
         local MAX_INSTANCE_NAME = {MAX_INSTANCE_NAME}\n\
         local MAX_NATIVE_SAVE_BYTES = {MAX_NATIVE_SAVE_BYTES}\n\
         local NATIVE_ENDPOINT = {native_endpoint}\n\
         local ENDPOINT = {}\nlocal SESSION = {}\nlocal FIXTURE = {}\nlocal MARKER_NAME = {}\n\
         local MAX_BODY = {MAX_BODY}\nlocal MAX_CLASSES = {MAX_CLASSES}\n\
         local MAX_CLASS_NAME = {MAX_CLASS_NAME}\n\
         local MAX_CAPABILITIES = {MAX_CAPABILITIES}\n\
         local MAX_CAPABILITY_NAME = {MAX_CAPABILITY_NAME}\nlocal EXPECTED_NAMES = {{{}}}\n{}",
        literal(endpoint),
        literal(&session.nonce),
        literal(&session.fixture),
        literal(SESSION_MARKER_NAME),
        expected_names
            .iter()
            .map(|name| literal(name))
            .collect::<Vec<_>>()
            .join(","),
        PLUGIN_SOURCE,
    ))
}

fn validate_response(
    method: &str,
    route: &str,
    body: &[u8],
    session: &FixtureSession,
) -> anyhow::Result<ClassMetadata> {
    ensure!(
        method == "POST" && route == RESPONSE_ROUTE,
        "Unexpected plugin route"
    );
    ensure!(body.len() <= MAX_BODY, "Plugin response body is too large");
    let response: PluginResponse = serde_json::from_slice(body)?;
    ensure!(
        response.session == session.nonce && response.fixture == session.fixture,
        "Plugin response does not match this fixture session",
    );
    ensure!(
        response.stage == "metadata" && response.construction.is_none(),
        "Unexpected plugin metadata stage"
    );
    ClassMetadata::from_response(response)
}

fn read_plugin_response(
    stream: &mut TcpStream,
    session: &FixtureSession,
    deadline: Instant,
) -> anyhow::Result<ClassMetadata> {
    read_plugin_message(stream, deadline, |body| {
        validate_response("POST", RESPONSE_ROUTE, body, session)
    })
}

fn read_plugin_message<T>(
    stream: &mut TcpStream,
    deadline: Instant,
    validate: impl FnOnce(&[u8]) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    read_plugin_request(stream, deadline, RESPONSE_ROUTE, MAX_BODY, |_, body| {
        Ok((validate(&body)?, Vec::new()))
    })
}

fn read_plugin_request<T>(
    stream: &mut TcpStream,
    deadline: Instant,
    route: &str,
    max_body: usize,
    validate: impl FnOnce(&BTreeMap<String, String>, Vec<u8>) -> anyhow::Result<(T, Vec<u8>)>,
) -> anyhow::Result<T> {
    let deadline = deadline.min(Instant::now() + REQUEST_TIMEOUT);
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        ensure!(
            headers.len() < MAX_HEADERS,
            "Plugin request headers are too large"
        );
        let mut byte = [0];
        read_before(stream, &mut byte, deadline, &CANCELLATION)?;
        headers.push(byte[0]);
    }
    let headers = std::str::from_utf8(&headers)?;
    let mut lines = headers.split("\r\n");
    let request_line: Vec<_> = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    ensure!(
        request_line.len() == 3
            && request_line[0] == "POST"
            && request_line[1] == route
            && request_line[2] == "HTTP/1.1",
        "Unexpected plugin request line",
    );
    let mut length = None;
    let mut request_headers = BTreeMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').context("Malformed HTTP header")?;
        ensure!(
            request_headers
                .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                .is_none(),
            "Duplicate plugin request header"
        );
        ensure!(
            !name.eq_ignore_ascii_case("Transfer-Encoding"),
            "Chunked requests are not supported"
        );
        if name.eq_ignore_ascii_case("Content-Length") {
            ensure!(length.is_none(), "Duplicate Content-Length");
            let value: usize = value.trim().parse()?;
            ensure!(value <= max_body, "Plugin response body is too large");
            length = Some(value);
        }
    }
    let mut body = vec![0; length.context("Missing Content-Length")?];
    let mut offset = 0;
    while offset < body.len() {
        offset += read_before(stream, &mut body[offset..], deadline, &CANCELLATION)?;
    }
    let (info, reply) = validate(&request_headers, body)?;
    ensure!(
        reply.len() <= MAX_HEADERS,
        "Plugin instruction exceeds its response bound"
    );
    CANCELLATION.check_before(deadline, "Plugin request timed out")?;
    stream.set_write_timeout(Some(
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1)),
    ))?;
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len())?;
    stream.write_all(&reply)?;
    Ok(info)
}

fn read_before(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    deadline: Instant,
    cancellation: &Cancellation,
) -> anyhow::Result<usize> {
    loop {
        cancellation.check_before(deadline, "Plugin request timed out")?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        stream.set_read_timeout(Some(
            remaining.min(POLL_INTERVAL).max(Duration::from_millis(1)),
        ))?;
        match stream.read(buffer) {
            Ok(read) => {
                cancellation.check()?;
                ensure!(read != 0, "Incomplete plugin request");
                return Ok(read);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Requires an installed Studio and an owned unpublished Edit fixture"]
    fn native_material_content_changes_latch_after_restoration() -> anyhow::Result<()> {
        super::super::install_cancellation_handler()?;
        let api_dump = PathBuf::from(std::env::var_os("RBX_REFLECTOR_GUARD_API_DUMP").context(
            "Set RBX_REFLECTOR_GUARD_API_DUMP to a dump from the selected installation",
        )?);
        let evidence = PathBuf::from(
            std::env::var_os("RBX_REFLECTOR_GUARD_EVIDENCE_DIR").context(
                "Set RBX_REFLECTOR_GUARD_EVIDENCE_DIR to an existing exclusive evidence directory",
            )?,
        );
        ensure!(evidence.is_dir(), "Guard evidence directory must exist");
        let installation = roblox_install::RobloxStudio::locate()?;
        let application = studio_application_path(&installation)?;
        let plugins = super::super::studio_plugins_directory(&installation, None)?;
        let directory = tempfile::tempdir()?;
        let fresh_path = directory.path().join("fresh-api-dump.json");
        super::super::dump::DumpSubcommand {
            output: fresh_path.clone(),
        }
        .run_with_studio(&installation)?;
        let supplied = fs::read(api_dump)?;
        let fresh = fs::read(fresh_path)?;
        let dump = validate_dump_agreement(&supplied, &fresh)?;
        let preflight = probe_class_metadata(directory.path(), &dump, &application, &plugins)?;
        let contract = SerializationContract::from_dump(&dump)?;
        let plan = pilot_plan(&preflight, &contract)?;
        let properties = material_content_properties(&dump)?;
        let names: Vec<_> = preflight
            .classes
            .keys()
            .chain(preflight.unavailable.iter())
            .map(String::as_str)
            .collect();
        let mutation = r#"
            do
                local target = targets[contentTargetIndex]
                local property = contentProperties[1]
                local original = target[property]
                assert(original.SourceType == Enum.ContentSourceType.None)
                target[property] = Content.fromUri("rbxasset://guard-probe")
                task.wait()
                target[property] = original
                task.wait()
                assert(target[property].SourceType == Enum.ContentSourceType.None)
                TEST_MUTATION_REACHED = true
            end
        "#;
        for (scenario, anchor) in [
            (
                "original-ack",
                "assert(instruction.session == SESSION and instruction.fixture == FIXTURE)",
            ),
            (
                "native-return",
                "local native = SerializationService:SerializeInstancesAsync(roots)",
            ),
            (
                "first-guard",
                "assert(type(uploaded) == \"table\" and uploaded.Success == true)",
            ),
            (
                "second-guard",
                "\n\t\tHttpService:PostAsync(ENDPOINT, body, Enum.HttpContentType.ApplicationJson)",
            ),
        ] {
            let session = FixtureSession::new();
            let path = directory.path().join(&session.fixture);
            let original = metadata_probe_xml(&session);
            fs::write(&path, &original)?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            listener.set_nonblocking(true)?;
            let endpoint = format!("http://{}{RESPONSE_ROUTE}", listener.local_addr()?);
            let mut source = plugin_source_for(
                &endpoint,
                &session,
                &names,
                Some(&plan),
                Some(&contract),
                Some(&properties),
            )?;
            assert_eq!(source.matches(anchor).count(), 1);
            source = source.replacen(anchor, &format!("{anchor}\n{mutation}"), 1);
            let latch = "assert(not invalidated)";
            assert_eq!(source.matches(latch).count(), 1);
            source = source.replacen(
                latch,
                "if invalidated then TEST_LATCH_DETECTED = true end\nassert(not invalidated)",
                1,
            );
            let completion = "local ok = pcall(run)";
            assert_eq!(source.matches(completion).count(), 1);
            source = source.replacen(
                completion,
                r#"
                local ok = pcall(run)
                if not ok and TEST_MUTATION_REACHED and TEST_LATCH_DETECTED then
                    local http = game:GetService("HttpService")
                    http:PostAsync(ENDPOINT, http:JSONEncode({
                        fixture = FIXTURE, session = SESSION, stage = "test-refused",
                        restored = true, latched = true,
                    }), Enum.HttpContentType.ApplicationJson)
                end
            "#,
                1,
            );
            source.insert_str(
                0,
                "local TEST_MUTATION_REACHED = false\nlocal TEST_LATCH_DETECTED = false\n",
            );
            let mut plugin = Builder::new()
                .prefix("RbxDomDefaultsPlace-")
                .suffix(".lua")
                .tempfile_in(&plugins)?;
            plugin.write_all(source.as_bytes())?;
            plugin.flush()?;
            let mut child = OwnedChild(
                Command::new(&application)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .arg(&path)
                    .spawn()?,
            );
            println!(
                "Launched Studio process {} for owned negative fixture \"{}\".",
                child.0.id(),
                path.display()
            );
            std::io::stdout().flush()?;
            let deadline = Instant::now() + RESPONSE_TIMEOUT;
            let mut stream = accept_plugin_request(&listener, &mut child, deadline)?;
            let original_path = evidence.join(format!("{scenario}.original.json"));
            let (metadata, manifest) = read_plugin_request(
                &mut stream,
                deadline,
                RESPONSE_ROUTE,
                MAX_BODY,
                |_, body| {
                    prepare_selected_capture(
                        &body,
                        original.as_bytes(),
                        &plan,
                        &contract,
                        &properties,
                        &dump,
                        &session,
                        &preflight,
                        &original_path,
                    )
                },
            )?;
            let deadline = Instant::now() + SAVE_TIMEOUT;
            let transfers_native = scenario == "first-guard" || scenario == "second-guard";
            if transfers_native {
                let mut stream = accept_plugin_request(&listener, &mut child, deadline)?;
                read_plugin_request(
                    &mut stream,
                    deadline,
                    NATIVE_ROUTE,
                    MAX_NATIVE_SAVE_BYTES as usize,
                    |headers, body| {
                        validate_native_headers(headers, &session)?;
                        validate_selected_native(&body, &manifest)?;
                        Ok(((), Vec::new()))
                    },
                )?;
            }
            if scenario == "second-guard" {
                let mut stream = accept_plugin_request(&listener, &mut child, deadline)?;
                read_plugin_message(&mut stream, deadline, |body| {
                    validate_frozen_response(
                        body,
                        &session,
                        metadata.version,
                        &manifest.empty_contents,
                    )
                })?;
            }
            let mut stream = accept_plugin_request(&listener, &mut child, deadline)?;
            read_plugin_message(&mut stream, deadline, |body| {
                let response: serde_json::Value = serde_json::from_slice(body)?;
                ensure!(
                    response["session"] == session.nonce && response["fixture"] == session.fixture,
                    "Negative guard response has the wrong fixture identity"
                );
                if transfers_native {
                    ensure!(
                        response["stage"] == "invalidated",
                        "Restored Content cleared its latch"
                    );
                } else {
                    ensure!(
                        response["stage"] == "test-refused"
                            && response["latched"] == true
                            && response["restored"] == true,
                        "Expected a restored, latched refusal"
                    );
                }
                ensure!(
                    validate_frozen_response(
                        body,
                        &session,
                        metadata.version,
                        &manifest.empty_contents
                    )
                    .is_err(),
                    "Negative guard must not be accepted"
                );
                Ok(())
            })?;
            let result = serde_json::to_vec_pretty(&serde_json::json!({
                "scenario": scenario, "fixture": session.fixture, "session": session.nonce,
                "pid": child.0.id(), "restoredContentRejected": true,
                "nativeTransferredForValidationOnly": transfers_native,
                "acceptedDefaultsPublished": false,
            }))?;
            publish_native_save(&result, &evidence.join(format!("{scenario}.result.json")))?;
            drop(child);
            drop(plugin);
        }
        Ok(())
    }

    fn serialization_dump() -> serde_json::Value {
        serde_json::json!({
            "Classes": [{
                "Name": "SerializationService", "Superclass": "Instance",
                "Members": [{
                    "MemberType": "Function", "Name": "SerializeInstancesAsync",
                    "Tags": ["Yields"],
                    "Parameters": [{"Name": "inputInstances",
                        "Type": {"Category": "DataType", "Name": "Instances"}}],
                    "ReturnType": {"Category": "DataType", "Name": "buffer"},
                }],
            }],
            "Enums": [],
        })
    }

    fn read_serialization_contract(
        value: &serde_json::Value,
    ) -> anyhow::Result<SerializationContract> {
        let bytes = serde_json::to_vec(value)?;
        SerializationContract::from_dump(&validate_dump_agreement(&bytes, &bytes)?)
    }

    #[test]
    fn pilot_requires_the_selected_operation_not_any_available_permit() {
        let contract = read_serialization_contract(&serialization_dump()).unwrap();
        let mut metadata = metadata_response(serde_json::json!([
            record("SerializationService", false, false, true),
            record("ReplicatedStorage", true, false, true),
            record("StringValue", true, true, false),
            record("Part", true, true, false),
            record("Model", true, true, false),
            record("ParticleEmitter", true, true, false),
            record("ModuleScript", true, true, false),
            record("MaterialVariant", true, true, false),
        ]))
        .unwrap();
        assert_eq!(pilot_plan(&metadata, &contract).unwrap().len(), 6);
        let part = metadata.classes.get_mut("Part").unwrap();
        part.constructible = false;
        part.service = true;
        assert!(pilot_plan(&metadata, &contract).is_err());
        let part = metadata.classes.get_mut("Part").unwrap();
        part.constructible = true;
        part.new_requirements = vec!["RobloxScript".into()];
        assert!(pilot_plan(&metadata, &contract).is_err());
        assert!(metadata.permits_operation("Part", &ConstructionOperation::Service));
    }

    fn material_capture_dump() -> Dump {
        let mut dump = dump_with_names(&[
            "Camera",
            "Model",
            "Part",
            "StringValue",
            "ParticleEmitter",
            "ModuleScript",
            "MaterialVariant",
        ]);
        dump.classes
            .iter_mut()
            .find(|class| class.name == "MaterialVariant")
            .unwrap()
            .members
            .push(
                serde_json::from_value(serde_json::json!({
                    "MemberType": "Property", "Name": "MetalnessMapContent",
                    "ValueType": {"Category": "DataType", "Name": "Content"},
                    "Serialization": {"CanLoad": true, "CanSave": true},
                    "Security": {"Read": "None", "Write": "None"},
                }))
                .unwrap(),
            );
        dump.enums.push(
            serde_json::from_value(serde_json::json!({
                "Name": "ContentSourceType", "Items": [{"Name": "None", "Value": 0}],
            }))
            .unwrap(),
        );
        dump
    }

    fn pilot_evidence() -> ConstructionEvidence {
        serde_json::from_value(serde_json::json!({
            "before": [
                {"id":1,"parent":0,"class":"DataModel","name":"DataModel"},
            ],
            "after": [
                {"id":1,"parent":0,"class":"DataModel","name":"DataModel"},
                {"id":2,"parent":1,"class":"Part","name":"RbxDomCapture_Part"},
                {"id":5,"parent":2,"class":"ParticleEmitter","name":"RbxDomCapture_ParticleEmitter"},
                {"id":3,"parent":1,"class":"Model","name":"RbxDomCapture_Model"},
                {"id":6,"parent":3,"class":"Camera","name":"Camera"},
                {"id":4,"parent":1,"class":"StringValue","name":"RbxDomCapture_StringValue"},
                {"id":7,"parent":1,"class":"ModuleScript","name":"RbxDomCapture_ModuleScript"},
                {"id":8,"parent":1,"class":"MaterialVariant","name":"RbxDomCapture_MaterialVariant"},
            ],
            "frozen": [
                {"id":1,"parent":0,"class":"DataModel","name":"DataModel"},
                {"id":2,"parent":1,"class":"Part","name":"RbxDomCapture_Part"},
                {"id":5,"parent":2,"class":"ParticleEmitter","name":"RbxDomCapture_ParticleEmitter"},
                {"id":3,"parent":1,"class":"Model","name":"RbxDomCapture_Model"},
                {"id":6,"parent":3,"class":"Camera","name":"Camera"},
                {"id":4,"parent":1,"class":"StringValue","name":"RbxDomCapture_StringValue"},
                {"id":7,"parent":1,"class":"ModuleScript","name":"RbxDomCapture_ModuleScript"},
                {"id":8,"parent":1,"class":"MaterialVariant","name":"RbxDomCapture_MaterialVariant"},
            ],
            "outcomes": [
                {"class":"Part","operation":"new","name":"RbxDomCapture_Part","parentId":1,"targetId":2,"existed":false,"status":"accepted"},
                {"class":"Model","operation":"new","name":"RbxDomCapture_Model","parentId":1,"targetId":3,"existed":false,"status":"accepted"},
                {"class":"StringValue","operation":"new","name":"RbxDomCapture_StringValue","parentId":1,"targetId":4,"existed":false,"status":"accepted"},
                {"class":"ParticleEmitter","operation":"new","name":"RbxDomCapture_ParticleEmitter","parentId":2,"targetId":5,"existed":false,"status":"accepted"},
                {"class":"ModuleScript","operation":"new","name":"RbxDomCapture_ModuleScript","parentId":1,"targetId":7,"existed":false,"status":"accepted"},
                {"class":"MaterialVariant","operation":"new","name":"RbxDomCapture_MaterialVariant","parentId":1,"targetId":8,"existed":false,"status":"accepted"},
            ],
            "emptyContents": [],
        })).unwrap()
    }

    #[test]
    fn material_content_proof_requires_bounded_readable_serialized_api_properties() {
        assert_eq!(
            material_content_properties(&material_capture_dump()).unwrap(),
            ["MetalnessMapContent"]
        );
        let mut dump = material_capture_dump();
        let material = dump
            .classes
            .iter_mut()
            .find(|class| class.name == "MaterialVariant")
            .unwrap();
        material.members.push(
            serde_json::from_value(serde_json::json!({
                "MemberType": "Property", "Name": "TexturePackContent",
                "ValueType": {"Category": "DataType", "Name": "Content"},
                "Serialization": {"CanLoad": true, "CanSave": true},
                "Security": {"Read": "None", "Write": "None"},
                "Tags": ["Hidden", "NotScriptable"],
            }))
            .unwrap(),
        );
        assert_eq!(
            material_content_properties(&dump).unwrap(),
            ["MetalnessMapContent"]
        );
        let mut evidence = pilot_evidence();
        evidence.empty_contents.push(EmptyContentObservation {
            target_id: 8,
            property: "TexturePackContent".into(),
            source_type: "None".into(),
        });
        assert!(validate_empty_content_observations(
            &evidence,
            &material_content_properties(&dump).unwrap()
        )
        .is_err());
        for change in [
            "elevated",
            "not-scriptable",
            "not-loadable",
            "duplicate",
            "missing-enum",
        ] {
            let mut dump = material_capture_dump();
            if change == "missing-enum" {
                dump.enums.clear();
            } else {
                let material = dump
                    .classes
                    .iter_mut()
                    .find(|class| class.name == "MaterialVariant")
                    .unwrap();
                if change == "duplicate" {
                    let property = material_capture_dump()
                        .classes
                        .into_iter()
                        .find(|class| class.name == "MaterialVariant")
                        .unwrap()
                        .members
                        .remove(0);
                    material.members.push(property);
                } else {
                    let DumpClassMember::Property(property) = &mut material.members[0] else {
                        unreachable!()
                    };
                    match change {
                        "elevated" => property.security.read = Security::RobloxScriptSecurity,
                        "not-scriptable" => {
                            property.tags.push(Tag::Regular("NotScriptable".into()))
                        }
                        "not-loadable" => property.serialization.can_load = false,
                        _ => unreachable!(),
                    }
                }
            }
            assert!(material_content_properties(&dump).is_err(), "{change}");
        }
    }

    #[test]
    fn empty_content_observations_refuse_unselected_targets_and_unproved_properties() {
        let properties = material_content_properties(&material_capture_dump()).unwrap();
        let original = EmptyContentObservation {
            target_id: 8,
            property: "MetalnessMapContent".into(),
            source_type: "None".into(),
        };
        let mut evidence = pilot_evidence();
        evidence.empty_contents = vec![original.clone()];
        validate_empty_content_observations(&evidence, &properties).unwrap();
        for change in ["target", "property", "object", "duplicate"] {
            evidence.empty_contents = vec![original.clone()];
            match change {
                "target" => evidence.empty_contents[0].target_id = 2,
                "property" => evidence.empty_contents[0].property = "UnprovedContent".into(),
                "object" => evidence.empty_contents[0].source_type = "Object".into(),
                "duplicate" => evidence.empty_contents.push(original.clone()),
                _ => unreachable!(),
            }
            assert!(
                validate_empty_content_observations(&evidence, &properties).is_err(),
                "{change}"
            );
        }
    }

    #[test]
    fn construction_evidence_preserves_incidental_inventory_without_target_authority() {
        let contract = read_serialization_contract(&serialization_dump()).unwrap();
        let metadata = metadata_response(serde_json::json!([
            record("SerializationService", false, false, true),
            record("ReplicatedStorage", true, false, true),
            record("StringValue", true, true, false),
            record("Part", true, true, false),
            record("Model", true, true, false),
            record("ParticleEmitter", true, true, false),
            record("ModuleScript", true, true, false),
            record("MaterialVariant", true, true, false),
        ]))
        .unwrap();
        let plan = pilot_plan(&metadata, &contract).unwrap();
        let dump = material_capture_dump();
        let evidence = pilot_evidence();
        let inventory = evidence.validate(&plan, &dump).unwrap();
        assert!(inventory
            .children
            .iter()
            .find(|child| child.class == "Model")
            .unwrap()
            .children
            .iter()
            .any(|child| child.class == "Camera"));
        assert!(!evidence
            .outcomes
            .iter()
            .any(|outcome| outcome.class == "Camera"));
        let mut drift = pilot_evidence();
        drift.frozen[3].name = "Changed".into();
        assert!(drift.validate(&plan, &dump).is_err());
        let mut substituted = pilot_evidence();
        substituted.outcomes[2].class = "Camera".into();
        assert!(substituted.validate(&plan, &dump).is_err());
        let mut retrieved = pilot_evidence();
        retrieved.outcomes[2].existed = true;
        assert!(retrieved.validate(&plan, &dump).is_err());
        let mut cyclic = pilot_evidence();
        cyclic.frozen[1].parent = 6;
        assert!(cyclic.validate(&plan, &dump).is_err());
    }

    #[test]
    fn selected_handoff_persists_validated_original_before_returning_instruction() {
        let contract = read_serialization_contract(&serialization_dump()).unwrap();
        let session = FixtureSession::new();
        let mut envelope: serde_json::Value = serde_json::from_slice(&response(&session)).unwrap();
        envelope["stage"] = serde_json::json!("selected-constructed");
        envelope["serialization"]
            .as_object_mut()
            .unwrap()
            .remove("canYield");
        envelope["classes"] = serde_json::json!([
            record("SerializationService", false, false, true),
            record("ReplicatedStorage", true, false, true),
            record("StringValue", true, true, false),
            record("Part", true, true, false),
            record("Model", true, true, false),
            record("ParticleEmitter", true, true, false),
            record("ModuleScript", true, true, false),
            record("MaterialVariant", true, true, false),
        ]);
        envelope["construction"] = serde_json::to_value(pilot_evidence()).unwrap();
        let preflight =
            ClassMetadata::from_response(serde_json::from_value(envelope.clone()).unwrap())
                .unwrap();
        let plan = pilot_plan(&preflight, &contract).unwrap();
        let dump = material_capture_dump();
        let content_properties = material_content_properties(&dump).unwrap();
        let directory = tempdir().unwrap();
        let output = directory.path().join("original.json");
        let original = metadata_probe_xml(&session);
        let body = serde_json::to_vec(&envelope).unwrap();
        let ((_, manifest), instruction) = prepare_selected_capture(
            &body,
            original.as_bytes(),
            &plan,
            &contract,
            &content_properties,
            &dump,
            &session,
            &preflight,
            &output,
        )
        .unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
        assert_eq!(persisted["original"], envelope);
        assert_eq!(persisted["plan"], serde_json::to_value(&plan).unwrap());
        assert_eq!(
            persisted["serializationContract"],
            serde_json::json!({
                "owner": "SerializationService", "method": "SerializeInstancesAsync",
                "input": "Instances", "output": "buffer", "yields": true,
            })
        );
        let instruction: serde_json::Value = serde_json::from_slice(&instruction).unwrap();
        assert_eq!(
            instruction,
            serde_json::json!({
                "action": "serialize-selected", "session": session.nonce, "fixture": session.fixture,
            })
        );
        assert_eq!(manifest.target_paths.len(), 6);
        assert!(!manifest.classes.contains("Camera"));
        assert!(prepare_selected_capture(
            &body,
            original.as_bytes(),
            &plan,
            &contract,
            &content_properties,
            &dump,
            &session,
            &preflight,
            &output,
        )
        .is_err());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&output).unwrap()).unwrap(),
            persisted
        );
        let refused_metadata = directory.path().join("refused-metadata.json");
        let mut changed = envelope.clone();
        changed["serialization"]["canYield"] = serde_json::json!(true);
        assert!(prepare_selected_capture(
            &serde_json::to_vec(&changed).unwrap(),
            original.as_bytes(),
            &plan,
            &contract,
            &content_properties,
            &dump,
            &session,
            &preflight,
            &refused_metadata,
        )
        .is_err());
        assert!(!refused_metadata.exists());
        changed["serialization"]["canYield"] = serde_json::json!(false);
        let refused_preflight =
            ClassMetadata::from_response(serde_json::from_value(changed.clone()).unwrap()).unwrap();
        // Even exact stage agreement cannot authorize a negative native yield flag.
        assert!(prepare_selected_capture(
            &serde_json::to_vec(&changed).unwrap(),
            original.as_bytes(),
            &plan,
            &contract,
            &content_properties,
            &dump,
            &session,
            &refused_preflight,
            &refused_metadata,
        )
        .is_err());
        assert!(!refused_metadata.exists());
        envelope["construction"]["frozen"][1]["name"] = serde_json::json!("Substituted");
        let refused = directory.path().join("refused.json");
        assert!(prepare_selected_capture(
            &serde_json::to_vec(&envelope).unwrap(),
            original.as_bytes(),
            &plan,
            &contract,
            &content_properties,
            &dump,
            &session,
            &preflight,
            &refused,
        )
        .is_err());
        assert!(!refused.exists());
    }

    #[test]
    fn selected_serialization_requires_explicit_method_and_service_permits() {
        let contract = read_serialization_contract(&serialization_dump()).unwrap();
        let session = FixtureSession::new();
        let mut envelope: serde_json::Value = serde_json::from_slice(&response(&session)).unwrap();
        envelope["classes"] =
            serde_json::json!([record("SerializationService", false, false, true,)]);
        let parse = |value: &serde_json::Value| {
            validate_response(
                "POST",
                RESPONSE_ROUTE,
                &serde_json::to_vec(value).unwrap(),
                &session,
            )
        };
        let affirmative = parse(&envelope).unwrap();
        assert_eq!(affirmative.serialization.can_yield, Some(true));
        assert!(affirmative.permits_selected_serialization(&contract));
        envelope["serialization"]
            .as_object_mut()
            .unwrap()
            .remove("canYield");
        let mut metadata = parse(&envelope).unwrap();
        assert_eq!(metadata.serialization.can_yield, None);
        assert!(metadata.permits_selected_serialization(&contract));
        assert!(affirmative.validate_agreement(&metadata).is_err());
        for value in [
            serde_json::json!(false),
            serde_json::json!("true"),
            serde_json::json!(1),
        ] {
            envelope["serialization"]["canYield"] = value;
            match parse(&envelope) {
                Ok(refused) => {
                    assert_eq!(refused.serialization.can_yield, Some(false));
                    assert!(!refused.permits_selected_serialization(&contract));
                    assert!(metadata.validate_agreement(&refused).is_err());
                }
                Err(_) => assert!(!envelope["serialization"]["canYield"].is_boolean()),
            }
        }
        envelope["serialization"]
            .as_object_mut()
            .unwrap()
            .remove("canYield");
        envelope["serialization"]
            .as_object_mut()
            .unwrap()
            .remove("requirements");
        assert!(parse(&envelope).is_err());
        // Missing native Call/GetService permits cannot be supplied by dump evidence.
        metadata.serialization.callable = false;
        assert!(!metadata.permits_selected_serialization(&contract));
        metadata.serialization.callable = true;
        metadata.serialization.available = false;
        assert!(!metadata.permits_selected_serialization(&contract));
        metadata.serialization.available = true;
        for requirement in ["RobloxScript", "UnknownFutureCapability"] {
            metadata.serialization.requirements.push(requirement.into());
            assert!(!metadata.permits_selected_serialization(&contract));
            metadata.serialization.requirements.pop();
            metadata
                .classes
                .get_mut("SerializationService")
                .unwrap()
                .service_requirements
                .push(requirement.into());
            assert!(!metadata.permits_selected_serialization(&contract));
            metadata
                .classes
                .get_mut("SerializationService")
                .unwrap()
                .service_requirements
                .pop();
        }
        metadata
            .classes
            .get_mut("SerializationService")
            .unwrap()
            .service_requirements
            .push("PluginOrOpenCloud".into());
        assert!(metadata.permits_selected_serialization(&contract));
        metadata
            .classes
            .get_mut("SerializationService")
            .unwrap()
            .service = false;
        assert!(!metadata.permits_selected_serialization(&contract));
        metadata.classes.remove("SerializationService");
        assert!(!metadata.permits_selected_serialization(&contract));
        envelope["serialization"] = serde_json::json!({
            "available": true, "callable": true, "requirements": [], "canYield": true,
        });
        envelope["classes"][0]
            .as_object_mut()
            .unwrap()
            .remove("serviceRequirements");
        assert!(parse(&envelope).is_err());
    }

    #[test]
    fn serialization_contract_requires_unique_explicit_dump_signature_and_yields() {
        let valid = serialization_dump();
        let proof = read_serialization_contract(&valid).unwrap();
        assert_eq!(
            serde_json::to_value(&proof).unwrap(),
            serde_json::json!({
                "owner": "SerializationService", "method": "SerializeInstancesAsync",
                "input": "Instances", "output": "buffer", "yields": true,
            })
        );
        let mut changed = valid.clone();
        changed["Classes"] = serde_json::json!([]);
        assert!(read_serialization_contract(&changed).is_err());
        changed["Classes"] = serde_json::json!([valid["Classes"][0], valid["Classes"][0]]);
        assert!(read_serialization_contract(&changed).is_err());
        changed = valid.clone();
        changed["Classes"][0]["Members"] = serde_json::json!([]);
        assert!(read_serialization_contract(&changed).is_err());
        let function = &valid["Classes"][0]["Members"][0];
        changed["Classes"][0]["Members"] = serde_json::json!([function, function]);
        assert!(read_serialization_contract(&changed).is_err());
        for field in ["Tags", "Parameters", "ReturnType"] {
            changed = valid.clone();
            changed["Classes"][0]["Members"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(read_serialization_contract(&changed).is_err());
        }
        for (pointer, value) in [
            ("/Classes/0/Name", serde_json::json!("OtherService")),
            (
                "/Classes/0/Members/0/Name",
                serde_json::json!("SerializeInstances"),
            ),
            (
                "/Classes/0/Members/0/MemberType",
                serde_json::json!("Event"),
            ),
            ("/Classes/0/Members/0/Tags", serde_json::json!([])),
            (
                "/Classes/0/Members/0/Tags",
                serde_json::json!([{"Yields": "true"}]),
            ),
            ("/Classes/0/Members/0/Tags", serde_json::json!([true])),
            ("/Classes/0/Members/0/Parameters", serde_json::json!([])),
            (
                "/Classes/0/Members/0/Parameters",
                serde_json::json!([function["Parameters"][0], function["Parameters"][0],]),
            ),
            (
                "/Classes/0/Members/0/Parameters/0/Name",
                serde_json::json!("instances"),
            ),
            (
                "/Classes/0/Members/0/Parameters/0/Type/Category",
                serde_json::json!("Group"),
            ),
            (
                "/Classes/0/Members/0/Parameters/0/Type/Name",
                serde_json::json!("Instance"),
            ),
            (
                "/Classes/0/Members/0/Parameters/0/Type",
                serde_json::json!({"Name": "Instances"}),
            ),
            (
                "/Classes/0/Members/0/Parameters/0/Type",
                serde_json::json!(["DataType", "Instances"]),
            ),
            (
                "/Classes/0/Members/0/ReturnType/Category",
                serde_json::json!("Primitive"),
            ),
            (
                "/Classes/0/Members/0/ReturnType/Name",
                serde_json::json!("string"),
            ),
            ("/Classes/0/Members/0/ReturnType", serde_json::json!(null)),
            (
                "/Classes/0/Members/0/ReturnType",
                serde_json::json!(["DataType", "buffer"]),
            ),
            (
                "/Classes/0/Members/0/ReturnType",
                serde_json::json!([function["ReturnType"]]),
            ),
            (
                "/Classes/0/Members/0/ReturnType",
                serde_json::json!([function["ReturnType"], function["ReturnType"]]),
            ),
        ] {
            changed = valid.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(read_serialization_contract(&changed).is_err(), "{pointer}");
        }
        // Ordinary parsing still accepts absent signatures and open function categories.
        let dump: Dump = serde_json::from_value(serde_json::json!({
            "Classes": [{"Name": "OtherService", "Superclass": "Instance", "Members": [
                {"MemberType": "Function", "Name": "WithoutSignature"},
                {"MemberType": "Function", "Name": "GroupSignature", "Parameters": [],
                    "ReturnType": {"Category": "Group", "Name": "Tuple"}},
                {"MemberType": "Function", "Name": "GetBoundingBox", "Parameters": [],
                    "ReturnType": [
                        {"Category": "DataType", "Name": "CFrame"},
                        {"Category": "DataType", "Name": "Vector3"},
                    ]},
            ]}], "Enums": [],
        }))
        .unwrap();
        assert!(matches!(
            &dump.classes[0].members[0],
            DumpClassMember::Function {
                parameters: None,
                return_type: None,
                ..
            }
        ));
        assert!(
            matches!(&dump.classes[0].members[1], DumpClassMember::Function {
            return_type: Some(FunctionReturnType::Single(ty)), ..
        } if ty.category == "Group")
        );
        assert!(matches!(
            &dump.classes[0].members[2],
            DumpClassMember::Function {
                return_type: Some(FunctionReturnType::Multiple(types)), ..
            } if types.len() == 2 && types[0].name == "CFrame" && types[1].name == "Vector3"
        ));
    }

    #[test]
    fn frozen_status_refuses_invalidation_and_replacement_evidence() {
        let session = FixtureSession::new();
        let mut response = serde_json::json!({
            "session": session.nonce, "fixture": session.fixture,
            "version": [1,2,3,4], "stage": "frozen", "emptyContents": [],
        });
        assert!(validate_frozen_response(
            &serde_json::to_vec(&response).unwrap(),
            &session,
            [1, 2, 3, 4],
            &[],
        )
        .is_ok());
        response["stage"] = serde_json::json!("invalidated");
        assert!(validate_frozen_response(
            &serde_json::to_vec(&response).unwrap(),
            &session,
            [1, 2, 3, 4],
            &[],
        )
        .is_err());
        response["stage"] = serde_json::json!("frozen");
        response["construction"] = serde_json::json!({});
        assert!(validate_frozen_response(
            &serde_json::to_vec(&response).unwrap(),
            &session,
            [1, 2, 3, 4],
            &[],
        )
        .is_err());
    }

    #[test]
    fn frozen_content_guards_require_the_original_property_observations() {
        let session = FixtureSession::new();
        let original = [EmptyContentObservation {
            target_id: 8,
            property: "MetalnessMapContent".into(),
            source_type: "None".into(),
        }];
        let body = serde_json::json!({
            "session": session.nonce, "fixture": session.fixture, "version": [1, 2, 3, 4],
            "stage": "frozen", "emptyContents": original,
        });
        validate_frozen_response(
            &serde_json::to_vec(&body).unwrap(),
            &session,
            [1, 2, 3, 4],
            &original,
        )
        .unwrap();
        for change in [
            "missing",
            "target",
            "property",
            "kind",
            "duplicate",
            "version",
            "session",
        ] {
            let mut changed = body.clone();
            match change {
                "missing" => {
                    changed.as_object_mut().unwrap().remove("emptyContents");
                }
                "target" => changed["emptyContents"][0]["targetId"] = serde_json::json!(2),
                "property" => {
                    changed["emptyContents"][0]["property"] = serde_json::json!("UnprovedContent")
                }
                "kind" => changed["emptyContents"][0]["sourceType"] = serde_json::json!("Object"),
                "duplicate" => {
                    changed["emptyContents"] = serde_json::json!([original[0], original[0]])
                }
                "version" => changed["version"] = serde_json::json!([1, 2, 3, 5]),
                "session" => changed["session"] = serde_json::json!("other"),
                _ => unreachable!(),
            }
            assert!(
                validate_frozen_response(
                    &serde_json::to_vec(&changed).unwrap(),
                    &session,
                    [1, 2, 3, 4],
                    &original
                )
                .is_err(),
                "{change}"
            );
        }
    }

    #[test]
    fn native_readback_rejects_oversized_files_before_loading_them() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"native bytes").unwrap();
        assert_eq!(read_native_save(file.path()).unwrap(), b"native bytes");
        file.as_file().set_len(MAX_NATIVE_SAVE_BYTES + 1).unwrap();
        assert!(read_native_save(file.path())
            .unwrap_err()
            .to_string()
            .contains("byte limit"));
    }

    fn selected_test_capture() -> StudioInfo {
        use rbx_dom_weak::InstanceBuilder;

        let tree = WeakDom::new(
            InstanceBuilder::new("DataModel")
                .with_child(
                    InstanceBuilder::new("StringValue")
                        .with_name("IncidentalString")
                        .with_property("Value", "not-authorized"),
                )
                .with_child(
                    InstanceBuilder::new("ParticleEmitter")
                        .with_name("IncidentalEmitter")
                        .with_property("Rate", 999.0_f32),
                )
                .with_child(
                    InstanceBuilder::new("Part")
                        .with_name("AuthorizedPart")
                        .with_property("Archivable", true)
                        .with_child(
                            InstanceBuilder::new("ParticleEmitter")
                                .with_name("AuthorizedEmitter")
                                .with_property("Rate", 10.0_f32),
                        ),
                )
                .with_child(
                    InstanceBuilder::new("Model")
                        .with_name("AuthorizedModel")
                        .with_property("Archivable", true)
                        .with_child(
                            InstanceBuilder::new("Camera").with_property("FieldOfView", 70.0_f32),
                        ),
                )
                .with_child(
                    InstanceBuilder::new("StringValue")
                        .with_name("AuthorizedString")
                        .with_property("Value", ""),
                ),
        );
        let manifest = FixtureManifest {
            inventory: FixtureInstance::inventory(&tree, tree.root()),
            classes: ["Model", "Part", "ParticleEmitter", "StringValue"]
                .into_iter()
                .map(String::from)
                .collect(),
            source_classes: HashSet::new(),
            target_paths: BTreeMap::from([
                (
                    "Model".into(),
                    vec![("Model".into(), "AuthorizedModel".into())],
                ),
                (
                    "Part".into(),
                    vec![("Part".into(), "AuthorizedPart".into())],
                ),
                (
                    "ParticleEmitter".into(),
                    vec![
                        ("Part".into(), "AuthorizedPart".into()),
                        ("ParticleEmitter".into(), "AuthorizedEmitter".into()),
                    ],
                ),
                (
                    "StringValue".into(),
                    vec![("StringValue".into(), "AuthorizedString".into())],
                ),
            ]),
            empty_contents: Vec::new(),
        };
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &tree, tree.root().children()).unwrap();
        let tree = validate_selected_native(&bytes, &manifest).unwrap();
        let metadata = classified_response(
            serde_json::json!([
                record("Part", true, true, false),
                record("Model", true, true, false),
                record("ParticleEmitter", true, true, false),
                record("StringValue", true, true, false),
                record("Camera", true, true, false),
            ]),
            serde_json::json!(["UnavailableClass"]),
        )
        .unwrap();
        StudioInfo {
            version: metadata.version,
            metadata,
            selected_capture: Some(SelectedCapture { tree, manifest }),
        }
    }

    #[test]
    fn accepted_handoff_collects_only_exact_authorized_targets() {
        let info = selected_test_capture();
        let mut database = ReflectionDatabase::new();
        for name in [
            "Model",
            "Part",
            "ParticleEmitter",
            "StringValue",
            "Camera",
            "UnavailableClass",
        ] {
            database
                .classes
                .insert(name, rbx_reflection::ClassDescriptor::new(name));
        }
        info.metadata.initialize_default_capture(&mut database);
        info.apply_selected_defaults(&mut database).unwrap();
        assert_eq!(
            database.classes["ParticleEmitter"].default_properties["Rate"],
            Variant::Float32(10.0)
        );
        assert_eq!(
            database.classes["StringValue"].default_properties["Value"],
            Variant::String(String::new())
        );
        for name in ["Model", "Part", "ParticleEmitter", "StringValue"] {
            assert_eq!(
                database.classes[name].default_capture,
                DefaultCaptureStatus::Captured
            );
            assert!(!database.classes[name]
                .default_properties
                .contains_key("Name"));
        }
        assert_eq!(
            database.classes["Camera"].default_capture,
            DefaultCaptureStatus::Withheld
        );
        assert!(database.classes["Camera"].default_properties.is_empty());
        assert_eq!(
            database.classes["UnavailableClass"].default_capture,
            DefaultCaptureStatus::MetadataUnavailable
        );
    }

    #[test]
    fn selected_material_none_defaults_require_matching_original_native_evidence() {
        use rbx_dom_weak::InstanceBuilder;
        use rbx_types::Content;

        for value in [
            Content::none(),
            Content::from_referent(Ref::none()),
            Content::from_referent(Ref::new()),
            Content::from_uri("rbxasset://authored"),
        ] {
            let expected = matches!(value.value(), ContentType::None);
            let mut info = selected_test_capture();
            let capture = info.selected_capture.as_mut().unwrap();
            let root = capture.tree.root_ref();
            let material = capture.tree.insert(
                root,
                InstanceBuilder::new("MaterialVariant")
                    .with_name("AuthorizedMaterial")
                    .with_property("Archivable", true)
                    .with_property("MetalnessMapContent", value),
            );
            capture.manifest.inventory =
                FixtureInstance::inventory(&capture.tree, capture.tree.root());
            capture.manifest.classes.insert("MaterialVariant".into());
            capture.manifest.target_paths.insert(
                "MaterialVariant".into(),
                vec![("MaterialVariant".into(), "AuthorizedMaterial".into())],
            );
            capture.manifest.empty_contents = vec![EmptyContentObservation {
                target_id: 8,
                property: "MetalnessMapContent".into(),
                source_type: "None".into(),
            }];
            let mut native_bytes = Vec::new();
            rbx_binary::to_writer(
                &mut native_bytes,
                &capture.tree,
                capture.tree.root().children(),
            )
            .unwrap();
            assert_eq!(
                validate_selected_native(&native_bytes, &capture.manifest).is_ok(),
                expected,
                "Native Content must preserve its source discriminator"
            );
            let classes: Vec<_> = capture.manifest.classes.iter().cloned().collect();
            let mut database = ReflectionDatabase::new();
            for class in &classes {
                database
                    .classes
                    .insert(class.as_str(), rbx_reflection::ClassDescriptor::new(class));
            }
            let before = serde_json::to_value(&database).unwrap();
            let result = info.apply_selected_defaults(&mut database);
            assert_eq!(result.is_ok(), expected);
            if expected {
                assert_eq!(
                    database.classes["MaterialVariant"].default_properties["MetalnessMapContent"],
                    Content::none().into()
                );
                let capture = info.selected_capture.as_ref().unwrap();
                assert_eq!(
                    capture
                        .manifest
                        .empty_content_defaults(&capture.tree)
                        .unwrap(),
                    HashSet::from([(material, "MetalnessMapContent".into())])
                );
            } else {
                assert_eq!(serde_json::to_value(&database).unwrap(), before);
            }
        }
    }

    #[test]
    fn rejected_selected_handoff_never_partially_mutates_defaults() {
        let mut info = selected_test_capture();
        let mut database = ReflectionDatabase::new();
        // StringValue sorts after the other targets. A missing descriptor must not leave
        // the earlier targets promoted or populated.
        for name in ["Model", "Part", "ParticleEmitter"] {
            database
                .classes
                .insert(name, rbx_reflection::ClassDescriptor::new(name));
        }
        info.metadata.initialize_default_capture(&mut database);
        let before = serde_json::to_value(&database).unwrap();
        assert!(info.apply_selected_defaults(&mut database).is_err());
        assert_eq!(serde_json::to_value(&database).unwrap(), before);
        database.classes.insert(
            "StringValue",
            rbx_reflection::ClassDescriptor::new("StringValue"),
        );
        info.metadata.initialize_default_capture(&mut database);
        let before = serde_json::to_value(&database).unwrap();
        let capture = info.selected_capture.as_mut().unwrap();
        let target = capture
            .manifest
            .capture_instances(&capture.tree)
            .unwrap()
            .into_iter()
            .find(|instance| instance.class == "StringValue")
            .unwrap()
            .referent();
        let instance = capture.tree.get_by_ref_mut(target).unwrap();
        let properties = std::mem::take(&mut instance.properties);
        // Fixture-only and nonportable values cannot populate a selected identity.
        instance
            .properties
            .insert("Name".into(), "AuthoredName".into());
        instance
            .properties
            .insert("HistoryId".into(), rbx_types::UniqueId::nil().into());
        instance
            .properties
            .insert("Target".into(), Ref::none().into());
        instance
            .properties
            .insert("Content".into(), rbx_types::Content::none().into());
        assert!(info
            .apply_selected_defaults(&mut database)
            .unwrap_err()
            .to_string()
            .contains("missing populated class defaults"));
        assert_eq!(serde_json::to_value(&database).unwrap(), before);
        let capture = info.selected_capture.as_mut().unwrap();
        capture.tree.get_by_ref_mut(target).unwrap().properties = properties;
        capture
            .manifest
            .target_paths
            .get_mut("StringValue")
            .unwrap()[0]
            .1 = "Missing".into();
        assert!(info
            .apply_selected_defaults(&mut database)
            .unwrap_err()
            .to_string()
            .contains("target path is missing"));
        assert_eq!(serde_json::to_value(&database).unwrap(), before);
        info.selected_capture = None;
        assert!(info
            .apply_selected_defaults(&mut database)
            .unwrap_err()
            .to_string()
            .contains("fresh accepted selected capture"));
        assert_eq!(serde_json::to_value(&database).unwrap(), before);
    }

    #[test]
    fn incidental_population_cannot_satisfy_an_authorized_target() {
        let session = FixtureSession::new();
        let target = "<Item class=\"StringValue\"><Properties><string name=\"Name\">Authorized</string></Properties></Item>";
        let original = String::from_utf8(native_xml(&session, false))
            .unwrap()
            .replace("</roblox>", &format!("{target}</roblox>"));
        let dump = dump_with_names(&["ReplicatedStorage", "StringValue"]);
        let mut manifest = FixtureManifest::from_original(original.as_bytes(), &dump).unwrap();
        manifest.classes = HashSet::from([String::from("StringValue")]);
        manifest.target_paths.insert(
            "StringValue".into(),
            vec![("StringValue".into(), "Authorized".into())],
        );
        let saved = String::from_utf8(native_xml(&session, true))
            .unwrap()
            .replace("</roblox>", &format!("{target}</roblox>"));
        let error =
            validate_native_save(original.as_bytes(), saved.as_bytes(), &manifest, &session)
                .unwrap_err();
        assert!(error
            .to_string()
            .contains("missing populated class defaults"));
        let populated_target = target.replace(
            "</Properties>",
            "<bool name=\"Archivable\">true</bool></Properties>",
        );
        let accepted = saved.replace(target, &populated_target);
        assert!(validate_native_save(
            original.as_bytes(),
            accepted.as_bytes(),
            &manifest,
            &session
        )
        .unwrap());
    }

    #[test]
    fn native_bytes_are_published_exactly_to_new_output() {
        let directory = tempdir().unwrap();
        let output = directory.path().join("defaults.rbxlx");
        ensure_output_absent(&output).unwrap();
        let saved = native_xml(&FixtureSession::new(), true);
        publish_native_save(&saved, &output).unwrap();
        assert_eq!(fs::read(&output).unwrap(), saved);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn native_publication_preserves_output_created_after_preflight() {
        for is_directory in [false, true] {
            let directory = tempdir().unwrap();
            let output = directory.path().join("defaults.rbxlx");
            ensure_output_absent(&output).unwrap();
            if is_directory {
                fs::create_dir(&output).unwrap();
            } else {
                fs::write(&output, b"unrelated place").unwrap();
            }
            let error = DefaultsPlaceSubcommand {
                api_dump: directory.path().join("missing.json"),
                studio_plugins_dir: None,
                construction_pilot: false,
                output: output.clone(),
            }
            .run()
            .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert!(publish_native_save(b"saved place", &output).is_err());
            if is_directory {
                assert!(output.is_dir());
            } else {
                assert_eq!(fs::read(&output).unwrap(), b"unrelated place");
            }
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_publication_refuses_and_preserves_existing_or_racing_output_symlinks() {
        for dangling in [false, true] {
            let directory = tempdir().unwrap();
            let output = directory.path().join("defaults.rbxlx");
            let target = directory.path().join("target.rbxlx");
            if !dangling {
                fs::write(&target, b"unrelated target").unwrap();
            }
            ensure_output_absent(&output).unwrap();
            std::os::unix::fs::symlink(&target, &output).unwrap();
            let error = DefaultsPlaceSubcommand {
                api_dump: directory.path().join("missing.json"),
                studio_plugins_dir: None,
                construction_pilot: false,
                output: output.clone(),
            }
            .run()
            .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert!(publish_native_save(b"saved place", &output).is_err());
            assert_eq!(fs::read_link(&output).unwrap(), target);
            if dangling {
                assert!(fs::symlink_metadata(&target).is_err());
            } else {
                assert_eq!(fs::read(&target).unwrap(), b"unrelated target");
            }
            assert_eq!(
                fs::read_dir(directory.path()).unwrap().count(),
                if dangling { 1 } else { 2 },
            );
        }
    }

    fn response(session: &FixtureSession) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "stage": "metadata",
            "serialization": {"available": true, "callable": true,
                "requirements": ["PluginOrOpenCloud"], "canYield": true},
            "classes": [record("Part", true, true, false)],
            "unavailable": [],
            "fixture": session.fixture,
            "session": session.nonce,
            "version": [1, 2, 3, 4],
        }))
        .unwrap()
    }

    #[test]
    fn response_requires_this_nonce_fixture_and_post_route() {
        let session = FixtureSession::new();
        let other = FixtureSession::new();
        assert_ne!(session.nonce, other.nonce);
        assert_ne!(session.fixture, other.fixture);
        let body = response(&session);
        assert_eq!(
            validate_response("POST", RESPONSE_ROUTE, &body, &session)
                .unwrap()
                .version,
            [1, 2, 3, 4],
        );
        assert!(validate_response("GET", RESPONSE_ROUTE, &body, &session).is_err());
        assert!(validate_response("POST", "/", &body, &session).is_err());
        assert!(validate_response("POST", RESPONSE_ROUTE, &body, &other).is_err());
        let wrong_fixture = FixtureSession {
            nonce: session.nonce.clone(),
            fixture: other.fixture,
        };
        assert!(validate_response("POST", RESPONSE_ROUTE, &body, &wrong_fixture).is_err());
        assert!(validate_response("POST", RESPONSE_ROUTE, b"{}", &session).is_err());
        assert!(
            validate_response("POST", RESPONSE_ROUTE, &vec![b' '; MAX_BODY + 1], &session).is_err()
        );
    }

    fn metadata_response(classes: serde_json::Value) -> anyhow::Result<ClassMetadata> {
        classified_response(classes, serde_json::json!([]))
    }

    fn classified_response(
        classes: serde_json::Value,
        unavailable: serde_json::Value,
    ) -> anyhow::Result<ClassMetadata> {
        let session = FixtureSession::new();
        let mut body: serde_json::Value = serde_json::from_slice(&response(&session)).unwrap();
        body["classes"] = classes;
        body["unavailable"] = unavailable;
        validate_response(
            "POST",
            RESPONSE_ROUTE,
            &serde_json::to_vec(&body).unwrap(),
            &session,
        )
    }

    fn record(
        name: &str,
        serialized: bool,
        constructible: bool,
        service: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "name": name, "serialized": serialized,
            "constructible": constructible, "newRequirements": [],
            "service": service, "serviceRequirements": [],
        })
    }

    fn dump_with_names(names: &[&str]) -> Dump {
        serde_json::from_value(serde_json::json!({
            "Classes": names.iter().map(|name| serde_json::json!({
                "Name": name, "Superclass": "Instance", "Members": [],
            })).collect::<Vec<_>>(),
            "Enums": [],
        }))
        .unwrap()
    }

    #[test]
    fn metadata_records_require_unique_bounded_names_count_and_strict_fields() {
        let valid = record("Part", true, true, false);
        assert!(metadata_response(serde_json::json!([valid.clone()])).is_ok());
        assert!(metadata_response(serde_json::json!([])).is_err());
        assert!(metadata_response(serde_json::json!([valid.clone(), valid.clone()])).is_err());
        for name in [
            "".to_owned(),
            "A".repeat(MAX_CLASS_NAME + 1),
            "1Part".into(),
            "Part<".into(),
            "Pärt".into(),
        ] {
            assert!(
                metadata_response(serde_json::json!([record(&name, true, true, false)])).is_err()
            );
        }
        let boundary: Vec<_> = (0..MAX_CLASSES)
            .map(|index| record(&format!("Class{index}"), true, true, false))
            .collect();
        assert!(metadata_response(serde_json::json!(boundary)).is_ok());
        let mut excessive = boundary;
        excessive.push(record("OneTooMany", true, true, false));
        assert!(metadata_response(serde_json::json!(excessive)).is_err());
        assert!(metadata_response(serde_json::json!([record(
            &"A".repeat(MAX_CLASS_NAME),
            true,
            true,
            false
        )]))
        .is_ok());
        for field in [
            "name",
            "constructible",
            "newRequirements",
            "service",
            "serviceRequirements",
        ] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(metadata_response(serde_json::json!([missing])).is_err());
            let mut wrong_type = valid.clone();
            wrong_type[field] = serde_json::Value::Null;
            assert!(metadata_response(serde_json::json!([wrong_type])).is_err());
        }
        for value in [
            serde_json::json!(0),
            serde_json::json!("true"),
            serde_json::json!([]),
        ] {
            let mut malformed = valid.clone();
            malformed["serialized"] = value;
            assert!(metadata_response(serde_json::json!([malformed])).is_err());
        }
        let mut absent = valid.clone();
        absent.as_object_mut().unwrap().remove("serialized");
        let absent = metadata_response(serde_json::json!([absent])).unwrap();
        assert_eq!(absent.classes["Part"].serialized, None);
        assert!(!absent.eligible("Part"));
        let denied =
            metadata_response(serde_json::json!([record("Part", false, true, false)])).unwrap();
        assert_eq!(denied.classes["Part"].serialized, Some(false));
        assert!(!denied.eligible("Part"));
        assert!(absent.validate_agreement(&denied).is_err());
        let mut unknown = valid;
        unknown["properties"] = serde_json::json!({});
        assert!(metadata_response(serde_json::json!([unknown])).is_err());
    }

    #[test]
    fn permit_requirements_are_strict_arrays_of_unique_bounded_names() {
        for field in ["newRequirements", "serviceRequirements"] {
            let mut class = record("Part", true, true, true);
            for invalid in [
                serde_json::json!({}),
                serde_json::json!([1]),
                serde_json::json!(["Basic", "Basic"]),
                serde_json::json!([""]),
                serde_json::json!(["1Basic"]),
                serde_json::json!(["Basic<"]),
                serde_json::json!(["Bäsic"]),
                serde_json::json!(["A".repeat(MAX_CAPABILITY_NAME + 1)]),
                serde_json::json!((0..=MAX_CAPABILITIES)
                    .map(|index| format!("Capability{index}"))
                    .collect::<Vec<_>>()),
            ] {
                class[field] = invalid;
                assert!(metadata_response(serde_json::json!([class])).is_err());
            }
            class[field] = serde_json::json!(["Basic"]);
            class[if field == "newRequirements" {
                "constructible"
            } else {
                "service"
            }] = serde_json::json!(false);
            assert!(metadata_response(serde_json::json!([class])).is_err());
        }
    }

    #[test]
    fn only_present_empty_or_explicitly_public_permits_are_eligible() {
        assert!(
            !metadata_response(serde_json::json!([record("Part", true, false, false)]))
                .unwrap()
                .eligible("Part")
        );
        for (constructor, service, field) in [
            (true, false, "newRequirements"),
            (false, true, "serviceRequirements"),
        ] {
            let mut class = record("Part", true, constructor, service);
            for permitted in [
                serde_json::json!([]),
                serde_json::json!(["CreateInstances", "Basic", "Physics"]),
            ] {
                class[field] = permitted;
                assert!(metadata_response(serde_json::json!([class]))
                    .unwrap()
                    .eligible("Part"));
            }
            for restricted in [
                "Plugin",
                "LocalUser",
                "WritePlayer",
                "RobloxScript",
                "RobloxEngine",
                "Unassigned",
                "InternalTest",
                "PluginOrOpenCloud",
                "Assistant",
                "RemoteCommand",
                "UnknownFutureCapability",
            ] {
                class[field] = serde_json::json!(["Basic", restricted]);
                assert!(!metadata_response(serde_json::json!([class]))
                    .unwrap()
                    .eligible("Part"));
            }
        }
        // An independently public route suffices even when the other route is restricted.
        let mut class = record("Part", true, true, true);
        class["newRequirements"] = serde_json::json!(["Plugin"]);
        assert!(metadata_response(serde_json::json!([class]))
            .unwrap()
            .eligible("Part"));
    }

    #[test]
    fn supplied_dump_must_match_fresh_bytes_not_just_class_names() {
        let fresh = br#"{
            "Classes": [{"Name": "Part", "Superclass": "Instance", "Members": [{
                "MemberType": "Property", "Name": "Archivable",
                "ValueType": {"Name": "bool", "Category": "Primitive"},
                "Serialization": {"CanSave": true, "CanLoad": true},
                "Security": {"Read": "None", "Write": "None"}
            }]}],
            "Enums": [{"Name": "Axis", "Items": [{"Name": "X", "Value": 0}]}]
        }"#;
        let dump = validate_dump_agreement(fresh, fresh).unwrap();
        let metadata =
            metadata_response(serde_json::json!([record("Part", true, true, false)])).unwrap();
        metadata.validate_coverage(&dump).unwrap();
        for (from, to) in [
            ("Instance", "LuaSourceContainer"),
            ("Archivable", "Source"),
            ("\"Value\": 0", "\"Value\": 1"),
            ("\"CanSave\": true", "\"CanSave\": false"),
            ("\"Classes\"", " \"Classes\""),
        ] {
            let supplied = std::str::from_utf8(fresh).unwrap().replace(from, to);
            let altered: Dump = serde_json::from_str(&supplied).unwrap();
            metadata.validate_coverage(&altered).unwrap();
            assert!(validate_dump_agreement(supplied.as_bytes(), fresh).is_err());
        }
    }

    #[test]
    fn metadata_requires_exact_api_coverage_and_second_stage_agreement() {
        let part = record("Part", true, true, false);
        let workspace = record("Workspace", true, false, true);
        let metadata = metadata_response(serde_json::json!([part, workspace])).unwrap();
        metadata
            .validate_coverage(&dump_with_names(&["Part", "Workspace"]))
            .unwrap();
        for names in [
            vec!["Part"],
            vec!["Part", "Workspace", "Camera"],
            vec!["Part", "Camera"],
            vec!["Part", "Workspace", "Workspace"],
        ] {
            assert!(metadata
                .validate_coverage(&dump_with_names(&names))
                .is_err());
        }
        let mut observed = metadata_response(serde_json::json!([workspace, part])).unwrap();
        metadata.validate_agreement(&observed).unwrap();
        observed.version[3] += 1;
        assert!(metadata
            .validate_agreement(&observed)
            .unwrap_err()
            .to_string()
            .contains("version"));
        observed.version = metadata.version;
        observed.classes.get_mut("Part").unwrap().new_requirements = vec!["Basic".into()];
        assert!(metadata.validate_agreement(&observed).is_err());
        observed
            .classes
            .get_mut("Part")
            .unwrap()
            .new_requirements
            .clear();
        observed
            .classes
            .get_mut("Workspace")
            .unwrap()
            .service_requirements = vec!["Plugin".into()];
        assert!(metadata.validate_agreement(&observed).is_err());
        observed
            .classes
            .get_mut("Workspace")
            .unwrap()
            .service_requirements
            .clear();
        observed.classes.get_mut("Part").unwrap().constructible = false;
        assert!(metadata
            .validate_agreement(&observed)
            .unwrap_err()
            .to_string()
            .contains("metadata"));
        observed.classes.remove("Workspace");
        assert!(metadata.validate_agreement(&observed).is_err());

        // Missing public metadata is an explicit classification, not nonserialization.
        let classified = classified_response(
            serde_json::json!([part, workspace]),
            serde_json::json!(["AuroraScript"]),
        )
        .unwrap();
        let complete_dump = dump_with_names(&["Part", "Workspace", "AuroraScript"]);
        classified.validate_coverage(&complete_dump).unwrap();
        assert!(!classified.eligible("AuroraScript"));
        assert!(metadata.validate_coverage(&complete_dump).is_err());
        assert!(classified
            .validate_coverage(&dump_with_names(&["Part", "Workspace"]))
            .is_err());
        assert!(metadata.validate_agreement(&classified).is_err());
        let now_available = metadata_response(serde_json::json!([
            part,
            workspace,
            record("AuroraScript", true, true, false),
        ]))
        .unwrap();
        now_available.validate_coverage(&complete_dump).unwrap();
        assert!(classified.validate_agreement(&now_available).is_err());
        for unavailable in [
            serde_json::json!(["Part"]),
            serde_json::json!(["AuroraScript", "AuroraScript"]),
            serde_json::json!(["Bad<Name"]),
            serde_json::json!([false]),
            serde_json::json!({}),
        ] {
            assert!(classified_response(serde_json::json!([part]), unavailable).is_err());
        }
        let unavailable_only =
            classified_response(serde_json::json!([]), serde_json::json!(["AuroraScript"]))
                .unwrap();
        unavailable_only
            .validate_coverage(&dump_with_names(&["AuroraScript"]))
            .unwrap();
        let mut database = ReflectionDatabase::new();
        for name in ["Part", "Workspace", "AuroraScript"] {
            database
                .classes
                .insert(name, rbx_reflection::ClassDescriptor::new(name));
        }
        classified.initialize_default_capture(&mut database);
        assert_eq!(
            database.classes["AuroraScript"].default_capture,
            DefaultCaptureStatus::MetadataUnavailable
        );
        assert_eq!(
            database.classes["Part"].default_capture,
            DefaultCaptureStatus::Withheld
        );
        assert_eq!(
            database.classes["Workspace"].default_capture,
            DefaultCaptureStatus::Withheld
        );
    }

    #[test]
    fn metadata_probe_authors_only_storage_and_the_nonce_marker() {
        let session = FixtureSession::new();
        let tree = rbx_xml::from_reader_default(metadata_probe_xml(&session).as_bytes()).unwrap();
        assert_eq!(tree.root().children().len(), 1);
        let storage = tree.get_by_ref(tree.root().children()[0]).unwrap();
        assert_eq!(storage.class, "ReplicatedStorage");
        assert!(storage.properties.is_empty());
        assert_eq!(storage.children().len(), 1);
        let marker = tree.get_by_ref(storage.children()[0]).unwrap();
        assert!(is_session_marker(marker));
        assert_eq!(marker.properties.len(), 1);
        assert_eq!(
            marker.properties.get(&"Value".into()),
            Some(&Variant::String(session.nonce))
        );
        assert!(marker.children().is_empty());
    }

    #[test]
    fn generated_fixture_uses_serialized_eligible_classes_and_exact_nested_roles() {
        let records = serde_json::json!([
            record("ReplicatedStorage", true, false, true),
            record("StringValue", true, true, false),
            record("AccountService", false, false, true),
            record("AnimationClip", true, false, false),
            record("Part", true, true, false),
            record("ParticleEmitter", true, true, false),
            record("Camera", true, true, false),
            record("Workspace", true, false, true),
            record("Terrain", true, false, false),
            record("StarterPlayer", true, false, true),
            record("StarterPlayerScripts", true, false, false),
            record("StarterCharacterScripts", true, false, false),
            record("MeshPart", true, true, false),
            record("BaseWrap", true, false, false),
            record("WrapLayer", true, true, false),
            record("WrapTarget", false, true, false),
            record("WrapDeformer", true, false, false),
            record("Humanoid", true, true, false),
            record("Animator", true, true, false),
            record("Attachment", true, true, false),
            record("Bone", false, true, false),
            record("VoiceSource", true, true, false),
            record("PackageLink", true, true, false),
            record("Studio", true, false, true),
        ]);
        let mut metadata = metadata_response(records).unwrap();
        let restricted = metadata.classes.get_mut("AccountService").unwrap();
        restricted.serialized = Some(true);
        restricted.service_requirements = vec!["RobloxScript".into()];
        let restricted = metadata.classes.get_mut("WrapDeformer").unwrap();
        restricted.constructible = true;
        restricted.new_requirements = vec!["UnknownFutureCapability".into()];
        metadata.unavailable.insert("MissingMetadataClass".into());
        let names: Vec<_> = metadata
            .classes
            .keys()
            .chain(metadata.unavailable.iter())
            .map(String::as_str)
            .collect();
        let dump = dump_with_names(&names);
        metadata.validate_coverage(&dump).unwrap();
        let directory = tempdir().unwrap();
        let session = FixtureSession::new();
        let path = directory.path().join(&session.fixture);
        generate_place_with_all_classes(&path, &dump, &session, &metadata).unwrap();
        let tree = rbx_xml::from_reader_default(fs::read(&path).unwrap().as_slice()).unwrap();
        let authored: BTreeMap<_, _> = tree
            .descendants()
            .filter(|instance| !is_session_marker(instance) && instance.class != "DataModel")
            .map(|instance| {
                (
                    instance.class.to_string(),
                    tree.get_by_ref(instance.parent())
                        .unwrap()
                        .class
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(
            authored,
            BTreeMap::from(
                [
                    ("Animator", "Humanoid"),
                    ("Attachment", "Part"),
                    ("Camera", "DataModel"),
                    ("Humanoid", "DataModel"),
                    ("MeshPart", "DataModel"),
                    ("Part", "DataModel"),
                    ("ParticleEmitter", "DataModel"),
                    ("ReplicatedStorage", "DataModel"),
                    ("StarterCharacterScripts", "StarterPlayer"),
                    ("StarterPlayer", "DataModel"),
                    ("StarterPlayerScripts", "StarterPlayer"),
                    ("StringValue", "DataModel"),
                    ("Terrain", "Workspace"),
                    ("Workspace", "DataModel"),
                    ("WrapLayer", "MeshPart"),
                ]
                .map(|(class, parent)| (class.to_owned(), parent.to_owned()))
            )
        );
        // Even special service roles must serialize; no child can fall back to API tags.
        let mut changed = metadata;
        changed.classes.get_mut("Terrain").unwrap().serialized = Some(false);
        changed
            .classes
            .get_mut("StarterCharacterScripts")
            .unwrap()
            .serialized = Some(false);
        changed.classes.remove("Attachment");
        generate_place_with_all_classes(&path, &dump, &session, &changed).unwrap();
        let xml = fs::read_to_string(&path).unwrap();
        assert!(!xml.contains("class=\"Terrain\""));
        assert!(!xml.contains("class=\"StarterCharacterScripts\""));
        assert!(!xml.contains("class=\"Attachment\""));
        // Parent-provided roles remain special only under publicly eligible parents.
        changed
            .classes
            .get_mut("StarterPlayer")
            .unwrap()
            .service_requirements = vec!["Plugin".into()];
        generate_place_with_all_classes(&path, &dump, &session, &changed).unwrap();
        let xml = fs::read_to_string(&path).unwrap();
        assert!(!xml.contains("class=\"StarterPlayer\""));
        assert!(!xml.contains("class=\"StarterPlayerScripts\""));
        changed.classes.get_mut("StringValue").unwrap().serialized = Some(false);
        assert!(generate_place_with_all_classes(&path, &dump, &session, &changed).is_err());
    }

    #[test]
    fn parent_provided_roles_cannot_bypass_present_restricted_or_unknown_permits() {
        for (parent_name, child_name) in [
            ("Workspace", "Terrain"),
            ("StarterPlayer", "StarterPlayerScripts"),
            ("StarterPlayer", "StarterCharacterScripts"),
        ] {
            for (constructor, service, field, capability) in [
                (true, false, "newRequirements", "Plugin"),
                (
                    false,
                    true,
                    "serviceRequirements",
                    "UnknownFutureCapability",
                ),
            ] {
                let mut child = record(child_name, true, constructor, service);
                child[field] = serde_json::json!([capability]);
                let metadata = metadata_response(serde_json::json!([
                    record(parent_name, true, false, true),
                    child,
                ]))
                .unwrap();
                let mut parent = Instance::new(parent_name);
                metadata.add_eligible_child(&mut parent, child_name);
                assert!(parent.children.is_empty());

                // An independently public ordinary route still suffices.
                child[if constructor {
                    "service"
                } else {
                    "constructible"
                }] = serde_json::json!(true);
                let metadata = metadata_response(serde_json::json!([
                    record(parent_name, true, false, true),
                    child,
                ]))
                .unwrap();
                metadata.add_eligible_child(&mut parent, child_name);
                assert_eq!(parent.children.len(), 1);
                assert_eq!(parent.children[0].class_name, child_name);
            }
        }
    }

    #[test]
    fn plugins_use_independent_loopback_endpoints_and_only_clean_up_owned_files() {
        let directory = tempdir().unwrap();
        let existing = directory.path().join("RbxDomDefaultsPlacePlugin.lua");
        fs::write(&existing, "unrelated existing plugin").unwrap();
        let first_session = FixtureSession::new();
        let first = PluginInjector::start(directory.path(), &first_session, &["Part"]).unwrap();
        let second =
            PluginInjector::start(directory.path(), &FixtureSession::new(), &["Part"]).unwrap();
        let first_address = first.listener.local_addr().unwrap();
        let second_address = second.listener.local_addr().unwrap();
        assert!(first_address.ip().is_loopback());
        assert!(second_address.ip().is_loopback());
        assert_ne!(first_address, second_address);
        let first_path = first._plugin.path().to_owned();
        let second_path = second._plugin.path().to_owned();
        assert_ne!(first_path, second_path);
        assert_eq!(first_path.extension().unwrap(), "lua");
        assert_eq!(
            fs::read_to_string(&first_path).unwrap(),
            plugin_source(
                &format!("http://{first_address}{RESPONSE_ROUTE}"),
                &first_session,
                &["Part"],
            )
            .unwrap(),
        );
        drop(first);
        assert!(!first_path.exists());
        assert!(second_path.exists());
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "unrelated existing plugin"
        );
        drop(second);
        assert!(!second_path.exists());
        assert!(existing.exists());
    }

    #[test]
    fn source_configuration_cannot_escape_luau_literals() {
        let session = FixtureSession {
            nonce: "\"\n\\\0é".into(),
            fixture: "fixture".into(),
        };
        let source = plugin_source("endpoint", &session, &["Part"]).unwrap();
        assert!(source.contains("local SESSION = \"\\034\\010\\092\\000\\195\\169\"\n"));
        assert!(source.contains("local EXPECTED_NAMES = {\"\\080\\097\\114\\116\"}\n"));
        assert!(source.contains("local SERIALIZATION_CONTRACT = nil\n"));
        let contract = read_serialization_contract(&serialization_dump()).unwrap();
        let plan = [ConstructionRequest {
            class: "Part",
            operation: ConstructionOperation::New,
            name: "Part",
            parent: 0,
        }];
        let selected = plugin_source_for(
            "endpoint",
            &session,
            &["Part"],
            Some(&plan),
            Some(&contract),
            None,
        )
        .unwrap();
        let escaped = |value: &str| {
            format!(
                "\"{}\"",
                value
                    .bytes()
                    .map(|byte| format!("\\{byte:03}"))
                    .collect::<String>()
            )
        };
        let proof_line =
            format!(
            "local SERIALIZATION_CONTRACT = {{owner={},method={},input={},output={},yields=true}}",
            escaped("SerializationService"), escaped("SerializeInstancesAsync"),
            escaped("Instances"), escaped("buffer"),
        );
        assert_eq!(
            selected
                .lines()
                .filter(|line| line.starts_with("local SERIALIZATION_CONTRACT = "))
                .collect::<Vec<_>>(),
            [proof_line.as_str()]
        );
        assert!(
            plugin_source_for("endpoint", &session, &["Part"], Some(&plan), None, None).is_err()
        );
        assert!(
            plugin_source_for("endpoint", &session, &["Part"], None, Some(&contract), None)
                .is_err()
        );
        let directory = tempdir().unwrap();
        assert!(PluginInjector::start_with_plan(
            directory.path(),
            &session,
            &["Part"],
            Some(&plan),
            None,
            None,
        )
        .is_err());
        assert!(PluginInjector::start_with_plan(
            directory.path(),
            &session,
            &["Part"],
            None,
            Some(&contract),
            None,
        )
        .is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        for names in [
            vec![],
            vec!["Part", "Part"],
            vec!["Bad<Name"],
            vec!["Part"; MAX_CLASSES + 1],
        ] {
            assert!(validate_expected_names(&names).is_err());
        }
        assert!(validate_expected_names(&["Part", "AuroraScript"]).is_ok());
    }

    #[test]
    fn native_transport_authenticates_the_session_and_preserves_raw_bytes() {
        let session = FixtureSession::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let body = b"\0\xffnative\r\nbytes";
        for variant in ["valid", "wrong-session", "duplicate-session"] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            write!(client,
                "POST {NATIVE_ROUTE} HTTP/1.1\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nX-Rbx-Dom-Session: {}\r\nX-Rbx-Dom-Fixture: {}\r\nX-Rbx-Dom-Stage: selected-native\r\n{}\r\n",
                body.len(), if variant == "wrong-session" { "other" } else { &session.nonce },
                session.fixture, if variant == "duplicate-session" {
                    "x-rbx-dom-session: other\r\n"
                } else { "" },
            ).unwrap();
            client.write_all(body).unwrap();
            let result = read_plugin_request(
                &mut server,
                Instant::now() + REQUEST_TIMEOUT,
                NATIVE_ROUTE,
                MAX_NATIVE_SAVE_BYTES as usize,
                |headers, received| {
                    validate_native_headers(headers, &session)?;
                    Ok((received, Vec::new()))
                },
            );
            if variant == "valid" {
                assert_eq!(result.unwrap(), body);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn http_body_is_size_and_time_bounded() {
        let session = FixtureSession::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let body = response(&session);
        write!(
            client,
            "POST {RESPONSE_ROUTE} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        client.write_all(&body).unwrap();
        assert_eq!(
            read_plugin_response(&mut server, &session, Instant::now() + REQUEST_TIMEOUT)
                .unwrap()
                .version,
            [1, 2, 3, 4],
        );

        for length in [MAX_BODY + 1, body.len()] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            write!(
                client,
                "POST {RESPONSE_ROUTE} HTTP/1.1\r\nContent-Length: {length}\r\n\r\n"
            )
            .unwrap();
            // The second request declares a valid length but never sends its body.
            assert!(read_plugin_response(
                &mut server,
                &session,
                Instant::now() + Duration::from_millis(20),
            )
            .is_err());
        }
    }

    #[test]
    fn cancelled_http_wait_unwinds_owned_plugin_and_fixture() {
        let plugins = tempdir().unwrap();
        let session = FixtureSession::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let cancellation = Cancellation(std::sync::atomic::AtomicBool::new(false));
        let fixture = tempdir().unwrap();
        let fixture_path = fixture.path().to_owned();
        let plugin = PluginInjector::start(plugins.path(), &session, &["Part"]).unwrap();
        let plugin_path = plugin._plugin.path().to_owned();
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(20));
                cancellation
                    .0
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            });
            (|| -> anyhow::Result<()> {
                let _fixture = fixture;
                let _plugin = plugin;
                read_before(
                    &mut server,
                    &mut [0],
                    Instant::now() + Duration::from_secs(5),
                    &cancellation,
                )?;
                Ok(())
            })()
        });
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(!plugin_path.exists());
        assert!(!fixture_path.exists());
    }

    fn native_xml(session: &FixtureSession, populated: bool) -> Vec<u8> {
        let properties = if populated {
            "<bool name=\"Archivable\">true</bool>"
        } else {
            ""
        };
        format!(
            "<roblox version=\"4\">\
             <Item class=\"ReplicatedStorage\" referent=\"storage\"><Properties>{properties}</Properties>\
             <Item class=\"StringValue\" referent=\"marker\"><Properties>\
             <string name=\"Name\">{SESSION_MARKER_NAME}</string>\
             <string name=\"Value\">{}</string></Properties></Item></Item>\
             <Item class=\"StringValue\" referent=\"defaults\"><Properties>{properties}</Properties>\
             </Item></roblox>",
            session.nonce,
        ).into_bytes()
    }

    fn generated_fixture(
        session: &FixtureSession,
        classes: &[(&str, &str)],
    ) -> (Vec<u8>, FixtureManifest) {
        let directory = tempdir().unwrap();
        let path = directory.path().join(&session.fixture);
        let classes: Vec<_> = classes
            .iter()
            .map(|(name, superclass)| {
                serde_json::json!({ "Name": name, "Superclass": superclass, "Members": [] })
            })
            .collect();
        let dump = serde_json::from_value(serde_json::json!({
            "Classes": classes,
            "Enums": [],
        }))
        .unwrap();
        // Preserve the original inventory test fixtures. Eligibility itself is tested
        // separately against explicit metadata, including absent nested records.
        let names = classes
            .iter()
            .filter_map(|class| class["Name"].as_str())
            .chain([
                "ReplicatedStorage",
                "StringValue",
                "Terrain",
                "StarterPlayerScripts",
                "StarterCharacterScripts",
                "Attachment",
                "Bone",
                "Animator",
                "WrapLayer",
                "WrapTarget",
                "WrapDeformer",
            ]);
        let metadata = ClassMetadata {
            version: [1, 2, 3, 4],
            serialization: SerializationRecord {
                available: false,
                callable: false,
                requirements: Vec::new(),
                can_yield: Some(false),
            },
            unavailable: BTreeSet::new(),
            classes: names
                .map(|name| {
                    (
                        name.to_owned(),
                        ClassRecord {
                            name: name.to_owned(),
                            serialized: Some(true),
                            constructible: true,
                            new_requirements: Vec::new(),
                            service: false,
                            service_requirements: Vec::new(),
                        },
                    )
                })
                .collect(),
        };
        generate_place_with_all_classes(&path, &dump, session, &metadata).unwrap();
        let original = fs::read(&path).unwrap();
        let manifest = FixtureManifest::from_original(&original, &dump).unwrap();
        (original, manifest)
    }

    fn populate(original: &[u8]) -> String {
        std::str::from_utf8(original).unwrap().replace(
            "</Properties>",
            "<bool name=\"Archivable\">true</bool></Properties>",
        )
    }

    #[test]
    fn native_save_requires_changed_valid_xml_intact_marker_and_populated_defaults() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[
                ("ReplicatedStorage", "Instance"),
                ("StringValue", "Instance"),
            ],
        );
        assert!(!validate_native_save(&original, &original, &manifest, &session).unwrap());
        assert!(validate_native_save(&original, b"<roblox>", &manifest, &session).is_err());
        assert!(
            validate_native_save(&original, &native_xml(&session, false), &manifest, &session)
                .is_err()
        );
        assert!(validate_native_save(
            &original,
            &native_xml(&FixtureSession::new(), true),
            &manifest,
            &session
        )
        .is_err());
        assert!(
            validate_native_save(&original, &native_xml(&session, true), &manifest, &session)
                .unwrap()
        );
    }

    #[test]
    fn native_save_rejects_extra_folder_or_script_even_when_already_expected_classes() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[
                ("ReplicatedStorage", "Instance"),
                ("Folder", "Instance"),
                ("Script", "LuaSourceContainer"),
            ],
        );
        let saved = populate(&original);
        assert!(validate_native_save(&original, saved.as_bytes(), &manifest, &session).unwrap());
        for class in ["Folder", "Script"] {
            let extra = saved.replace(
                "</roblox>",
                &format!(
                    "<Item class=\"{class}\" referent=\"extra\"><Properties>\
                     <bool name=\"Archivable\">true</bool></Properties></Item></roblox>",
                ),
            );
            let error =
                validate_native_save(&original, extra.as_bytes(), &manifest, &session).unwrap_err();
            assert!(error.to_string().contains("fixture inventory"));
        }
    }

    #[test]
    fn native_save_rejects_removed_renamed_reparented_or_reclassified_owned_instances() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[("ReplicatedStorage", "Instance"), ("Part", "Instance")],
        );
        // The generator gives restricted children their own explicit names too.
        let saved = populate(&original);
        assert!(saved.contains("<string name=\"Name\">Attachment</string>"));
        let attachment_start = saved.find("<Item class=\"Attachment\"").unwrap();
        let attachment_end =
            attachment_start + saved[attachment_start..].find("</Item>").unwrap() + "</Item>".len();
        let attachment = &saved[attachment_start..attachment_end];
        let removed = saved.replace(attachment, "");
        let reparented = removed.replace("</roblox>", &format!("{attachment}</roblox>"));
        let renamed = saved.replace(
            "<string name=\"Name\">Attachment</string>",
            "<string name=\"Name\">Changed</string>",
        );
        let reclassified = saved.replace("class=\"Attachment\"", "class=\"Folder\"");
        for changed in [removed, reparented, renamed, reclassified] {
            let error = validate_native_save(&original, changed.as_bytes(), &manifest, &session)
                .unwrap_err();
            assert!(error.to_string().contains("fixture inventory"));
        }
    }

    fn encode_fixture(tree: &WeakDom) -> Vec<u8> {
        let mut bytes = Vec::new();
        rbx_xml::to_writer(
            &mut bytes,
            tree,
            tree.root().children(),
            rbx_xml::EncodeOptions::new()
                .property_behavior(rbx_xml::EncodePropertyBehavior::WriteUnknown),
        )
        .unwrap();
        bytes
    }

    #[test]
    fn inventory_diagnostics_count_added_camera_without_disclosing_names_or_values() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[
                ("ReplicatedStorage", "Instance"),
                ("Workspace", "Instance"),
                ("Camera", "Instance"),
            ],
        );
        let mut tree = rbx_xml::from_reader_default(populate(&original).as_bytes()).unwrap();
        let workspace = tree
            .descendants()
            .find(|instance| instance.class == "Workspace")
            .unwrap()
            .referent();
        tree.insert(
            workspace,
            rbx_dom_weak::InstanceBuilder::new("Camera")
                .with_name("SyntheticCameraLabel")
                .with_property("Source", "synthetic-source-payload")
                .with_property("SyntheticValue", "synthetic-property-payload"),
        );
        assert_ne!(
            FixtureInstance::inventory(&tree, tree.root()),
            manifest.inventory
        );
        let error = validate_native_save(&original, &encode_fixture(&tree), &manifest, &session)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fixture inventory"));
        assert!(error.contains("Category census has 1 differing category"));
        assert!(error.contains(
            "Class \"Camera\", immediate parent class \"Workspace\", \
             name category \"other-name\" expected 0, observed 1",
        ));
        assert!(error.contains("Omitted category count 0"));
        for hidden in [
            "SyntheticCameraLabel",
            "synthetic-source-payload",
            "synthetic-property-payload",
            session.nonce.as_str(),
        ] {
            assert!(!error.contains(hidden));
        }
    }

    #[test]
    fn inventory_diagnostics_redact_unlisted_classes_and_parent_classes() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[("ReplicatedStorage", "Instance"), ("Folder", "Instance")],
        );
        let mut tree = rbx_xml::from_reader_default(populate(&original).as_bytes()).unwrap();
        tree.insert(
            tree.root_ref(),
            rbx_dom_weak::InstanceBuilder::new("SyntheticUnlistedClass")
                .with_name("SyntheticParentLabel")
                .with_child(
                    rbx_dom_weak::InstanceBuilder::new("Folder").with_name("SyntheticChildLabel"),
                ),
        );
        let error = validate_native_save(&original, &encode_fixture(&tree), &manifest, &session)
            .unwrap_err()
            .to_string();
        assert!(error.contains(
            "Class \"unlisted-class\", immediate parent class \"DataModel\", \
             name category \"other-name\" expected 0, observed 1",
        ));
        assert!(error.contains(
            "Class \"Folder\", immediate parent class \"unlisted-class\", \
             name category \"other-name\" expected 0, observed 1",
        ));
        for hidden in [
            "SyntheticUnlistedClass",
            "SyntheticParentLabel",
            "SyntheticChildLabel",
            session.nonce.as_str(),
        ] {
            assert!(!error.contains(hidden));
        }
    }

    #[test]
    fn identical_category_census_does_not_accept_renamed_instances() {
        let session = FixtureSession::new();
        let (original, _) = generated_fixture(
            &session,
            &[("ReplicatedStorage", "Instance"), ("Folder", "Instance")],
        );
        let mut tree = rbx_xml::from_reader_default(populate(&original).as_bytes()).unwrap();
        let folder = tree
            .descendants()
            .find(|instance| instance.class == "Folder")
            .unwrap()
            .referent();
        tree.get_by_ref_mut(folder).unwrap().name = "SyntheticOriginalLabel".into();
        let original = encode_fixture(&tree);
        let manifest = FixtureManifest::from_original(
            &original,
            &Dump {
                classes: Vec::new(),
                enums: Vec::new(),
            },
        )
        .unwrap();
        tree.get_by_ref_mut(folder).unwrap().name = "SyntheticAlteredLabel".into();
        assert_ne!(
            FixtureInstance::inventory(&tree, tree.root()),
            manifest.inventory
        );
        let error = validate_native_save(&original, &encode_fixture(&tree), &manifest, &session)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fixture inventory"));
        assert!(error.contains("Tree differs but category census is identical"));
        assert!(error.contains("Coarse diagnostics are not validation"));
        for hidden in [
            "SyntheticOriginalLabel",
            "SyntheticAlteredLabel",
            session.nonce.as_str(),
        ] {
            assert!(!error.contains(hidden));
        }
    }

    #[test]
    fn inventory_diagnostics_bound_differing_categories() {
        let session = FixtureSession::new();
        let names: Vec<_> = (0..14)
            .map(|index| format!("SyntheticClass{index:02}"))
            .collect();
        let mut classes = vec![("ReplicatedStorage", "Instance")];
        classes.extend(names.iter().map(|name| (name.as_str(), "Instance")));
        let (original, manifest) = generated_fixture(&session, &classes);
        let mut tree = rbx_xml::from_reader_default(populate(&original).as_bytes()).unwrap();
        for name in &names {
            tree.insert(
                tree.root_ref(),
                rbx_dom_weak::InstanceBuilder::new(name.as_str()).with_name("SyntheticExtraLabel"),
            );
        }
        let error = validate_native_save(&original, &encode_fixture(&tree), &manifest, &session)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Category census has 14 differing categories"));
        assert_eq!(error.matches("name category").count(), 12);
        assert!(error.contains("Omitted category count 2"));
        assert!(!error.contains("SyntheticExtraLabel"));
    }

    #[test]
    fn native_save_population_uses_first_bfs_instance_with_exact_duplicate_inventory() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[
                ("ReplicatedStorage", "Instance"),
                ("StringValue", "Instance"),
                ("StringValue", "Instance"),
            ],
        );
        let populated = String::from_utf8(native_xml(&session, true)).unwrap();
        let empty = "<Item class=\"StringValue\" referent=\"empty\"></Item>";
        let empty_first = populated.replace(
            "<Item class=\"StringValue\" referent=\"defaults\">",
            &format!("{empty}<Item class=\"StringValue\" referent=\"defaults\">"),
        );
        let error = validate_native_save(&original, empty_first.as_bytes(), &manifest, &session)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("missing populated class defaults"));
        // Moving the empty duplicate under storage preserves its BFS priority after the
        // populated root instance, even though a depth-first traversal sees it first.
        let mut nested_original = String::from_utf8(original.clone()).unwrap();
        let start = nested_original
            .rfind("<Item class=\"StringValue\"")
            .unwrap();
        let end = start + nested_original[start..].find("</Item>").unwrap() + "</Item>".len();
        let duplicate = nested_original[start..end].to_owned();
        nested_original.replace_range(start..end, "");
        nested_original = nested_original.replacen("</Item>", &format!("</Item>{duplicate}"), 1);
        let nested_saved = populated.replace("</Item></Item>", &format!("</Item>{empty}</Item>"));
        let dump = Dump {
            classes: Vec::new(),
            enums: Vec::new(),
        };
        let nested_manifest =
            FixtureManifest::from_original(nested_original.as_bytes(), &dump).unwrap();
        assert!(validate_native_save(
            nested_original.as_bytes(),
            nested_saved.as_bytes(),
            &nested_manifest,
            &session,
        )
        .unwrap());
    }

    #[test]
    fn native_save_allows_only_empty_source_on_expected_lua_source_containers() {
        let session = FixtureSession::new();
        let (original, manifest) = generated_fixture(
            &session,
            &[
                ("ReplicatedStorage", "Instance"),
                ("Script", "BaseScript"),
                ("BaseScript", "LuaSourceContainer"),
                ("Folder", "Instance"),
            ],
        );
        let saved = populate(&original);
        for class in ["Script", "Folder"] {
            for source in ["", "print(1)"] {
                let with_source = saved.replace(
                    &format!("<string name=\"Name\">{class}</string>"),
                    &format!(
                        "<string name=\"Name\">{class}</string>\
                         <ProtectedString name=\"Source\">{source}</ProtectedString>",
                    ),
                );
                let result =
                    validate_native_save(&original, with_source.as_bytes(), &manifest, &session);
                if class == "Script" && source.is_empty() {
                    assert!(result.unwrap());
                } else {
                    assert!(result
                        .unwrap_err()
                        .to_string()
                        .contains("unexpected Source"));
                }
            }
        }
    }
}
