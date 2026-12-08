use rbx_dom_weak::{
    types::{
        AssetContentMap, BrickColor, CFrame, Color3, Color3uint8, ColorSequence,
        ColorSequenceKeypoint, Content, Enum, Font, NetAssetRef, NumberSequence,
        NumberSequenceKeypoint, Ref, Region3, SharedString, Tags, UDim, Variant, VariantType,
        Vector3,
    },
    InstanceBuilder, WeakDom,
};

use rbx_reflection::{
    ClassDescriptor, DataType, DefaultCaptureStatus, DefaultPropertyEvidence,
    DefaultUnavailableReason, PropertyDescriptor, PropertyKind, PropertySerialization,
    ReflectionDatabase,
};

use crate::{
    text_deserializer::{DecodedChunk, DecodedModel},
    to_writer, Deserializer, Serializer,
};

fn reverse_property_chunks(input: &[u8]) -> Vec<u8> {
    use std::io::Cursor;

    use crate::{chunk::Chunk, deserializer::FileHeader};

    let mut reader = Cursor::new(input);
    FileHeader::decode(&mut reader).unwrap();
    let mut reordered = input[..reader.position() as usize].to_vec();
    let mut chunks = Vec::new();
    let mut properties = Vec::new();
    loop {
        let start = reader.position() as usize;
        let chunk = Chunk::decode(&mut reader).unwrap();
        let bytes = &input[start..reader.position() as usize];
        if chunk.name == *b"PROP" {
            properties.push(bytes);
        }
        chunks.push((chunk.name, bytes));
        if chunk.name == *b"END\0" {
            break;
        }
    }
    for (name, bytes) in chunks {
        reordered.extend_from_slice(if name == *b"PROP" {
            properties.pop().unwrap()
        } else {
            bytes
        });
    }
    reordered
}

#[test]
fn decal_color_map_aliases_preserve_native_texture_content() {
    let raw_database = ReflectionDatabase::new();
    for class in ["Decal", "Texture"] {
        for (source_name, source_value) in [
            ("ColorMap", Variant::ContentId("rbxassetid://123".into())),
            (
                "ColorMapContent",
                Variant::Content(Content::from_uri("rbxassetid://123")),
            ),
            ("Texture", Variant::ContentId("rbxassetid://123".into())),
        ] {
            let tree = WeakDom::new(
                InstanceBuilder::new("Folder").with_children([
                    InstanceBuilder::new(class).with_property(source_name, source_value.clone()),
                    InstanceBuilder::new(class)
                        .with_property(source_name, source_value)
                        .with_property("TextureContent", Content::from_uri("rbxassetid://456")),
                ]),
            );
            let mut buffer = Vec::new();
            to_writer(&mut buffer, &tree, tree.root().children()).unwrap();
            let decoded = Deserializer::new()
                .reflection_database(&raw_database)
                .deserialize(buffer.as_slice())
                .unwrap();
            for (referent, uri) in decoded
                .root()
                .children()
                .iter()
                .zip(["rbxassetid://123", "rbxassetid://456"])
            {
                let instance = decoded.get_by_ref(*referent).unwrap();
                assert_eq!(instance.class.as_str(), class);
                assert_eq!(
                    instance.properties.get(&"TextureContent".into()),
                    Some(&Variant::Content(Content::from_uri(uri))),
                    "{class}.{source_name}"
                );
                for legacy_name in ["ColorMap", "ColorMapContent", "Texture"] {
                    assert!(!instance.properties.contains_key(&legacy_name.into()));
                }
            }
        }
    }
}

#[test]
fn decal_alias_precedence_preserves_authored_content() {
    let raw_database = ReflectionDatabase::new();
    for class in ["Decal", "Texture"] {
        let tree = WeakDom::new(
            InstanceBuilder::new("Folder").with_children([
                InstanceBuilder::new(class)
                    .with_property("ColorMap", Variant::ContentId("rbxassetid://123".into()))
                    .with_property("Texture", Variant::ContentId("rbxassetid://456".into())),
                InstanceBuilder::new(class)
                    .with_property("Texture", Variant::ContentId("rbxassetid://456".into()))
                    .with_property("ColorMap", Variant::ContentId("rbxassetid://123".into())),
                InstanceBuilder::new(class)
                    .with_property("ColorMapContent", Content::from_uri("rbxassetid://456"))
                    .with_property("Texture", Variant::ContentId("rbxassetid://123".into())),
                InstanceBuilder::new(class)
                    .with_property("ColorMap", Variant::ContentId("rbxassetid://123".into()))
                    .with_property("ColorMapContent", Content::from_uri("rbxassetid://456"))
                    .with_property("Texture", Variant::ContentId("rbxassetid://789".into())),
                InstanceBuilder::new(class)
                    .with_property("TextureContent", Content::from_uri("rbxassetid://456"))
                    .with_property("ColorMapContent", Content::from_uri("rbxassetid://123")),
            ]),
        );
        let bundled_database = rbx_reflection_database::get().unwrap();
        for (writer_database, reader_database, reverse_properties) in [
            (bundled_database, &raw_database, false),
            (&raw_database, bundled_database, false),
            (&raw_database, bundled_database, true),
        ] {
            let mut buffer = Vec::new();
            Serializer::new()
                .reflection_database(writer_database)
                .serialize(&mut buffer, &tree, tree.root().children())
                .unwrap();
            if reverse_properties {
                buffer = reverse_property_chunks(&buffer);
            }
            let decoded = Deserializer::new()
                .reflection_database(reader_database)
                .deserialize(buffer.as_slice())
                .unwrap();
            for referent in decoded.root().children() {
                let instance = decoded.get_by_ref(*referent).unwrap();
                assert_eq!(
                    instance.properties.get(&"TextureContent".into()),
                    Some(&Variant::Content(Content::from_uri("rbxassetid://456"))),
                    "{class}"
                );
            }
        }
    }
}

#[test]
fn invalid_migration_targets_return_errors_before_writing() {
    for missing_target in [false, true] {
        let mut database = rbx_reflection_database::get().unwrap().clone();
        let decal = database.classes.get_mut("Decal").unwrap();
        if missing_target {
            decal.properties.remove("TextureContent");
        } else {
            decal.properties.get_mut("TextureContent").unwrap().kind = PropertyKind::Canonical {
                serialization: PropertySerialization::DoesNotSerialize,
            };
        }
        let tree = WeakDom::new(
            InstanceBuilder::new("Decal")
                .with_property("Texture", Variant::ContentId("rbxassetid://123".into())),
        );
        let mut output = Vec::new();
        let error = Serializer::new()
            .reflection_database(&database)
            .serialize(&mut output, &tree, &[tree.root_ref()])
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Migration for Decal.Texture targets TextureContent, which has no serializable property descriptor."
        );
        assert!(output.is_empty());
    }
}

#[test]
fn historical_input_sink_roundtrips_without_defaulting_absent_values() {
    let bundled_database = rbx_reflection_database::get().unwrap();
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([
        InstanceBuilder::new("Frame").with_property("InputSink", Enum::from_u32(100)),
        InstanceBuilder::new("TextLabel"),
    ]));
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(bundled_database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    let decoded = Deserializer::new()
        .reflection_database(bundled_database)
        .deserialize(buffer.as_slice())
        .unwrap();
    let frame = decoded.get_by_ref(decoded.root().children()[0]).unwrap();
    assert_eq!(
        frame.properties.get(&"InputSink".into()),
        Some(&Enum::from_u32(100).into())
    );
    let label = decoded.get_by_ref(decoded.root().children()[1]).unwrap();
    assert!(!label.properties.contains_key(&"InputSink".into()));
}

#[test]
fn historical_collision_mode_migrates_with_explicit_target_precedence() {
    let bundled_database = rbx_reflection_database::get().unwrap();
    // An empty reflection database lets the maintained writer emit historical
    // field names without applying the new migration before the reader sees them.
    let historical = ReflectionDatabase::new();
    for (source, target, reverse_properties) in [
        (2, None, false),
        (2, Some(1), false),
        (2, Some(1), true),
        (u32::MAX, None, false),
    ] {
        let mut builder = InstanceBuilder::new("AvatarCollisionRules")
            .with_property("HitAndTouchDetectionMode", Enum::from_u32(source));
        if let Some(target) = target {
            builder = builder.with_property("TouchAndQueryDetectionMode", Enum::from_u32(target));
        }
        let tree = WeakDom::new(InstanceBuilder::new("Folder").with_child(builder));
        let expected = Variant::Enum(Enum::from_u32(target.unwrap_or(source)));
        let mut legacy = Vec::new();
        Serializer::new()
            .reflection_database(&historical)
            .serialize(&mut legacy, &tree, tree.root().children())
            .unwrap();

        if reverse_properties {
            // Reorder complete PROP chunks decoded by the existing chunk reader,
            // not a second codec. This exercises both actual wire orderings.
            legacy = reverse_property_chunks(&legacy);
        }

        let decoded = Deserializer::new()
            .reflection_database(bundled_database)
            .deserialize(legacy.as_slice())
            .unwrap();
        let rules = decoded.get_by_ref(decoded.root().children()[0]).unwrap();
        assert_eq!(
            rules.properties.get(&"TouchAndQueryDetectionMode".into()),
            Some(&expected)
        );
        assert!(!rules
            .properties
            .contains_key(&"HitAndTouchDetectionMode".into()));

        // Validate migration by the writer independently of migration by the reader.
        for input in [&tree, &decoded] {
            let mut encoded = Vec::new();
            Serializer::new()
                .reflection_database(bundled_database)
                .serialize(&mut encoded, input, input.root().children())
                .unwrap();
            let written = Deserializer::new()
                .reflection_database(&historical)
                .deserialize(encoded.as_slice())
                .unwrap();
            let rules = written.get_by_ref(written.root().children()[0]).unwrap();
            assert_eq!(
                rules.properties.get(&"TouchAndQueryDetectionMode".into()),
                Some(&expected)
            );
            assert!(!rules
                .properties
                .contains_key(&"HitAndTouchDetectionMode".into()));
        }
    }
}

#[test]
fn historical_enum_migration_rejects_non_enum_values() {
    let bundled_database = rbx_reflection_database::get().unwrap();
    let PropertyKind::Canonical {
        serialization: PropertySerialization::Migrate(migration),
    } = &bundled_database.classes["AvatarCollisionRules"].properties["HitAndTouchDetectionMode"]
        .kind
    else {
        panic!("expected an enum migration");
    };
    assert!(matches!(
        migration.perform(&Variant::Int32(2)),
        Err(rbx_reflection::MigrationError::InvalidTypeForMigration {
            migration: rbx_reflection::MigrationOperation::EnumToEnum,
            expected: "Enum",
            actual: Variant::Int32(2),
        })
    ));
}

/// A basic test to make sure we can serialize the simplest instance: a Folder.
#[test]
fn just_folder() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder"));
    let mut buffer = Vec::new();

    to_writer(&mut buffer, &tree, &[tree.root_ref()]).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

/// Ensures that a tree containing some instances with a value and others
/// without will use the concrete class's captured default value.
#[test]
fn partially_present() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(vec![
        // This instance's `Value` property should be preserved.
        InstanceBuilder::new("StringValue").with_property("Value", "Hello"),
        // This instance's `Value` property should be the empty string.
        InstanceBuilder::new("StringValue"),
    ]));

    let root_refs = tree.root().children();

    let mut buffer = Vec::new();
    to_writer(&mut buffer, &tree, root_refs).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

#[test]
fn unavailable_defaults_preserve_present_empty_and_absent_properties() {
    let database = rbx_reflection_database::get().unwrap();
    for (class, property, value, empty) in [
        (
            "Folder",
            "Tags",
            Variant::Tags(Tags::from(vec!["Authored".to_owned()])),
            Variant::Tags(Tags::new()),
        ),
        (
            "MaterialVariant",
            "TexturePackContent",
            Variant::Content(Content::from_uri("rbxasset://authored-texture-pack")),
            Variant::Content(Content::none()),
        ),
    ] {
        assert!(matches!(
            database.classes[class].concrete_default(property),
            DefaultPropertyEvidence::Unknown(_)
        ));
        for missing_first in [true, false] {
            let mut children = vec![
                InstanceBuilder::new(class).with_name("Missing"),
                InstanceBuilder::new(class)
                    .with_name("Authored")
                    .with_property(property, value.clone()),
                InstanceBuilder::new(class)
                    .with_name("Empty")
                    .with_property(property, empty.clone()),
            ];
            if !missing_first {
                children.reverse();
            }
            let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
            let mut buffer = Vec::new();
            to_writer(&mut buffer, &tree, tree.root().children()).unwrap();
            let model = DecodedModel::from_reader(buffer.as_slice());
            assert_eq!(model.num_types, 2);
            assert_eq!(model.num_instances, 3);
            let groups: Vec<_> = model
                .chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    DecodedChunk::Inst {
                        type_name,
                        referents,
                        ..
                    } => {
                        assert_eq!(type_name, class);
                        Some(referents.len())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(groups.len(), 2);
            assert!(groups.contains(&1) && groups.contains(&2));

            let decoded = Deserializer::new().deserialize(buffer.as_slice()).unwrap();
            for (&before, &after) in tree.root().children().iter().zip(decoded.root().children()) {
                let original = tree.get_by_ref(before).unwrap();
                let instance = decoded.get_by_ref(after).unwrap();
                assert_eq!(instance.name, original.name);
                assert_eq!(instance.class, original.class);
                assert_eq!(
                    instance.properties.get(&property.into()),
                    original.properties.get(&property.into())
                );
            }
        }
    }
}

#[test]
fn presence_groups_preserve_links_shared_strings_order_and_determinism() {
    let mut previous = None;
    for reverse_properties in [false, true, false] {
        let tagged = || InstanceBuilder::new("Folder").with_property("Tags", Tags::new());
        let mut tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([
            tagged().with_name("Parent").with_children([
                InstanceBuilder::new("Folder").with_name("First"),
                tagged().with_name("Second"),
            ]),
            InstanceBuilder::new("Folder").with_name("Sibling"),
        ]));
        let parent = tree.root().children()[0];
        let sibling = tree.root().children()[1];
        let first = tree.get_by_ref(parent).unwrap().children()[0];
        let second = tree.get_by_ref(parent).unwrap().children()[1];
        let referents = [parent, first, second, sibling];
        for (index, &referent) in referents.iter().enumerate() {
            let target = referents[(index + 1) % referents.len()];
            let mut properties = vec![
                ("Link", Variant::Ref(target)),
                (
                    "ObjectLink",
                    Variant::Content(Content::from_referent(target)),
                ),
                (
                    "Shared",
                    Variant::SharedString(SharedString::new(vec![index as u8 % 2])),
                ),
            ];
            if reverse_properties {
                properties.reverse();
            }
            for (name, value) in properties {
                tree.get_by_ref_mut(referent)
                    .unwrap()
                    .properties
                    .insert(name.into(), value);
            }
        }
        let mut buffer = Vec::new();
        to_writer(&mut buffer, &tree, tree.root().children()).unwrap();
        if let Some(previous) = &previous {
            assert_eq!(&buffer, previous);
        }
        previous = Some(buffer.clone());
        let model = DecodedModel::from_reader(buffer.as_slice());
        assert_eq!(model.num_types, 2);
        assert_eq!(model.num_instances, 4);
        let mut groups = Vec::new();
        for chunk in &model.chunks {
            match chunk {
                DecodedChunk::Inst {
                    type_name,
                    referents,
                    ..
                } => {
                    assert_eq!(type_name, "Folder");
                    groups.push(referents.clone());
                }
                DecodedChunk::Prnt {
                    links, remaining, ..
                } => {
                    assert_eq!(links, &[(0, 2), (1, 2), (2, -1), (3, -1)]);
                    assert!(remaining.is_empty());
                }
                DecodedChunk::Sstr {
                    entries, remaining, ..
                } => {
                    assert_eq!(entries.len(), 2);
                    assert!(entries[0].hash() < entries[1].hash());
                    assert!(remaining.is_empty());
                }
                _ => {}
            }
        }
        assert_eq!(groups.len(), 2);
        assert!(groups.contains(&vec![0, 3]));
        assert!(groups.contains(&vec![1, 2]));
        let decoded = Deserializer::new()
            .reject_unresolved_references(true)
            .deserialize(buffer.as_slice())
            .unwrap();
        let parent = decoded.get_by_ref(decoded.root().children()[0]).unwrap();
        let sibling = decoded.get_by_ref(decoded.root().children()[1]).unwrap();
        assert_eq!(parent.name, "Parent");
        assert_eq!(sibling.name, "Sibling");
        let first = decoded.get_by_ref(parent.children()[0]).unwrap();
        let second = decoded.get_by_ref(parent.children()[1]).unwrap();
        assert_eq!(first.name, "First");
        assert_eq!(second.name, "Second");
        let instances = [parent, first, second, sibling];
        for (index, instance) in instances.iter().enumerate() {
            let target = instances[(index + 1) % instances.len()].referent();
            assert_eq!(instance.properties[&"Link".into()], Variant::Ref(target));
            assert_eq!(
                instance.properties[&"ObjectLink".into()],
                Variant::Content(Content::from_referent(target))
            );
            assert_eq!(
                instance.properties[&"Shared".into()],
                Variant::SharedString(SharedString::new(vec![index as u8 % 2]))
            );
            assert_eq!(
                instance.properties.contains_key(&"Tags".into()),
                index % 2 == 0
            );
        }
    }
}

#[test]
fn presence_groups_preserve_service_markers() {
    let mut database = rbx_reflection_database::get().unwrap().clone();
    database
        .classes
        .get_mut("Lighting")
        .unwrap()
        .default_capture = DefaultCaptureStatus::Withheld;
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder").with_children([
            InstanceBuilder::new("Lighting")
                .with_name("Authored")
                .with_property("Ambient", Color3::new(0.25, 0.5, 0.75)),
            InstanceBuilder::new("Lighting").with_name("Missing"),
        ]),
    );
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(&database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    let model = DecodedModel::from_reader(buffer.as_slice());
    assert_eq!(model.num_types, 2);
    for chunk in &model.chunks {
        if let DecodedChunk::Inst {
            type_name,
            object_format,
            referents,
            remaining,
            ..
        } = chunk
        {
            assert_eq!(type_name, "Lighting");
            assert_eq!(*object_format, 1);
            assert_eq!(remaining, &vec![1; referents.len()]);
        }
    }
    let decoded = Deserializer::new()
        .reflection_database(&database)
        .deserialize(buffer.as_slice())
        .unwrap();
    assert_eq!(decoded.root().children().len(), 2);
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        assert_eq!(instance.class, "Lighting");
        assert_eq!(
            instance.properties.contains_key(&"Ambient".into()),
            instance.name == "Authored"
        );
    }
}

#[test]
fn presence_groups_normalize_aliases_and_exclude_nonserialized_properties_and_name() {
    let mut database = rbx_reflection_database::get().unwrap().clone();
    database.classes.get_mut("Part").unwrap().default_capture = DefaultCaptureStatus::Withheld;
    let size = Vector3::new(1.0, 2.0, 3.0);
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder").with_children([
            InstanceBuilder::new("Part")
                .with_name("Canonical")
                .with_property("Size", size)
                .with_property("ExtentsCFrame", CFrame::identity()),
            InstanceBuilder::new("Part")
                .with_name("Alias")
                .with_property("size", size),
            InstanceBuilder::new("Part")
                .with_name("Both")
                .with_property("Size", size)
                .with_property("size", size),
            InstanceBuilder::new("Part")
                .with_name("Missing")
                .with_property("Name", "Ignored"),
        ]),
    );
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(&database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    let model = DecodedModel::from_reader(buffer.as_slice());
    assert_eq!(model.num_types, 2);
    let size_columns = model
        .chunks
        .iter()
        .filter(
            |chunk| matches!(chunk, DecodedChunk::Prop { prop_name, .. } if prop_name == "size"),
        )
        .count();
    assert_eq!(size_columns, 1);
    let decoded = Deserializer::new()
        .reflection_database(&database)
        .deserialize(buffer.as_slice())
        .unwrap();
    for (&before, &after) in tree.root().children().iter().zip(decoded.root().children()) {
        let original = tree.get_by_ref(before).unwrap();
        let instance = decoded.get_by_ref(after).unwrap();
        assert_eq!(instance.name, original.name);
        let expected = (instance.name != "Missing").then_some(Variant::Vector3(size));
        assert_eq!(instance.properties.get(&"Size".into()), expected.as_ref());
        assert!(!instance.properties.contains_key(&"ExtentsCFrame".into()));
    }
}

#[test]
fn presence_groups_expand_all_migration_targets() {
    let mut database = rbx_reflection_database::get().unwrap().clone();
    database
        .classes
        .get_mut("UICorner")
        .unwrap()
        .default_capture = DefaultCaptureStatus::Withheld;
    let targets = [
        "BottomLeftRadius",
        "BottomRightRadius",
        "TopLeftRadius",
        "TopRightRadius",
    ];
    let migrated = UDim::new(0.5, 12);
    let explicit = UDim::new(0.75, 24);
    let mut authored = InstanceBuilder::new("UICorner").with_name("Targets");
    for name in targets {
        authored = authored.with_property(
            name,
            if name == "BottomLeftRadius" {
                explicit
            } else {
                migrated
            },
        );
    }
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder").with_children([
            InstanceBuilder::new("UICorner")
                .with_name("Migrated")
                .with_property("CornerRadius", migrated)
                .with_property("BottomLeftRadius", explicit),
            authored,
            InstanceBuilder::new("UICorner").with_name("Missing"),
            InstanceBuilder::new("UICorner")
                .with_name("Partial")
                .with_property("TopRightRadius", explicit),
        ]),
    );
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(&database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    assert_eq!(DecodedModel::from_reader(buffer.as_slice()).num_types, 3);
    let decoded = Deserializer::new()
        .reflection_database(&database)
        .deserialize(buffer.as_slice())
        .unwrap();
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        for name in targets {
            let expected = match instance.name.as_str() {
                "Missing" => None,
                "Partial" => (name == "TopRightRadius").then_some(Variant::UDim(explicit)),
                _ => Some(Variant::UDim(if name == "BottomLeftRadius" {
                    explicit
                } else {
                    migrated
                })),
            };
            assert_eq!(instance.properties.get(&name.into()), expected.as_ref());
        }
        assert!(!instance.properties.contains_key(&"CornerRadius".into()));
    }
}

#[test]
fn unknown_sequences_preserve_authored_values_and_omissions() {
    let number = NumberSequence {
        keypoints: vec![
            NumberSequenceKeypoint::new(-0.0, -0.0, -0.0),
            NumberSequenceKeypoint::new(1.0, 2.5, 0.25),
        ],
    };
    let color = ColorSequence {
        keypoints: vec![
            ColorSequenceKeypoint::new(-0.0, Color3::new(-0.0, 0.25, 0.5)),
            ColorSequenceKeypoint::new(1.0, Color3::new(0.75, 1.0, 0.5)),
        ],
    };
    let authored = || {
        InstanceBuilder::new("Folder")
            .with_name("Authored")
            .with_property("UnknownNumberSequence", number.clone())
            .with_property("UnknownColorSequence", color.clone())
    };
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([authored(), authored()]));
    let mut buffer = Vec::new();
    to_writer(&mut buffer, &tree, tree.root().children()).expect("failed to encode model");
    let decoded = Deserializer::new()
        .deserialize(buffer.as_slice())
        .expect("failed to decode model");
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        let actual_number = &instance.properties[&"UnknownNumberSequence".into()];
        let actual_color = &instance.properties[&"UnknownColorSequence".into()];
        assert_eq!(actual_number, &Variant::NumberSequence(number.clone()));
        assert_eq!(actual_color, &Variant::ColorSequence(color.clone()));
        let Variant::NumberSequence(sequence) = actual_number else {
            panic!("expected a number sequence");
        };
        let first = &sequence.keypoints[0];
        assert_eq!(first.time.to_bits(), (-0.0f32).to_bits());
        assert_eq!(first.value.to_bits(), (-0.0f32).to_bits());
        assert_eq!(first.envelope.to_bits(), (-0.0f32).to_bits());
        let Variant::ColorSequence(sequence) = actual_color else {
            panic!("expected a color sequence");
        };
        assert_eq!(sequence.keypoints[0].time.to_bits(), (-0.0f32).to_bits());
        assert_eq!(sequence.keypoints[0].color.r.to_bits(), (-0.0f32).to_bits());
    }

    for property in ["UnknownNumberSequence", "UnknownColorSequence"] {
        for authored_first in [true, false] {
            let value = if property == "UnknownNumberSequence" {
                Variant::NumberSequence(number.clone())
            } else {
                Variant::ColorSequence(color.clone())
            };
            let authored = InstanceBuilder::new("Folder")
                .with_name("Authored")
                .with_property(property, value.clone());
            let missing = InstanceBuilder::new("Folder").with_name("Missing");
            let children = if authored_first {
                [authored, missing]
            } else {
                [missing, authored]
            };
            let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
            let mut buffer = Vec::new();
            to_writer(&mut buffer, &tree, tree.root().children()).unwrap();
            let decoded = Deserializer::new().deserialize(buffer.as_slice()).unwrap();
            for referent in decoded.root().children() {
                let instance = decoded.get_by_ref(*referent).unwrap();
                let expected = (instance.name == "Authored").then_some(&value);
                assert_eq!(instance.properties.get(&property.into()), expected);
            }
        }
    }
}

#[test]
fn unavailable_concrete_defaults_do_not_inherit_or_guess_values() {
    let mut base = ClassDescriptor::new("DefaultBase");
    base.default_capture = DefaultCaptureStatus::Captured;
    base.properties.insert(
        "Value",
        PropertyDescriptor::new("Value", DataType::Value(VariantType::Float32)),
    );
    base.default_properties.insert("Value", 42.0f32.into());
    let mut database = ReflectionDatabase::new();
    database.classes.insert("DefaultBase", base);

    for (status, reason) in [
        (
            DefaultCaptureStatus::Unrecorded,
            DefaultUnavailableReason::UnrecordedCapture,
        ),
        (
            DefaultCaptureStatus::MetadataUnavailable,
            DefaultUnavailableReason::MetadataUnavailable,
        ),
        (
            DefaultCaptureStatus::Withheld,
            DefaultUnavailableReason::CaptureWithheld,
        ),
        (
            DefaultCaptureStatus::Captured,
            DefaultUnavailableReason::PropertyNotCaptured,
        ),
    ] {
        let mut class = ClassDescriptor::new("DefaultChild");
        class.superclass = Some("DefaultBase");
        class.default_capture = status;
        // Even a direct policy entry cannot authorize an uncaptured class.
        if status != DefaultCaptureStatus::Captured {
            class.default_properties.insert("Value", 7.0f32.into());
            class.policy_default_properties.insert("Value");
        }
        database.classes.insert("DefaultChild", class);
        assert_default_evidence(&database, "DefaultChild", reason);
    }
    assert_default_evidence(
        &database,
        "UnknownDefaultClass",
        DefaultUnavailableReason::UnknownClass,
    );

    fn assert_default_evidence(
        database: &ReflectionDatabase,
        class: &str,
        reason: DefaultUnavailableReason,
    ) {
        if let Some(class) = database.classes.get(class) {
            assert!(matches!(
                class.concrete_default("Value"),
                DefaultPropertyEvidence::Unknown(actual) if actual == reason
            ));
        } else {
            assert_eq!(reason, DefaultUnavailableReason::UnknownClass);
        }
        let authored = || InstanceBuilder::new(class).with_property("Value", -0.0f32);
        let tree =
            WeakDom::new(InstanceBuilder::new("Folder").with_children([authored(), authored()]));
        let mut buffer = Vec::new();
        Serializer::new()
            .reflection_database(database)
            .serialize(&mut buffer, &tree, tree.root().children())
            .unwrap();
        let decoded = Deserializer::new()
            .reflection_database(database)
            .deserialize(buffer.as_slice())
            .unwrap();
        for referent in decoded.root().children() {
            let instance = decoded.get_by_ref(*referent).unwrap();
            let Variant::Float32(value) = instance.properties[&"Value".into()] else {
                panic!("expected Float32");
            };
            assert_eq!(value.to_bits(), (-0.0f32).to_bits());
        }
        for authored_first in [true, false] {
            let missing = InstanceBuilder::new(class).with_name("Missing");
            let children = if authored_first {
                [authored(), missing]
            } else {
                [missing, authored()]
            };
            let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
            let mut buffer = Vec::new();
            Serializer::new()
                .reflection_database(database)
                .serialize(&mut buffer, &tree, tree.root().children())
                .unwrap();
            let decoded = Deserializer::new()
                .reflection_database(database)
                .deserialize(buffer.as_slice())
                .unwrap();
            for referent in decoded.root().children() {
                let instance = decoded.get_by_ref(*referent).unwrap();
                if instance.name == "Missing" {
                    assert!(!instance.properties.contains_key(&"Value".into()));
                } else {
                    let Variant::Float32(value) = instance.properties[&"Value".into()] else {
                        panic!("expected Float32");
                    };
                    assert_eq!(value.to_bits(), (-0.0f32).to_bits());
                }
            }
        }
    }
}

#[test]
fn concrete_padding_finalizes_sequences_and_shared_strings() {
    let properties = [
        (
            "Sequence",
            Variant::NumberSequence(NumberSequence {
                keypoints: vec![
                    NumberSequenceKeypoint::new(0.0, 1.0, 0.0),
                    NumberSequenceKeypoint::new(1.0, 1.0, 0.0),
                ],
            }),
            Variant::NumberSequence(NumberSequence {
                keypoints: vec![
                    NumberSequenceKeypoint::new(-0.0, -0.0, -0.0),
                    NumberSequenceKeypoint::new(1.0, 2.0, 0.5),
                ],
            }),
        ),
        (
            "Shared",
            Variant::SharedString(SharedString::new(b"captured shared".to_vec())),
            Variant::SharedString(SharedString::new(b"authored shared".to_vec())),
        ),
        (
            "Net",
            Variant::NetAssetRef(NetAssetRef::new(b"policy net".to_vec())),
            Variant::NetAssetRef(NetAssetRef::new(b"authored net".to_vec())),
        ),
    ];
    let mut class = ClassDescriptor::new("ConcretePadding");
    class.default_capture = DefaultCaptureStatus::Captured;
    for (name, default, _) in &properties {
        class.properties.insert(
            *name,
            PropertyDescriptor::new(name, DataType::Value(default.ty())),
        );
        class.default_properties.insert(*name, default.clone());
    }
    class.policy_default_properties.insert("Net");
    let mut database = ReflectionDatabase::new();
    database.classes.insert("ConcretePadding", class);
    for missing_rows in [false, true] {
        let authored = || {
            let mut builder = InstanceBuilder::new("ConcretePadding").with_name("Authored");
            for (name, _, value) in &properties {
                builder = builder.with_property(*name, value.clone());
            }
            builder
        };
        let missing = || InstanceBuilder::new("ConcretePadding").with_name("Missing");
        let children = if missing_rows {
            vec![missing(), authored(), missing(), authored(), missing()]
        } else {
            vec![authored(), authored()]
        };
        let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
        let mut buffer = Vec::new();
        Serializer::new()
            .reflection_database(&database)
            .serialize(&mut buffer, &tree, tree.root().children())
            .unwrap();
        let decoded = Deserializer::new()
            .reflection_database(&database)
            .deserialize(buffer.as_slice())
            .unwrap();
        for referent in decoded.root().children() {
            let instance = decoded.get_by_ref(*referent).unwrap();
            for (name, default, authored) in &properties {
                let expected = if instance.name == "Missing" {
                    default
                } else {
                    authored
                };
                assert_eq!(instance.properties.get(&(*name).into()), Some(expected));
            }
        }
        let model = DecodedModel::from_reader(buffer.as_slice());
        let entries = model
            .chunks
            .iter()
            .find_map(|chunk| match chunk {
                DecodedChunk::Sstr { entries, .. } => Some(entries),
                _ => None,
            })
            .expect("missing SSTR chunk");
        assert_eq!(entries.len(), if missing_rows { 4 } else { 2 });
        assert!(entries
            .windows(2)
            .all(|pair| pair[0].hash() < pair[1].hash()));
    }
}

#[test]
fn migrated_columns_pad_each_target_without_converting_defaults() {
    let mut class = ClassDescriptor::new("MigratingDefaults");
    class.default_capture = DefaultCaptureStatus::Captured;
    let bundled = rbx_reflection_database::get().unwrap();
    let legacy = bundled.classes["UICorner"].properties["CornerRadius"].clone();
    assert!(matches!(
        legacy.kind,
        PropertyKind::Canonical {
            serialization: PropertySerialization::Migrate(_)
        }
    ));
    class.properties.insert("CornerRadius", legacy);
    let defaults = [
        ("BottomLeftRadius", UDim::new(0.1, 1)),
        ("BottomRightRadius", UDim::new(0.2, 2)),
        ("TopLeftRadius", UDim::new(0.3, 3)),
        ("TopRightRadius", UDim::new(0.4, 4)),
    ];
    for (name, value) in defaults {
        class.properties.insert(
            name,
            PropertyDescriptor::new(name, DataType::Value(VariantType::UDim)),
        );
        class.default_properties.insert(name, value.into());
    }
    let mut database = ReflectionDatabase::new();
    database.classes.insert("MigratingDefaults", class);
    let migrated = UDim::new(0.5, 12);
    let explicit = UDim::new(0.75, 24);
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder").with_children([
            InstanceBuilder::new("MigratingDefaults").with_name("Missing"),
            InstanceBuilder::new("MigratingDefaults")
                .with_name("Migrated")
                .with_property("CornerRadius", migrated)
                .with_property("BottomLeftRadius", explicit),
            InstanceBuilder::new("MigratingDefaults").with_name("Missing"),
        ]),
    );
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(&database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    let decoded = Deserializer::new()
        .reflection_database(&database)
        .deserialize(buffer.as_slice())
        .unwrap();
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        for (name, default) in defaults {
            let expected = if instance.name == "Missing" {
                default
            } else if name == "BottomLeftRadius" {
                explicit
            } else {
                migrated
            };
            assert_eq!(
                instance.properties.get(&name.into()),
                Some(&Variant::UDim(expected))
            );
        }
        assert!(!instance.properties.contains_key(&"CornerRadius".into()));
    }
    // The second target must provide its own evidence, not reuse the first target.
    database
        .classes
        .get_mut("MigratingDefaults")
        .unwrap()
        .default_properties
        .remove("BottomRightRadius");
    let mut buffer = Vec::new();
    Serializer::new()
        .reflection_database(&database)
        .serialize(&mut buffer, &tree, tree.root().children())
        .unwrap();
    let decoded = Deserializer::new()
        .reflection_database(&database)
        .deserialize(buffer.as_slice())
        .unwrap();
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        for (name, _) in defaults {
            let expected = if instance.name == "Missing" {
                None
            } else if name == "BottomLeftRadius" {
                Some(Variant::UDim(explicit))
            } else {
                Some(Variant::UDim(migrated))
            };
            assert_eq!(instance.properties.get(&name.into()), expected.as_ref());
        }
    }
}

#[test]
fn mixed_particle_schemas_use_concrete_defaults() {
    let default_sequence = Variant::NumberSequence(NumberSequence {
        keypoints: vec![
            NumberSequenceKeypoint::new(0.0, 1.0, 0.0),
            NumberSequenceKeypoint::new(1.0, 1.0, 0.0),
        ],
    });
    let authored_sequence = Variant::NumberSequence(NumberSequence {
        keypoints: vec![
            NumberSequenceKeypoint::new(0.0, 0.25, 0.125),
            NumberSequenceKeypoint::new(1.0, 2.0, 0.5),
        ],
    });
    let properties = [
        (
            "BaseWarpStrength",
            default_sequence.clone(),
            authored_sequence.clone(),
        ),
        (
            "DetailSize",
            default_sequence.clone(),
            authored_sequence.clone(),
        ),
        (
            "DetailWarpStrength",
            default_sequence.clone(),
            authored_sequence.clone(),
        ),
        ("WarpSize", default_sequence, authored_sequence),
        (
            "DetailContent",
            Variant::Content(Content::from_uri("rbxassetid://122825750317644")),
            Variant::Content(Content::none()),
        ),
        (
            "WarpContent",
            Variant::Content(Content::from_uri("rbxassetid://109051681185542")),
            Variant::Content(Content::none()),
        ),
    ];

    for authored_first in [true, false] {
        let mut authored = InstanceBuilder::new("ParticleEmitter").with_name("Authored");
        for (name, _, value) in &properties {
            authored = authored.with_property(*name, value.clone());
        }
        let missing = InstanceBuilder::new("ParticleEmitter").with_name("Missing");
        let children = if authored_first {
            [authored, missing]
        } else {
            [missing, authored]
        };
        let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
        let mut buffer = Vec::new();
        to_writer(&mut buffer, &tree, tree.root().children()).expect("failed to encode model");
        let decoded = Deserializer::new()
            .deserialize(buffer.as_slice())
            .expect("failed to decode model");

        for referent in decoded.root().children() {
            let instance = decoded.get_by_ref(*referent).unwrap();
            for (name, default, authored) in &properties {
                let expected = match instance.name.as_str() {
                    "Missing" => default,
                    "Authored" => authored,
                    other => panic!("unexpected instance {}", other),
                };
                assert_eq!(
                    instance.properties.get(&(*name).into()),
                    Some(expected),
                    "{}.{name} should retain its authored value or concrete default",
                    instance.name,
                );
            }
        }
    }
}

#[test]
fn mixed_script_and_material_rows_use_captured_concrete_defaults() {
    let bundled = rbx_reflection_database::get().unwrap();
    for (class, property, authored) in [
        ("ModuleScript", "SourceAssetId", Variant::Int64(87234)),
        (
            "MaterialVariant",
            "MetalnessMapContent",
            Variant::Content(Content::from_uri("rbxasset://authored-material")),
        ),
    ] {
        assert_eq!(
            bundled.classes[class].default_capture,
            DefaultCaptureStatus::Captured
        );
        let captured = &bundled.classes[class].default_properties[property];
        assert_ne!(&authored, captured);
        for authored_first in [true, false] {
            let authored_row = InstanceBuilder::new(class)
                .with_name("Authored")
                .with_property(property, authored.clone());
            let missing_row = InstanceBuilder::new(class).with_name("Missing");
            let children = if authored_first {
                [authored_row, missing_row]
            } else {
                [missing_row, authored_row]
            };
            let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
            let mut bytes = Vec::new();
            to_writer(&mut bytes, &tree, tree.root().children()).unwrap();
            let decoded = Deserializer::new()
                .reject_unresolved_references(true)
                .deserialize(bytes.as_slice())
                .unwrap();
            for referent in decoded.root().children() {
                let row = decoded.get_by_ref(*referent).unwrap();
                let expected = if row.name == "Authored" {
                    &authored
                } else {
                    captured
                };
                assert_eq!(row.properties.get(&property.into()), Some(expected));
            }
            for withhold_class in [true, false] {
                let mut unavailable = bundled.clone();
                let descriptor = unavailable.classes.get_mut(class).unwrap();
                if withhold_class {
                    descriptor.default_capture = DefaultCaptureStatus::Withheld;
                } else {
                    descriptor.default_properties.remove(property);
                }
                let mut preserved = Vec::new();
                Serializer::new()
                    .reflection_database(&unavailable)
                    .serialize(&mut preserved, &tree, tree.root().children())
                    .unwrap();
                let decoded = Deserializer::new()
                    .reflection_database(&unavailable)
                    .deserialize(preserved.as_slice())
                    .unwrap();
                for referent in decoded.root().children() {
                    let row = decoded.get_by_ref(*referent).unwrap();
                    let expected = (row.name == "Authored").then_some(&authored);
                    assert_eq!(row.properties.get(&property.into()), expected);
                }
            }
        }
    }
}

#[test]
fn unknown_asset_content_maps_preserve_authored_values_and_omissions() {
    let mut value = AssetContentMap::new();
    value.insert("Entry".into(), vec![0, 255, 17].into());
    value.set_bundle_asset_id(Some(123));
    let authored = || {
        InstanceBuilder::new("Folder")
            .with_name("Authored")
            .with_property("UnknownAssetContentMap", value.clone())
    };
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([authored(), authored()]));
    let mut buffer = Vec::new();
    to_writer(&mut buffer, &tree, tree.root().children()).expect("failed to encode model");
    let decoded = Deserializer::new()
        .deserialize(buffer.as_slice())
        .expect("failed to decode model");
    assert_eq!(decoded.root().children().len(), 2);
    for referent in decoded.root().children() {
        let instance = decoded.get_by_ref(*referent).unwrap();
        assert_eq!(
            instance.properties.get(&"UnknownAssetContentMap".into()),
            Some(&Variant::AssetContentMap(value.clone())),
        );
    }
    for authored_first in [true, false] {
        let missing = InstanceBuilder::new("Folder").with_name("Missing");
        let children = if authored_first {
            [authored(), missing]
        } else {
            [missing, authored()]
        };
        let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children(children));
        let mut buffer = Vec::new();
        to_writer(&mut buffer, &tree, tree.root().children()).unwrap();
        let decoded = Deserializer::new().deserialize(buffer.as_slice()).unwrap();
        for referent in decoded.root().children() {
            let instance = decoded.get_by_ref(*referent).unwrap();
            let expected =
                (instance.name == "Authored").then_some(Variant::AssetContentMap(value.clone()));
            assert_eq!(
                instance.properties.get(&"UnknownAssetContentMap".into()),
                expected.as_ref()
            );
        }
    }
}

/// Ensures that unknown properties get serialized on instances.
#[test]
fn unknown_property() {
    let tree =
        WeakDom::new(InstanceBuilder::new("Folder").with_property("WILL_NEVER_EXIST", "Hi, mom!"));

    let mut buffer = Vec::new();
    to_writer(&mut buffer, &tree, &[tree.root_ref()]).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

/// Ensures that serializing a tree with an unimplemented property type returns
/// an error instead of panicking.
///
/// This test will need to be updated once we implement the type used here.
#[test]
fn unimplemented_type_known_property() {
    let tree = WeakDom::new(InstanceBuilder::new("UIListLayout").with_property(
        "Padding",
        Region3::new(Vector3::new(0.0, 0.0, 50.0), Vector3::new(0.0, 0.0, 50.0)),
    ));

    let mut buffer = Vec::new();
    let result = to_writer(&mut buffer, &tree, &[tree.root_ref()]);

    assert!(result.is_err());
}

/// Ensures that serializing a tree with an unimplemented property type AND an
/// unknown property descriptor returns an error instead of panicking.
///
/// Because rbx_binary has additional logic for falling back to values with no
/// known property descriptor, we should make sure that logic works.
///
/// This test will need to be updated once we implement the type used here.
#[test]
fn unimplemented_type_unknown_property() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_property(
        "WILL_NEVER_EXIST",
        Region3::new(Vector3::new(0.0, 0.0, 50.0), Vector3::new(0.0, 0.0, 50.0)),
    ));

    let mut buffer = Vec::new();
    let result = to_writer(&mut buffer, &tree, &[tree.root_ref()]);

    assert!(result.is_err());
}

/// Ensures that the serializer returns an error instead of panicking if we give
/// it an ID not present in the tree.
#[test]
fn unknown_id() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder"));

    let mut buffer = Vec::new();
    let result = to_writer(&mut buffer, &tree, &[Ref::new()]);

    assert!(result.is_err());
}

#[test]
fn migrated_properties() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([
        InstanceBuilder::new("ScreenGui").with_property("ScreenInsets", Enum::from_u32(0)),
        InstanceBuilder::new("ScreenGui").with_property("IgnoreGuiInset", true),
        InstanceBuilder::new("Part").with_property("Color", Color3::new(1.0, 1.0, 1.0)),
        InstanceBuilder::new("Part").with_property("BrickColor", BrickColor::Alder),
        InstanceBuilder::new("Part").with_property("brickColor", BrickColor::Alder),
        InstanceBuilder::new("TextLabel").with_property("FontFace", Font::default()),
        InstanceBuilder::new("TextLabel").with_property("Font", Enum::from_u32(8)),
    ]));

    let mut buffer = Vec::new();

    to_writer(&mut buffer, &tree, &[tree.root_ref()]).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

#[test]
fn one_to_many_migrated_properties() {
    let tree = WeakDom::new(
        InstanceBuilder::new("UICorner").with_property("CornerRadius", UDim::new(0.5, 12)),
    );

    let mut buffer = Vec::new();
    Serializer::new()
        .serialize(&mut buffer, &tree, &[tree.root_ref()])
        .expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

#[test]
fn one_to_many_migrated_properties_deserialize() {
    let tree = WeakDom::new(
        InstanceBuilder::new("UICorner").with_property("CornerRadius", UDim::new(0.5, 12)),
    );

    let mut buffer = Vec::new();
    Serializer::new()
        .serialize(&mut buffer, &tree, &[tree.root_ref()])
        .expect("failed to encode model");

    let decoded = Deserializer::new()
        .deserialize(buffer.as_slice())
        .expect("failed to decode model");

    let ui_corner = decoded
        .get_by_ref(decoded.root().children()[0])
        .expect("missing UICorner");
    let expected = Variant::UDim(UDim::new(0.5, 12));

    for property_name in [
        "BottomLeftRadius",
        "BottomRightRadius",
        "TopLeftRadius",
        "TopRightRadius",
    ] {
        assert_eq!(
            ui_corner.properties.get(&property_name.into()),
            Some(&expected),
            "{property_name} should receive the migrated CornerRadius value",
        );
    }
    assert!(!ui_corner.properties.contains_key(&"CornerRadius".into()));
}

#[test]
fn one_to_many_migrated_properties_preserve_explicit_targets() {
    let migrated = UDim::new(0.5, 12);
    let explicit = UDim::new(0.25, 4);
    let tree = WeakDom::new(
        InstanceBuilder::new("UICorner")
            .with_property("CornerRadius", migrated)
            .with_property("BottomLeftRadius", explicit),
    );

    let mut buffer = Vec::new();
    Serializer::new()
        .serialize(&mut buffer, &tree, &[tree.root_ref()])
        .expect("failed to encode model");

    let decoded = Deserializer::new()
        .deserialize(buffer.as_slice())
        .expect("failed to decode model");

    let ui_corner = decoded
        .get_by_ref(decoded.root().children()[0])
        .expect("missing UICorner");

    assert_eq!(
        ui_corner.properties.get(&"BottomLeftRadius".into()),
        Some(&Variant::UDim(explicit)),
    );

    for property_name in ["BottomRightRadius", "TopLeftRadius", "TopRightRadius"] {
        assert_eq!(
            ui_corner.properties.get(&property_name.into()),
            Some(&Variant::UDim(migrated)),
            "{property_name} should receive the migrated CornerRadius value",
        );
    }

    assert!(!ui_corner.properties.contains_key(&"CornerRadius".into()));
}

/// Ensures that only one name for each logical property is serialized to a
/// file. Here, we use BasePart.Size and BasePart.size, which alias and both
/// serialize to BasePart.size.
///
/// For fun, we also have a part with no size property at all. It should default
/// to (4.0, 1.2, 2.0), a relic of Roblox's distant past.
#[test]
fn logical_properties_basepart_size() {
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder")
            .with_child(
                InstanceBuilder::new("Part").with_property("Size", Vector3::new(1.0, 2.0, 3.0)),
            )
            .with_child(
                InstanceBuilder::new("Part").with_property("size", Vector3::new(4.0, 5.0, 6.0)),
            )
            .with_child(InstanceBuilder::new("Part")),
    );

    let mut buffer = Vec::new();
    to_writer(&mut buffer, &tree, tree.root().children()).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buffer.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

/// Ensures that all valid combinations of color property names and
/// value types are properly handled.
#[test]
fn part_color() {
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder")
            .with_child(
                InstanceBuilder::new("Part")
                    .with_property("Color3uint8", Color3::new(-0.25, 0.5, 1.2)),
            )
            .with_child(
                InstanceBuilder::new("Part")
                    .with_property("Color3uint8", Color3uint8::new(25, 86, 254)),
            )
            .with_child(
                InstanceBuilder::new("Part").with_property("Color", Color3::new(0.0, 0.5, 1.0)),
            )
            .with_child(
                InstanceBuilder::new("Part").with_property("Color", Color3uint8::new(1, 30, 100)),
            ),
    );

    let mut buf = Vec::new();
    let _ = to_writer(&mut buf, &tree, tree.root().children());

    let decoded = DecodedModel::from_reader(buf.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

#[test]
fn default_shared_string() {
    let mut tree = WeakDom::new(InstanceBuilder::new("Folder"));
    let ref_1 = tree.insert(
        tree.root_ref(),
        InstanceBuilder::new("Model").with_property(
            // This is the first SharedString property I saw in the database
            "ModelMeshData",
            SharedString::new(b"arbitrary string".to_vec()),
        ),
    );
    let ref_2 = tree.insert(tree.root_ref(), InstanceBuilder::new("Model"));

    let mut buf = Vec::new();
    to_writer(&mut buf, &tree, &[ref_1, ref_2]).expect("failed to encode model");

    let decoded = DecodedModel::from_reader(buf.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}

#[test]
fn does_not_serialize() {
    let default_vector3 = Vector3::new(0.0, 0.0, 0.0);
    let default_cframe = CFrame::identity();

    let root = InstanceBuilder::new("Folder").with_children([
        InstanceBuilder::new("Motor6D").with_property("ChildName", String::new()),
        InstanceBuilder::new("FaceControls").with_property("RightCheekRaiser", 0.0f32),
        InstanceBuilder::new("Motor6D").with_property("ReplicateCurrentOffset6D", default_vector3),
        InstanceBuilder::new("GuiService").with_property("MenuIsOpen", false),
        InstanceBuilder::new("PVInstance").with_property("Origin", default_cframe),
        InstanceBuilder::new("Stats").with_property("RenderCPUFrameTime", 0.0f32),
        InstanceBuilder::new("VRService").with_property("VREnabled", false),
        InstanceBuilder::new("TorsionSpringConstraint").with_property("CurrentAngle", 0.0f32),
        InstanceBuilder::new("Lighting").with_property("ShadowColor", Color3::new(0.0, 0.0, 0.0)),
        InstanceBuilder::new("BasePart").with_property("ExtentsCFrame", default_cframe),
    ]);

    let tree = WeakDom::new(root);

    let mut buf = Vec::new();
    let _ = to_writer(&mut buf, &tree, tree.root().children());

    let decoded = DecodedModel::from_reader(buf.as_slice());
    insta::assert_yaml_snapshot!(decoded);
}
