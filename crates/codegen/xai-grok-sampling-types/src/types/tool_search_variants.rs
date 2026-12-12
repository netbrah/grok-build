use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ToolSearchVariant {
    Bm25,
    Regex,
}

/// An ordered, non-empty selection with no repeated search variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct ToolSearchVariants(#[schemars(length(min = 1, max = 2))] Vec<ToolSearchVariant>);

impl ToolSearchVariants {
    pub fn as_slice(&self) -> &[ToolSearchVariant] {
        self.0.as_slice()
    }
}

impl<'de> Deserialize<'de> for ToolSearchVariants {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let variants = Vec::<ToolSearchVariant>::deserialize(deserializer)?;
        if variants.is_empty() {
            return Err(serde::de::Error::custom(
                "tool_search_variants must be non-empty",
            ));
        }
        let mut bm25_seen = false;
        let mut regex_seen = false;
        for variant in &variants {
            let seen = match variant {
                ToolSearchVariant::Bm25 => &mut bm25_seen,
                ToolSearchVariant::Regex => &mut regex_seen,
            };
            if *seen {
                return Err(serde::de::Error::custom(format!(
                    "duplicate tool_search_variants member {variant:?}"
                )));
            }
            *seen = true;
        }
        Ok(Self(variants))
    }
}
