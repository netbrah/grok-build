use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The requested deployment profile can restrict an endpoint's native features.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RouteProfile {
    OpenAiProxy,
    OpenAiPublicApi,
    XaiFirstParty,
    AnthropicFirstParty,
    GoogleGemini,
    Vertex,
    ChatGptPlan,
    CopilotPlan,
    #[default]
    Custom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RequestCompression {
    #[default]
    None,
    Zstd,
}
