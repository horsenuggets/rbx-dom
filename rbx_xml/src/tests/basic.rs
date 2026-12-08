//! Basic functionality tests

use rbx_dom_weak::types::{
    Attributes, BinaryString, BrickColor, Color3, Color3uint8, ColorSequence,
    ColorSequenceKeypoint, Content, Enum, EnumItem, Font, MaterialColors, NumberRange,
    NumberSequence, NumberSequenceKeypoint, Rect, Tags, TerrainMaterials, UDim, UDim2, UniqueId,
    Variant, VariantType, Vector2, Vector3,
};
use rbx_dom_weak::{ustr, InstanceBuilder, WeakDom};

#[test]
fn decal_color_map_aliases_preserve_native_texture_content() {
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
            crate::to_writer_default(&mut buffer, &tree, tree.root().children()).unwrap();
            let xml = std::str::from_utf8(&buffer).unwrap();
            assert_eq!(xml.matches("name=\"TextureContent\"").count(), 2);
            let decoded = crate::from_reader(
                buffer.as_slice(),
                crate::DecodeOptions::new()
                    .property_behavior(crate::DecodePropertyBehavior::NoReflection),
            )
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
                    instance.properties.get(&ustr("TextureContent")),
                    Some(&Variant::Content(Content::from_uri(uri))),
                    "{class}.{source_name}"
                );
                for legacy_name in ["ColorMap", "ColorMapContent", "Texture"] {
                    assert!(!instance.properties.contains_key(&ustr(legacy_name)));
                }
            }
        }
    }
}

#[test]
fn decal_alias_precedence_preserves_authored_content() {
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
        for (encode_behavior, decode_behavior) in [
            (
                crate::EncodePropertyBehavior::IgnoreUnknown,
                crate::DecodePropertyBehavior::NoReflection,
            ),
            (
                crate::EncodePropertyBehavior::NoReflection,
                crate::DecodePropertyBehavior::IgnoreUnknown,
            ),
        ] {
            let mut buffer = Vec::new();
            crate::to_writer(
                &mut buffer,
                &tree,
                tree.root().children(),
                crate::EncodeOptions::new().property_behavior(encode_behavior),
            )
            .unwrap();
            if encode_behavior != crate::EncodePropertyBehavior::NoReflection {
                let xml = std::str::from_utf8(&buffer).unwrap();
                assert_eq!(xml.matches("name=\"TextureContent\"").count(), 5);
            }
            let decoded = crate::from_reader(
                buffer.as_slice(),
                crate::DecodeOptions::new().property_behavior(decode_behavior),
            )
            .unwrap();
            for referent in decoded.root().children() {
                let instance = decoded.get_by_ref(*referent).unwrap();
                assert_eq!(
                    instance.properties.get(&ustr("TextureContent")),
                    Some(&Variant::Content(Content::from_uri("rbxassetid://456"))),
                    "{class}"
                );
            }
        }
    }
}

#[test]
fn decal_canonical_content_overrides_aliases_in_both_input_orders() {
    let canonical = r#"<Content name="TextureContent"><uri>rbxassetid://456</uri></Content>"#;
    let alias = r#"<Content name="ColorMapContent"><uri>rbxassetid://123</uri></Content>"#;
    for class in ["Decal", "Texture"] {
        for properties in [format!("{canonical}{alias}"), format!("{alias}{canonical}")] {
            let document = format!(
                r#"<roblox version="4"><Item class="{class}"><Properties>{properties}</Properties></Item></roblox>"#
            );
            let tree = crate::from_str_default(&document).unwrap();
            let instance = tree.get_by_ref(tree.root().children()[0]).unwrap();
            assert_eq!(
                instance.properties.get(&ustr("TextureContent")),
                Some(&Variant::Content(Content::from_uri("rbxassetid://456"))),
            );
        }
    }
}

#[test]
fn deferred_references_preserve_canonical_values_over_aliases() {
    for canonical in ["null", "target"] {
        for alias in ["other", "missing"] {
            let canonical_property = format!(r#"<Ref name="Part1">{canonical}</Ref>"#);
            let alias_property = format!(r#"<Ref name="part1">{alias}</Ref>"#);
            for properties in [
                format!("{canonical_property}{alias_property}"),
                format!("{alias_property}{canonical_property}"),
            ] {
                let document = format!(
                    r#"<roblox version="4"><Item class="Weld"><Properties>{properties}</Properties></Item><Item class="Part" referent="target"/><Item class="Part" referent="other"/></roblox>"#
                );
                let tree = crate::from_str(
                    &document,
                    crate::DecodeOptions::new().reject_unresolved_references(true),
                )
                .unwrap();
                let instance = tree.get_by_ref(tree.root().children()[0]).unwrap();
                let expected = if canonical == "null" {
                    rbx_dom_weak::types::Ref::none()
                } else {
                    tree.root().children()[1]
                };
                assert_eq!(
                    instance.properties.get(&ustr("Part1")),
                    Some(&Variant::Ref(expected)),
                    "{canonical} versus {alias}"
                );
            }
        }
    }
}

#[test]
fn canonical_properties_override_serialized_aliases() {
    let tree = WeakDom::new(
        InstanceBuilder::new("Folder")
            .with_property("Archivable", true)
            .with_property("archivable", false),
    );
    let mut buffer = Vec::new();
    crate::to_writer_default(&mut buffer, &tree, &[tree.root_ref()]).unwrap();
    let xml = std::str::from_utf8(&buffer).unwrap();
    assert_eq!(xml.matches("name=\"archivable\"").count(), 1);
    let decoded = crate::from_reader(
        buffer.as_slice(),
        crate::DecodeOptions::new().property_behavior(crate::DecodePropertyBehavior::NoReflection),
    )
    .unwrap();
    let instance = decoded.get_by_ref(decoded.root().children()[0]).unwrap();
    assert_eq!(
        instance.properties.get(&ustr("archivable")),
        Some(&Variant::Bool(true))
    );
}

#[test]
fn instance_limits_bound_decoding_before_recursive_population() {
    let document = "<roblox version=\"4\"><Item class=\"Folder\"><Item class=\"Folder\"/></Item><Item class=\"Folder\"/></roblox>";
    assert!(crate::from_str_default(document).is_ok());
    assert!(crate::from_reader(
        document.as_bytes(),
        crate::DecodeOptions::new().instance_limits(3, 2)
    )
    .is_ok());
    for options in [
        crate::DecodeOptions::new().instance_limits(2, 2),
        crate::DecodeOptions::new().instance_limits(3, 1),
        crate::DecodeOptions::new().instance_limits(0, 2),
    ] {
        let error = crate::from_reader(document.as_bytes(), options).unwrap_err();
        assert!(error.to_string().contains("count or depth limit"));
    }
    let deep = format!(
        "<roblox version=\"4\">{}{}</roblox>",
        "<Item class=\"Folder\">".repeat(256),
        "</Item>".repeat(256)
    );
    let error = crate::from_reader(
        deep.as_bytes(),
        crate::DecodeOptions::new().instance_limits(1023, 64),
    )
    .unwrap_err();
    assert!(error.to_string().contains("count or depth limit"));
}

#[test]
fn with_bool() {
    let _ = env_logger::try_init();

    let document = r#"
        <roblox version="4">
            <Item class="BoolValue" referent="hello">
                <Properties>
                    <bool name="Value">true</bool>
                </Properties>
            </Item>
        </roblox>
    "#;

    let tree = crate::from_str_default(document).unwrap();

    let root = tree.root();
    let child = tree.get_by_ref(root.children()[0]).unwrap();

    assert_eq!(child.name, "BoolValue");
    assert_eq!(child.class, "BoolValue");
    assert_eq!(
        child.properties.get(&"Value".into()),
        Some(&Variant::Bool(true))
    );
}

#[test]
fn unresolved_reference_rejection_uses_decoded_targets() {
    for (external, skipped_property, trailing_root) in [
        ("", "", ""),
        (
            "<External><Item class=\"Folder\" referent=\"ghost\"/></External>",
            "",
            "",
        ),
        (
            "",
            "<Unknown name=\"Skipped\"><Item class=\"Folder\" referent=\"ghost\"/></Unknown>",
            "",
        ),
        (
            "",
            "",
            "<roblox version=\"4\"><Item class=\"Folder\" referent=\"ghost\"/></roblox>",
        ),
    ] {
        let document = format!("<roblox version=\"4\">{external}<Item class=\"ObjectValue\"><Properties>{skipped_property}<Ref name=\"Value\">ghost</Ref></Properties></Item></roblox>{trailing_root}");
        let ordinary = crate::from_str_default(&document).unwrap();
        let instance = ordinary.get_by_ref(ordinary.root().children()[0]).unwrap();
        assert!(
            matches!(instance.properties.get(&ustr("Value")), Some(Variant::Ref(value)) if value.is_none())
        );
        let error = crate::from_str(
            &document,
            crate::DecodeOptions::new().reject_unresolved_references(true),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unresolved reference \"ghost\""));
    }
}

#[test]
fn strict_references_preserve_explicit_null_and_forward_references() {
    let document = "<roblox version=\"4\"><Item class=\"ObjectValue\" referent=\"source\"><Properties><Ref name=\"Value\">target</Ref></Properties></Item><Item class=\"ObjectValue\" referent=\"target\"><Properties><Ref name=\"Value\">null</Ref></Properties></Item></roblox>";
    let tree = crate::from_str(
        document,
        crate::DecodeOptions::new().reject_unresolved_references(true),
    )
    .unwrap();
    let source = tree.get_by_ref(tree.root().children()[0]).unwrap();
    let target = tree.get_by_ref(tree.root().children()[1]).unwrap();
    assert_eq!(
        source.properties[&ustr("Value")],
        Variant::Ref(target.referent())
    );
    assert!(matches!(&target.properties[&ustr("Value")], Variant::Ref(value) if value.is_none()));
}

#[test]
fn read_tags() {
    let _ = env_logger::try_init();

    let document = r#"
        <roblox version="4">
            <Item class="Folder" referent="hello">
                <Properties>
                    <BinaryString name="Tags">SGVsbG8AV29ybGQ=</BinaryString>
                </Properties>
            </Item>
        </roblox>
    "#;

    let dom = crate::from_str_default(document).unwrap();
    let folder = dom.get_by_ref(dom.root().children()[0]).unwrap();

    let mut tags = Tags::new();
    tags.push("Hello");
    tags.push("World");

    assert_eq!(
        folder.properties.get(&"Tags".into()),
        Some(&Variant::Tags(tags))
    );
}

#[test]
fn write_empty_tags() {
    let _ = env_logger::try_init();

    let part = InstanceBuilder::new("Part").with_property("Tags", Tags::new());
    let dom = WeakDom::new(part);

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &dom, &[dom.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

/// Roblox requires that an empty `PropertiesSerialize` (StyleRule.Properties)
/// still writes its attribute count. An empty Attributes value normally
/// serializes to nothing, so the serializer must write a `0` count (base64
/// `AAAAAA==`) in its place. See https://github.com/rojo-rbx/rbx-dom/issues/639.
#[test]
fn write_empty_properties_serialize() {
    let _ = env_logger::try_init();

    let style_rule =
        InstanceBuilder::new("StyleRule").with_property("Properties", Attributes::new());
    let dom = WeakDom::new(style_rule);

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &dom, &[dom.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn write_tags() {
    let _ = env_logger::try_init();

    let mut tags = Tags::new();
    tags.push("Hello");
    tags.push("World");

    let part = InstanceBuilder::new("Part").with_property("Tags", tags);
    let dom = WeakDom::new(part);

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &dom, &[dom.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn read_attributes() {
    let _ = env_logger::try_init();

    let document = r#"
        <roblox version="4">
            <Item class="Folder" referent="RBX10E3276249364E44B1EBE3BF36E14C1D">
                <Properties>
                    <BinaryString name="AttributesSerialize"><![CDATA[DwAAAAMAAABOYU4GAAAAAAAA+P8IAAAASW5maW5pdHkGAAAAAAAA8H8NAAAAQ29sb3JTZXF1
        ZW5jZRkDAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAAAAAAAAPwAAAAAAAIA/AAAAAAAAAAAA
        AIA/AAAAAAAAAAAAAIA/BwAAAFZlY3RvcjMRAACAPwAAAEAAAEBABwAAAFZlY3RvcjIQAAAg
        QQAASEIOAAAATnVtYmVyU2VxdWVuY2UXAwAAAAAAAAAAAAAAAACAPwAAAAAAAAA/AAAAAAAA
        AAAAAIA/AACAPwYAAABDb2xvcjMPo6IiPwAAAAAAAIA/CgAAAEJyaWNrQ29sb3IO7AMAAAQA
        AABSZWN0HAAAgD8AAABAAABAQAAAgEAFAAAAVURpbTIKAAAAPwoAAAAzMzM/HgAAAAQAAABV
        RGltCQAAAD9kAAAACwAAAE51bWJlclJhbmdlGwAAoEAAACBBBgAAAE51bWJlcgYAAAAAgBzI
        QAcAAABCb29sZWFuAwEGAAAAU3RyaW5nAg0AAABIZWxsbywgd29ybGQh]]></BinaryString>
                    <string name="Name">Folder</string>
                </Properties>
            </Item>
        </roblox>
    "#;

    let dom = crate::from_str_default(document).unwrap();
    let folder = dom.get_by_ref(dom.root().children()[0]).unwrap();

    assert_eq!(folder.properties.get(&"AttributesSerialize".into()), None);
    let folder_attributes = match folder.properties.get(&"Attributes".into()) {
        Some(Variant::Attributes(attrs)) => attrs,
        Some(other) => panic!(
            "Attributes property was not Attributes, it was: {:?}",
            other.ty()
        ),
        None => panic!("Attributes property was missing"),
    };

    let mut attributes = Attributes::new();
    attributes.insert("Boolean".into(), true.into());
    attributes.insert("BrickColor".into(), BrickColor::ReallyRed.into());
    attributes.insert("Color3".into(), Color3::new(162.0 / 255.0, 0.0, 1.0).into());
    attributes.insert(
        "ColorSequence".into(),
        ColorSequence {
            keypoints: vec![
                ColorSequenceKeypoint {
                    time: 0.0,
                    color: Color3::new(1.0, 0.0, 0.0),
                },
                ColorSequenceKeypoint {
                    time: 0.5,
                    color: Color3::new(0.0, 1.0, 0.0),
                },
                ColorSequenceKeypoint {
                    time: 1.0,
                    color: Color3::new(0.0, 0.0, 1.0),
                },
            ],
        }
        .into(),
    );
    attributes.insert("Number".into(), 12345.0f64.into());
    attributes.insert("NumberRange".into(), NumberRange::new(5.0, 10.0).into());
    attributes.insert(
        "NumberSequence".into(),
        NumberSequence {
            keypoints: vec![
                NumberSequenceKeypoint {
                    time: 0.0,
                    value: 1.0,
                    envelope: 0.0,
                },
                NumberSequenceKeypoint {
                    time: 0.5,
                    value: 0.0,
                    envelope: 0.0,
                },
                NumberSequenceKeypoint {
                    time: 1.0,
                    value: 1.0,
                    envelope: 0.0,
                },
            ],
        }
        .into(),
    );
    attributes.insert(
        "Rect".into(),
        Rect::new(Vector2::new(1.0, 2.0), Vector2::new(3.0, 4.0)).into(),
    );
    attributes.insert(
        "String".into(),
        BinaryString::from(&b"Hello, world!"[..]).into(),
    );
    attributes.insert("UDim".into(), UDim::new(0.5, 100).into());
    attributes.insert(
        "UDim2".into(),
        UDim2::new(UDim::new(0.5, 10), UDim::new(0.7, 30)).into(),
    );
    attributes.insert("Vector2".into(), Vector2::new(10.0, 50.0).into());
    attributes.insert("Vector3".into(), Vector3::new(1.0, 2.0, 3.0).into());
    attributes.insert("Infinity".into(), f64::INFINITY.into());

    for (key, value) in attributes {
        assert_eq!(folder_attributes.get(key), Some(&value));
    }
}

#[test]
fn write_material_colors() {
    let _ = env_logger::try_init();

    let terrain =
        InstanceBuilder::new("Terrain").with_property("MaterialColors", MaterialColors::new());
    let dom = WeakDom::new(terrain);

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &dom, &[dom.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn read_material_colors() {
    let _ = env_logger::try_init();

    let document = r#"
        <roblox version="4">
            <Item class="Terrain" referent="hope your day is swell :-)">
                <Properties>
                    <BinaryString name="MaterialColors">AAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4/</BinaryString>
                </Properties>
            </Item>
        </roblox>
    "#;

    let dom = crate::from_str_default(document).unwrap();
    let terrain = dom.get_by_ref(dom.root().children()[0]).unwrap();

    if let Some(Variant::MaterialColors(colors)) = terrain.properties.get(&"MaterialColors".into())
    {
        // There are tests to ensure competency in the actual MaterialColors
        // implementation, so these are just basic "are you ok" checks.
        assert_eq!(
            colors.get_color(TerrainMaterials::Grass),
            Color3uint8::new(1, 2, 3)
        );
        assert_eq!(
            colors.get_color(TerrainMaterials::CrackedLava),
            Color3uint8::new(40, 41, 42)
        );
        assert_eq!(
            colors.get_color(TerrainMaterials::Limestone),
            Color3uint8::new(58, 59, 60)
        );
    } else {
        panic!(
            "MaterialColors was not Some(Variant::MaterialColors(_)) and was instead {:?}",
            terrain.properties.get(&"MaterialColors".into())
        )
    }
}

#[test]
fn read_unique_id() {
    let _ = env_logger::try_init();

    let document = r#"
        <roblox version="4">
            <Item class="Workspace" referent="RBX10E3276249364E44B1EBE3BF36E14C1D">
                <Properties>
                    <UniqueId name="UniqueId">44b188dace632b4702e9c68d004815fc</UniqueId>
                    <bool name="Archivable">true</bool>
                    <string name="Name">Workspace</string>
                </Properties>
            </Item>
        </roblox>
    "#;

    let tree = crate::from_str(
        document,
        crate::DecodeOptions::new()
            // This is necessary at the moment because we do not actually
            // have UniqueId properties in our reflection database. This may
            // change, but it should in general be safe.
            .property_behavior(crate::DecodePropertyBehavior::ReadUnknown),
    )
    .unwrap();

    let root = tree.root();
    let child = tree.get_by_ref(root.children()[0]).unwrap();

    assert_eq!(child.name, "Workspace");
    assert_eq!(child.class, "Workspace");

    assert_eq!(
        child.properties.get(&"UniqueId".into()),
        Some(&Variant::UniqueId(UniqueId::new(
            0x0048_15fc,
            0x02e9_c68d,
            0x44b1_88da_ce63_2b47,
        )))
    );
}

#[test]
fn number_widening() {
    let _ = env_logger::try_init();
    let document = r#"
        <roblox version="4">
            <Item class="IntValue" referent="Test">
                <Properties>
                    <int name="Value">194</int>
                </Properties>
            </Item>
            <Item class="NumberValue" referent="Test">
                <Properties>
                    <float name="Value">1337</float>
                </Properties>
            </Item>
        </roblox>
    "#;
    let tree = crate::from_str_default(document).unwrap();

    let int_value = tree.get_by_ref(tree.root().children()[0]).unwrap();
    assert_eq!(int_value.class, "IntValue");
    assert_eq!(
        int_value.properties.get(&"Value".into()),
        Some(&Variant::Int64(194))
    );
    let float_value = tree.get_by_ref(tree.root().children()[1]).unwrap();
    assert_eq!(float_value.class, "NumberValue");
    assert_eq!(
        float_value.properties.get(&"Value".into()),
        Some(&Variant::Float64(1337.0))
    );
}

#[test]
fn historical_input_sink_roundtrips_without_defaulting_absent_values() {
    let bundled_database = rbx_reflection_database::get().unwrap();
    let document = r#"<roblox version="4">
        <Item class="Frame"><Properties><token name="InputSink">100</token></Properties></Item>
        <Item class="TextLabel"><Properties/></Item>
    </roblox>"#;
    let tree = crate::from_str(
        document,
        crate::DecodeOptions::new().reflection_database(bundled_database),
    )
    .unwrap();
    let mut encoded = Vec::new();
    crate::to_writer(
        &mut encoded,
        &tree,
        tree.root().children(),
        crate::EncodeOptions::new().reflection_database(bundled_database),
    )
    .unwrap();
    let decoded = crate::from_reader(
        encoded.as_slice(),
        crate::DecodeOptions::new().reflection_database(bundled_database),
    )
    .unwrap();
    for dom in [&tree, &decoded] {
        let frame = dom.get_by_ref(dom.root().children()[0]).unwrap();
        assert_eq!(
            frame.properties.get(&ustr("InputSink")),
            Some(&Enum::from_u32(100).into())
        );
        let label = dom.get_by_ref(dom.root().children()[1]).unwrap();
        assert!(!label.properties.contains_key(&ustr("InputSink")));
    }
}

#[test]
fn historical_collision_mode_migrates_with_explicit_target_precedence() {
    let bundled_database = rbx_reflection_database::get().unwrap();
    let source = r#"<token name="HitAndTouchDetectionMode">2</token>"#;
    let target = r#"<token name="TouchAndQueryDetectionMode">1</token>"#;
    for (properties, expected) in [
        (source.to_owned(), 2),
        (format!("{source}{target}"), 1),
        (format!("{target}{source}"), 1),
    ] {
        let document = format!(
            r#"<roblox version="4"><Item class="AvatarCollisionRules"><Properties>{properties}</Properties></Item></roblox>"#
        );
        let decoded = crate::from_str(
            &document,
            crate::DecodeOptions::new().reflection_database(bundled_database),
        )
        .unwrap();
        let rules = decoded.get_by_ref(decoded.root().children()[0]).unwrap();
        assert_eq!(
            rules.properties.get(&ustr("TouchAndQueryDetectionMode")),
            Some(&Enum::from_u32(expected).into())
        );
        assert!(!rules
            .properties
            .contains_key(&ustr("HitAndTouchDetectionMode")));

        let mut builder = InstanceBuilder::new("AvatarCollisionRules")
            .with_property("HitAndTouchDetectionMode", Enum::from_u32(2));
        if expected == 1 {
            builder = builder.with_property("TouchAndQueryDetectionMode", Enum::from_u32(1));
        }
        let tree = WeakDom::new(InstanceBuilder::new("Folder").with_child(builder));
        // Test the writer on both unmigrated input and the reader's migrated DOM.
        for input in [&tree, &decoded] {
            let mut encoded = Vec::new();
            crate::to_writer(
                &mut encoded,
                input,
                input.root().children(),
                crate::EncodeOptions::new().reflection_database(bundled_database),
            )
            .unwrap();
            // NoReflection makes the assertion independent of reader migration.
            let written = crate::from_reader(
                encoded.as_slice(),
                crate::DecodeOptions::new()
                    .property_behavior(crate::DecodePropertyBehavior::NoReflection),
            )
            .unwrap();
            let rules = written.get_by_ref(written.root().children()[0]).unwrap();
            assert_eq!(
                rules.properties.get(&ustr("TouchAndQueryDetectionMode")),
                Some(&Enum::from_u32(expected).into())
            );
            assert!(!rules
                .properties
                .contains_key(&ustr("HitAndTouchDetectionMode")));
        }
    }
}

#[test]
fn historical_unknown_int64_requires_read_unknown_and_write_unknown() {
    let document = r#"<roblox version="4"><Item class="StarterPlayer"><Properties>
        <int64 name="GameSettingsAssetIDHead">9007199254740993</int64>
    </Properties></Item></roblox>"#;
    let ignored = crate::from_str_default(document).unwrap();
    let player = ignored.get_by_ref(ignored.root().children()[0]).unwrap();
    assert!(!player
        .properties
        .contains_key(&ustr("GameSettingsAssetIDHead")));

    let tree = crate::from_str(
        document,
        crate::DecodeOptions::new().property_behavior(crate::DecodePropertyBehavior::ReadUnknown),
    )
    .unwrap();
    let mut encoded = Vec::new();
    crate::to_writer(
        &mut encoded,
        &tree,
        tree.root().children(),
        crate::EncodeOptions::new().property_behavior(crate::EncodePropertyBehavior::WriteUnknown),
    )
    .unwrap();
    let decoded = crate::from_reader(
        encoded.as_slice(),
        crate::DecodeOptions::new().property_behavior(crate::DecodePropertyBehavior::ReadUnknown),
    )
    .unwrap();
    for dom in [&tree, &decoded] {
        let player = dom.get_by_ref(dom.root().children()[0]).unwrap();
        assert_eq!(
            player.properties.get(&ustr("GameSettingsAssetIDHead")),
            Some(&Variant::Int64(9_007_199_254_740_993))
        );
    }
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

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &tree, &[tree.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn one_to_many_migrated_properties() {
    let tree = WeakDom::new(
        InstanceBuilder::new("UICorner").with_property("CornerRadius", UDim::new(0.5, 12)),
    );

    let mut encoded = Vec::new();
    crate::to_writer(
        &mut encoded,
        &tree,
        &[tree.root_ref()],
        crate::EncodeOptions::default(),
    )
    .unwrap();

    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn one_to_many_migrated_properties_deserialize() {
    let document = r#"
        <roblox version="4">
            <Item class="UICorner" referent="0">
                <Properties>
                    <UDim name="CornerRadius">
                        <S>0.5</S>
                        <O>12</O>
                    </UDim>
                </Properties>
            </Item>
        </roblox>
    "#;

    let tree = crate::from_str(document, crate::DecodeOptions::default()).unwrap();

    let ui_corner = tree.get_by_ref(tree.root().children()[0]).unwrap();
    let expected = Variant::UDim(UDim::new(0.5, 12));

    for property_name in [
        "BottomLeftRadius",
        "BottomRightRadius",
        "TopLeftRadius",
        "TopRightRadius",
    ] {
        assert_eq!(
            ui_corner.properties.get(&ustr(property_name)),
            Some(&expected),
            "{property_name} should receive the migrated CornerRadius value",
        );
    }
    assert!(!ui_corner.properties.contains_key(&ustr("CornerRadius")));
}

#[test]
fn bad_migrated_property() {
    let tree = WeakDom::new(InstanceBuilder::new("Folder").with_children([
        InstanceBuilder::new("TextLabel").with_property("Font", Enum::from_u32(u32::MAX)),
    ]));

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &tree, &[tree.root_ref()]).unwrap();
    insta::assert_snapshot!(std::str::from_utf8(&encoded).unwrap());
}

#[test]
fn enum_item_to_enum() {
    let tree = WeakDom::new(InstanceBuilder::new("Part").with_property(
        "Material",
        EnumItem {
            ty: "Material".into(),
            value: 256,
        },
    ));

    let mut encoded = Vec::new();
    crate::to_writer_default(&mut encoded, &tree, &[tree.root_ref()]).unwrap();

    let decoded = crate::from_reader_default(encoded.as_slice()).unwrap();
    let prop_type = decoded
        .get_by_ref(*decoded.root().children().first().unwrap())
        .unwrap()
        .properties
        .get(&ustr("Material"))
        .unwrap()
        .ty();

    assert_eq!(prop_type, VariantType::Enum);
}

#[test]
fn sharedstring_tags() {
    let _ = env_logger::try_init();
    let document = r#"
        <roblox version="4">
            <Item class="Folder" referent="Unimportant">
                <Properties>
                    <SharedString name="Tags">Xp9+1IrNPJ11i2LY/+DKKQ==</SharedString>
                </Properties>
            </Item>
            <SharedStrings>
                <SharedString md5="Xp9+1IrNPJ11i2LY/+DKKQ==">VGVzdFRhZw==</SharedString>
            </SharedStrings>
        </roblox>
    "#;
    let tree = crate::from_str_default(document).unwrap();

    let folder = tree.get_by_ref(tree.root().children()[0]).unwrap();
    assert_eq!(folder.class, "Folder");
    let tags = folder
        .properties
        .get(&"Tags".into())
        .expect("the read Folder to have Tags");

    let Variant::Tags(inner) = tags else {
        panic!("read Tags property was a {:?} and not a Tags", tags.ty());
    };

    assert_eq!(inner.len(), 1);
    assert_eq!(inner.iter().next(), Some("TestTag"));
}
