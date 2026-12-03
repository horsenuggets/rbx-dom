use std::{collections::HashMap, fmt};

use serde::{de::value::MapAccessDeserializer, Deserialize, Deserializer};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Dump {
    pub classes: Vec<DumpClass>,
    pub enums: Vec<DumpEnum>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DumpClass {
    pub name: String,
    pub superclass: String,

    #[serde(default)]
    pub tags: Vec<Tag>,
    pub members: Vec<DumpClassMember>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "MemberType")]
// We're using this with Serde, it's ok that there's unused struct members.
#[allow(dead_code)]
pub enum DumpClassMember {
    Property(DumpClassProperty),

    #[serde(rename_all = "PascalCase")]
    Function {
        name: String,
        #[serde(default)]
        tags: Vec<Tag>,
        parameters: Option<Vec<Parameter>>,
        return_type: Option<FunctionReturnType>,
    },

    #[serde(rename_all = "PascalCase")]
    Event {
        name: String,
    },

    #[serde(rename_all = "PascalCase")]
    Callback {
        name: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum FunctionReturnType {
    Single(SignatureType),
    Multiple(Vec<SignatureType>),
}

// Function signatures also use open categories such as Group, unlike property values.
#[derive(Debug)]
pub struct SignatureType {
    pub category: String,
    pub name: String,
}

impl<'de> Deserialize<'de> for SignatureType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SignatureVisitor;

        impl<'de> serde::de::Visitor<'de> for SignatureVisitor {
            type Value = SignatureType;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a signature type object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                #[derive(Deserialize)]
                #[serde(rename_all = "PascalCase")]
                struct Fields {
                    category: String,
                    name: String,
                }

                let fields = Fields::deserialize(MapAccessDeserializer::new(map))?;
                Ok(SignatureType {
                    category: fields.category,
                    name: fields.name,
                })
            }
        }

        deserializer.deserialize_map(SignatureVisitor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Parameter {
    pub name: String,
    #[serde(rename = "Type")]
    pub ty: SignatureType,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DumpClassProperty {
    pub name: String,
    pub value_type: ValueType,
    pub serialization: Serialization,
    pub security: PropertySecurity,

    #[serde(default)]
    pub tags: Vec<Tag>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ValueType {
    pub name: String,
    pub category: ValueCategory,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub enum ValueCategory {
    /// Lua primitives like float or string
    Primitive,

    /// Roblox data types like Vector3 or CFrame
    DataType,

    /// Roblox enum like FormFactor or Genre
    Enum,

    /// An instance reference
    Class,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[allow(clippy::enum_variant_names)]
pub enum Security {
    None,
    LocalUserSecurity,
    PluginSecurity,
    RobloxScriptSecurity,
    NotAccessibleSecurity,
    RobloxSecurity,
    WritePlayerSecurity,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PropertySecurity {
    pub read: Security,
    pub write: Security,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
// We're using this with Serde, it's ok that there's unused struct members.
#[allow(dead_code)]
pub struct Serialization {
    pub can_save: bool,
    pub can_load: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DumpEnum {
    pub name: String,
    pub items: Vec<DumpEnumItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DumpEnumItem {
    pub name: String,
    pub value: u32,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
// We're using this with Serde, it's ok that there's unused struct members.
#[allow(dead_code)]
pub enum Tag {
    Regular(String),
    Named(HashMap<String, String>),
}
