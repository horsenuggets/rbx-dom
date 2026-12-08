use std::{collections::VecDeque, convert::TryInto, io::Read, mem::size_of};

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use rbx_dom_weak::{
    types::{
        Attributes, Axes, BinaryString, BrickColor, CFrame, Color3, Color3uint8, ColorSequence,
        ColorSequenceKeypoint, Content, ContentId, CustomPhysicalProperties, Enum, Faces, Font,
        FontStyle, FontWeight, MaterialColors, Matrix3, NetAssetRef, NumberRange, NumberSequence,
        NumberSequenceKeypoint, PhysicalProperties, Ray, Rect, Ref, SecurityCapabilities,
        SharedString, Tags, UDim, UDim2, UniqueId, Variant, VariantType, Vector2, Vector3,
        Vector3int16,
    },
    InstanceBuilder, Ustr, WeakDom,
};
use rbx_reflection::{ClassDescriptor, PropertyKind, PropertySerialization, ReflectionDatabase};

use crate::{
    asset_content_map::read_asset_content_map,
    chunk::Chunk,
    core::{check_count, find_property_descriptors, RbxReadExt},
    types::Type,
};

use super::{error::InnerError, header::FileHeader, Deserializer};

pub(super) struct DeserializerState<'db, R> {
    /// The user-provided configuration that we should use.
    deserializer: &'db Deserializer<'db>,

    /// The input data encoded as a binary model.
    input: R,

    header: FileHeader,
    total_bytes: usize,
    materialization: MaterializationBudget,
    parent_count: usize,
    property_columns: HashSet<(u32, Ustr)>,

    /// The tree that instances should be written into. Eventually returned to
    /// the user.
    tree: WeakDom,

    /// The metadata contained in the file, which affects how some constructs
    /// are interpreted by Roblox.
    metadata: HashMap<String, String>,

    /// The SharedStrings contained in the file, if any, in the order that they
    /// appear in the file.
    shared_strings: Vec<SharedString>,

    /// All of the instance types described by the file so far.
    /// The index is the type_id.
    type_infos: HashMap<u32, TypeInfo<'db>>,

    /// Key into `instances`.  Contains a Ref to sidestep
    /// mutable + immutable aliasing when reading Content and Ref properties.
    instance_key_by_ref: HashMap<i32, InstanceKey>,

    /// All of the instances known by the deserializer.
    instances: Vec<Instance>,

    /// Referents for all of the instances with no parent, in order they appear
    /// in the file.
    root_instance_refs: Vec<i32>,

    /// Contains a set of unknown type IDs that we've encountered so far while
    /// deserializing this file. We use this map in order to ensure we only
    /// print one warning per unknown type ID when deserializing a file.
    unknown_type_ids: HashSet<u8>,
}

/// Cumulative logical allocation/work charges, not an allocator or RSS measurement.
/// Never refund charges when a value is replaced or a temporary buffer is dropped.
/// Payload copies are charged separately from expanded entries and shared-backed copies.
struct MaterializationBudget {
    limit: Option<usize>,
    used: usize,
}

impl MaterializationBudget {
    fn charge(&mut self, count: usize, width: usize) -> Result<(), InnerError> {
        if let Some(limit) = self.limit {
            self.used = count
                .checked_mul(width)
                .and_then(|bytes| self.used.checked_add(bytes))
                .filter(|&total| total <= limit)
                .ok_or(InnerError::LimitExceeded {
                    resource: "aggregate materialization/work",
                })?;
        }
        Ok(())
    }

    fn tags(&mut self, bytes: &[u8]) -> Result<(), InnerError> {
        if self.limit.is_some() {
            // Charge the scan and owned bytes before inspecting or copying shared data.
            self.charge(bytes.len(), 1)?;
            let entries = bytes
                .split(|&byte| byte == 0)
                .filter(|tag| !tag.is_empty())
                .count();
            self.charge(entries, size_of::<String>())?;
        }
        Ok(())
    }

    fn expanded_entries(&mut self, bytes: usize) -> Result<(), InnerError> {
        // Embedded maps are decoded by their maintained readers. Each entry or
        // keypoint consumes at least one input byte. Charging
        // one full key/value cell per byte conservatively covers their expansion,
        // including repeated keys and incremental arrays, without a second parser.
        self.charge(bytes, size_of::<(String, Variant)>())
    }
}

/// Represents a unique instance class. Binary models define all their instance
/// types up front and give them a short u32 identifier.
struct TypeInfo<'db> {
    /// The common name for this type like `Folder` or `UserInputService`.
    type_name: Ustr,

    /// A slice of `instances` which contains every instance of this class.
    instances: core::ops::Range<usize>,

    /// A reference to the type's class descriptor from rbx_reflection, if this
    /// is a known class.
    class_descriptor: Option<&'db ClassDescriptor<'db>>,
}

/// A key into an array of instances which also contains the instance ref
/// to sidestep mutable + immutable aliasing.
struct InstanceKey {
    key: usize,
    referent: Ref,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PropertySource {
    AliasMigration,
    Migration,
    Alias,
}

/// Contains all the information we need to gather in order to construct an
/// instance. Incrementally built up by the deserializer as we decode different
/// chunks.
struct Instance {
    /// A work-in-progress builder that will be used to construct this instance.
    builder: InstanceBuilder,

    /// Document-defined IDs for the children of this instance.
    children: Vec<i32>,

    /// Set exactly once by PRNT, including for roots.
    has_parent: bool,

    // Stored values without an entry here are explicit canonical properties.
    property_sources: HashMap<Ustr, PropertySource>,
}

/// Properties may be serialized under different names or types than
/// they ultimately should have in the DOM. CanonicalProperty
/// represents the "proper" name and type of a property, and possibly
/// contains a migration for some properties Roblox has replaced with
/// others (like Font, which has been superceded by FontFace).
#[derive(Debug)]
struct CanonicalProperty<'db> {
    name: Ustr,
    ty: VariantType,
    migration: Option<&'db PropertySerialization<'db>>,
    is_alias: bool,
}

fn find_canonical_property<'de>(
    database: &'de ReflectionDatabase,
    binary_type: Type,
    class_descriptor: Option<&'de ClassDescriptor<'de>>,
    prop_name: &str,
) -> Option<CanonicalProperty<'de>> {
    match find_property_descriptors(database, class_descriptor, prop_name) {
        Some((_, descriptors)) => {
            // If this descriptor is known but wasn't supposed to be
            // serialized, we should skip it.
            //
            // On 2021-09-07 (v494), BasePart.MaterialVariant was added as a
            // serializable Referent property. It was removed soon after, on
            // 2021-10-12 (v499). Any models saved during that period have
            // BasePart.MaterialVariant present.
            //
            // On 2022-03-08 (v517), BasePart.MaterialVariant was
            // reintroduced as a string property that does not serialize. It
            // serializes as MaterialVariantSerialized.
            //
            // In case we run into a model serialized during that period, or
            // this happens again, we need to make sure that the name we
            // found is the one that's supposed to serialize.
            if let PropertyKind::Canonical { serialization } = &descriptors.canonical.kind {
                if matches!(serialization, PropertySerialization::DoesNotSerialize) {
                    log::debug!(
                        "Skipping property {} as it is canonical and should not serialize.",
                        descriptors.canonical.name
                    );
                    return None;
                }
            }

            // TODO: Do we need an additional fix here?
            let canonical_name = descriptors.canonical.name;
            let canonical_type = descriptors.canonical.data_type.ty();
            let migration = match &descriptors.canonical.kind {
                PropertyKind::Canonical {
                    serialization: migration @ PropertySerialization::Migrate(_),
                } => Some(migration),
                _ => None,
            };

            log::trace!(
                "Known prop, canonical name {canonical_name} and type {canonical_type:?}, with {migration:?} migration",
            );

            Some(CanonicalProperty {
                name: canonical_name.into(),
                ty: canonical_type,
                migration,
                is_alias: prop_name != canonical_name,
            })
        }
        None => {
            let canonical_type = match binary_type.to_default_rbx_type() {
                Some(rbx_type) => rbx_type,
                None => {
                    log::warn!("Unsupported prop type {binary_type:?}, skipping property");
                    return None;
                }
            };

            log::trace!("Unknown prop, using type {canonical_type:?}");

            Some(CanonicalProperty {
                name: prop_name.into(),
                ty: canonical_type,
                migration: None,
                is_alias: false,
            })
        }
    }
}

fn add_property(instance: &mut Instance, canonical_property: &CanonicalProperty, value: Variant) {
    if let Some(PropertySerialization::Migrate(migration)) = canonical_property.migration {
        let old_property_name = canonical_property.name;
        match migration.perform(&value) {
            Ok(new_value) => {
                for &new_property_name in migration.new_property_names() {
                    let target_name = Ustr::from(new_property_name);
                    let source = if canonical_property.is_alias {
                        PropertySource::AliasMigration
                    } else {
                        PropertySource::Migration
                    };
                    if !instance.builder.has_property(new_property_name)
                        || instance
                            .property_sources
                            .get(&target_name)
                            .is_some_and(|previous| source > *previous)
                    {
                        log::trace!(
                            "Attempting to migrate property {old_property_name} to {new_property_name}"
                        );
                        instance
                            .builder
                            .add_property(new_property_name, new_value.clone());
                        instance.property_sources.insert(target_name, source);
                    }
                }
            }

            Err(e) => {
                log::warn!("Failed to migrate property {old_property_name} because: {e}");
            }
        };
    } else {
        if canonical_property.is_alias {
            if instance.builder.has_property(canonical_property.name)
                && !instance
                    .property_sources
                    .contains_key(&canonical_property.name)
            {
                return;
            }
            instance
                .property_sources
                .insert(canonical_property.name, PropertySource::Alias);
        } else {
            instance.property_sources.remove(&canonical_property.name);
        }
        instance
            .builder
            .add_property(canonical_property.name, value)
    }
}

impl<'db, R: Read> DeserializerState<'db, R> {
    pub(super) fn new(
        deserializer: &'db Deserializer<'db>,
        mut input: R,
    ) -> Result<Self, InnerError> {
        let header = FileHeader::decode(&mut input)?;
        if let Some(limits) = deserializer.limits {
            if header.num_instances as usize > limits.max_instances
                || header.num_types as usize > limits.max_instances
            {
                return Err(InnerError::LimitExceeded {
                    resource: "header instance/type count",
                });
            }
        }
        // Header counts are claims, not allocation hints. Grow only as validated
        // INST records arrive, and reserve DOM storage after graph validation.
        let tree = WeakDom::new(InstanceBuilder::new("DataModel"));
        let type_infos = HashMap::new();
        let instance_key_by_ref = HashMap::new();
        let instances = Vec::new();

        Ok(DeserializerState {
            deserializer,
            input,
            header,
            total_bytes: 0,
            materialization: MaterializationBudget {
                limit: deserializer.limits.map(|limits| limits.max_total_bytes),
                used: 0,
            },
            parent_count: 0,
            property_columns: HashSet::new(),
            tree,
            metadata: HashMap::new(),
            shared_strings: Vec::new(),
            type_infos,
            instance_key_by_ref,
            instances,
            root_instance_refs: Vec::new(),
            unknown_type_ids: HashSet::new(),
        })
    }

    pub(super) fn next_chunk(&mut self) -> Result<Chunk, InnerError> {
        let chunk = Chunk::decode_with_limits(
            &mut self.input,
            self.deserializer.limits,
            &mut self.total_bytes,
        )?;
        // Account for an input-backed owned buffer (including interleaved
        // arrays) plus at most three UTF-8 replacement bytes per lossy input byte.
        self.materialization.charge(chunk.data.len(), 1 + 3)?;
        Ok(chunk)
    }

    fn check_consumed(&self, remaining: &[u8]) -> Result<(), InnerError> {
        if self.deserializer.limits.is_some() && !remaining.is_empty() {
            return Err(InnerError::MalformedFile("trailing chunk data"));
        }
        Ok(())
    }

    #[profiling::function]
    pub(super) fn decode_meta_chunk(&mut self, mut chunk: &[u8]) -> Result<(), InnerError> {
        let len = chunk.read_le_u32()?;
        check_count(len as usize, 8, chunk.len())?;
        self.materialization
            .charge(len as usize, size_of::<(String, String)>())?;

        for _ in 0..len {
            let key = chunk.read_string()?;
            let value = chunk.read_string()?;

            self.metadata.insert(key, value);
        }

        self.check_consumed(chunk)
    }

    #[profiling::function]
    pub(super) fn decode_sstr_chunk(&mut self, mut chunk: &[u8]) -> Result<(), InnerError> {
        let version = chunk.read_le_u32()?;

        if version != 0 {
            return Err(InnerError::UnknownChunkVersion {
                chunk_name: "SSTR",
                version,
            });
        }

        let num_entries = chunk.read_le_u32()?;
        check_count(num_entries as usize, 20, chunk.len())?;
        self.materialization
            .charge(num_entries as usize, size_of::<SharedString>())?;

        for _ in 0..num_entries {
            chunk.read_exact(&mut [0; 16])?; // We don't do anything with the hash.
            let data = chunk.read_binary_string()?;
            self.shared_strings.push(SharedString::new(data));
        }

        self.check_consumed(chunk)
    }

    #[profiling::function]
    pub(super) fn decode_inst_chunk(&mut self, mut chunk: &[u8]) -> Result<(), InnerError> {
        let type_id = chunk.read_le_u32()?;
        let type_name = chunk.read_string()?;
        let object_format = chunk.read_u8()?;
        let number_instances = chunk.read_le_u32()?;

        log::trace!(
            "INST chunk (type ID {type_id}, type name {type_name}, format {object_format}, {number_instances} instances)",
        );

        if object_format > 1 {
            return Err(InnerError::MalformedFile("unknown INST object format"));
        }
        let number_instances = number_instances as usize;
        check_count(number_instances, 4 + object_format as usize, chunk.len())?;
        let end = self
            .instances
            .len()
            .checked_add(number_instances)
            .ok_or(InnerError::MalformedFile("instance count overflow"))?;
        if end > self.header.num_instances as usize
            || self.type_infos.len() >= self.header.num_types as usize
        {
            return Err(InnerError::MalformedFile(
                "INST exceeds declared header counts",
            ));
        }
        if let Some(limits) = self.deserializer.limits {
            if end > limits.max_instances {
                return Err(InnerError::LimitExceeded {
                    resource: "instances",
                });
            }
        }
        let referents = chunk.read_referent_array(number_instances)?;
        if object_format == 1 {
            // Service markers follow the referent array.
            chunk = &chunk[number_instances..];
        }
        if !chunk.is_empty() {
            return Err(InnerError::MalformedFile("trailing INST data"));
        }

        let (class_descriptor, prop_capacity) =
            if let Some(class) = self.deserializer.database.classes.get(type_name.as_str()) {
                (Some(class), class.default_properties.len())
            } else {
                (None, 0)
            };

        // Check all default Name copies before the first builder interns the class
        // name or allocates a copy. A small referent column can fan out a huge name.
        self.materialization
            .charge(number_instances, type_name.len())?;
        self.materialization.charge(1, size_of::<TypeInfo>())?;
        self.materialization.charge(
            number_instances,
            size_of::<Instance>()
                + size_of::<(i32, InstanceKey)>()
                + size_of::<rbx_dom_weak::Instance>()
                + size_of::<(i32, usize)>()
                + size_of::<(i32, Ref)>()
                + size_of::<i32>(),
        )?;
        // Bounded decoding charges actual property entries below, rather than
        // reserving reflection defaults that may never occur in the input.
        let prop_capacity = if self.deserializer.limits.is_some() {
            0
        } else {
            prop_capacity
        };
        let start = self.instances.len();
        for (key, referent) in referents.enumerate() {
            if referent == -1 {
                return Err(InnerError::MalformedFile("INST declares the null referent"));
            }
            let builder =
                InstanceBuilder::with_property_capacity(type_name.as_str(), prop_capacity);

            let replaced_referent = self.instance_key_by_ref.insert(
                referent,
                InstanceKey {
                    key: start + key,
                    referent: builder.referent(),
                },
            );

            // Every referent should be unique
            if replaced_referent.is_some() {
                return Err(InnerError::DuplicateReferent { referent });
            };

            self.instances.push(Instance {
                builder,
                children: Vec::new(),
                has_parent: false,
                property_sources: HashMap::new(),
            });
        }
        let end = self.instances.len();

        let replaced_type_info = self.type_infos.insert(
            type_id,
            TypeInfo {
                type_name: type_name.into(),
                instances: start..end,
                class_descriptor,
            },
        );

        // Every type_id should be unique
        if replaced_type_info.is_some() {
            return Err(InnerError::DuplicateInstChunk { type_id });
        };

        Ok(())
    }

    #[profiling::function]
    pub(super) fn decode_prop_chunk(&mut self, mut chunk: &[u8]) -> Result<(), InnerError> {
        let type_id = chunk.read_le_u32()?;
        let prop_name = chunk.read_string()?;

        let &TypeInfo {
            type_name,
            ref instances,
            class_descriptor,
        } = self
            .type_infos
            .get(&type_id)
            .ok_or(InnerError::InvalidTypeId { type_id })?;

        // PROP chunks that contain no type byte are ignored by Roblox. This can
        // happen when a new type is introduced.
        //
        // On 2021-04-08, OptionalCoordinateFrame was introduced, but its
        // serialized format was just a type ID followed by the prop name. This
        // leads us to believe that Roblox will silently ignore any PROP chunks
        // that end immediately after the prop name, so we do the same.
        let binary_type_byte = match chunk.read_u8() {
            Ok(byte) => byte,
            Err(_)
                if self.deserializer.limits.is_none()
                    && !self.deserializer.reject_unresolved_references =>
            {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        };

        let binary_type: Type = match binary_type_byte.try_into() {
            Ok(ty) => ty,
            Err(error) => {
                if self.deserializer.limits.is_some()
                    || self.deserializer.reject_unresolved_references
                {
                    return Err(error.into());
                }
                if self.unknown_type_ids.insert(binary_type_byte) {
                    log::warn!(
                        "Unknown value type ID {byte:#04x} ({byte}) in Roblox \
                         binary model file. Found in property {class}.{prop}.",
                        byte = binary_type_byte,
                        class = type_name,
                        prop = prop_name,
                    );
                }

                return Ok(());
            }
        };

        log::trace!(
            "PROP chunk ({}.{}, instance type {}",
            type_name,
            prop_name,
            type_id
        );

        if self.deserializer.limits.is_some() {
            self.materialization.charge(1, size_of::<(u32, Ustr)>())?;
            if !self
                .property_columns
                .insert((type_id, prop_name.as_str().into()))
            {
                return Err(InnerError::MalformedFile("duplicate PROP column"));
            }
        }
        let instance_count = instances.len();
        // Charge builder and final DOM cells for every entry, even aliases or
        // repeated canonical names. Include temporary rotation and Content pool cells.
        self.materialization.charge(
            instance_count,
            2 * size_of::<(Ustr, Variant)>()
                + size_of::<Matrix3>()
                + size_of::<String>()
                + size_of::<i32>(),
        )?;
        let instances = &mut self.instances[instances.start..instances.end];

        // The `Name` prop is special and is routed to a different spot for
        // rbx_dom_weak, so we handle it specially here.
        if prop_name == "Name" {
            if binary_type != Type::String
                && (self.deserializer.limits.is_some()
                    || self.deserializer.reject_unresolved_references)
            {
                return Err(InnerError::MalformedFile("Name must use wire String type"));
            }
            // TODO: If an instance is never assigned a name through this code
            // path, we should use the reflection database to figure out its
            // default name. This should be rare: effectively never!

            for instance in instances {
                let binary_string = chunk.read_binary_string()?;
                let value = match std::str::from_utf8(&binary_string) {
                    Ok(value) => value.to_owned(),
                    Err(_) => {
                        log::warn!(
                            "Performing lossy string conversion on property {}.{} because it did not contain UTF-8.
This may cause unexpected or broken behavior in your final results if you rely on this property being non UTF-8.",
                            type_name,
                            prop_name
                        );

                        String::from_utf8_lossy(binary_string.as_ref()).into_owned()
                    }
                };
                instance.builder.set_name(value);
            }

            return self.check_consumed(chunk);
        }

        let property = if let Some(property) = find_canonical_property(
            self.deserializer.database,
            binary_type,
            class_descriptor,
            &prop_name,
        ) {
            property
        } else {
            if self.deserializer.limits.is_some()
                || (self.deserializer.reject_unresolved_references
                    && matches!(binary_type, Type::Ref | Type::Content))
            {
                return Err(InnerError::MalformedFile("unsupported skipped PROP column"));
            }
            return Ok(());
        };

        if let Some(PropertySerialization::Migrate(migration)) = property.migration {
            // Migrations can allocate and clone owned results into multiple target
            // columns. Reserve a conservative input-derived expansion allowance
            // before invoking them, including their schema names and value cells.
            let targets = migration.new_property_names();
            for name in targets {
                self.materialization.charge(instance_count, name.len())?;
                self.materialization
                    .charge(instance_count, 2 * size_of::<(Ustr, Variant)>())?;
                self.materialization.expanded_entries(chunk.len())?;
            }
        }
        let canonical_type = property.ty;
        if canonical_type == VariantType::AssetContentMap {
            self.materialization.expanded_entries(chunk.len())?;
        }

        match binary_type {
            Type::String => match canonical_type {
                VariantType::String => {
                    for instance in instances {
                        let binary_string = chunk.read_binary_string()?;
                        let value = match std::str::from_utf8(&binary_string) {
                            Ok(value) => value.to_owned(),
                            Err(_) => {
                                log::warn!(
                            "Performing lossy string conversion on property {}.{} because it did not contain UTF-8.
This may cause unexpected or broken behavior in your final results if you rely on this property being non UTF-8.",
                                    type_name,
                                    property.name
                                );

                                String::from_utf8_lossy(&binary_string).into_owned()
                            }
                        };

                        add_property(instance, &property, value.into());
                    }
                }
                VariantType::ContentId => {
                    for instance in instances {
                        let value = chunk.read_string()?;
                        add_property(instance, &property, ContentId::from(value).into());
                    }
                }
                VariantType::BinaryString => {
                    for instance in instances {
                        let value: BinaryString = chunk.read_binary_string()?.into();
                        add_property(instance, &property, value.into());
                    }
                }
                VariantType::Tags => {
                    for instance in instances {
                        let buffer = chunk.read_binary_string()?;
                        self.materialization.tags(&buffer)?;

                        let value = Tags::decode(buffer.as_ref()).map_err(|_| {
                            InnerError::InvalidPropData {
                                type_name: type_name.to_string(),
                                prop_name: prop_name.clone(),
                                valid_value: "a list of valid null-delimited UTF-8 strings",
                                actual_value: "invalid UTF-8".to_string(),
                            }
                        })?;

                        add_property(instance, &property, value.into());
                    }
                }
                VariantType::Attributes => {
                    for instance in instances {
                        let buffer = chunk.read_binary_string()?;
                        self.materialization.expanded_entries(buffer.len())?;

                        let mut reader = buffer.as_slice();
                        match Attributes::from_reader(&mut reader) {
                            Ok(value) => {
                                if self.deserializer.limits.is_some() && !reader.is_empty() {
                                    return Err(InnerError::MalformedFile(
                                        "trailing Attributes data",
                                    ));
                                }
                                add_property(instance, &property, value.into());
                            }
                            Err(_) if self.deserializer.limits.is_some() => {
                                return Err(InnerError::MalformedFile("invalid Attributes data"));
                            }
                            Err(err) => {
                                log::warn!(
                                    "Failed to parse Attributes on {} because {:?}; falling back to BinaryString.

rbx-dom may require changes to fully support this property. Please open an issue at https://github.com/rojo-rbx/rbx-dom/issues and show this warning.",
                                    type_name,
                                    err
                                );

                                add_property(
                                    instance,
                                    &property,
                                    BinaryString::from(buffer).into(),
                                );
                            }
                        }
                    }
                }
                VariantType::MaterialColors => {
                    for instance in instances {
                        let buffer = chunk.read_binary_string()?;
                        self.materialization.expanded_entries(buffer.len())?;
                        match MaterialColors::decode(&buffer) {
                            Ok(value) => add_property(instance, &property, value.into()),
                            Err(_) if self.deserializer.limits.is_some() => {
                                return Err(InnerError::MalformedFile(
                                    "invalid MaterialColors data",
                                ));
                            }
                            Err(err) => {
                                log::warn!(
                                    "Failed to parse MaterialColors on {} because {:?}; falling back to BinaryString.

rbx-dom may require changes to fully support this property. Please open an issue at https://github.com/rojo-rbx/rbx-dom/issues and show this warning.",
                                    type_name,
                                    err
                                );

                                add_property(
                                    instance,
                                    &property,
                                    BinaryString::from(buffer).into(),
                                );
                            }
                        }
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names:
                            "String, ContentId, Content, Tags, Attributes, or BinaryString",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Bool => match canonical_type {
                VariantType::Bool => {
                    for instance in instances {
                        let value = chunk.read_bool()?;
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Bool",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Int32 => match canonical_type {
                VariantType::Int32 => {
                    let values = chunk.read_interleaved_i32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                // This branch allows values serialized as Int32 to be converted to Int64 when we expect a Int64
                // Basically, we convert Int32 to Int64 when we expect a Int64 but read a Int32
                // See: #301
                VariantType::Int64 => {
                    let values = chunk.read_interleaved_i32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let value_converted = i64::from(value);
                        add_property(instance, &property, value_converted.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Int32",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Float32 => match canonical_type {
                VariantType::Float32 => {
                    let values = chunk.read_interleaved_f32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Float32",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Float64 => match canonical_type {
                VariantType::Float64 => {
                    for instance in instances {
                        let value = chunk.read_le_f64()?;
                        add_property(instance, &property, value.into());
                    }
                }
                // This branch allows values serialized as Float32 to be converted to Float64 when we expect a Float64
                // Basically, we convert Float32 to Float64 when we expect a Float64 but read a Float32
                // See: #301
                VariantType::Float32 => {
                    let values = chunk.read_interleaved_f32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let converted_value = f64::from(value);
                        add_property(instance, &property, converted_value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Float64",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::UDim => match canonical_type {
                VariantType::UDim => {
                    let scales = chunk.read_interleaved_f32_array(instances.len())?;
                    let offsets = chunk.read_interleaved_i32_array(instances.len())?;

                    let values = scales
                        .zip(offsets)
                        .map(|(scale, offset)| UDim::new(scale, offset));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "UDim",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::UDim2 => match canonical_type {
                VariantType::UDim2 => {
                    let prop_count = instances.len();
                    let scale_x = chunk.read_interleaved_f32_array(prop_count)?;
                    let scale_y = chunk.read_interleaved_f32_array(prop_count)?;
                    let offset_x = chunk.read_interleaved_i32_array(prop_count)?;
                    let offset_y = chunk.read_interleaved_i32_array(prop_count)?;

                    let x = scale_x
                        .zip(offset_x)
                        .map(|(scale, offset)| UDim::new(scale, offset));

                    let y = scale_y
                        .zip(offset_y)
                        .map(|(scale, offset)| UDim::new(scale, offset));

                    let values = x.zip(y).map(|(x, y)| UDim2::new(x, y));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "UDim2",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Ray => match canonical_type {
                VariantType::Ray => {
                    for instance in instances {
                        let origin_x = chunk.read_le_f32()?;
                        let origin_y = chunk.read_le_f32()?;
                        let origin_z = chunk.read_le_f32()?;
                        let direction_x = chunk.read_le_f32()?;
                        let direction_y = chunk.read_le_f32()?;
                        let direction_z = chunk.read_le_f32()?;

                        add_property(
                            instance,
                            &property,
                            Ray::new(
                                Vector3::new(origin_x, origin_y, origin_z),
                                Vector3::new(direction_x, direction_y, direction_z),
                            )
                            .into(),
                        );
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Ray",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Faces => match canonical_type {
                VariantType::Faces => {
                    for instance in instances {
                        let value = chunk.read_u8()?;
                        let faces =
                            Faces::from_bits(value).ok_or_else(|| InnerError::InvalidPropData {
                                type_name: type_name.to_string(),
                                prop_name: prop_name.clone(),
                                valid_value: "less than 63",
                                actual_value: value.to_string(),
                            })?;

                        add_property(instance, &property, faces.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Faces",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Axes => match canonical_type {
                VariantType::Axes => {
                    for instance in instances {
                        let value = chunk.read_u8()?;

                        let axes =
                            Axes::from_bits(value).ok_or_else(|| InnerError::InvalidPropData {
                                type_name: type_name.to_string(),
                                prop_name: prop_name.clone(),
                                valid_value: "less than 7",
                                actual_value: value.to_string(),
                            })?;

                        add_property(instance, &property, axes.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Axes",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::BrickColor => match canonical_type {
                VariantType::BrickColor => {
                    let values = chunk.read_interleaved_u32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let color = value
                            .try_into()
                            .ok()
                            .and_then(BrickColor::from_number)
                            .ok_or_else(|| InnerError::InvalidPropData {
                                type_name: type_name.to_string(),
                                prop_name: prop_name.clone(),
                                valid_value: "a valid BrickColor",
                                actual_value: value.to_string(),
                            })?;

                        add_property(instance, &property, color.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "BrickColor",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Color3 => match canonical_type {
                VariantType::Color3 => {
                    let r = chunk.read_interleaved_f32_array(instances.len())?;
                    let g = chunk.read_interleaved_f32_array(instances.len())?;
                    let b = chunk.read_interleaved_f32_array(instances.len())?;

                    let values = r.zip(g).zip(b).map(|((r, g), b)| Color3::new(r, g, b));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Color3",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Vector2 => match canonical_type {
                VariantType::Vector2 => {
                    let x = chunk.read_interleaved_f32_array(instances.len())?;
                    let y = chunk.read_interleaved_f32_array(instances.len())?;

                    let values = x.zip(y).map(|(x, y)| Vector2::new(x, y));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Vector2",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Vector3 => match canonical_type {
                VariantType::Vector3 => {
                    let x = chunk.read_interleaved_f32_array(instances.len())?;
                    let y = chunk.read_interleaved_f32_array(instances.len())?;
                    let z = chunk.read_interleaved_f32_array(instances.len())?;

                    let values = x.zip(y).zip(z).map(|((x, y), z)| Vector3::new(x, y, z));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Vector3",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::CFrame => match canonical_type {
                VariantType::CFrame => {
                    check_count(instances.len(), 1, chunk.len())?;
                    let mut rotations = Vec::with_capacity(instances.len());

                    for _ in 0..instances.len() {
                        let id = chunk.read_u8()?;
                        if id == 0 {
                            rotations.push(Matrix3::new(
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                            ));
                        } else if let Ok(basic_rotation) = Matrix3::from_basic_rotation_id(id) {
                            rotations.push(basic_rotation);
                        } else {
                            return Err(InnerError::BadRotationId {
                                type_name: type_name.to_string(),
                                prop_name,
                                id,
                            });
                        }
                    }

                    let x = chunk.read_interleaved_f32_array(instances.len())?;
                    let y = chunk.read_interleaved_f32_array(instances.len())?;
                    let z = chunk.read_interleaved_f32_array(instances.len())?;

                    let values = x
                        .zip(y)
                        .zip(z)
                        .map(|((x, y), z)| Vector3::new(x, y, z))
                        .zip(rotations)
                        .map(|(position, rotation)| CFrame::new(position, rotation));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "CFrame",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Enum => match canonical_type {
                VariantType::Enum => {
                    let values = chunk.read_interleaved_u32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, Enum::from_u32(value).into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Enum",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Ref => match canonical_type {
                VariantType::Ref => {
                    let values = chunk.read_referent_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let rbx_value = if value == -1 {
                            Ref::none()
                        } else if let Some(key) = self.instance_key_by_ref.get(&value) {
                            key.referent
                        } else if self.deserializer.reject_unresolved_references {
                            return Err(InnerError::UnresolvedReference { referent: value });
                        } else {
                            Ref::none()
                        };
                        add_property(instance, &property, rbx_value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Ref",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Vector3int16 => match canonical_type {
                VariantType::Vector3int16 => {
                    for instance in instances {
                        add_property(
                            instance,
                            &property,
                            Vector3int16::new(
                                chunk.read_le_i16()?,
                                chunk.read_le_i16()?,
                                chunk.read_le_i16()?,
                            )
                            .into(),
                        )
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Vector3int16",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Font => match canonical_type {
                VariantType::Font => {
                    for instance in instances {
                        let family = chunk.read_string()?;
                        let weight = FontWeight::from_u16(chunk.read_le_u16()?).unwrap_or_default();
                        let style = FontStyle::from_u8(chunk.read_u8()?).unwrap_or_default();
                        let cached_face_id = chunk.read_string()?;

                        let cached_face_id = if cached_face_id.is_empty() {
                            None
                        } else {
                            Some(cached_face_id)
                        };

                        add_property(
                            instance,
                            &property,
                            Font {
                                family,
                                weight,
                                style,
                                cached_face_id,
                            }
                            .into(),
                        );
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Font",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::NumberSequence => match canonical_type {
                VariantType::NumberSequence => {
                    for instance in instances {
                        let keypoint_count = chunk.read_le_u32()? as usize;
                        check_count(keypoint_count, 12, chunk.len())?;
                        let mut keypoints = Vec::with_capacity(keypoint_count);

                        for _ in 0..keypoint_count {
                            keypoints.push(NumberSequenceKeypoint::new(
                                chunk.read_le_f32()?,
                                chunk.read_le_f32()?,
                                chunk.read_le_f32()?,
                            ))
                        }

                        add_property(instance, &property, NumberSequence { keypoints }.into())
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "NumberSequence",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::ColorSequence => match canonical_type {
                VariantType::ColorSequence => {
                    for instance in instances {
                        let keypoint_count = chunk.read_le_u32()? as usize;
                        check_count(keypoint_count, 20, chunk.len())?;
                        let mut keypoints = Vec::with_capacity(keypoint_count);

                        for _ in 0..keypoint_count {
                            keypoints.push(ColorSequenceKeypoint::new(
                                chunk.read_le_f32()?,
                                Color3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                            ));

                            // envelope is serialized but doesn't do anything; don't do anything with it
                            chunk.read_le_f32()?;
                        }

                        add_property(instance, &property, ColorSequence { keypoints }.into())
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "ColorSequence",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::NumberRange => match canonical_type {
                VariantType::NumberRange => {
                    for instance in instances {
                        add_property(
                            instance,
                            &property,
                            NumberRange::new(chunk.read_le_f32()?, chunk.read_le_f32()?).into(),
                        )
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "NumberRange",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Rect => match canonical_type {
                VariantType::Rect => {
                    let len = instances.len();
                    let x_min = chunk.read_interleaved_f32_array(len)?;
                    let y_min = chunk.read_interleaved_f32_array(len)?;
                    let x_max = chunk.read_interleaved_f32_array(len)?;
                    let y_max = chunk.read_interleaved_f32_array(len)?;

                    let values = x_min.zip(y_min).zip(x_max).zip(y_max).map(
                        |(((x_min, y_min), x_max), y_max)| {
                            Rect::new(Vector2::new(x_min, y_min), Vector2::new(x_max, y_max))
                        },
                    );

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into())
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Rect",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::PhysicalProperties => match canonical_type {
                VariantType::PhysicalProperties => {
                    for instance in instances {
                        let discriminator = chunk.read_u8()?;
                        let value = match discriminator {
                            0b00 | 0b10 => Variant::PhysicalProperties(PhysicalProperties::Default),
                            0b01 => Variant::PhysicalProperties(PhysicalProperties::Custom(
                                CustomPhysicalProperties::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    1.0,
                                ),
                            )),
                            0b11 => Variant::PhysicalProperties(PhysicalProperties::Custom(
                                CustomPhysicalProperties::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                            )),
                            _ => return Err(InnerError::BadPhysicalPropertiesType(discriminator)),
                        };

                        add_property(instance, &property, value);
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "PhysicalProperties",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Color3uint8 => match canonical_type {
                VariantType::Color3 => {
                    let len = instances.len();
                    check_count(len, 3, chunk.len())?;
                    let mut r = vec![0; len];
                    let mut g = vec![0; len];
                    let mut b = vec![0; len];

                    chunk.read_exact(r.as_mut_slice())?;
                    chunk.read_exact(g.as_mut_slice())?;
                    chunk.read_exact(b.as_mut_slice())?;

                    let values = r
                        .into_iter()
                        .zip(g)
                        .zip(b)
                        .map(|((r, g), b)| Color3uint8::new(r, g, b));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Color3",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Int64 => match canonical_type {
                VariantType::Int64 => {
                    let values = chunk.read_interleaved_i64_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Int64",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::SharedString => match canonical_type {
                VariantType::SharedString => {
                    let values = chunk.read_interleaved_u32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let shared_string =
                            self.shared_strings.get(value as usize).ok_or_else(|| {
                                InnerError::InvalidPropData {
                                    type_name: type_name.to_string(),
                                    prop_name: prop_name.clone(),
                                    valid_value: "a valid SharedString",
                                    actual_value: format!("{value:?}"),
                                }
                            })?;

                        add_property(instance, &property, shared_string.clone().into());
                    }
                }
                VariantType::NetAssetRef => {
                    let values = chunk.read_interleaved_u32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let net_asset = NetAssetRef::from(
                            self.shared_strings
                                .get(value as usize)
                                .ok_or_else(|| InnerError::InvalidPropData {
                                    type_name: type_name.to_string(),
                                    prop_name: prop_name.clone(),
                                    valid_value: "a valid NetAssetRef",
                                    actual_value: format!("{value:?}"),
                                })?
                                .clone(),
                        );

                        add_property(instance, &property, net_asset.into());
                    }
                }
                // On 2026-06-30, Roblox began storing Tags in the SharedString index.
                VariantType::Tags => {
                    let values = chunk.read_interleaved_u32_array(instances.len())?;

                    for (value, instance) in values.zip(instances) {
                        let tags_shared_string = self
                            .shared_strings
                            .get(value as usize)
                            .ok_or_else(|| InnerError::InvalidPropData {
                                type_name: type_name.to_string(),
                                prop_name: prop_name.clone(),
                                valid_value: "a valid Tags SharedString index",
                                actual_value: format!("{value:?}"),
                            })?;

                        self.materialization.tags(tags_shared_string.data())?;
                        if property.migration.is_some() {
                            self.materialization
                                .expanded_entries(tags_shared_string.data().len())?;
                        }
                        add_property(
                            instance,
                            &property,
                            Tags::decode(tags_shared_string.data())
                                .map_err(|_| InnerError::InvalidPropData {
                                    type_name: type_name.to_string(),
                                    prop_name: prop_name.clone(),
                                    valid_value: "a list of valid null-delimited UTF-8 strings",
                                    actual_value: "invalid UTF-8".to_string(),
                                })?
                                .into(),
                        );
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "SharedString",
                        actual_type_name: format!("{invalid_type:?}"),
                    })
                }
            },
            Type::OptionalCFrame => match canonical_type {
                VariantType::OptionalCFrame => {
                    check_count(instances.len(), 1, chunk.len())?;
                    let mut rotations = Vec::with_capacity(instances.len());

                    // Roblox writes a type marker for CFrame here that we don't
                    // need to use. We explicitly check for this right now just
                    // in case we're wrong and we do need it!
                    let actual_type_id = chunk.read_u8()?;
                    if actual_type_id != Type::CFrame as u8 {
                        return Err(InnerError::BadOptionalCFrameFormat {
                            expected_type_name: String::from("CFrame"),
                            expected_type_id: Type::CFrame as u8,
                            actual_type_id,
                        });
                    }

                    for _ in 0..instances.len() {
                        let id = chunk.read_u8()?;
                        if id == 0 {
                            rotations.push(Matrix3::new(
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                                Vector3::new(
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                    chunk.read_le_f32()?,
                                ),
                            ));
                        } else if let Ok(basic_rotation) = Matrix3::from_basic_rotation_id(id) {
                            rotations.push(basic_rotation);
                        } else {
                            return Err(InnerError::BadRotationId {
                                type_name: type_name.to_string(),
                                prop_name,
                                id,
                            });
                        }
                    }

                    let x = chunk.read_interleaved_f32_array(instances.len())?;
                    let y = chunk.read_interleaved_f32_array(instances.len())?;
                    let z = chunk.read_interleaved_f32_array(instances.len())?;

                    // Roblox writes a type marker for Bool here that we don't
                    // need to use. We explicitly check for this right now just
                    // in case we're wrong and we do need it!
                    let actual_type_id = chunk.read_u8()?;
                    if actual_type_id != Type::Bool as u8 {
                        return Err(InnerError::BadOptionalCFrameFormat {
                            expected_type_name: String::from("Bool"),
                            expected_type_id: Type::Bool as u8,
                            actual_type_id,
                        });
                    }

                    let values = x
                        .zip(y)
                        .zip(z)
                        .map(|((x, y), z)| Vector3::new(x, y, z))
                        .zip(rotations)
                        .map(|(position, rotation)| {
                            chunk.read_u8().map(|byte| {
                                if byte == 0 {
                                    None
                                } else {
                                    Some(CFrame::new(position, rotation))
                                }
                            })
                        });

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value?.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "OptionalCFrame",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::UniqueId => match canonical_type {
                VariantType::UniqueId => {
                    let n = instances.len();
                    let values = chunk.read_interleaved_bytes::<16>(n)?;

                    for (value, instance) in values.zip(instances) {
                        let mut value = value.as_slice();
                        add_property(
                            instance,
                            &property,
                            UniqueId::new(
                                value.read_be_u32()?,
                                value.read_be_u32()?,
                                value.read_be_i64()?.rotate_right(1),
                            )
                            .into(),
                        )
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "UniqueId",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::SecurityCapabilities => match canonical_type {
                VariantType::SecurityCapabilities => {
                    let values = chunk.read_interleaved_i64_array(instances.len())?;

                    let values = values.map(|value| SecurityCapabilities::from_bits(value as u64));

                    for (value, instance) in values.zip(instances) {
                        add_property(instance, &property, value.into())
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "SecurityCapabilities",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::Content => match canonical_type {
                VariantType::Content => {
                    let values = chunk.read_interleaved_i32_array(instances.len())?;

                    let uri_count = chunk.read_le_u32()? as usize;
                    if uri_count > instances.len() {
                        return Err(InnerError::MalformedFile(
                            "Content URI count exceeds column length",
                        ));
                    }
                    check_count(uri_count, 4, chunk.len())?;
                    let mut uris = VecDeque::with_capacity(uri_count);
                    for _ in 0..uri_count {
                        uris.push_front(chunk.read_string()?);
                    }

                    let object_count = chunk.read_le_u32()? as usize;
                    if object_count > instances.len() {
                        return Err(InnerError::MalformedFile(
                            "Content object count exceeds column length",
                        ));
                    }
                    check_count(object_count, 4, chunk.len())?;
                    let mut objects: VecDeque<i32> =
                        chunk.read_referent_array(object_count)?.collect();

                    let external_count = chunk.read_le_u32()? as usize;
                    if external_count != 0
                        && (self.deserializer.limits.is_some()
                            || self.deserializer.reject_unresolved_references)
                    {
                        return Err(InnerError::MalformedFile(
                            "unsupported Content external references",
                        ));
                    }
                    // We are advised by Roblox to just ignore this, as it's
                    // meant for internal use. If we want to use it in the
                    // future, it's a referent array.
                    check_count(external_count, 4, chunk.len())?;
                    let external_bytes = external_count * 4;
                    chunk = &chunk[external_bytes..];
                    if !chunk.is_empty() {
                        return Err(InnerError::MalformedFile("trailing Content data"));
                    }

                    for (ty, instance) in values.zip(instances) {
                        let value = match ty {
                            0 => Content::none(),
                            1 => Content::from_uri(
                                uris.pop_back()
                                    .ok_or(InnerError::MalformedFile("missing Content URI"))?,
                            ),
                            2 => {
                                let read_value = objects.pop_front().ok_or(
                                    InnerError::MalformedFile("missing Content object reference"),
                                )?;
                                if read_value == -1 {
                                    Content::from_referent(Ref::none())
                                } else if let Some(key) = self.instance_key_by_ref.get(&read_value)
                                {
                                    Content::from_referent(key.referent)
                                } else if self.deserializer.reject_unresolved_references {
                                    return Err(InnerError::UnresolvedReference {
                                        referent: read_value,
                                    });
                                } else {
                                    Content::none()
                                }
                            }
                            n => return Err(InnerError::BadContentType(n)),
                        };
                        add_property(instance, &property, value.into())
                    }
                    if !uris.is_empty() || !objects.is_empty() {
                        return Err(InnerError::MalformedFile("unused Content entries"));
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "Content",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
            Type::AssetContentMap => match canonical_type {
                VariantType::AssetContentMap => {
                    for instance in instances {
                        let value =
                            read_asset_content_map(&mut chunk, self.deserializer.limits.is_some())?;

                        add_property(instance, &property, value.into());
                    }
                }
                invalid_type => {
                    return Err(InnerError::PropTypeMismatch {
                        type_name: type_name.to_string(),
                        prop_name,
                        valid_type_names: "AssetContentMap",
                        actual_type_name: format!("{invalid_type:?}"),
                    });
                }
            },
        }

        self.check_consumed(chunk)
    }

    #[profiling::function]
    pub(super) fn decode_prnt_chunk(&mut self, mut chunk: &[u8]) -> Result<(), InnerError> {
        let version = chunk.read_u8()?;

        if version != 0 {
            return Err(InnerError::UnknownChunkVersion {
                chunk_name: "PRNT",
                version: version as u32,
            });
        }

        let number_objects = chunk.read_le_u32()? as usize;
        check_count(number_objects, 8, chunk.len())?;
        if number_objects > self.instances.len().saturating_sub(self.parent_count) {
            return Err(InnerError::MalformedFile("PRNT exceeds instance count"));
        }

        log::trace!("PRNT chunk ({number_objects} instances)");

        let subjects = chunk.read_referent_array(number_objects)?;
        let parents = chunk.read_referent_array(number_objects)?;
        if !chunk.is_empty() {
            return Err(InnerError::MalformedFile("trailing PRNT data"));
        }

        for (id, parent_ref) in subjects.zip(parents) {
            let subject_key = self
                .instance_key_by_ref
                .get(&id)
                .ok_or(InnerError::MalformedFile("unknown PRNT subject"))?
                .key;
            if self.instances[subject_key].has_parent {
                return Err(InnerError::MalformedFile("duplicate PRNT subject"));
            }
            self.instances[subject_key].has_parent = true;
            self.parent_count += 1;
            if parent_ref == -1 {
                self.root_instance_refs.push(id);
            } else {
                let instance_key = self
                    .instance_key_by_ref
                    .get(&parent_ref)
                    .ok_or(InnerError::MalformedFile("unknown PRNT parent"))?
                    .key;
                self.instances[instance_key].children.push(id);
            }
        }

        Ok(())
    }

    #[profiling::function]
    pub(super) fn decode_end_chunk(&mut self, chunk: &[u8]) -> Result<(), InnerError> {
        log::trace!("END chunk");

        if self.deserializer.limits.is_some() {
            if chunk != b"</roblox>" {
                return Err(InnerError::MalformedFile("invalid END payload"));
            }
            // Read only one byte beyond END. Bounded decoding requires a complete
            // document, not a prefix that conceals another document or chunk.
            let mut remaining = [0];
            loop {
                match self.input.read(&mut remaining) {
                    Ok(0) => break,
                    Ok(_) => return Err(InnerError::MalformedFile("trailing input after END")),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    /// Combines together all the decoded information to build and emplace
    /// instances in our tree.
    #[profiling::function]
    pub(super) fn finish(mut self) -> Result<WeakDom, InnerError> {
        if self.instances.len() != self.header.num_instances as usize
            || self.type_infos.len() != self.header.num_types as usize
        {
            return Err(InnerError::MalformedFile(
                "declared header counts do not match INST data",
            ));
        }
        if self.parent_count != self.instances.len() {
            return Err(InnerError::MalformedFile("incomplete PRNT coverage"));
        }
        // Every participant has exactly one parent. A traversal from all roots
        // therefore visits each reachable node once; any unvisited participants
        // necessarily form or descend from a cycle. Validate before DOM insertion.
        let mut pending: VecDeque<_> = self
            .root_instance_refs
            .iter()
            .map(|&referent| (referent, 1usize))
            .collect();
        let mut visited = 0;
        while let Some((referent, depth)) = pending.pop_front() {
            if let Some(limits) = self.deserializer.limits {
                if depth > limits.max_depth {
                    return Err(InnerError::LimitExceeded {
                        resource: "instance depth",
                    });
                }
            }
            let key = self
                .instance_key_by_ref
                .get(&referent)
                .ok_or(InnerError::MalformedFile("unknown graph participant"))?
                .key;
            visited += 1;
            let next_depth = depth
                .checked_add(1)
                .ok_or(InnerError::MalformedFile("instance depth overflow"))?;
            for &child in &self.instances[key].children {
                pending.push_back((child, next_depth));
            }
        }
        if visited != self.instances.len() {
            return Err(InnerError::MalformedFile(
                "cyclic or unreachable parent graph",
            ));
        }
        self.tree.reserve(self.instances.len());
        log::trace!("Constructing tree from deserialized data");

        // Track all the instances we need to construct. Order of construction
        // is important to preserve for both determinism and sometimes
        // functionality of models we handle.
        let mut instances_to_construct = VecDeque::new();

        // Any instance with a parent of -1 will be at the top level of the
        // tree. Because of the way rbx_dom_weak generally works, we need to
        // start at the top of the tree to begin construction.
        let root_ref = self.tree.root_ref();
        for &referent in &self.root_instance_refs {
            instances_to_construct.push_back((referent, root_ref));
        }

        // Ensure we hit the global ustr lock array only once
        let empty_ustr = Ustr::default();

        while let Some((referent, parent_ref)) = instances_to_construct.pop_front() {
            // We need to drain the instances Vec in a random order without
            // disturbing the indices. Replace each instance with an impostor!
            // We guarantee this is done once by removing the key from `instance_key_by_ref`.
            let instance_key = self
                .instance_key_by_ref
                .remove(&referent)
                .ok_or(InnerError::MalformedFile("duplicate graph participant"))?
                .key;
            let impostor = Instance {
                builder: InstanceBuilder::new(empty_ustr),
                children: Vec::new(),
                has_parent: false,
                property_sources: HashMap::new(),
            };
            let instance = core::mem::replace(&mut self.instances[instance_key], impostor);
            let id = self.tree.insert(parent_ref, instance.builder);

            for referent in instance.children {
                instances_to_construct.push_back((referent, id));
            }
        }

        Ok(self.tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chunk::ChunkBuilder, core::RbxWriteExt, CompressionType, DecodeLimits};

    #[test]
    fn default_name_fanout_is_rejected_before_building_any_instance() {
        let options = Deserializer::new().limits(DecodeLimits {
            max_instances: 1023,
            max_depth: 64,
            max_chunk_bytes: 64 * 1024,
            max_total_bytes: 64 * 1024,
        });
        let header = super::super::tests::header(1, 1023);
        let mut state = DeserializerState::new(&options, header.as_slice()).unwrap();
        let mut inst = ChunkBuilder::new(b"INST", CompressionType::None);
        inst.write_le_u32(0).unwrap();
        inst.write_string(&"x".repeat(4096)).unwrap();
        inst.write_u8(0).unwrap();
        inst.write_le_u32(1023).unwrap();
        inst.write_referent_array(0..1023).unwrap();
        let mut bytes = Vec::new();
        inst.dump(&mut bytes).unwrap();
        assert!(bytes.len() < options.limits.unwrap().max_total_bytes);
        let error = state.decode_inst_chunk(&bytes[16..]).unwrap_err();
        assert!(error.to_string().contains("aggregate materialization/work"));
        assert!(state.instances.is_empty());
        assert!(state.instance_key_by_ref.is_empty());
        assert!(state.type_infos.is_empty());
    }
}
