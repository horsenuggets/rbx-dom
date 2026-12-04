use std::{
    collections::{HashSet, VecDeque},
    fs::File,
    io::BufReader,
    path::PathBuf,
};

use anyhow::{ensure, Context};
use rbx_dom_weak::{Instance, WeakDom};
use rbx_reflection::{DefaultCaptureStatus, ReflectionDatabase};
use rbx_types::{ContentType, Ref, Variant};

pub(crate) const SESSION_MARKER_NAME: &str = "RbxDomDefaultsSession";

pub(crate) fn is_session_marker(instance: &Instance) -> bool {
    instance.class == "StringValue" && instance.name == SESSION_MARKER_NAME
}

pub(crate) fn default_instances(tree: &WeakDom) -> impl Iterator<Item = &Instance> {
    let mut found_classes = HashSet::new();
    let mut to_visit = VecDeque::from_iter(tree.root().children());
    std::iter::from_fn(move || {
        while let Some(referent) = to_visit.pop_front() {
            let instance = tree.get_by_ref(*referent).unwrap();
            to_visit.extend(instance.children());
            if is_session_marker(instance) || !found_classes.insert(instance.class) {
                continue;
            }
            return Some(instance);
        }
        None
    })
}

// Retained for legacy XML compatibility, never a generation fallback.
#[allow(dead_code)]
pub fn apply_defaults(
    database: &mut ReflectionDatabase,
    defaults_place: &PathBuf,
) -> anyhow::Result<()> {
    let file = BufReader::new(File::open(defaults_place).context("Could not find defaults place")?);

    let decode_options = rbx_xml::DecodeOptions::new()
        .property_behavior(rbx_xml::DecodePropertyBehavior::IgnoreUnknown)
        .reflection_database(database)
        .reject_unresolved_references(true);

    let tree =
        rbx_xml::from_reader(file, decode_options).context("Could not decode defaults place")?;

    // Validation and collection must select the same first instance of each class,
    // excluding the session marker before class de-duplication.
    for instance in default_instances(&tree) {
        apply_instance_defaults(database, instance, |_, value| {
            // Legacy XML establishes literal nulls, unlike selected native exports.
            !matches!(value, Variant::Ref(referent) if referent.is_some())
        });
    }

    Ok(())
}

// The caller resolves exact authorized identities from its private accepted capture.
// Empty Content attestations must come from original session/fixture/version-bound
// observations, exact MaterialVariant target mapping, API-dump canonical readable
// serialized Content properties, and successful native plus two post-byte guards.
// Validate the whole collection before promoting or writing any class.
pub(crate) fn apply_selected_defaults(
    database: &mut ReflectionDatabase,
    instances: &[&Instance],
    empty_contents: &HashSet<(Ref, String)>,
) -> anyhow::Result<()> {
    ensure!(
        !instances.is_empty(),
        "Selected capture has no authorized targets"
    );
    for (referent, name) in empty_contents {
        let mut targets = instances
            .iter()
            .filter(|instance| instance.referent() == *referent);
        let instance = targets
            .next()
            .context("Empty Content attestation target is missing from the selected capture")?;
        ensure!(
            targets.next().is_none(),
            "Empty Content attestation target is duplicated in the selected capture"
        );
        ensure!(
            instance.class == "MaterialVariant",
            "Empty Content attestation target class {:?} is not MaterialVariant",
            instance.class.as_str(),
        );
        ensure!(
            matches!(instance.properties.get(&name.as_str().into()), Some(Variant::Content(content))
                if matches!(content.value(), ContentType::None)),
            "Empty Content attestation property {:?} is missing or is not ContentType::None",
            name,
        );
    }
    let include = |instance: &Instance, name: &str, value: &Variant| {
        is_selected_default(name, value)
            || (matches!(value, Variant::Content(content)
                if matches!(content.value(), ContentType::None))
                && empty_contents.contains(&(instance.referent(), name.to_owned())))
    };
    for instance in instances {
        ensure!(
            database.classes.contains_key(instance.class.as_str()),
            "Selected target class {:?} is missing from the reflection database",
            instance.class.as_str(),
        );
        ensure!(
            instance
                .properties
                .iter()
                .any(|(name, value)| include(instance, name.as_str(), value)),
            "Selected target class {:?} has no portable populated defaults",
            instance.class.as_str(),
        );
    }
    for instance in instances {
        apply_instance_defaults(database, instance, |name, value| {
            include(instance, name, value)
        });
    }
    Ok(())
}

pub(crate) fn is_selected_default(name: &str, value: &Variant) -> bool {
    name != "Name" && is_portable_selected_value(value)
}

fn is_portable_selected_value(value: &Variant) -> bool {
    match value {
        // Even literal nulls/None cannot establish retained external pointer semantics
        // through selected native export. Unique IDs are fixture identities, not defaults.
        Variant::Ref(_) | Variant::UniqueId(_) => false,
        Variant::Content(content) => content.as_uri().is_some(),
        Variant::Attributes(attributes) => attributes
            .iter()
            .all(|(_, value)| is_portable_selected_value(value)),
        // These supported forms contain no DOM references. Font/ContentId use strings;
        // NetAssetRef and AssetContentMap hold opaque bytes or asset IDs, not DOM refs.
        Variant::AssetContentMap(_)
        | Variant::Axes(_)
        | Variant::BinaryString(_)
        | Variant::Bool(_)
        | Variant::BrickColor(_)
        | Variant::CFrame(_)
        | Variant::Color3(_)
        | Variant::Color3uint8(_)
        | Variant::ColorSequence(_)
        | Variant::ContentId(_)
        | Variant::Enum(_)
        | Variant::EnumItem(_)
        | Variant::Faces(_)
        | Variant::Float32(_)
        | Variant::Float64(_)
        | Variant::Font(_)
        | Variant::Int32(_)
        | Variant::Int64(_)
        | Variant::MaterialColors(_)
        | Variant::NetAssetRef(_)
        | Variant::NumberRange(_)
        | Variant::NumberSequence(_)
        | Variant::OptionalCFrame(_)
        | Variant::PhysicalProperties(_)
        | Variant::Ray(_)
        | Variant::Rect(_)
        | Variant::Region3(_)
        | Variant::Region3int16(_)
        | Variant::SecurityCapabilities(_)
        | Variant::SharedString(_)
        | Variant::String(_)
        | Variant::Tags(_)
        | Variant::UDim(_)
        | Variant::UDim2(_)
        | Variant::Vector2(_)
        | Variant::Vector2int16(_)
        | Variant::Vector3(_)
        | Variant::Vector3int16(_) => true,
        // Future Variant forms require a portability audit before becoming evidence.
        _ => false,
    }
}

fn apply_instance_defaults(
    database: &mut ReflectionDatabase,
    instance: &Instance,
    include: impl Fn(&str, &Variant) -> bool,
) {
    let class = match database.classes.get_mut(instance.class.as_str()) {
        Some(class_descriptor) => class_descriptor,
        None => {
            log::warn!(
                "Class {} found in default place but not reflection database",
                instance.class
            );

            return;
        }
    };

    // Only a selected snapshot, rather than eligibility or a policy patch, establishes
    // capture. Unsupported/missing properties remain unknown.
    class.default_capture = DefaultCaptureStatus::Captured;
    for (property_name, property_value) in &instance.properties {
        if !include(property_name.as_str(), property_value) {
            continue;
        }
        class
            .default_properties
            .insert(property_name.as_str(), property_value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::InstanceBuilder;
    use rbx_reflection::{ClassDescriptor, DataType, PropertyDescriptor};
    use rbx_types::{
        AssetContentMap, Attributes, Content, NetAssetRef, Ref, UniqueId, VariantType,
    };
    use std::io::Write;

    #[test]
    fn selected_defaults_withhold_fixture_identity_and_nonportable_properties() {
        let mut nested_ref = Attributes::new();
        nested_ref.insert("Target".into(), Variant::Ref(Ref::none()));
        let mut nested_content = Attributes::new();
        nested_content.insert("Source".into(), Content::none().into());
        let mut portable = Attributes::new();
        portable.insert(
            "Source".into(),
            Content::from_uri("rbxasset://portable").into(),
        );
        portable.insert("Enabled".into(), true.into());
        let mut map = AssetContentMap::new();
        map.set_bundle_asset_id(Some(123));
        map.insert("opaque".into(), vec![1, 2, 3].into());
        let tree = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("Part")
                    .with_name("AuthoredFixtureName")
                    .with_property("Name", "AuthoredPropertyName")
                    .with_property("HistoryId", UniqueId::new(1, 2, 3))
                    .with_property("UniqueId", UniqueId::nil())
                    .with_property("NullTarget", Ref::none())
                    .with_property("LocalTarget", Ref::new())
                    .with_property("NoneContent", Content::none())
                    .with_property("NullContent", Content::from_referent(Ref::none()))
                    .with_property("ObjectContent", Content::from_referent(Ref::new()))
                    .with_property(
                        "NestedRef",
                        Attributes::from_iter([
                            ("PortableSibling".into(), true.into()),
                            ("Nested".into(), nested_ref.into()),
                        ]),
                    )
                    .with_property(
                        "NestedContent",
                        Attributes::from_iter([("Nested".into(), nested_content.into())]),
                    )
                    .with_property("PortableAttributes", portable.clone())
                    .with_property("UriContent", Content::from_uri("rbxasset://portable"))
                    .with_property("AssetMap", map.clone())
                    .with_property("AssetRef", NetAssetRef::new(vec![4, 5]))
                    .with_property("Archivable", true),
            ),
        );
        let mut database = ReflectionDatabase::new();
        database
            .classes
            .insert("Part", ClassDescriptor::new("Part"));
        let instance = tree.get_by_ref(tree.root().children()[0]).unwrap();
        apply_selected_defaults(&mut database, &[instance], &HashSet::new()).unwrap();
        let class = &database.classes["Part"];
        assert_eq!(class.default_capture, DefaultCaptureStatus::Captured);
        assert_eq!(class.default_properties.len(), 5);
        assert_eq!(class.default_properties["Archivable"], true.into());
        assert_eq!(
            class.default_properties["PortableAttributes"],
            portable.into()
        );
        assert_eq!(
            class.default_properties["UriContent"],
            Content::from_uri("rbxasset://portable").into()
        );
        assert_eq!(class.default_properties["AssetMap"], map.into());
        assert_eq!(
            class.default_properties["AssetRef"],
            NetAssetRef::new(vec![4, 5]).into()
        );
        for name in [
            "Name",
            "HistoryId",
            "UniqueId",
            "NullTarget",
            "LocalTarget",
            "NoneContent",
            "NullContent",
            "ObjectContent",
            "NestedRef",
            "NestedContent",
        ] {
            assert!(!class.default_properties.contains_key(name), "{name}");
        }
    }

    #[test]
    fn attested_material_variant_none_is_property_and_referent_specific() {
        let nested = Attributes::from_iter([("Source".into(), Content::none().into())]);
        let tree = WeakDom::new(
            InstanceBuilder::new("DataModel")
                .with_child(
                    InstanceBuilder::new("MaterialVariant")
                        .with_property("ColorMapContent", Content::none())
                        .with_property("NormalMapContent", Content::none())
                        .with_property("Attributes", nested),
                )
                .with_child(
                    InstanceBuilder::new("MaterialVariant")
                        .with_property("ColorMapContent", Content::none()),
                ),
        );
        let first = tree.get_by_ref(tree.root().children()[0]).unwrap();
        let second = tree.get_by_ref(tree.root().children()[1]).unwrap();
        let mut database = ReflectionDatabase::new();
        let mut class = ClassDescriptor::new("MaterialVariant");
        class.default_capture = DefaultCaptureStatus::Withheld;
        database.classes.insert("MaterialVariant", class);
        let empty_contents = HashSet::from([(first.referent(), "ColorMapContent".into())]);

        assert!(!is_selected_default(
            "ColorMapContent",
            &Content::none().into()
        ));
        assert!(apply_selected_defaults(&mut database, &[first], &HashSet::new()).is_err());
        // A different referent with the same class/property cannot reuse the attestation.
        assert!(apply_selected_defaults(&mut database, &[first, second], &empty_contents).is_err());
        assert!(database.classes["MaterialVariant"]
            .default_properties
            .is_empty());
        assert_eq!(
            database.classes["MaterialVariant"].default_capture,
            DefaultCaptureStatus::Withheld
        );
        apply_selected_defaults(&mut database, &[first], &empty_contents).unwrap();
        let class = &database.classes["MaterialVariant"];
        assert_eq!(class.default_capture, DefaultCaptureStatus::Captured);
        assert_eq!(class.default_properties.len(), 1);
        assert_eq!(
            class.default_properties["ColorMapContent"],
            Content::none().into()
        );
        assert!(!class.default_properties.contains_key("NormalMapContent"));
        assert!(!class.default_properties.contains_key("Attributes"));
    }

    #[test]
    fn invalid_empty_content_attestations_reject_before_any_mutation() {
        let tree = WeakDom::new(
            InstanceBuilder::new("DataModel")
                .with_child(InstanceBuilder::new("Part").with_property("Archivable", true))
                .with_child(
                    InstanceBuilder::new("MaterialVariant")
                        .with_property("ColorMapContent", Content::none())
                        .with_property("NullContent", Content::from_referent(Ref::none()))
                        .with_property("ObjectContent", Content::from_referent(Ref::new()))
                        .with_property("Archivable", true)
                        .with_property(
                            "Attributes",
                            Attributes::from_iter([("Source".into(), Content::none().into())]),
                        ),
                )
                .with_child(
                    InstanceBuilder::new("Part").with_property("ColorMapContent", Content::none()),
                )
                .with_child(
                    InstanceBuilder::new("MaterialVariant")
                        .with_property("ColorMapContent", Content::none()),
                ),
        );
        let instances: Vec<_> = tree
            .root()
            .children()
            .iter()
            .map(|referent| tree.get_by_ref(*referent).unwrap())
            .collect();
        let selected = &instances[..3];
        let material = instances[1];
        let duplicate = [instances[0], material, material];
        for (referent, name, targets) in [
            (Ref::new(), "ColorMapContent", selected),
            (instances[3].referent(), "ColorMapContent", selected),
            (instances[2].referent(), "ColorMapContent", selected),
            (material.referent(), "MissingProperty", selected),
            (material.referent(), "NullContent", selected),
            (material.referent(), "ObjectContent", selected),
            (material.referent(), "Archivable", selected),
            (material.referent(), "Attributes", selected),
            (material.referent(), "ColorMapContent", duplicate.as_slice()),
        ] {
            let mut database = ReflectionDatabase::new();
            for name in ["Part", "MaterialVariant"] {
                let mut class = ClassDescriptor::new(name);
                class.default_capture = DefaultCaptureStatus::Withheld;
                database.classes.insert(name, class);
            }
            let empty_contents = HashSet::from([
                (material.referent(), "ColorMapContent".into()),
                (referent, name.into()),
            ]);
            let error =
                apply_selected_defaults(&mut database, targets, &empty_contents).expect_err(name);
            assert!(
                error.to_string().contains("Empty Content attestation"),
                "{error:#}"
            );
            for class in database.classes.values() {
                assert_eq!(
                    class.default_capture,
                    DefaultCaptureStatus::Withheld,
                    "{name}"
                );
                assert!(class.default_properties.is_empty(), "{name}");
            }
        }

        let mut database = ReflectionDatabase::new();
        let mut class = ClassDescriptor::new("Part");
        class.default_capture = DefaultCaptureStatus::Withheld;
        database.classes.insert("Part", class);
        let empty_contents = HashSet::from([(material.referent(), "ColorMapContent".into())]);
        let error = apply_selected_defaults(&mut database, selected, &empty_contents).unwrap_err();
        assert!(error
            .to_string()
            .contains("missing from the reflection database"));
        assert_eq!(
            database.classes["Part"].default_capture,
            DefaultCaptureStatus::Withheld
        );
        assert!(database.classes["Part"].default_properties.is_empty());
    }

    #[test]
    fn unresolved_reference_cannot_establish_a_null_default() {
        let mut database = ReflectionDatabase::new();
        let mut class = ClassDescriptor::new("StringValue");
        class.default_capture = DefaultCaptureStatus::Withheld;
        class.properties.insert(
            "Target",
            PropertyDescriptor::new("Target", DataType::Value(VariantType::Ref)),
        );
        database.classes.insert("StringValue", class);
        let mut file = tempfile::Builder::new()
            .suffix(".rbxlx")
            .tempfile()
            .unwrap();
        write!(file, "<roblox version=\"4\"><Item class=\"StringValue\" referent=\"defaults\"><Properties><Ref name=\"Target\">missing</Ref></Properties></Item></roblox>").unwrap();
        let error = apply_defaults(&mut database, &file.path().to_path_buf()).unwrap_err();
        assert!(format!("{error:#}").contains("unresolved reference \"missing\""));
        let class = &database.classes["StringValue"];
        assert_eq!(class.default_capture, DefaultCaptureStatus::Withheld);
        assert!(class.default_properties.is_empty());
    }

    #[test]
    fn session_marker_does_not_override_or_hide_string_value_defaults() {
        let mut database = ReflectionDatabase::new();
        let mut class = ClassDescriptor::new("StringValue");
        class.properties.insert(
            "Name",
            PropertyDescriptor::new("Name", DataType::Value(VariantType::String)),
        );
        class.properties.insert(
            "Value",
            PropertyDescriptor::new("Value", DataType::Value(VariantType::String)),
        );
        for name in ["NullTarget", "LocalTarget"] {
            class.properties.insert(
                name,
                PropertyDescriptor::new(name, DataType::Value(VariantType::Ref)),
            );
        }
        class.default_capture = DefaultCaptureStatus::Withheld;
        database.classes.insert("StringValue", class);
        let mut missing = ClassDescriptor::new("UnavailableClass");
        missing.default_capture = DefaultCaptureStatus::MetadataUnavailable;
        database.classes.insert("UnavailableClass", missing);
        let mut withheld = ClassDescriptor::new("UncollectedClass");
        withheld.default_capture = DefaultCaptureStatus::Withheld;
        database.classes.insert("UncollectedClass", withheld);
        let mut file = tempfile::Builder::new()
            .suffix(".rbxlx")
            .tempfile()
            .unwrap();
        write!(
            file,
            "<roblox version=\"4\">\
             <Item class=\"StringValue\" referent=\"marker\"><Properties>\
             <string name=\"Name\">{SESSION_MARKER_NAME}</string>\
             <string name=\"Value\">private-session-nonce</string></Properties></Item>\
             <Item class=\"StringValue\" referent=\"defaults\"><Properties>\
             <string name=\"Value\"></string>\
             <Ref name=\"NullTarget\">null</Ref>\
             <Ref name=\"LocalTarget\">defaults</Ref></Properties></Item>\
             <Item class=\"StringValue\" referent=\"later\"><Properties>\
             <string name=\"Value\">not-the-first-snapshot</string></Properties></Item></roblox>",
        )
        .unwrap();
        apply_defaults(&mut database, &file.path().to_path_buf()).unwrap();
        assert_eq!(
            database.classes["StringValue"].default_properties["Value"],
            Variant::String(String::new()),
        );
        let class = &database.classes["StringValue"];
        assert_eq!(class.default_capture, DefaultCaptureStatus::Captured);
        assert_eq!(
            class.default_properties["NullTarget"],
            Variant::Ref(Ref::none())
        );
        assert!(!class.default_properties.contains_key("LocalTarget"));
        assert_eq!(
            database.classes["UnavailableClass"].default_capture,
            DefaultCaptureStatus::MetadataUnavailable
        );
        assert_eq!(
            database.classes["UncollectedClass"].default_capture,
            DefaultCaptureStatus::Withheld
        );
    }
}
