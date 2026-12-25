use serde::{Deserialize, Serialize};

#[derive(Clone, Debug)]
pub enum AccessKind {
    Read(Option<String>),
    Grep {
        path: Option<String>,
        glob: Option<String>,
    },
    /// A file edit, named by its path.
    Edit(String),
    Bash(String),
    MCPTool {
        name: String,
        input: serde_json::Value,
    },
    WebFetch(String),
    WebSearch(String),
    AgentMessage {
        subagent_id: String,
    },
    /// Native multi-agent team coordination operations (`spawn_agent`, `send_message`,
    /// `followup_task`, `list_agents`, `wait_agent`, `interrupt_agent`). Never auto-allowed as
    /// `Read` and never widened by file/edit grants.
    TeamCoordination {
        tool_name: String,
        target: Option<String>,
    },
    /// A mutating tool that is neither a file edit, a command, nor an MCP call (subagent spawn,
    /// scheduler, workflow, generation, deploy, feedback, browser, anything unclassified), named by
    /// its tool id. No grant scope covers it: every call prompts.
    Tool(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
    FollowupMessage(String),
    Reject(String),
    PolicyDeny(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditPolicy {
    #[default]
    Ask,
    Allow,
    Reject,
}

impl Serialize for EditPolicy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Ask => "ask",
            Self::Allow => "allow",
            Self::Reject => "reject",
        })
    }
}

impl<'de> Deserialize<'de> for EditPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = EditPolicy;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("one of: ask, allow, reject")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<EditPolicy, E> {
                match v {
                    "ask" => Ok(EditPolicy::Ask),
                    "allow" => Ok(EditPolicy::Allow),
                    "reject" => Ok(EditPolicy::Reject),
                    other => Err(E::unknown_variant(other, &["ask", "allow", "reject"])),
                }
            }
        }
        deserializer.deserialize_str(V)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PermissionConfig {
    pub rules: Vec<PermissionRule>,
    #[serde(default)]
    pub prompt_policy: PromptPolicy,
    #[serde(default)]
    pub default_mode_configured: bool,
}

impl PermissionConfig {
    pub fn new(rules: Vec<PermissionRule>) -> Self {
        Self {
            rules,
            prompt_policy: PromptPolicy::Ask,
            default_mode_configured: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptPolicy {
    #[default]
    Ask,
    Deny,
    Auto,
    Allow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRule {
    pub action: RuleAction,
    #[serde(default)]
    pub tool: ToolFilter,
    pub pattern: Option<String>,
    #[serde(default)]
    pub pattern_mode: PatternMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PatternMode {
    #[default]
    Glob,
    Domain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Allow,
    #[default]
    Deny,
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToolFilter {
    #[default]
    Any,
    Bash,
    Edit,
    Read,
    Grep,
    Mcp,
    WebFetch,
    WebSearch,
    #[serde(rename = "agent_message", alias = "agentmessage")]
    AgentMessage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequirementSource {
    Unknown,
    Requirements { path: std::path::PathBuf },
    SystemRequirements { path: std::path::PathBuf },
    ManagedSettings { path: std::path::PathBuf },
    ManagedConfig { path: std::path::PathBuf },
    Config { path: std::path::PathBuf },
    Settings { path: std::path::PathBuf },
}

impl std::fmt::Display for RequirementSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("<unknown>"),
            Self::Requirements { path } => write!(f, "{} (requirements)", path.display()),
            Self::SystemRequirements { path } => {
                write!(f, "{} (system requirements)", path.display())
            }
            Self::ManagedSettings { path } => write!(f, "{} (managed-settings)", path.display()),
            Self::ManagedConfig { path } => write!(f, "{} (managed config)", path.display()),
            Self::Config { path } => write!(f, "{} (config)", path.display()),
            Self::Settings { path } => write!(f, "{} (settings)", path.display()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sourced<T> {
    pub value: T,
    pub source: RequirementSource,
}

/// Explicit 5-axis permission capability lattice for parent-child authority intersection.
///
/// `Auto`, `DontAsk`, `AcceptEdits`, and `Plan` do NOT form a total scalar order (for example,
/// `Plan` forbids mutations while allowing prompts, whereas `DontAsk` forbids prompts while
/// allowing pre-granted mutations; `Auto` allows classifier auto-approval without blanket edit
/// auto-approval). Modeling authority as a boolean product lattice ensures `intersect` is a true
/// greatest lower bound where neither parent overrides nor child frontmatter can widen authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionCapabilities {
    /// Whether workspace/coordination mutations (e.g. non-plan edits, team coordination) are permitted.
    pub allow_mutations: bool,
    /// Whether the session may interactively prompt the user for ungranted actions (`false` in `DontAsk`).
    pub allow_prompt: bool,
    /// Whether file edits may be auto-approved without prompting (`AcceptEdits` / `BypassPermissions`).
    pub auto_approve_edits: bool,
    /// Whether the background auto-mode classifier may approve ungranted actions (`Auto` / `BypassPermissions`).
    pub allow_auto_classifier: bool,
    /// Whether yolo/always-approve bypass is permitted (`BypassPermissions`).
    pub allow_bypass: bool,
}

impl PermissionCapabilities {
    /// Top of the lattice: grants no restriction of its own (`parent.intersect(unrestricted) == parent`).
    /// Used ONLY for subagents that declare no explicit permission ceiling (e.g. unconstrained `general-purpose`).
    pub const fn unrestricted() -> Self {
        Self {
            allow_mutations: true,
            allow_prompt: true,
            auto_approve_edits: true,
            allow_auto_classifier: true,
            allow_bypass: true,
        }
    }

    /// `BypassPermissions`: all five capabilities enabled.
    pub const fn bypass() -> Self {
        Self::unrestricted()
    }

    /// `Auto`: mutations, prompting, and auto classifier enabled; no blanket edit auto-approve or bypass.
    pub const fn auto_mode() -> Self {
        Self {
            allow_mutations: true,
            allow_prompt: true,
            auto_approve_edits: false,
            allow_auto_classifier: true,
            allow_bypass: false,
        }
    }

    /// `AcceptEdits`: mutations, prompting, and session edit auto-approve enabled; no auto classifier or bypass.
    pub const fn accept_edits() -> Self {
        Self {
            allow_mutations: true,
            allow_prompt: true,
            auto_approve_edits: true,
            allow_auto_classifier: false,
            allow_bypass: false,
        }
    }

    /// `Default`: mutations and prompting enabled; no auto-approvals or bypass.
    pub const fn default_ask() -> Self {
        Self {
            allow_mutations: true,
            allow_prompt: true,
            auto_approve_edits: false,
            allow_auto_classifier: false,
            allow_bypass: false,
        }
    }

    /// `DontAsk`: mutations allowed only via pre-existing grants/policy; prompting, edit auto-approve,
    /// auto classifier, and bypass are all disabled.
    pub const fn dont_ask() -> Self {
        Self {
            allow_mutations: true,
            allow_prompt: false,
            auto_approve_edits: false,
            allow_auto_classifier: false,
            allow_bypass: false,
        }
    }

    /// `Plan`: read-only planning ceiling; mutations, edit auto-approve, auto classifier, and bypass
    /// are all disabled.
    pub const fn plan_only() -> Self {
        Self {
            allow_mutations: false,
            allow_prompt: true,
            auto_approve_edits: false,
            allow_auto_classifier: false,
            allow_bypass: false,
        }
    }

    /// Greatest lower bound (component-wise AND). Neither side can widen the other.
    pub const fn intersect(self, other: Self) -> Self {
        Self {
            allow_mutations: self.allow_mutations && other.allow_mutations,
            allow_prompt: self.allow_prompt && other.allow_prompt,
            auto_approve_edits: self.auto_approve_edits && other.auto_approve_edits,
            allow_auto_classifier: self.allow_auto_classifier && other.allow_auto_classifier,
            allow_bypass: self.allow_bypass && other.allow_bypass,
        }
    }

    /// Clear `allow_bypass` (e.g. when managed policy pins always-approve off).
    pub const fn without_bypass(mut self) -> Self {
        self.allow_bypass = false;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_message_tool_filter_serde_is_dedicated_and_unknown_is_rejected() {
        let filter: ToolFilter = serde_json::from_str(r#""agent_message""#).unwrap();
        assert_eq!(filter, ToolFilter::AgentMessage);
        assert_eq!(
            serde_json::to_string(&filter).unwrap(),
            r#""agent_message""#
        );
        assert!(serde_json::from_str::<ToolFilter>(r#""future_tool""#).is_err());
    }

    #[test]
    fn permission_capabilities_intersection_preserves_incomparable_modes_and_never_widens() {
        let bypass = PermissionCapabilities::bypass();
        let auto = PermissionCapabilities::auto_mode();
        let accept = PermissionCapabilities::accept_edits();
        let ask = PermissionCapabilities::default_ask();
        let dont_ask = PermissionCapabilities::dont_ask();
        let plan = PermissionCapabilities::plan_only();

        // Parent bypass/auto/acceptEdits never erase child Plan or DontAsk.
        for parent in [bypass, auto, accept, ask] {
            assert_eq!(parent.intersect(plan), plan);
            assert_eq!(plan.intersect(parent), plan);
            assert_eq!(parent.intersect(dont_ask), dont_ask);
            assert_eq!(dont_ask.intersect(parent), dont_ask);
        }

        // Plan ∩ DontAsk is strictly tighter than either (read-only AND non-prompting).
        let plan_dont_ask = plan.intersect(dont_ask);
        assert!(!plan_dont_ask.allow_mutations);
        assert!(!plan_dont_ask.allow_prompt);
        assert!(!plan_dont_ask.allow_bypass);
        assert_eq!(plan_dont_ask, dont_ask.intersect(plan));

        // Auto ∩ AcceptEdits loses both auto-classifier and edit auto-approve -> Default.
        assert_eq!(auto.intersect(accept), ask);
        assert_eq!(accept.intersect(auto), ask);

        // Child BypassPermissions under Default parent NEVER escalates via OR.
        assert_eq!(ask.intersect(bypass), ask);
        assert!(!ask.intersect(bypass).allow_bypass);
    }
}
