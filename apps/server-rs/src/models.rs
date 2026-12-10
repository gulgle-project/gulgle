use bson::oid::ObjectId;
use bson::{Bson, DateTime};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROVIDER_GITHUB: &str = "github";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub provider: String,
    /// A string, or a number for users created before ids were stored as strings.
    pub external_id: Bson,
    pub display_name: Option<String>,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    #[default]
    Web,
    Ios,
}

/// One pending OAuth login, keyed by the `sso-auth-code` cookie.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthEntity {
    pub provider: String,
    pub code_verifier: String,
    pub auth_code: String,
    #[serde(default)]
    pub platform: Platform,
    #[serde(rename = "createdAt")]
    pub created_at: DateTime,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltInBang {
    /// Trigger
    pub t: String,
    /// Name/Description
    pub s: String,
    /// URL Template
    pub u: String,
    /// Domain
    pub d: String,
    /// Additional Triggers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomBang {
    #[serde(flatten)]
    pub bang: BuiltInBang,
    pub c: True,
}

/// The literal `true`, like Zod's `z.literal(true)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct True;

impl Serialize for True {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for True {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match bool::deserialize(deserializer)? {
            true => Ok(True),
            false => Err(D::Error::custom("expected `true`")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub user_id: String,
    #[serde(default)]
    pub custom_bangs: Vec<CustomBang>,
    // The Node server validated this with `z.union([BuiltIn, Custom])`, whose
    // first (non-strict) member matched and stripped `c`, so a stored default
    // bang never has it. Keep that: clients don't depend on it.
    #[serde(default)]
    pub default_bang: Option<BuiltInBang>,
    pub last_modified: DateTime,
}
