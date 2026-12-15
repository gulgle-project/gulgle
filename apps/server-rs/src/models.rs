use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROVIDER_GITHUB: &str = "github";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    #[default]
    Web,
    Ios,
}

impl Platform {
    /// The value stored in `oauth_logins.platform`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Ios => "ios",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "ios" => Self::Ios,
            _ => Self::Web,
        }
    }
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

/// A default bang: a custom one keeps its `c` flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Bang {
    Custom(CustomBang),
    BuiltIn(BuiltInBang),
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
