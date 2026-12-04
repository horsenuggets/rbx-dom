mod error;
mod header;
mod state;

use std::{io::Read, str};

use rbx_dom_weak::WeakDom;
use rbx_reflection::ReflectionDatabase;

use self::state::DeserializerState;

#[cfg(any(test, feature = "unstable_text_format"))]
pub(crate) use self::header::FileHeader;

pub use self::error::Error;
pub(crate) use self::error::InnerError;

/// A configurable deserializer for Roblox binary models and places.
///
/// ## Example
/// ```no_run
/// use std::fs::File;
/// use std::io::BufReader;
///
/// use rbx_binary::Deserializer;
///
/// let input = BufReader::new(File::open("File.rbxm")?);
///
/// let deserializer = Deserializer::new();
/// let dom = deserializer.deserialize(input)?;
///
/// // rbx_binary always returns a DOM with a DataModel at the top level.
/// // To get to the instances from our file, we need to go one level deeper.
///
/// println!("Root instances in file:");
/// for &referent in dom.root().children() {
///     let instance = dom.get_by_ref(referent).unwrap();
///     println!("- {}", instance.name);
/// }
///
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// ## Configuration
///
/// A custom [`ReflectionDatabase`][ReflectionDatabase] can be specified via
/// [`reflection_database`][reflection_database].
///
/// [ReflectionDatabase]: rbx_reflection::ReflectionDatabase
/// [reflection_database]: Deserializer#method.reflection_database
pub struct Deserializer<'db> {
    database: &'db ReflectionDatabase<'db>,
    limits: Option<DecodeLimits>,
    reject_unresolved_references: bool,
}

/// Explicit resource limits for decoding untrusted binary models.
///
/// Depth counts file roots as one and excludes the synthetic DataModel root.
/// Byte limits apply to each compressed and decompressed chunk, cumulative
/// decompressed payload, and cumulative logical materialization/work charges.
/// Bounded decoding also requires supported, complete chunks and EOF after END.
/// No limits are enabled by default.
#[derive(Debug, Clone, Copy)]
pub struct DecodeLimits {
    /// Maximum number of file instances, excluding the synthetic root.
    pub max_instances: usize,
    /// Maximum nesting depth, with file roots at depth one.
    pub max_depth: usize,
    /// Maximum compressed or decompressed size of an individual chunk.
    pub max_chunk_bytes: usize,
    /// Independent maximum for cumulative decompressed payload bytes and for
    /// aggregate materialization/work charges. Charges include payload copies,
    /// instance/default-name storage, property/schema entries, temporary arrays,
    /// migrations and shared-backed owned expansion. Replaced entries are not
    /// refunded. Embedded maps use conservative input-derived entry charges.
    /// This is a logical bound, not an exact allocator/RSS or execution-time cap.
    pub max_total_bytes: usize,
}

impl<'db> Deserializer<'db> {
    /// Create a new `Deserializer` with the default settings.
    pub fn new() -> Self {
        Self {
            database: rbx_reflection_database::get().unwrap(),
            limits: None,
            reject_unresolved_references: false,
        }
    }

    /// Sets what reflection database for the deserializer to use.
    #[inline]
    pub fn reflection_database(self, database: &'db ReflectionDatabase<'db>) -> Self {
        Self { database, ..self }
    }

    /// Enables explicit resource limits for this deserializer.
    #[inline]
    pub fn limits(self, limits: DecodeLimits) -> Self {
        Self {
            limits: Some(limits),
            ..self
        }
    }

    /// Rejects non-null Ref and Content references to undeclared instances.
    ///
    /// By default, unresolved references become null for compatibility.
    #[inline]
    pub fn reject_unresolved_references(self, reject: bool) -> Self {
        Self {
            reject_unresolved_references: reject,
            ..self
        }
    }

    /// Deserialize a Roblox binary model or place from the given stream using
    /// this deserializer.
    pub fn deserialize<R: Read>(&self, reader: R) -> Result<WeakDom, Error> {
        profiling::scope!("rbx_binary::deserialize");

        let mut deserializer = DeserializerState::new(self, reader)?;

        loop {
            let chunk = deserializer.next_chunk()?;

            match &chunk.name {
                b"META" => deserializer.decode_meta_chunk(&chunk.data)?,
                b"SSTR" => deserializer.decode_sstr_chunk(&chunk.data)?,
                b"INST" => deserializer.decode_inst_chunk(&chunk.data)?,
                b"PROP" => deserializer.decode_prop_chunk(&chunk.data)?,
                b"PRNT" => deserializer.decode_prnt_chunk(&chunk.data)?,
                b"END\0" => {
                    deserializer.decode_end_chunk(&chunk.data)?;
                    break;
                }
                _ if self.limits.is_some() => {
                    return Err(InnerError::MalformedFile("unknown chunk format").into());
                }
                _ => match str::from_utf8(&chunk.name) {
                    Ok(name) => log::info!("Unknown binary chunk name {name}"),
                    Err(_) => log::info!("Unknown binary chunk name {:?}", chunk.name),
                },
            }
        }

        Ok(deserializer.finish()?)
    }
}

impl Default for Deserializer<'_> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rbx_dom_weak::types::{Content, Ref, Variant};

    use crate::{
        chunk::ChunkBuilder,
        core::{RbxWriteExt, FILE_MAGIC_HEADER, FILE_SIGNATURE, FILE_VERSION},
        types::Type,
        CompressionType,
    };

    use super::*;

    fn limits() -> DecodeLimits {
        DecodeLimits {
            max_instances: 3,
            max_depth: 2,
            max_chunk_bytes: 1024,
            max_total_bytes: 2048,
        }
    }

    pub(super) fn header(types: u32, instances: u32) -> Vec<u8> {
        let mut file = Vec::new();
        file.extend_from_slice(FILE_MAGIC_HEADER);
        file.extend_from_slice(FILE_SIGNATURE);
        file.write_le_u16(FILE_VERSION).unwrap();
        file.write_le_u32(types).unwrap();
        file.write_le_u32(instances).unwrap();
        file.extend_from_slice(&[0; 8]);
        file
    }

    fn append_chunk(file: &mut Vec<u8>, name: &'static [u8], data: &[u8]) {
        let mut chunk = ChunkBuilder::new(name, CompressionType::None);
        chunk.write_all(data).unwrap();
        chunk.dump(file).unwrap();
    }

    fn model(
        ids: &[i32],
        subjects: &[i32],
        parents: &[i32],
        prop: Option<(Type, &[u8])>,
    ) -> Vec<u8> {
        named_model("DecoderFixture", "Value", ids, subjects, parents, prop)
    }

    fn named_model(
        class: &str,
        property: &str,
        ids: &[i32],
        subjects: &[i32],
        parents: &[i32],
        prop: Option<(Type, &[u8])>,
    ) -> Vec<u8> {
        let mut file = header(1, ids.len() as u32);
        let mut inst = ChunkBuilder::new(b"INST", CompressionType::None);
        inst.write_le_u32(0).unwrap();
        inst.write_string(class).unwrap();
        inst.write_u8(0).unwrap();
        inst.write_le_u32(ids.len() as u32).unwrap();
        inst.write_referent_array(ids.iter().copied()).unwrap();
        inst.dump(&mut file).unwrap();
        if let Some((ty, data)) = prop {
            let mut chunk = ChunkBuilder::new(b"PROP", CompressionType::None);
            chunk.write_le_u32(0).unwrap();
            chunk.write_string(property).unwrap();
            chunk.write_u8(ty as u8).unwrap();
            chunk.write_all(data).unwrap();
            chunk.dump(&mut file).unwrap();
        }
        let mut prnt = ChunkBuilder::new(b"PRNT", CompressionType::None);
        prnt.write_u8(0).unwrap();
        prnt.write_le_u32(subjects.len() as u32).unwrap();
        prnt.write_referent_array(subjects.iter().copied()).unwrap();
        prnt.write_referent_array(parents.iter().copied()).unwrap();
        prnt.dump(&mut file).unwrap();
        append_chunk(&mut file, b"END\0", b"</roblox>");
        file
    }

    fn referents(values: &[i32]) -> Vec<u8> {
        let mut chunk = ChunkBuilder::new(b"TEST", CompressionType::None);
        chunk.write_referent_array(values.iter().copied()).unwrap();
        let mut bytes = Vec::new();
        chunk.dump(&mut bytes).unwrap();
        bytes[16..].to_vec()
    }

    #[test]
    fn limits_validate_counts_and_depth_without_changing_default_options() {
        let options = Deserializer::new()
            .limits(limits())
            .reject_unresolved_references(true)
            .reflection_database(rbx_reflection_database::get().unwrap());
        assert!(options.limits.is_some());
        assert!(options.reject_unresolved_references);
        assert!(Deserializer::new().limits.is_none());
        assert!(!Deserializer::new().reject_unresolved_references);
        for file in [header(1, u32::MAX), header(u32::MAX, 1)] {
            let error = options.deserialize(file.as_slice()).unwrap_err();
            assert!(error.to_string().contains("header instance/type count"));
        }
        let file = model(&[0, 1, 2], &[0, 1, 2], &[-1, 0, 1], None);
        assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
        assert!(options
            .deserialize(file.as_slice())
            .unwrap_err()
            .to_string()
            .contains("depth"));
        let file = model(&[0, 1], &[0, 1], &[-1, 0], None);
        assert!(options.deserialize(file.as_slice()).is_ok());
        let zero_depth = DecodeLimits {
            max_depth: 0,
            ..limits()
        };
        let file = model(&[0], &[0], &[-1], None);
        assert!(Deserializer::new()
            .limits(zero_depth)
            .deserialize(file.as_slice())
            .is_err());
        assert!(Deserializer::new()
            .limits(zero_depth)
            .deserialize(model(&[], &[], &[], None).as_slice())
            .is_ok());
    }

    #[test]
    fn malformed_parent_graphs_and_declared_counts_are_rejected() {
        for (subjects, parents) in [
            (vec![0], vec![-1]),        // Missing participant.
            (vec![0, 0], vec![-1, -1]), // Duplicate participant.
            (vec![0, 9], vec![-1, 0]),  // Unknown subject.
            (vec![0, 1], vec![-1, 9]),  // Unknown parent.
            (vec![0, 1], vec![0, -1]),  // Self cycle.
            (vec![0, 1], vec![1, 0]),   // Cycle with no roots.
        ] {
            let file = model(&[0, 1], &subjects, &parents, None);
            assert!(Deserializer::new().deserialize(file.as_slice()).is_err());
        }
        // A valid root must not conceal a disconnected cycle.
        let file = model(&[0, 1, 2], &[0, 1, 2], &[-1, 2, 1], None);
        assert!(Deserializer::new().deserialize(file.as_slice()).is_err());
        let file = model(&[0, 1], &[1, 0], &[0, -1], None);
        let dom = Deserializer::new()
            .limits(limits())
            .deserialize(file.as_slice())
            .unwrap();
        assert_eq!(dom.root().children().len(), 1);
        assert_eq!(
            dom.get_by_ref(dom.root().children()[0])
                .unwrap()
                .children()
                .len(),
            1
        );
        for (types, instances) in [(2u32, 2u32), (1, 1), (1, 3)] {
            let mut file = model(&[0, 1], &[0, 1], &[-1, 0], None);
            file[16..20].copy_from_slice(&types.to_le_bytes());
            file[20..24].copy_from_slice(&instances.to_le_bytes());
            assert!(Deserializer::new().deserialize(file.as_slice()).is_err());
        }
    }

    #[test]
    fn unresolved_refs_and_content_objects_are_opt_in_errors() {
        for ty in [Type::Ref, Type::Content] {
            for target in [-1, -2, 77, 1] {
                let mut data = Vec::new();
                if ty == Type::Content {
                    // Interleaved source discriminants, followed by URI/object pools.
                    data.extend_from_slice(&[0, 0, 0, 4]);
                    data.write_le_u32(0).unwrap();
                    data.write_le_u32(1).unwrap();
                }
                data.extend(referents(&[target]));
                if ty == Type::Content {
                    data.write_le_u32(0).unwrap();
                }
                let file = model(&[1], &[1], &[-1], Some((ty, &data)));
                let ordinary = Deserializer::new().deserialize(file.as_slice()).unwrap();
                let strict = Deserializer::new()
                    .reject_unresolved_references(true)
                    .deserialize(file.as_slice());
                let instance = ordinary.get_by_ref(ordinary.root().children()[0]).unwrap();
                if target == -2 || target == 77 {
                    assert!(strict
                        .unwrap_err()
                        .to_string()
                        .contains("Unresolved non-null"));
                    let expected = if ty == Type::Ref {
                        Variant::Ref(Ref::none())
                    } else {
                        Variant::Content(Content::none())
                    };
                    assert_eq!(instance.properties.get(&"Value".into()), Some(&expected));
                } else {
                    let strict = strict.unwrap();
                    let instance = strict.get_by_ref(strict.root().children()[0]).unwrap();
                    let referent = if target == -1 {
                        Ref::none()
                    } else {
                        instance.referent()
                    };
                    let expected = if ty == Type::Ref {
                        Variant::Ref(referent)
                    } else {
                        Variant::Content(Content::from_referent(referent))
                    };
                    assert_eq!(instance.properties.get(&"Value".into()), Some(&expected));
                    if target == -1 {
                        let instance = ordinary.get_by_ref(ordinary.root().children()[0]).unwrap();
                        assert_eq!(instance.properties.get(&"Value".into()), Some(&expected));
                    }
                }
            }
        }
    }

    #[test]
    fn content_objects_keep_column_order() {
        let mut data = vec![0, 0, 0, 0, 0, 0, 4, 4];
        data.write_le_u32(0).unwrap();
        data.write_le_u32(2).unwrap();
        data.extend(referents(&[0, 1]));
        data.write_le_u32(0).unwrap();
        let file = model(&[0, 1], &[0, 1], &[-1, -1], Some((Type::Content, &data)));
        let dom = Deserializer::new()
            .reject_unresolved_references(true)
            .deserialize(file.as_slice())
            .unwrap();
        for &referent in dom.root().children() {
            let instance = dom.get_by_ref(referent).unwrap();
            assert_eq!(
                instance.properties.get(&"Value".into()),
                Some(&Variant::Content(Content::from_referent(referent)))
            );
        }
    }

    #[test]
    fn declared_variable_counts_are_checked_before_allocation() {
        for name in [b"META", b"SSTR"] {
            let mut file = header(0, 0);
            let mut data = Vec::new();
            if name == b"SSTR" {
                data.write_le_u32(0).unwrap();
            }
            data.write_le_u32(u32::MAX).unwrap();
            append_chunk(&mut file, name, &data);
            assert!(Deserializer::new()
                .limits(limits())
                .deserialize(file.as_slice())
                .is_err());
        }
        for ty in [Type::NumberSequence, Type::ColorSequence] {
            let data = u32::MAX.to_le_bytes();
            let file = model(&[0], &[0], &[-1], Some((ty, &data)));
            assert!(Deserializer::new()
                .limits(limits())
                .deserialize(file.as_slice())
                .is_err());
        }
        // Each Content pool count is independently untrusted.
        for pool in 0..3 {
            let mut data = vec![0, 0, 0, 0];
            for _ in 0..pool {
                data.write_le_u32(0).unwrap();
            }
            data.write_le_u32(u32::MAX).unwrap();
            let file = model(&[0], &[0], &[-1], Some((Type::Content, &data)));
            assert!(Deserializer::new()
                .limits(limits())
                .deserialize(file.as_slice())
                .is_err());
        }
        // A Content object discriminant without a pool entry used to panic.
        let mut data = vec![0, 0, 0, 4];
        for _ in 0..3 {
            data.write_le_u32(0).unwrap();
        }
        let file = model(&[0], &[0], &[-1], Some((Type::Content, &data)));
        assert!(Deserializer::new().deserialize(file.as_slice()).is_err());
    }

    #[test]
    fn strict_options_do_not_skip_name_or_nonserializing_reference_payloads() {
        let zero_ref = referents(&[0]);
        for property in ["Name", "Parent"] {
            let file = named_model(
                "Part",
                property,
                &[1],
                &[1],
                &[-1],
                Some((Type::Ref, &zero_ref)),
            );
            // Legacy Name treats zero as an empty string length, while Parent is
            // ignored by reflection. Neither is a reference-validation escape.
            assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
            for options in [
                Deserializer::new().reject_unresolved_references(true),
                Deserializer::new().limits(limits()),
            ] {
                assert!(options.deserialize(file.as_slice()).is_err());
            }
        }
        let file = named_model(
            "Part",
            "Parent",
            &[1],
            &[1],
            &[-1],
            Some((Type::Bool, &[0])),
        );
        assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
        assert!(Deserializer::new()
            .limits(limits())
            .deserialize(file.as_slice())
            .is_err());
    }

    #[test]
    fn bounded_decoding_requires_complete_chunks_and_input() {
        let options = Deserializer::new().limits(limits());
        for (ty, data) in [
            (Type::Bool, vec![1, 0xaa, 0xbb]),
            (Type::String, vec![0, 0, 0, 0, 0xaa, 0xbb]),
        ] {
            let file = named_model(
                "DecoderFixture",
                if ty == Type::String { "Name" } else { "Value" },
                &[0],
                &[0],
                &[-1],
                Some((ty, &data)),
            );
            assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
            assert!(options
                .deserialize(file.as_slice())
                .unwrap_err()
                .to_string()
                .contains("trailing chunk data"));
        }
        for name in [b"META", b"SSTR"] {
            let mut file = header(0, 0);
            let mut data = vec![0; if name == b"SSTR" { 8 } else { 4 }];
            data.push(0xaa);
            append_chunk(&mut file, name, &data);
            append_chunk(&mut file, b"END\0", b"</roblox>");
            assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
            assert!(options
                .deserialize(file.as_slice())
                .unwrap_err()
                .to_string()
                .contains("trailing chunk data"));
        }
        let mut file = model(&[0], &[0], &[-1], None);
        file.extend_from_slice(&[0; 24]);
        assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
        assert!(options
            .deserialize(file.as_slice())
            .unwrap_err()
            .to_string()
            .contains("trailing input after END"));
        let mut file = header(0, 0);
        append_chunk(&mut file, b"END\0", b"</roblox>junk");
        assert!(options
            .deserialize(file.as_slice())
            .unwrap_err()
            .to_string()
            .contains("invalid END payload"));
    }

    #[test]
    fn bounded_decoding_requires_valid_complete_embedded_values() {
        let options = Deserializer::new()
            .limits(DecodeLimits {
                max_total_bytes: 64 * 1024,
                ..limits()
            })
            .reject_unresolved_references(true);
        for (class, property, payload, expected) in [
            (
                "Folder",
                "AttributesSerialize",
                &[0, 0, 0, 0, 0xaa][..],
                "trailing Attributes data",
            ),
            (
                "Folder",
                "AttributesSerialize",
                &[1, 0, 0, 0][..],
                "invalid Attributes data",
            ),
            (
                "Terrain",
                "MaterialColors",
                &[0][..],
                "invalid MaterialColors data",
            ),
        ] {
            let mut data = Vec::new();
            data.write_binary_string(payload).unwrap();
            let file = named_model(
                class,
                property,
                &[0],
                &[0],
                &[-1],
                Some((Type::String, &data)),
            );
            assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
            assert!(options
                .deserialize(file.as_slice())
                .unwrap_err()
                .to_string()
                .contains(expected));
        }
        for (class, property, payload) in [
            ("Folder", "AttributesSerialize", vec![0; 4]),
            ("Terrain", "MaterialColors", vec![0; 69]),
        ] {
            let mut data = Vec::new();
            data.write_binary_string(&payload).unwrap();
            let file = named_model(
                class,
                property,
                &[0],
                &[0],
                &[-1],
                Some((Type::String, &data)),
            );
            assert!(options.deserialize(file.as_slice()).is_ok());
        }
    }

    #[test]
    fn bounded_asset_content_map_rejects_unknown_flags() {
        let options = Deserializer::new()
            .limits(limits())
            .reject_unresolved_references(true);
        let file = model(&[0], &[0], &[-1], Some((Type::AssetContentMap, &[0x80])));
        assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
        assert!(options
            .deserialize(file.as_slice())
            .unwrap_err()
            .to_string()
            .contains("unknown AssetContentMap flags"));
        let file = model(&[0], &[0], &[-1], Some((Type::AssetContentMap, &[0])));
        assert!(options.deserialize(file.as_slice()).is_ok());
    }

    #[test]
    fn shared_tags_expansion_and_repeated_columns_are_bounded() {
        let bound = DecodeLimits {
            max_instances: 64,
            max_depth: 64,
            max_chunk_bytes: 64 * 1024,
            max_total_bytes: 64 * 1024,
        };
        // The first input amplifies owned bytes; the second amplifies String
        // cells while the aggregate owned tag bytes still fit in the limit.
        for tags in [vec![b'x'; 4096], b"a\0".repeat(512)] {
            let mut file = header(1, 16);
            let mut sstr = vec![0; 4];
            sstr.write_le_u32(1).unwrap();
            sstr.extend_from_slice(&[0; 16]);
            sstr.write_binary_string(&tags).unwrap();
            append_chunk(&mut file, b"SSTR", &sstr);
            let ids: Vec<_> = (0..16).collect();
            let indices = vec![0; 16 * 4];
            let body = named_model(
                "Folder",
                "Tags",
                &ids,
                &ids,
                &[-1; 16],
                Some((Type::SharedString, &indices)),
            );
            file.extend_from_slice(&body[32..]);
            assert!(file.len() < bound.max_total_bytes);
            let ordinary = Deserializer::new().deserialize(file.as_slice()).unwrap();
            assert_eq!(ordinary.root().children().len(), 16);
            assert!(Deserializer::new()
                .limits(bound)
                .deserialize(file.as_slice())
                .unwrap_err()
                .to_string()
                .contains("aggregate materialization/work"));
        }
        let file = model(&[0], &[0], &[-1], Some((Type::Bool, &[1])));
        // Insert a repeated column immediately before END. Ordinary decoding
        // retains its historical last-value behavior; bounded decoding refuses it.
        let mut repeated = file[..file.len() - 25].to_vec();
        let mut prop = Vec::new();
        prop.write_le_u32(0).unwrap();
        prop.write_string("Value").unwrap();
        prop.write_u8(Type::Bool as u8).unwrap();
        prop.write_u8(0).unwrap();
        append_chunk(&mut repeated, b"PROP", &prop);
        append_chunk(&mut repeated, b"END\0", b"</roblox>");
        assert!(Deserializer::new().deserialize(repeated.as_slice()).is_ok());
        assert!(Deserializer::new()
            .limits(bound)
            .deserialize(repeated.as_slice())
            .unwrap_err()
            .to_string()
            .contains("duplicate PROP column"));

        let ids: Vec<_> = (0..16).collect();
        let file = model(&ids, &ids, &[-1; 16], None);
        let mut columns = file[..file.len() - 25].to_vec();
        for index in 0..40 {
            let mut prop = Vec::new();
            prop.write_le_u32(0).unwrap();
            prop.write_string(&format!("Value{index}")).unwrap();
            prop.write_u8(Type::Bool as u8).unwrap();
            prop.extend_from_slice(&[1; 16]);
            append_chunk(&mut columns, b"PROP", &prop);
        }
        append_chunk(&mut columns, b"END\0", b"</roblox>");
        assert!(columns.len() < bound.max_total_bytes);
        assert!(Deserializer::new().deserialize(columns.as_slice()).is_ok());
        assert!(Deserializer::new()
            .limits(bound)
            .deserialize(columns.as_slice())
            .unwrap_err()
            .to_string()
            .contains("aggregate materialization/work"));
    }

    #[test]
    fn embedded_attribute_entry_expansion_is_bounded() {
        let mut attributes = rbx_dom_weak::types::Attributes::new();
        for index in 0..32 {
            attributes.insert(format!("Flag{index}"), true.into());
        }
        let mut encoded = Vec::new();
        attributes.to_writer(&mut encoded).unwrap();
        let mut data = Vec::new();
        data.write_binary_string(&encoded).unwrap();
        let file = named_model(
            "Folder",
            "AttributesSerialize",
            &[0],
            &[0],
            &[-1],
            Some((Type::String, &data)),
        );
        let bound = DecodeLimits {
            max_total_bytes: 16 * 1024,
            ..limits()
        };
        assert!(file.len() < bound.max_total_bytes);
        assert!(Deserializer::new().deserialize(file.as_slice()).is_ok());
        assert!(Deserializer::new()
            .limits(bound)
            .deserialize(file.as_slice())
            .unwrap_err()
            .to_string()
            .contains("aggregate materialization/work"));
    }

    #[test]
    fn existing_model_fixtures_decode_with_strict_capture_limits() {
        let options = Deserializer::new()
            .reject_unresolved_references(true)
            .limits(DecodeLimits {
                max_instances: 1023,
                max_depth: 64,
                max_chunk_bytes: 64 * 1024 * 1024,
                max_total_bytes: 64 * 1024 * 1024,
            });
        let models = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-files/models");
        let mut count = 0;
        for directory in std::fs::read_dir(models).unwrap() {
            let file = directory.unwrap().path().join("binary.rbxm");
            if file.is_file() {
                options
                    .deserialize(std::fs::File::open(&file).unwrap())
                    .unwrap_or_else(|error| panic!("{} failed with {}", file.display(), error));
                count += 1;
            }
        }
        assert!(count > 0);
        eprintln!("Decoded {count} existing model fixtures with strict capture limits.");
    }
}
