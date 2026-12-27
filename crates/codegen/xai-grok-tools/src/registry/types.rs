use crate::types::resources::{ManagedGatewayToolClient, ManagedGatewayToolSource};
use crate::{
    computer::types::{AsyncFileSystem, TerminalBackend},
    contract::{
        Concurrency, Registration, SchemaProjection, ToolContract, WorkspaceDispatch,
        WorkspacePermit,
    },
    implementations::{
        codex, grok_build, grok_build_concise, grok_build_hashline, opencode,
        skills::types::SkillInfo,
    },
    notification::ToolNotificationHandle,
    persistence::ResourcesPersistence,
    reminders::SkillDiscoveryReminder,
    types::{
        ToolInput,
        definition::ToolDefinition,
        output::{ToolOutput, ToolRunResult},
        params_validation::{ParamValidationError, validate_params_json},
        requirements::{EvalContext, Expr, ProposedTool, ToolRequirement},
        resources::{InnerDispatch, Resources, SharedResources},
        template_renderer::TemplateRenderer,
        tool::{Reminder, ToolKind, ToolNamespace},
        tool_metadata::ToolMetadata,
    },
    util::remap::remap_json_keys,
};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
/// Process-global registry of external "tool packs" — functions that contribute additional tool registrations into every
/// [`ToolRegistryBuilder::new`]. This inverts the dependency for harness code that must live outside this crate: instead of `xai-grok-tools`
/// referencing an out-of-tree tool pack, the pack calls [`register_tool_pack`] at startup and registers itself here.
pub type ToolPack = fn(&mut ToolRegistryBuilder);
static TOOL_PACKS: OnceLock<Mutex<Vec<ToolPack>>> = OnceLock::new();
fn tool_packs() -> &'static Mutex<Vec<ToolPack>> {
    TOOL_PACKS.get_or_init(|| Mutex::new(Vec::new()))
}
/// Register an out-of-tree tool pack. See [`TOOL_PACKS`] for the ordering
/// contract. Idempotency is the caller's responsibility (a pack registered
/// twice registers its tools twice).
pub fn register_tool_pack(pack: ToolPack) {
    tool_packs().lock().push(pack);
}
/// Input-schema property names that, across the harnesses served here, hold the file a tool
/// touches. A registered tool exposing one of these without a
/// [`ToolMetadata::lock_path_param`] is flagged by
/// [`ToolRegistryBuilder::unclassified_path_tools`].
pub const LOCK_PATH_SHAPED_PROPERTIES: &[&str] = &[
    "file_path",
    "path",
    "target_file",
    "filePath",
    "target_notebook",
];
/// Registered tools with a path-shaped property that deliberately declare no
/// [`ToolMetadata::lock_path_param`]. Every entry needs a reason; the audit skips these ids.
pub const LOCK_PATH_UNLOCKED_BY_DESIGN: &[&str] =
    &["OpenCode:glob", "Pi:find", "Pi:ls", "GrokBuild:memory_get"];
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolConfig {
    pub id: String,
    /// tool params, keyed by fully qualified name.
    pub params: Option<serde_json::Map<String, serde_json::Value>>,
    /// tool_id → client-facing name.
    pub name_override: Option<String>,
    /// { canonical param → client-facing param }.
    pub params_name_overrides: Option<HashMap<String, String>>,
    /// When `Some`, replaces the tool's `description_template()` entirely. Use this when the same
    /// built-in tool needs a context-specific description — e.g. `run_terminal_cmd` in a container
    /// environment vs. the default host-shell description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_override: Option<String>,
    /// Per-tool behavior version override. Wins over `ToolServerConfig::behavior_preset`.
    /// Only valid for version-managed tools (see `versions::MANAGED_TOOLS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_version: Option<String>,
    /// The tool's capability category. Populated automatically by `for_tool::<T>()` / `From<&T: Tool>` and used by capability-mode enforcement to
    /// filter tools without a hardcoded ID mapping. `ToolKind` is `#[serde(other)]`, so an unknown deserialized `kind` becomes `Some(Other)`
    /// (dropped by restrictive modes) rather than an error — not a live path today since `kind` is auto-populated and `from_id` leaves it `None`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_config_kind"
    )]
    pub kind: Option<ToolKind>,
}
/// Deserialize `ToolConfig::kind`, warning when an unknown string sinks into
/// `ToolKind::Other` via `#[serde(other)]` — otherwise a config typo silently
/// demotes the tool in restrictive capability modes.
fn deserialize_config_kind<'de, D>(deserializer: D) -> Result<Option<ToolKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    let Some(raw) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let kind = ToolKind::deserialize(serde::de::value::StrDeserializer::<D::Error>::new(&raw))?;
    if kind == ToolKind::Other && raw != "other" {
        tracing::warn!(kind = %raw, "unknown tool kind in config; treating as \"other\"");
    }
    Ok(Some(kind))
}
impl ToolConfig {
    /// Build a `ToolConfig` from a tool TYPE. The fully-qualified id (`"<namespace>:<id>"`) and `kind` are derived from the type via
    /// `ToolMetadata::tool_namespace()` and `xai_tool_runtime::Tool::id()`. Requires `T: Default` because deriving the namespace/id needs an
    /// instance. All built-in tools satisfy this (it is also a bound on `ToolRegistryBuilder::register`).
    pub fn for_tool<T>() -> Self
    where
        T: crate::types::tool_metadata::ToolMetadata + xai_tool_runtime::Tool + Default,
    {
        Self::from(&T::default())
    }
    /// Build a `ToolConfig` from a string id (no associated Rust type). Use this for MCP/custom
    /// tools or anywhere the id is only known at runtime. `kind` is left as `None`; capability-mode
    /// filtering then preserves the tool unconditionally.
    pub fn from_id(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            params: None,
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: None,
        }
    }
    /// Set the client-facing tool name (overrides the default id).
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name_override = Some(name.into());
        self
    }
    /// Replace the tool's `description_template()` with a custom description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description_override = Some(desc.into());
        self
    }
    /// Set a tool configuration parameter (stored in `params` JSON map).
    pub fn with_param(
        mut self,
        key: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.params
            .get_or_insert_with(serde_json::Map::new)
            .insert(key.into(), value.into());
        self
    }
    /// Add a single parameter name remapping (canonical -> client-facing).
    pub fn with_param_rename(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.params_name_overrides
            .get_or_insert_with(HashMap::new)
            .insert(from.into(), to.into());
        self
    }
    /// Resolve the client-facing tool name. Returns `name_override` when set, otherwise falls back
    /// to `default_id` (typically `ToolEntry::id` — the unqualified tool name such as
    /// `"read_file"`).
    pub fn resolve_client_name(&self, default_id: &str) -> String {
        self.name_override
            .clone()
            .unwrap_or_else(|| default_id.to_owned())
    }
}
impl<T: crate::types::tool_metadata::ToolMetadata + xai_tool_runtime::Tool> From<&T>
    for ToolConfig
{
    fn from(tool: &T) -> Self {
        Self {
            id: format!(
                "{}:{}",
                tool.tool_namespace(),
                xai_tool_runtime::Tool::id(tool).as_str()
            ),
            params: None,
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: Some(tool.kind()),
        }
    }
}
/// What the client sends: which tools to enable, their params, and
/// how to rename tools/params for the client-facing API.
/// TODO: This whole thing is a map from the tool_id to the per tool config
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ToolServerConfig {
    pub tools: Vec<ToolConfig>,
    /// Behavior preset name (e.g. `"current"`, `"legacy-0.4.10"`).
    /// Applied to all version-managed tools. Defaults to `"current"` when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_preset: Option<String>,
}
#[derive(Clone)]
pub struct SubagentSessionResources {
    pub backend: crate::implementations::grok_build::task::backend::SubagentBackendResource,
    /// Same channel as [`Self::backend`]; required so `TaskCompletionReminder`
    /// can drain completions onto the next tool result (shell parity).
    pub event_sender: crate::implementations::grok_build::task::types::SubagentEventSender,
    pub depth: crate::implementations::grok_build::task::types::SubagentDepthCounter,
    pub session_id: crate::implementations::grok_build::task::types::SessionIdResource,
}
/// Everything a session provides at finalization time. This is the **public API boundary** —
/// callers pass concrete, strongly-typed values. The builder converts these into type-erased
/// `Resources` entries internally, so callers never touch `Resources` directly.
pub struct SessionContext {
    /// Terminal backend for shell execution (bash, kill_task, task_output).
    pub backend: Arc<dyn TerminalBackend>,
    /// Async file system abstraction (read_file, search_replace).
    pub fs: Arc<dyn AsyncFileSystem>,
    /// Working directory for the session.
    pub cwd: PathBuf,
    /// Session-scoped folder for logs, output files, etc.
    pub session_folder: PathBuf,
    /// Environment variables inherited by shell commands (.envrc, etc.).
    pub session_env: Arc<HashMap<String, String>>,
    /// Handle for streaming tool output notifications.
    pub notification_handle: ToolNotificationHandle,
    /// Session ID that owns processes spawned by this session's tools.
    /// Used to scope kill operations on a shared terminal backend.
    pub owner_session_id: Option<String>,
    /// Complete subagent capability for this session.
    pub subagent: Option<SubagentSessionResources>,
    /// Parent's scheduler handle. When `Some`, the session reuses the parent's
    /// scheduler actor instead of spawning its own, so scheduled tasks survive
    /// subagent exit.
    pub parent_scheduler_handle:
        Option<crate::implementations::grok_build::scheduler::types::SchedulerHandle>,
    /// Available skills for the Skill tool and description templates.
    pub skills: Vec<SkillInfo>,
    /// File path for persisting Resources state across restarts. The toolset loads existing state on construction and
    /// auto-saves after every tool execution. The file stores serialized `State<T>` values (e.g., `TodoState`). Empty means
    /// this registry gives the session a handle that reads and writes nothing.
    pub state_path: PathBuf,
    /// Optional memory backend for cross-session knowledge retrieval.
    /// When `Some`, injected into `Resources` so `memory_search` / `memory_get`
    /// tools can access it. When `None`, the tools return "not enabled".
    pub memory_backend: Option<Arc<dyn crate::types::memory_backend::MemoryBackend>>,
    /// Optional web search configuration. When `Enabled`, a `WebSearchClient` is created and
    /// injected into `Resources` so the `web_search` tool can call the Responses API. When
    /// `Disabled` (default), the tool returns a graceful error if invoked.
    pub web_search_config: crate::implementations::web_search::WebSearchConfig,
    /// Optional web fetch configuration. When `Enabled`, a `WebFetchClient`
    /// is created and injected into `Resources` so the `web_fetch` tool can
    /// fetch URLs. When `Disabled` (default), the tool is not registered.
    pub web_fetch_config: crate::implementations::grok_build::web_fetch::WebFetchConfig,
    /// Optional shared LSP handle — created once by the caller (shell),
    /// passed to every session. Same pattern as `fs` and `backend`.
    /// When `Some`, inserted into `Resources` so `LspTool` can use it.
    pub lsp: Option<std::sync::Arc<dyn crate::implementations::lsp::LspBackend>>,
    /// Optional image generation configuration. When `Enabled`, an `ImageGenClient` is created and
    /// injected into `Resources` so the `image_gen` tool can call the xAI Imagine API. When
    /// `Disabled` (default), the tool is not registered and image generation is unavailable.
    pub image_gen_config: crate::implementations::grok_build::image_gen::ImageGenConfig,
    /// Optional video generation configuration. When `Enabled`, a `VideoGenClient` is created and
    /// injected into `Resources` so the `video_gen` tool can call the xAI Video Generation API.
    /// When `Disabled` (default), the tool is not registered and video generation is unavailable.
    pub video_gen_config: crate::implementations::grok_build::video_gen::VideoGenConfig,
    /// Optional deploy service configuration. When enabled, the
    /// `deploy_app` tool connects to the service at call time using the shared
    /// API key provider.
    pub app_builder_deployer_config:
        crate::implementations::grok_build::app_builder::AppBuilderDeployerConfig,
    /// Dynamic API key provider for tool HTTP clients. When set, clients resolve the API key
    /// per-request from this provider instead of using the key baked into their config at
    /// construction time. Prevents 401 failures when a session outlives the initial token lifetime.
    pub api_key_provider: Option<crate::types::SharedApiKeyProvider>,
    /// Auth provider which returns a xai_computer_hub_sdk::AuthCredential. Can be used by tools
    /// that need to authenticate with services. Not to be confused with the api_key_provider, which
    /// is a legacy provider used by the shell's auth manager.
    pub auth_provider: Option<xai_computer_hub_sdk::SharedAuthProvider>,
    /// Optional 401-attribution callback for tool HTTP clients. When set, a 401 from `image_gen` / `video_gen` /
    /// `web_search` emits an `auth_401_attribution` event via this hook. Hosts can wire this to the same attribution sink
    /// used for inference-side 401s so tool and chat auth failures share one telemetry path.
    pub attribution_callback: Option<crate::SharedAttributionCallback>,
    /// Tag name for `<system-reminder>` wrappers in tool result text.
    /// Defaults to [`crate::reminders::DEFAULT_REMINDER_TAG`] (hyphen).
    /// Hosts that expect a different tag name may override this.
    pub system_reminder_tag: &'static str,
}
/// Drain a `ToolStream<TypedToolOutput>` to the terminal result's `value`.
/// Progress items are discarded.
pub async fn drain_value_stream(
    mut stream: xai_tool_runtime::ToolStream<xai_tool_runtime::TypedToolOutput>,
) -> Result<serde_json::Value, xai_tool_runtime::ToolError> {
    use futures::StreamExt;
    while let Some(item) = stream.next().await {
        match item {
            xai_tool_runtime::ToolStreamItem::Progress(_) => continue,
            xai_tool_runtime::ToolStreamItem::Terminal(result) => {
                return result.map(|typed| typed.value);
            }
        }
    }
    Err(stream_no_terminal_error())
}
/// The error yielded when a dispatch stream ends without a terminal item.
/// Centralized so the code/message can't drift across call sites.
fn stream_no_terminal_error() -> xai_tool_runtime::ToolError {
    xai_tool_runtime::ToolError::custom(
        "stream_no_terminal",
        "dispatch stream ended without a terminal item",
    )
}
fn context_for_call(
    tool_call_id: &str,
    cwd_override: Option<std::path::PathBuf>,
    cancellation: Option<tokio_util::sync::CancellationToken>,
) -> xai_tool_runtime::ToolCallContext {
    let call_id = xai_tool_protocol::ToolCallId::new(tool_call_id)
        .unwrap_or_else(|_| xai_tool_protocol::ToolCallId::new_v7());
    let mut ctx = xai_tool_runtime::ToolCallContext::new(call_id);
    if let Some(cwd) = cwd_override {
        ctx.insert(xai_tool_runtime::Cwd(cwd));
    }
    if let Some(cancellation) = cancellation {
        ctx.insert(xai_tool_runtime::Cancellation(cancellation));
    }
    ctx
}
/// Converts a dispatch's `serde_json::Value` back into a `ToolOutput`.
type OutputConverter =
    Arc<dyn Fn(serde_json::Value) -> Result<ToolOutput, serde_json::Error> + Send + Sync>;
/// Everything captured during pre-dispatch setup that the dispatch and the post-dispatch tail need.
/// Produced by [`FinalizedToolset::prepare_dispatch`] after the tools read guard has been dropped,
/// so none of this is held across `.await`.
struct DispatchParts {
    workspace_access: Option<Concurrency>,
    /// Resolved `LocalRegistry` handle to dispatch through.
    lr_handle: Arc<dyn xai_computer_hub_core::ToolHandle>,
    /// Runtime context built for the call (resources, renderer, cwd,
    /// behavior version, inner-dispatch).
    ctx: xai_tool_runtime::ToolCallContext,
    /// Canonical (reverse-remapped) params to pass to dispatch.
    canonical_params: serde_json::Value,
    /// Converts the dispatch's `serde_json::Value` back to `ToolOutput`.
    output_converter: OutputConverter,
    /// `use_tool` target tool name, surfaced in the final `ToolRunResult`.
    effective_tool_name: Option<String>,
}
/// Per-tool metadata + instance stored in the builder. Stores a type-erased dispatch handle
/// (`ToolDispatchHandle`) and metadata (`ToolMetadata`) for each registered tool. Params-related
/// closures capture the concrete `P` type at registration time.
#[allow(clippy::type_complexity)]
struct ToolEntry {
    namespace: String,
    id: String,
    kind: ToolKind,
    requires: Expr<ToolRequirement>,
    default_params: serde_json::Value,
    contract: ToolContract,
    /// Tool metadata — kind, description, doom-loop, definitions, reminders.
    metadata: Arc<dyn ToolMetadata>,
    /// Converts `serde_json::Value` (from dispatch) back to `ToolOutput`.
    /// Captured at registration time with knowledge of `T::Output`.
    output_converter:
        Box<dyn Fn(serde_json::Value) -> Result<ToolOutput, serde_json::Error> + Send + Sync>,
    /// Validates client JSON against `T::Params`.
    validate_params:
        Box<dyn Fn(&serde_json::Value) -> Result<(), ParamValidationError> + Send + Sync>,
    /// Applies validated JSON params into Resources as `Params<T>`.
    apply_params: Box<dyn Fn(&serde_json::Value, &mut Resources) + Send + Sync>,
    /// Registers `Params<T::Params>` for serialization in Resources.
    /// Noop when `T::Params = ()`.
    register_params: Box<dyn Fn(&mut Resources) + Send + Sync>,
    parse_input: Box<
        dyn Fn(serde_json::Value) -> Result<ToolInput, xai_tool_runtime::ToolError> + Send + Sync,
    >,
    /// Registers this tool into a `LocalRegistry` using the concrete type.
    /// Captured at `register::<T>()` time when T is known.
    register_in_local: Box<
        dyn Fn(&xai_computer_hub_sdk::LocalRegistry) -> Arc<dyn xai_computer_hub_core::ToolHandle>
            + Send
            + Sync,
    >,
}
/// Per-reminder metadata stored in the builder.
struct ReminderEntry {
    requires: Expr<ToolRequirement>,
    reminder: Box<dyn Reminder + Send + Sync>,
}
/// Each definition, parser and executable belong to one registration.
struct FinalizedTool {
    namespace: String,
    id: String,
    /// The key under which this tool is stored in the `LocalRegistry`. For built-in tools this
    /// equals `id`; for dynamically-registered (MCP) tools it is `Tool::id().as_str()` which may
    /// differ from the client-facing `id` / `client_name`.
    registry_id: String,
    client_name: String,
    /// Tool metadata — kind, fingerprinting, doom-loop, reminders.
    metadata: Arc<dyn ToolMetadata>,
    /// Converts `serde_json::Value` (from dispatch) back to `ToolOutput`.
    output_converter:
        Arc<dyn Fn(serde_json::Value) -> Result<ToolOutput, serde_json::Error> + Send + Sync>,
    contract: ToolContract,
    handle: Arc<dyn xai_computer_hub_core::ToolHandle>,
    projection: Option<ConfiguredProjection>,
    /// Effective params (defaults merged with client overrides).
    /// Kept for building `ProposedTool` during reminder evaluation and for
    /// params-aware finalized definition construction.
    effective_params: serde_json::Value,
    /// Client-facing param → canonical param, for reverse-remapping at dispatch.
    reverse_params: HashMap<String, String>,
    /// useful for parsing input to specific type
    parse_input: Arc<
        dyn Fn(serde_json::Value) -> Result<ToolInput, xai_tool_runtime::ToolError> + Send + Sync,
    >,
    /// Resolved behavior contract version for this tool (e.g. `"current"`,
    /// `"legacy-0.4.10"`). `None` for unmanaged tools and dynamically
    /// registered (MCP) tools.
    contract_version: Option<String>,
}
struct ConfiguredProjection {
    description_override: Option<String>,
    param_map: HashMap<String, String>,
    renderer: Arc<TemplateRenderer>,
    truncation: Arc<crate::types::context::TruncationConfig>,
    file_input_supported: bool,
}

impl FinalizedTool {
    fn definition(&self, inline_only: bool) -> &ToolDefinition {
        let inline_only = inline_only
            && self
                .projection
                .as_ref()
                .is_some_and(|p| p.file_input_supported);
        self.contract.definition(inline_only, |projection| {
            self.render_definition(projection, inline_only)
        })
    }

    fn render_definition(&self, projection: SchemaProjection, inline_only: bool) -> ToolDefinition {
        let Some(config) = &self.projection else {
            return ToolDefinition::function(
                &self.client_name,
                Some(self.metadata.description_template()),
                self.contract.input_schema().clone(),
            );
        };
        let inline_params;
        let params = if inline_only {
            inline_params = merge_json(
                &self.effective_params,
                &serde_json::json!({crate::implementations::use_tool::FILE_INPUT_SUPPORTED: false}),
            );
            &inline_params
        } else {
            &self.effective_params
        };
        let mut definition = match projection {
            SchemaProjection::Versioned => self.metadata.versioned_definition(
                self.contract_version.as_deref(),
                &self.client_name,
                config.description_override.as_deref(),
                &config.renderer,
                &config.param_map,
                self.contract.input_schema(),
                params,
            ),
            SchemaProjection::Remote => ToolDefinition::function(
                &self.client_name,
                Some(self.metadata.description_template()),
                self.contract.input_schema().clone(),
            ),
        };
        if let Some(desc) = &definition.function.description {
            definition.function.description = Some(config.truncation.interpolate_description(
                desc,
                &self.client_name,
                crate::DEFAULT_TOOL_OUTPUT_BYTES,
                xai_tool_types::max_wait_block_ms(),
            ));
        }
        config
            .renderer
            .render_schema_descriptions(&mut definition.function.parameters);
        config.truncation.apply_to_schema(
            &mut definition.function.parameters,
            &self.client_name,
            crate::DEFAULT_TOOL_OUTPUT_BYTES,
            xai_tool_types::max_wait_block_ms(),
        );
        definition
    }

    fn canonical_args(
        &self,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, xai_tool_runtime::ToolError> {
        let mut canonical = crate::util::remap::remap_json_keys_checked(args, &self.reverse_params)
            .map_err(xai_tool_runtime::ToolError::invalid_arguments)?;
        if self.metadata.kind() == ToolKind::UseTool
            && let Some(input) = canonical.get_mut("tool_input")
        {
            *input = crate::implementations::use_tool::normalize_mcp_arguments(input.take());
        }
        self.contract.normalize_task_ids(&mut canonical)?;
        self.contract.validate(&canonical)?;
        Ok(canonical)
    }
}

/// Immutable, ordered generation. A snapshot pins the exact handles that own its schemas.
pub struct ToolInventory {
    entries: Vec<Arc<FinalizedTool>>,
    gateway: Arc<HashMap<String, GatewayEntry>>,
}

struct GatewayEntry {
    source: ManagedGatewayToolSource,
    client: ManagedGatewayToolClient,
    contract: ToolContract,
}

/// Captured before requesting permission. Only the approving host may issue a dispatch approval.
pub struct ValidatedToolCall {
    inventory: Arc<ToolInventory>,
    name: String,
    arguments: serde_json::Value,
    requires_prompt: bool,
    declared_access: Option<xai_grok_permission_rules::types::AccessKind>,
    patch: Option<Arc<codex::apply_patch::ParsedPatch>>,
    patch_plan: Option<Arc<codex::apply_patch::PatchPlan>>,
    patch_policy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl ValidatedToolCall {
    pub fn requires_prompt(&self) -> bool {
        self.requires_prompt
    }

    pub fn declared_access(&self) -> Option<xai_grok_permission_rules::types::AccessKind> {
        self.declared_access.clone()
    }

    pub fn patch(&self) -> Option<&codex::apply_patch::ParsedPatch> {
        self.patch.as_deref()
    }

    pub fn patch_plan(&self) -> Option<&codex::apply_patch::PatchPlan> {
        self.patch_plan.as_deref()
    }

    pub async fn prepare_patch(
        &mut self,
        resources: &SharedResources,
        cwd: &std::path::Path,
        memory_read_only: bool,
        policy: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<Arc<codex::apply_patch::PatchPlan>>, xai_tool_runtime::ToolError> {
        let Some(parsed) = &self.patch else {
            return Ok(None);
        };
        let plan = codex::apply_patch::PatchPlan::prepare(
            resources,
            cwd,
            parsed.clone(),
            memory_read_only,
        )
        .await
        .map_err(xai_tool_runtime::ToolError::invalid_arguments)?;
        let plan = Arc::new(plan);
        self.patch_plan = Some(plan.clone());
        self.patch_policy = Some(Arc::new(policy));
        Ok(Some(plan))
    }

    pub fn approve(self, user_prompted: bool) -> Result<ToolApproval, xai_tool_runtime::ToolError> {
        if self.patch.is_some() && self.patch_plan.is_none() {
            return Err(stale_approval());
        }
        if self.requires_prompt && !user_prompted {
            return Err(prompt_required());
        }
        Ok(ToolApproval(Arc::new(self)))
    }
}

#[derive(Clone)]
pub struct ToolApproval(Arc<ValidatedToolCall>);

impl ToolApproval {
    pub fn patch_plan(&self) -> Option<&codex::apply_patch::PatchPlan> {
        self.0.patch_plan()
    }
}

impl std::fmt::Debug for ToolApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolApproval")
            .field("name", &self.0.name)
            .finish_non_exhaustive()
    }
}

fn prompt_required() -> xai_tool_runtime::ToolError {
    xai_tool_runtime::ToolError::custom("prompt_required", "This tool needs explicit user approval")
}

fn stale_approval() -> xai_tool_runtime::ToolError {
    xai_tool_runtime::ToolError::custom(
        "stale_approval",
        "Tool registration or arguments changed. Request new approval.",
    )
}

impl std::fmt::Debug for ToolInventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.iter().map(|tool| &tool.client_name))
            .finish()
    }
}

impl ToolInventory {
    pub fn tool_definitions(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.iter().map(|tool| tool.definition(false))
    }

    /// Both declaration forms from this exact dispatch generation.
    pub fn tool_definition_variants(&self) -> Vec<ToolDefinitionVariants> {
        self.iter()
            .map(|tool| ToolDefinitionVariants {
                definition: tool.definition(false).clone(),
                inline_mcp_definition: tool.definition(true).clone(),
                namespace: tool.metadata.tool_namespace(),
                kind: tool.metadata.kind(),
            })
            .collect()
    }

    fn iter(&self) -> impl Iterator<Item = &FinalizedTool> {
        self.entries.iter().map(AsRef::as_ref)
    }

    fn lookup(&self, name: &str) -> Result<&FinalizedTool, xai_tool_runtime::ToolError> {
        self.iter()
            .find(|tool| tool.client_name == name)
            .ok_or_else(|| FinalizedToolset::tool_not_found_error(name))
    }

    pub fn tool_identity(&self, name: &str) -> Option<(ToolKind, ToolNamespace)> {
        self.lookup(name)
            .ok()
            .map(|entry| (entry.metadata.kind(), entry.metadata.tool_namespace()))
    }

    pub fn tool_kind(&self, name: &str) -> Option<ToolKind> {
        self.lookup(name).ok().map(|entry| entry.metadata.kind())
    }

    pub fn parse_mcp_wrapper_json(
        &self,
        name: &str,
        arguments: &str,
    ) -> Result<crate::implementations::UseToolInput, xai_tool_runtime::ToolError> {
        let entry = self.lookup(name)?;
        crate::implementations::UseToolInput::from_model_json(arguments, &entry.reverse_params)
            .map_err(|error| xai_tool_runtime::ToolError::invalid_arguments(error.to_string()))
    }

    pub fn contract(&self, name: &str) -> Option<&ToolContract> {
        self.lookup(name)
            .ok()
            .map(|entry| &entry.contract)
            .or_else(|| self.gateway.get(name).map(|entry| &entry.contract))
    }

    pub(crate) fn gateway(
        &self,
        name: &str,
    ) -> Option<(ManagedGatewayToolSource, ManagedGatewayToolClient)> {
        if self.lookup(name).is_ok() {
            return None;
        }
        let entry = self.gateway.get(name)?;
        Some((entry.source.clone(), entry.client.clone()))
    }

    /// The shell can normalize remote JSON before validation. This value cannot authorize execution.
    pub fn parse_before_coercion(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<ToolInput, xai_tool_runtime::ToolError> {
        let entry = self.lookup(name)?;
        if entry.projection.is_none() {
            (entry.parse_input)(args.clone())
        } else {
            self.try_parse(name, args)
        }
    }

    pub fn validate_call(
        self: &Arc<Self>,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<ValidatedToolCall, xai_tool_runtime::ToolError> {
        let entry = self.lookup(name)?;
        let input = self.try_parse(name, args)?;
        if let ToolInput::UseTool(wrapper) = &input {
            self.validate_target(wrapper)?;
        }
        let declared_access = crate::permission_access::declared_dynamic_access(
            &entry.contract,
            entry.metadata.kind(),
            &input,
        );
        let patch = if let ToolInput::ApplyPatch(input) = &input {
            Some(Arc::new(
                codex::apply_patch::parse_patch(&input.patch).map_err(|error| {
                    xai_tool_runtime::ToolError::invalid_arguments(error.to_string())
                })?,
            ))
        } else {
            None
        };
        Ok(ValidatedToolCall {
            inventory: self.clone(),
            name: name.to_owned(),
            arguments: args.clone(),
            requires_prompt: entry.contract.requires_prompt()
                || matches!(input, ToolInput::MCPTool(_) | ToolInput::UseTool(_))
                || (matches!(input, ToolInput::Dynamic(_)) && declared_access.is_none()),
            declared_access,
            patch,
            patch_plan: None,
            patch_policy: None,
        })
    }

    fn validate_target(
        &self,
        wrapper: &crate::implementations::UseToolInput,
    ) -> Result<(), xai_tool_runtime::ToolError> {
        let crate::implementations::UseToolInput::Inline(target) = wrapper else {
            return Err(xai_tool_runtime::ToolError::invalid_arguments(
                "File-backed MCP invocations require supported shell preparation",
            ));
        };
        if let Ok(remote) = self.lookup(&target.tool_name) {
            if remote.metadata.tool_namespace() != ToolNamespace::MCP {
                return Err(xai_tool_runtime::ToolError::invalid_arguments(
                    "use_tool requires an MCP target",
                ));
            }
            self.try_parse(&target.tool_name, &target.tool_input)?;
        } else {
            let remote = self
                .gateway
                .get(&target.tool_name)
                .ok_or_else(|| FinalizedToolset::tool_not_found_error(&target.tool_name))?;
            remote.contract.validate(&target.tool_input)?;
        }
        Ok(())
    }

    pub fn llm_input_schema(&self, name: &str, inline_mcp: bool) -> Option<&serde_json::Value> {
        self.lookup(name)
            .ok()
            .map(|entry| &entry.definition(inline_mcp).function.parameters)
    }

    pub fn try_parse(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<ToolInput, xai_tool_runtime::ToolError> {
        let entry = self.lookup(name)?;
        (entry.parse_input)(entry.canonical_args(args.clone())?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredToolIdentity {
    pub tool_id: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ToolDefinitionVariants {
    pub definition: ToolDefinition,
    pub inline_mcp_definition: ToolDefinition,
    pub namespace: ToolNamespace,
    pub kind: ToolKind,
}

/// Publishes a new inventory for every change. Readers keep their generation without a lock.
pub struct FinalizedToolset {
    tools: RwLock<Arc<ToolInventory>>,
    reminders: Vec<Box<dyn Reminder + Send + Sync>>,
    pub resources: SharedResources,
    resources_persistence: Arc<ResourcesPersistence>,
    scheduler_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Shared local registry for in-process dispatch.
    /// Contains only config-enabled tools. Can be shared with ToolHarness.
    local_registry: xai_computer_hub_sdk::LocalRegistry,
    /// Lock-free access to the template renderer for tool name/param resolution.
    /// Cloned into `ToolCallContext::extensions` on each `call()` so tools
    /// can resolve names without acquiring the `resources` mutex.
    renderer: Arc<TemplateRenderer>,
    /// Tag name for system-reminder wrappers in tool result text.
    system_reminder_tag: &'static str,
    /// Per-user feature-flag bag stamped on every dispatch ctx by
    /// `prepare_dispatch`. `None` outside a workspace bind.
    workspace_viewer_ctx: Option<xai_tool_runtime::WorkspaceViewerContext>,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RequirementError {
    pub tool: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bad_value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}
impl RequirementError {
    pub fn new(tool: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            message: message.into(),
            field_path: None,
            expected: None,
            bad_value: None,
            category: None,
        }
    }
    pub fn with_field_path(mut self, field_path: impl Into<String>) -> Self {
        self.field_path = Some(field_path.into());
        self
    }
    pub fn with_expected(mut self, expected: impl Into<String>) -> Self {
        self.expected = Some(expected.into());
        self
    }
    pub fn with_bad_value(mut self, bad_value: serde_json::Value) -> Self {
        self.bad_value = Some(bad_value);
        self
    }
    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }
    pub fn summary(&self) -> String {
        let mut parts = vec![];
        if let Some(path) = &self.field_path {
            parts.push(path.clone());
        }
        parts.push(self.message.clone());
        if let Some(expected) = &self.expected {
            parts.push(format!("expected {expected}"));
        }
        if let Some(value) = &self.bad_value {
            parts.push(format!("got {}", value));
        }
        format!("{}: {}", self.tool, parts.join("; "))
    }
}
pub struct ToolRegistryBuilder {
    tools: HashMap<String, ToolEntry>,
    reminders: Vec<ReminderEntry>,
    shared_local_registry: Option<xai_computer_hub_sdk::LocalRegistry>,
    /// Whether the client delivers system reminders (completion notifications for backgrounded commands/subagents) to the
    /// model. Exposed to description templates as `system_reminders_enabled` so "you are notified on completion" promises
    /// are only rendered when the client actually delivers them.
    system_reminders_enabled: bool,
    mcp_file_input_preparation: bool,
    /// The daemon's per-command sandbox seam, stored in `Resources` at finalize so the Bash tool's
    /// spawn site finds it (`crate::sandbox_launch`).
    sandbox_launch: Option<crate::sandbox_launch::SandboxLaunchHook>,
}
impl Default for ToolRegistryBuilder {
    fn default() -> Self {
        Self::new()
    }
}
impl ToolRegistryBuilder {
    /// Register a built-in tool with no configuration params. For tools with typed params, use
    /// [`register_with_params`] instead. `pub` so out-of-tree tool packs registered via
    /// [`register_tool_pack`] can contribute tool registrations.
    pub fn register<T>(&mut self)
    where
        T: xai_tool_runtime::Tool
            + ToolMetadata
            + std::fmt::Debug
            + Default
            + Send
            + Sync
            + 'static,
        T::Args: serde::de::DeserializeOwned + schemars::JsonSchema + Into<ToolInput>,
        T::Output: serde::Serialize + serde::de::DeserializeOwned + Into<ToolOutput>,
    {
        self.register_with_params::<T, ()>();
    }
    /// Register a built-in tool with typed configuration params. `P` is the tool's configuration type (e.g. `BashParams`),
    /// stored as `Params<P>` in Resources. For tools with no config, use [`register`] which defaults `P = ()`. `pub` so
    /// out-of-tree tool packs registered via [`register_tool_pack`] can contribute tool registrations.
    pub fn register_with_params<T, P>(&mut self)
    where
        T: xai_tool_runtime::Tool
            + ToolMetadata
            + std::fmt::Debug
            + Default
            + Send
            + Sync
            + 'static,
        T::Args: serde::de::DeserializeOwned + schemars::JsonSchema + Into<ToolInput>,
        T::Output: serde::Serialize + serde::de::DeserializeOwned + Into<ToolOutput>,
        P: crate::types::resources::ResourceType
            + serde::Serialize
            + serde::de::DeserializeOwned
            + Default
            + Send
            + Sync
            + 'static,
    {
        let tool = Arc::new(T::default());
        let contract = tool
            .contract()
            .bind::<T::Args>(
                tool.tool_namespace(),
                Registration::BuiltIn(std::any::TypeId::of::<T>()),
            )
            .expect("built-in contract must match its registered argument type");
        let name = format!(
            "{}:{}",
            tool.tool_namespace(),
            xai_tool_runtime::Tool::id(tool.as_ref()).as_str()
        );
        let namespace = tool.tool_namespace().to_string();
        let id = xai_tool_runtime::Tool::id(tool.as_ref())
            .as_str()
            .to_string();
        let kind = tool.kind();
        let requires = tool.requires_expr();
        self.tools.insert(
            name,
            ToolEntry {
                namespace,
                id,
                kind,
                requires,
                default_params: serde_json::to_value(P::default()).unwrap_or_default(),
                contract,
                metadata: tool.clone(),
                output_converter: Box::new(|value| {
                    let typed: T::Output = serde_json::from_value(value)?;
                    Ok(typed.into())
                }),
                validate_params: Box::new(validate_params_json::<P>),
                apply_params: Box::new(|json, resources| {
                    if let Ok(typed) = serde_json::from_value::<P>(json.clone()) {
                        resources.insert(crate::types::resources::Params(typed));
                    }
                }),
                register_params: Box::new(|resources| {
                    if !P::ID.is_empty() {
                        resources.register_params::<P>();
                    }
                }),
                parse_input: Box::new(|json| {
                    let typed = serde_json::from_value::<T::Args>(json)?;
                    Ok(typed.into())
                }),
                register_in_local: Box::new(move |lr: &xai_computer_hub_sdk::LocalRegistry| {
                    lr.register_arc(tool.clone());
                    Arc::new(xai_computer_hub_core::ErasedTool::from_arc(tool.clone()))
                }),
            },
        );
    }
    /// Whether this registry knows the fully-qualified tool id
    /// (`"GrokBuild:read_file"`).
    pub fn has_tool_id(&self, id: &str) -> bool {
        self.tools.contains_key(id)
    }
    pub fn known_tool_ids(&self) -> std::collections::HashSet<String> {
        self.tools.keys().cloned().collect()
    }
    /// Fully-qualified tool id (`"GrokBuild:read_file"`) → declared [`ToolKind`], for every
    /// registered tool. Lets consumers that receive kind-less tool configs (e.g. hub `session.bind`
    /// wire entries) backfill the kind from the binary's own registry before capability filtering.
    pub fn known_tool_kinds(&self) -> HashMap<String, ToolKind> {
        self.tools
            .iter()
            .map(|(name, entry)| (name.clone(), entry.kind))
            .collect()
    }
    /// Registry-wide audit of [`ToolMetadata::lock_path_param`]. Returns one message per
    /// registered tool that violates either rule:
    ///
    /// 1. A declared `lock_path_param` must name a property of the tool's canonical input schema.
    /// 2. A tool whose schema has a path-shaped property ([`LOCK_PATH_SHAPED_PROPERTIES`]) must
    ///    declare a `lock_path_param`, unless its qualified id is in `unlocked_by_design` — tools
    ///    whose path property is deliberately not a lock key (a directory to list, a memory-store
    ///    path). Each allowlisted id should carry a one-line reason at the call site.
    ///
    /// This is the guard that keeps a new harness from landing with an unclassified edit tool,
    /// which would otherwise silently lose per-path serialization on the server and every client.
    pub fn unclassified_path_tools(&self, unlocked_by_design: &[&str]) -> Vec<String> {
        let mut problems = Vec::new();
        let mut ids: Vec<&String> = self.tools.keys().collect();
        ids.sort();
        for id in ids {
            let Some(entry) = self.tools.get(id) else {
                continue;
            };
            let properties = entry
                .contract
                .input_schema()
                .get("properties")
                .and_then(serde_json::Value::as_object);
            let has_property =
                |name: &str| properties.is_some_and(|props| props.contains_key(name));
            match entry.metadata.lock_path_param() {
                Some(param) if !has_property(param) => problems.push(format!(
                    "{id}: lock_path_param() = {param:?} is not a property of its input schema"
                )),
                Some(_) => {}
                None => {
                    if unlocked_by_design.contains(&id.as_str()) {
                        continue;
                    }
                    if let Some(shaped) = LOCK_PATH_SHAPED_PROPERTIES
                        .iter()
                        .find(|name| has_property(name))
                    {
                        problems.push(format!(
                            "{id}: input schema has path-shaped property {shaped:?} but \
                             lock_path_param() is None; declare it on the tool's ToolMetadata \
                             or allowlist the tool with a reason"
                        ));
                    }
                }
            }
        }
        problems
    }
    /// Register a cross-cutting reminder. Cross-cutting reminders fire after every tool call. They inspect `ToolOutput` and
    /// `Resources` to decide whether to emit reminder text. Reminders that need tool/param names use `TemplateRenderer`
    /// from Resources at runtime — no per-reminder configuration needed.
    fn register_reminder<R>(&mut self, reminder: R)
    where
        R: Reminder + Send + Sync + 'static,
    {
        let requires = reminder.requires_expr();
        self.reminders.push(ReminderEntry {
            requires,
            reminder: Box::new(reminder),
        });
    }
    pub fn new() -> Self {
        let mut b = Self {
            tools: HashMap::new(),
            reminders: Vec::new(),
            shared_local_registry: None,
            system_reminders_enabled: true,
            mcp_file_input_preparation: false,
            sandbox_launch: None,
        };
        b.register_with_params::<grok_build::BashTool, grok_build::bash::BashParams>();
        b.register_with_params::<grok_build::ReadFileTool, grok_build::read_file::ReadFileParams>();
        b.register_with_params::<
                grok_build::SearchReplaceTool,
                grok_build::search_replace::SearchReplaceParams,
            >();
        b.register_with_params::<grok_build::ListDirTool, grok_build::list_dir::ListDirParams>();
        b.register_with_params::<grok_build::GrepTool, grok_build::grep::GrepParams>();
        b.register::<grok_build::KillTaskTool>();
        b.register::<grok_build::KillTerminalCommandTool>();
        b.register::<grok_build::TodoWriteTool>();
        b.register::<grok_build::UpdateGoalTool>();
        b.register::<grok_build::WorkflowTool>();
        b.register::<grok_build::TaskOutputTool>();
        b.register_with_params::<
                grok_build::GetTerminalCommandOutputTool,
                grok_build::task_output::terminal_command::TerminalCommandOutputParams,
            >();
        b.register::<grok_build::WaitTasksTool>();
        b.register::<grok_build::WaitForTool>();
        b.register_with_params::<grok_build::TaskTool, grok_build::task::TaskParams>();
        b.register::<grok_build::SendSubagentMessageTool>();
        // Native v2 multi-agent tools (MA-3): registered like every other
        // built-in; per-agent availability is controlled by the agent
        // builder native_agents_enabled push (and the call-time
        // NativeAgentsEnabled resource), so TOOLS-DARK agents never
        // advertise them.
        b.register::<grok_build::SpawnAgentTool>();
        b.register::<grok_build::SendMessageTool>();
        b.register::<grok_build::FollowupTaskTool>();
        b.register::<grok_build::ListAgentsTool>();
        b.register::<grok_build::WaitAgentTool>();
        b.register::<grok_build::InterruptAgentTool>();
        b.register::<grok_build::SendFeedbackTool>();
        b.register::<grok_build::WebSearchTool>();
        b.register_with_params::<grok_build::WebFetchTool, grok_build::web_fetch::WebFetchParams>();
        b.register::<grok_build::LspTool>();
        b.register::<grok_build::ImageGenTool>();
        b.register::<grok_build::ImageEditTool>();
        b.register::<grok_build::ImageToVideoTool>();
        b.register::<grok_build::ReferenceToVideoTool>();
        b.register::<grok_build::EnterPlanModeTool>();
        b.register::<grok_build::ExitPlanModeTool>();
        b.register_with_params::<
                grok_build::AskUserQuestionTool,
                grok_build::ask_user_question::AskUserQuestionParams,
            >();
        b.register::<grok_build::MonitorTool>();
        b.register::<grok_build::SchedulerCreateTool>();
        b.register::<grok_build::SchedulerDeleteTool>();
        b.register::<grok_build::SchedulerListTool>();
        b.register::<codex::apply_patch::ApplyPatchTool>();
        b.register::<codex::list_dir::CodexListDirTool>();
        b.register::<codex::grep_files::CodexGrepFilesTool>();
        b.register::<codex::read_file::CodexReadFileTool>();
        b.register::<opencode::OpenCodeBashTool>();
        b.register::<opencode::OpenCodeReadTool>();
        b.register::<opencode::OpenCodeEditTool>();
        b.register::<opencode::OpenCodeWriteTool>();
        b.register::<opencode::OpenCodeGrepTool>();
        b.register::<opencode::OpenCodeGlobTool>();
        b.register::<opencode::OpenCodeTodoWriteTool>();
        b.register::<opencode::OpenCodeSkillTool>();
        b.register::<crate::implementations::memory::search_tool::MemorySearchImpl>();
        b.register::<crate::implementations::memory::get_tool::MemoryGetImpl>();
        b.register::<crate::implementations::search_tool::SearchTool>();
        b.register_with_params::<
                crate::implementations::use_tool::UseTool,
                crate::implementations::use_tool::UseToolParams,
            >();
        b.register_with_params::<
                grok_build_concise::ReadFileConciseTool,
                grok_build::read_file::ReadFileParams,
            >();
        b.register_with_params::<
                grok_build_concise::SearchReplaceConciseTool,
                grok_build::search_replace::SearchReplaceParams,
            >();
        b.register_with_params::<
                grok_build_concise::BashConciseTool,
                grok_build::bash::BashParams,
            >();
        b.register_with_params::<
                grok_build_hashline::HashlineReadTool,
                grok_build_hashline::config::HashlineSchemeParams,
            >();
        b.register_with_params::<
                grok_build_hashline::HashlineEditTool,
                grok_build_hashline::config::HashlineSchemeParams,
            >();
        b.register_with_params::<
                grok_build_hashline::HashlineGrepTool,
                grok_build_hashline::config::HashlineSchemeParams,
            >();
        b.register_reminder(crate::reminders::LspDiagnosticsReminder);
        b.register_reminder(crate::reminders::TaskCompletionReminder);
        b.register_reminder(SkillDiscoveryReminder);
        for pack in tool_packs().lock().iter() {
            pack(&mut b);
        }
        b
    }
    pub fn with_local_registry(mut self, registry: xai_computer_hub_sdk::LocalRegistry) -> Self {
        self.shared_local_registry = Some(registry);
        self
    }
    /// Inject the per-command sandbox seam; the Bash tool's spawn site reads it back from
    /// `Resources` (`crate::sandbox_launch`). Without it every command runs unwrapped.
    pub fn with_sandbox_launch(mut self, hook: crate::sandbox_launch::SandboxLaunchHook) -> Self {
        self.sandbox_launch = Some(hook);
        self
    }
    /// Dump tools manifest as JSON for the client.
    pub fn get_tools_config_raw(&self) -> serde_json::Value {
        let out: HashMap<&str, serde_json::Value> = self
            .tools
            .iter()
            .map(|(name, e)| (
                name.as_str(),
                serde_json::json!({
                        "namespace": e.namespace,
                        "id": e.id,
                        "kind": e.kind,
                        "default_params": e.default_params,
                        "input_schema": if e.kind == ToolKind::UseTool {
                            serde_json::json!(crate::implementations::use_tool::UseToolInput::input_schema(false))
                        } else {
                            e.contract.input_schema().clone()
                        },
                        "requires": e.requires,
                    }),
            ))
            .collect();
        serde_json::to_value(&out).expect("tool_config_raw_to_not_fail")
    }
    /// Validate a client-proposed configuration. Returns errors (empty = valid).
    pub fn validate_config(&self, config: &ToolServerConfig) -> Vec<RequirementError> {
        let mut errors = vec![];
        let preset_name = config.behavior_preset.as_deref().unwrap_or("current");
        if crate::versions::lookup_preset(preset_name).is_none() {
            errors.push(
                RequirementError::new(
                    "(global)",
                    format!("unknown behavior_preset: \"{preset_name}\""),
                )
                .with_field_path("behavior_preset")
                .with_expected("one of the registered behavior presets")
                .with_bad_value(serde_json::Value::String(preset_name.to_owned()))
                .with_category("behavior_preset"),
            );
            return errors;
        }
        let mut resolved: Vec<(&ToolEntry, serde_json::Value)> = Vec::new();
        for tool_config in &config.tools {
            let Some(entry) = self.tools.get(tool_config.id.as_str()) else {
                tracing::warn!(
                    tool_id = %tool_config.id,
                    registered_keys = ?self.tools.keys().collect::<Vec<_>>(),
                    "validate_config: tool NOT FOUND in registry"
                );
                errors.push(
                    RequirementError::new(tool_config.id.clone(), "not found in registry")
                        .with_field_path("id")
                        .with_bad_value(serde_json::Value::String(tool_config.id.clone()))
                        .with_category("tool_not_found"),
                );
                continue;
            };
            if let Err(message) = crate::versions::resolve_version(
                preset_name,
                &tool_config.id,
                tool_config.behavior_version.as_deref(),
            ) {
                errors.push(
                    RequirementError::new(tool_config.id.clone(), message)
                        .with_field_path("behavior_version")
                        .with_bad_value(serde_json::Value::String(
                            tool_config.behavior_version.clone().unwrap_or_default(),
                        ))
                        .with_category("behavior_version"),
                );
                continue;
            }
            if entry.metadata.kind() == ToolKind::UseTool
                && let Some(mapping) = &tool_config.params_name_overrides
            {
                let fields = ["tool_name", "tool_input", "tool_input_file", "file"];
                let mut destinations = std::collections::HashSet::new();
                let has_collision = mapping.iter().any(|(canonical, client)| {
                    !destinations.insert(client.as_str())
                        || (canonical != client && fields.contains(&client.as_str()))
                }) || fields
                    .iter()
                    .filter(|field| !mapping.contains_key(**field))
                    .any(|field| !destinations.insert(*field));
                if has_collision {
                    errors.push(
                        RequirementError::new(
                            tool_config.id.clone(),
                            "ambiguous MCP wrapper parameter mapping",
                        )
                        .with_field_path("params_name_overrides")
                        .with_category("parameter_mapping"),
                    );
                    continue;
                }
            }
            let effective = match compute_effective_params(entry, tool_config) {
                Ok(effective) => effective,
                Err(e) => {
                    errors.push(requirement_error_from_param_error(&tool_config.id, e));
                    continue;
                }
            };
            resolved.push((entry, effective));
        }
        if !errors.is_empty() {
            return errors;
        }
        {
            let mut seen_names: HashMap<String, String> = HashMap::new();
            for (tool_config, (entry, _)) in config.tools.iter().zip(resolved.iter()) {
                let client_name = tool_config.resolve_client_name(&entry.id);
                if client_name.trim().is_empty() {
                    errors.push(
                        RequirementError::new(tool_config.id.clone(), "empty tool name")
                            .with_field_path("name_override")
                            .with_category("invalid_client_name"),
                    );
                }
                if let Some(prev_id) = seen_names.get(&client_name) {
                    errors.push(
                        RequirementError::new(
                            tool_config.id.clone(),
                            format!(
                                "duplicate client_name \"{client_name}\": \
                                 already used by {prev_id}. Use name_override \
                                 to give each tool a unique client-facing name."
                            ),
                        )
                        .with_field_path("name_override")
                        .with_expected("a unique client-facing tool name")
                        .with_bad_value(serde_json::Value::String(client_name.clone()))
                        .with_category("duplicate_client_name"),
                    );
                } else {
                    seen_names.insert(client_name, tool_config.id.clone());
                }
            }
        }
        if !errors.is_empty() {
            return errors;
        }
        {
            let standard_file_ids: &[&str] = &[
                "GrokBuild:read_file",
                "GrokBuild:search_replace",
                "GrokBuild:grep",
            ];
            let hashline_file_ids: &[&str] = &[
                "GrokBuildHashline:hashline_read",
                "GrokBuildHashline:hashline_edit",
                "GrokBuildHashline:hashline_grep",
            ];
            let has_standard = config
                .tools
                .iter()
                .any(|t| standard_file_ids.contains(&t.id.as_str()));
            let has_hashline = config
                .tools
                .iter()
                .any(|t| hashline_file_ids.contains(&t.id.as_str()));
            if has_standard && has_hashline {
                errors.push(
                    RequirementError::new(
                        "(file-toolset)",
                        "mixed standard and hashline file tools are not allowed. \
                         Use either the standard bundle (read_file, search_replace, grep) \
                         or the hashline bundle (hashline_read, hashline_edit, hashline_grep), \
                         not both.",
                    )
                    .with_field_path("tools")
                    .with_category("file_toolset_conflict"),
                );
            }
        }
        if !errors.is_empty() {
            return errors;
        }
        let proposed: Vec<ProposedTool> = resolved
            .iter()
            .map(|(e, params)| ProposedTool {
                namespace: &e.namespace,
                id: &e.id,
                kind: e.kind,
                params,
                input_schema: Some(e.contract.input_schema()),
            })
            .collect();
        for (entry, params) in &resolved {
            let ctx = EvalContext {
                tools: &proposed,
                self_params: params,
            };
            if !entry.requires.eval(&|req| req.eval(&ctx)) {
                errors.push(explain_requirement_failure(entry, params, &proposed));
            }
        }
        errors
    }
    /// Validate and finalize into an immutable toolset. Consumes the builder — no further modifications possible. Set
    /// whether the client delivers system reminders to the model. Must be called before [`finalize`]; affects how
    /// description templates render notification promises (see `TemplateContext::system_reminders_enabled`).
    pub fn set_system_reminders_enabled(&mut self, enabled: bool) {
        self.system_reminders_enabled = enabled;
    }
    /// Opt in only when the host prepares file-backed MCP calls before tool dispatch.
    pub fn with_mcp_file_input_preparation(mut self) -> Self {
        self.mcp_file_input_preparation = true;
        self
    }
    pub fn finalize(
        self,
        config: ToolServerConfig,
        ctx: SessionContext,
    ) -> Result<FinalizedToolset, Vec<RequirementError>> {
        self.finalize_with_trunc_config(
            config,
            ctx,
            crate::types::context::TruncationConfig::default(),
            None,
        )
    }
    /// Finalize with an explicit `TruncationConfig` so that per-tool
    /// `max_output_bytes` overrides are reflected in tool descriptions.
    /// `workspace_viewer_ctx` is `None` outside a workspace bind.
    pub fn finalize_with_trunc_config(
        mut self,
        config: ToolServerConfig,
        ctx: SessionContext,
        truncation_config: crate::types::context::TruncationConfig,
        workspace_viewer_ctx: Option<xai_tool_runtime::WorkspaceViewerContext>,
    ) -> Result<FinalizedToolset, Vec<RequirementError>> {
        let errors = self.validate_config(&config);
        if !errors.is_empty() {
            return Err(errors);
        }
        let mcp_file_input_supported =
            self.mcp_file_input_preparation && ctx.fs.supports_bounded_read();
        let preset_name = config.behavior_preset.as_deref().unwrap_or("current");
        let mut kind_to_name: HashMap<ToolKind, String> = HashMap::new();
        for tool_config in &config.tools {
            let Some(entry) = self.tools.get(&tool_config.id) else {
                continue;
            };
            let client_name = tool_config.resolve_client_name(&entry.id);
            kind_to_name.entry(entry.kind).or_insert(client_name);
        }
        let mut kind_params: HashMap<ToolKind, HashMap<String, String>> = HashMap::new();
        for tool_config in &config.tools {
            let Some(entry) = self.tools.get(&tool_config.id) else {
                continue;
            };
            let map = kind_params.entry(entry.kind).or_default();
            let version = crate::versions::resolve_version(
                preset_name,
                &tool_config.id,
                tool_config.behavior_version.as_deref(),
            )
            .expect("validated behavior version");
            let params =
                compute_effective_params(entry, tool_config).expect("validated tool params");
            let hidden = entry
                .metadata
                .hidden_input_params(version.as_deref(), &params);
            if let Some(props) = entry
                .contract
                .input_schema()
                .get("properties")
                .and_then(|p| p.as_object())
            {
                for key in props.keys().filter(|key| !hidden.contains(&key.as_str())) {
                    map.entry(key.clone()).or_insert_with(|| key.clone());
                }
            }
            if let Some(overrides) = &tool_config.params_name_overrides {
                map.extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        let session_folder = crate::types::resources::SessionFolder(ctx.session_folder.clone());
        let feedback_drafts_path =
            crate::implementations::grok_build::send_feedback::drafts_file_path(&session_folder.0);
        let renderer = TemplateRenderer::new(kind_to_name.clone(), kind_params.clone())
            .with_system_reminders_enabled(self.system_reminders_enabled)
            .with_feedback_drafts_path(feedback_drafts_path)
            .with_whole_read(truncation_config.whole_read);
        let mut tools = Vec::new();
        let mut resources = Resources::new();
        resources.insert(crate::types::resources::Terminal(ctx.backend));
        resources.insert(crate::types::resources::FileSystem(ctx.fs));
        let cwd = ctx.cwd;
        resources.insert(crate::types::resources::Cwd(cwd.clone()));
        resources.insert(session_folder);
        resources.insert(crate::types::resources::SessionEnv(ctx.session_env));
        if let Some(hook) = self.sandbox_launch.take() {
            resources.insert(hook);
        }
        if let Some(owner_session_id) = ctx.owner_session_id.clone() {
            resources.insert(crate::types::resources::OwnerSessionId(owner_session_id));
        }
        if let Some(subagent) = ctx.subagent {
            resources.insert(subagent.backend);
            resources.insert(subagent.event_sender);
            resources.insert(subagent.depth);
            resources.insert(subagent.session_id);
        }
        let scheduler_notification_handle = ctx.notification_handle.clone();
        resources.insert(crate::types::resources::NotificationHandle(
            ctx.notification_handle,
        ));
        let startup_skills = ctx.skills;
        resources.insert(crate::types::resources::AvailableSkills(
            startup_skills.clone(),
        ));
        {
            let mut mgr = crate::types::skill_discovery_tracker::SkillManager::new();
            mgr.set_discovery_snapshot_names(
                startup_skills.iter().map(|s| s.name.clone()).collect(),
            );
            mgr.seed(Some(cwd.clone()), None, startup_skills, None, None, None);
            let _ = mgr.take_pending();
            resources.insert(mgr);
        }
        if let Some(memory_backend) = ctx.memory_backend {
            resources.insert(memory_backend);
        }
        if let Some(auth_provider) = ctx.auth_provider.clone() {
            resources.insert(auth_provider);
        }
        if let Ok(client) = crate::implementations::web_search::client::WebSearchClient::new(
            &ctx.web_search_config,
            ctx.api_key_provider.clone(),
        ) {
            let client = client.with_attribution_callback(ctx.attribution_callback.clone());
            resources.insert(client);
        }
        if let Some(lsp) = ctx.lsp {
            resources.insert(lsp);
        }
        let image_gen_config = ctx.image_gen_config;
        let video_gen_config = ctx.video_gen_config;
        if image_gen_config.has_credentials() {
            match crate::implementations::grok_build::image_gen::ImageGenClient::new(
                &image_gen_config,
                ctx.api_key_provider.clone(),
            ) {
                Ok(client) => {
                    let mut client =
                        client.with_attribution_callback(ctx.attribution_callback.clone());
                    if let Some(session_id) = &ctx.owner_session_id {
                        client = client.with_session_id(session_id);
                    }
                    resources.insert(client);
                }
                Err(e) => {
                    tracing::warn!("Failed to create ImageGenClient: {e}");
                }
            }
        }
        if video_gen_config.is_enabled() {
            match crate::implementations::grok_build::video_gen::VideoGenClient::new(
                &video_gen_config,
                ctx.api_key_provider.clone(),
            ) {
                Ok(client) => {
                    let mut client =
                        client.with_attribution_callback(ctx.attribution_callback.clone());
                    if let Some(session_id) = &ctx.owner_session_id {
                        client = client.with_session_id(session_id);
                    }
                    resources.insert(client);
                }
                Err(e) => {
                    tracing::warn!("Failed to create VideoGenClient: {e}");
                }
            }
        }
        if let crate::implementations::grok_build::web_fetch::WebFetchConfig::Enabled {
            params,
            remote_route,
        } = &ctx.web_fetch_config
        {
            match crate::implementations::grok_build::web_fetch::WebFetchClient::new_with_remote(
                params,
                remote_route.clone(),
                ctx.api_key_provider.clone(),
                ctx.attribution_callback.clone(),
            ) {
                Ok(client) => {
                    resources.insert(client);
                }
                Err(e) => {
                    tracing::warn!("Failed to create WebFetchClient: {e}");
                }
            }
        }
        let concise_ns = crate::types::tool::ToolNamespace::GrokBuildConcise.to_string();
        let has_concise_tools = config.tools.iter().any(|tc| {
            self.tools
                .get(&tc.id)
                .is_some_and(|e| e.namespace == concise_ns)
        });
        if has_concise_tools {
            resources.insert(crate::types::resources::SystemRemindersEnabled(false));
        }
        resources.register_state::<crate::reminders::task_completion::ReportedTaskCompletions>();
        resources.register_state::<crate::implementations::grok_build::todo::TodoState>();
        resources.register_state::<crate::types::resources::WebCitationCounter>();
        resources
            .register_state::<
                crate::implementations::cursor_rules_on_read::CursorRulesOnReadTracker,
            >();
        resources
            .register_state::<crate::implementations::grok_build::scheduler::types::SchedulerState>(
            );
        for entry in self.tools.values() {
            (entry.register_params)(&mut resources);
        }
        let persistence = Arc::new(if ctx.state_path.as_os_str().is_empty() {
            ResourcesPersistence::noop()
        } else {
            let dir = ctx.state_path.parent().unwrap_or(&ctx.state_path);
            ResourcesPersistence::new(dir.join("resources_state.json"))
        });
        persistence.load(&mut resources);
        let renderer_arc = Arc::new(renderer.clone());
        let truncation = Arc::new(truncation_config.clone());
        let local_registry = self.shared_local_registry.take().unwrap_or_default();
        for tool_config in &config.tools {
            let entry = self.tools.remove(&tool_config.id).unwrap();
            let handle = (entry.register_in_local)(&local_registry);
            let contract_version = crate::versions::resolve_version(
                preset_name,
                &tool_config.id,
                tool_config.behavior_version.as_deref(),
            )
            .map_err(|e| {
                vec![
                    RequirementError::new(tool_config.id.clone(), e)
                        .with_field_path("behavior_version")
                        .with_bad_value(serde_json::Value::String(
                            tool_config.behavior_version.clone().unwrap_or_default(),
                        ))
                        .with_category("behavior_version"),
                ]
            })?;
            let client_name = tool_config.resolve_client_name(&entry.id);
            let param_map = tool_config
                .params_name_overrides
                .clone()
                .unwrap_or_default();
            let reverse_params: HashMap<String, String> = param_map
                .iter()
                .map(|(canonical, client)| (client.clone(), canonical.clone()))
                .collect();
            let mut effective_params = compute_effective_params(&entry, tool_config)
                .map_err(|e| vec![requirement_error_from_param_error(&tool_config.id, e)])?;
            if entry.kind == ToolKind::UseTool {
                effective_params = merge_json(
                    &effective_params,
                    &serde_json::json!({crate::implementations::use_tool::FILE_INPUT_SUPPORTED: mcp_file_input_supported}),
                );
            }
            (entry.apply_params)(&effective_params, &mut resources);
            tools.push(Arc::new(FinalizedTool {
                namespace: entry.namespace,
                registry_id: entry.id.clone(),
                id: entry.id,
                client_name,
                metadata: entry.metadata,
                output_converter: Arc::from(entry.output_converter),
                contract: entry.contract,
                handle,
                projection: Some(ConfiguredProjection {
                    description_override: tool_config.description_override.clone(),
                    param_map,
                    renderer: renderer_arc.clone(),
                    truncation: truncation.clone(),
                    file_input_supported: entry.kind == ToolKind::UseTool
                        && mcp_file_input_supported,
                }),
                effective_params,
                reverse_params,
                parse_input: Arc::from(entry.parse_input),
                contract_version,
            }));
        }
        let native_tool_names: std::collections::HashSet<String> = tools
            .iter()
            .filter(|t| t.metadata.tool_namespace() != ToolNamespace::MCP)
            .map(|t| t.client_name.clone())
            .collect();
        resources.insert(crate::types::resources::EnabledNativeToolNames(
            native_tool_names,
        ));
        resources.insert(crate::types::resources::NativeToolClientNames(
            tools
                .iter()
                .filter(|tool| tool.metadata.tool_namespace() != ToolNamespace::MCP)
                .map(|tool| (tool.registry_id.clone(), tool.client_name.clone()))
                .collect(),
        ));
        let proposed: Vec<ProposedTool> = tools
            .iter()
            .map(|t| ProposedTool {
                namespace: &t.namespace,
                id: &t.id,
                kind: t.metadata.kind(),
                params: &t.effective_params,
                input_schema: Some(t.contract.input_schema()),
            })
            .collect();
        let empty_params = serde_json::Value::Object(Default::default());
        let mut active_reminders: Vec<Box<dyn Reminder + Send + Sync>> = Vec::new();
        for entry in self.reminders {
            let ctx = EvalContext {
                tools: &proposed,
                self_params: &empty_params,
            };
            if entry.requires.eval(&|req| req.eval(&ctx)) {
                active_reminders.push(entry.reminder);
            }
        }
        resources.insert(renderer);
        let (scheduler_cmd_rx, scheduler_cancel_token) =
            if let Some(parent_handle) = ctx.parent_scheduler_handle {
                resources.insert(parent_handle);
                (None, None)
            } else {
                let (scheduler_cmd_tx, scheduler_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                resources.insert(
                    crate::implementations::grok_build::scheduler::types::SchedulerHandle(
                        scheduler_cmd_tx,
                    ),
                );
                (Some(scheduler_cmd_rx), Some(cancel_token))
            };
        resources.insert(crate::types::resources::TruncationCfg(truncation_config));
        let shared_resources = resources.into_shared();
        if let (Some(cmd_rx), Some(cancel_token)) = (scheduler_cmd_rx, &scheduler_cancel_token) {
            let actor = crate::implementations::grok_build::scheduler::actor::SchedulerActor {
                resources: shared_resources.clone(),
                resources_persistence: persistence.clone(),
                notification_handle: scheduler_notification_handle,
                cmd_rx,
                cancel_token: cancel_token.clone(),
                clock: Default::default(),
                pending_removal: None,
                blocked_expiries: Default::default(),
            };
            tokio::spawn(actor.run());
        }
        Ok(FinalizedToolset {
            tools: RwLock::new(Arc::new(ToolInventory {
                entries: tools,
                gateway: Arc::default(),
            })),
            reminders: active_reminders,
            resources: shared_resources,
            resources_persistence: persistence,
            scheduler_cancel: scheduler_cancel_token,
            local_registry,
            renderer: renderer_arc,
            system_reminder_tag: ctx.system_reminder_tag,
            workspace_viewer_ctx,
        })
    }
}
impl Drop for FinalizedToolset {
    fn drop(&mut self) {
        if let Some(cancel) = self.scheduler_cancel.take() {
            cancel.cancel();
        }
    }
}
/// Calls `FinalizedToolset::call_raw()`, bypassing the outer `ToolBridge` mutex to avoid deadlock when `use_tool` dispatches to a target MCP
/// tool. Stored in [`InnerDispatch`] inside `ToolCallContext::extensions` — stack-bounded, dropped when `Tool::run()` returns. Implements the
/// canonical `xai_tool_runtime::ToolDispatch` trait so the dispatch contract is uniform across all boundaries.
struct InnerDispatchForToolset {
    toolset: Arc<FinalizedToolset>,
    inventory: Arc<ToolInventory>,
}
#[async_trait::async_trait]
impl xai_tool_runtime::ToolDispatch for InnerDispatchForToolset {
    async fn call(
        &self,
        tool_id: xai_tool_protocol::ToolId,
        args: serde_json::Value,
        ctx: xai_tool_runtime::ToolCallContext,
    ) -> xai_tool_runtime::ToolStream<xai_tool_runtime::TypedToolOutput> {
        let result = self
            .toolset
            .call_raw(&self.inventory, tool_id.as_str(), args, ctx)
            .await
            .and_then(|output| {
                let value = serde_json::to_value(&output).map_err(|e| {
                    xai_tool_runtime::ToolError::custom("output_encoding", e.to_string())
                })?;
                Ok(xai_tool_runtime::TypedToolOutput::from_value(
                    tool_id.clone(),
                    value,
                ))
            });
        xai_tool_runtime::terminal_only(result)
    }
}
impl FinalizedToolset {
    /// Construct an empty toolset for tests. No tools, no background tasks.
    ///
    /// Safe to call from sync `#[test]` — does not require a tokio runtime.
    pub fn empty_for_test() -> Self {
        Self {
            tools: RwLock::new(Arc::new(ToolInventory {
                entries: vec![],
                gateway: Arc::default(),
            })),
            reminders: vec![],
            resources: Arc::new(tokio::sync::Mutex::new(
                crate::types::resources::Resources::default(),
            )),
            resources_persistence: Arc::new(ResourcesPersistence::noop()),
            scheduler_cancel: None,
            local_registry: xai_computer_hub_sdk::LocalRegistry::new(),
            renderer: Arc::new(TemplateRenderer::new(
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )),
            system_reminder_tag: "system-reminder",
            workspace_viewer_ctx: None,
        }
    }
    pub fn inventory(&self) -> Arc<ToolInventory> {
        self.tools.read().clone()
    }

    pub fn local_registry(&self) -> &xai_computer_hub_sdk::LocalRegistry {
        &self.local_registry
    }
    /// Whether the server must await this tool's in-process cancellation cleanup.
    pub fn cooperative_cancellation(&self, tool_name: &str) -> bool {
        {
            let _ = tool_name;
            false
        }
    }
    /// Get all tool definitions to send to the client.
    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.inventory().tool_definitions().cloned().collect()
    }
    /// Clone a consistent inventory paired with each entry's actual namespace.
    pub fn tools_namespaced(&self) -> Vec<(ToolDefinition, ToolNamespace)> {
        self.inventory()
            .iter()
            .map(|tool| {
                (
                    tool.definition(false).clone(),
                    tool.metadata.tool_namespace(),
                )
            })
            .collect()
    }
    /// Clone definitions with their registered namespace and kind under one lock.
    pub fn tools_with_identity(&self) -> Vec<(ToolDefinition, ToolNamespace, ToolKind)> {
        let tools = self.inventory();
        #[cfg(test)]
        tests::bridge_inventory_read_barrier();
        tools
            .iter()
            .map(|tool| {
                (
                    tool.definition(false).clone(),
                    tool.metadata.tool_namespace(),
                    tool.metadata.kind(),
                )
            })
            .collect()
    }
    /// Capture both backend declaration forms and their identity under one inventory lock.
    pub fn tool_definition_variants(&self) -> Vec<ToolDefinitionVariants> {
        let tools = self.inventory();
        #[cfg(test)]
        tests::bridge_inventory_read_barrier();
        tools.tool_definition_variants()
    }

    /// Client-facing name of the (first) enabled tool of `kind`, honoring `name_override` / preset
    /// renames — `None` if no tool of that kind is enabled. Mirrors `${{ tools.by_kind.<kind> }}`
    /// template resolution; used
    pub fn tool_name_for_kind(&self, kind: ToolKind) -> Option<String> {
        self.renderer.tool_for_kind(kind).map(str::to_owned)
    }
    /// Qualified registration id (`GrokBuild:read_file`) and managed behavior version.
    /// Lookup is by the finalized client-facing name. Unknown, custom, and dynamic
    /// registrations return `None`; callers use one opaque class instead of the alias.
    pub fn registered_identity(&self, client_name: &str) -> Option<RegisteredToolIdentity> {
        let tools = self.tools.read();
        let tool = tools.iter().find(|tool| tool.client_name == client_name)?;
        if tool.projection.is_none() || tool.metadata.tool_namespace() == ToolNamespace::MCP {
            return None;
        }
        Some(RegisteredToolIdentity {
            tool_id: format!("{}:{}", tool.namespace, tool.id),
            version: tool.contract_version.clone(),
        })
    }
    /// Client-facing name for a canonical registry ID, honoring name overrides.
    pub fn tool_name_for_registry_id(&self, registry_id: &str) -> Option<String> {
        self.inventory()
            .iter()
            .find(|tool| tool.registry_id == registry_id)
            .map(|tool| tool.client_name.clone())
    }
    /// Map of client-facing tool name → snake_case [`ToolKind`] key.
    pub fn tool_kinds(&self) -> HashMap<String, String> {
        self.inventory()
            .iter()
            .map(|t| (t.client_name.clone(), t.metadata.kind().as_key().to_owned()))
            .collect()
    }
    /// Map of client-facing tool name → typed [`ToolKind`]. Unlike the finalize-request `ToolConfig`s (whose `kind` is
    /// `None` when built from raw IDs over gRPC), the finalized tools always know their real kind from the registry
    /// metadata — use this for kind-derived metadata in server responses (e.g. capability-mode classification).
    pub fn tool_kind_map(&self) -> HashMap<String, ToolKind> {
        self.inventory()
            .iter()
            .map(|t| (t.client_name.clone(), t.metadata.kind()))
            .collect()
    }
    /// Finalized canonical-to-client parameter names by tool kind.
    pub fn template_param_names(&self) -> HashMap<ToolKind, HashMap<String, String>> {
        self.renderer.param_names()
    }
    pub async fn update_resource<T: Send + Sync + 'static>(&self, resource: T) {
        self.resources.lock().await.insert(resource);
    }
    /// Seed many resources under one lock. The closure runs under the lock; keep it to plain inserts.
    pub async fn update_resources_with(
        &self,
        seed: impl FnOnce(&mut crate::types::resources::Resources),
    ) {
        seed(&mut *self.resources.lock().await);
    }
    /// Clone a typed resource out of this toolset, if present. Used to carry session-scoped
    /// backends (e.g. the browser service) across toolset rebuilds so live state survives a hot
    /// reload.
    pub async fn get_resource_cloned<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.resources.lock().await.get::<T>().cloned()
    }
    /// Get built-in tool definitions, excluding entries whose metadata reports MCP.
    pub fn tool_definitions_builtins_only(&self) -> Vec<ToolDefinition> {
        self.inventory()
            .iter()
            .filter(|t| t.metadata.tool_namespace() != ToolNamespace::MCP)
            .map(|t| t.definition(false).clone())
            .collect()
    }
    /// Built-in definitions with `use_tool` advertised inline-only. The Anthropic Messages API rejects the file-form
    /// schema's root-level union, and Messages-backed models must not see the file forms at all.
    pub fn tool_definitions_builtins_only_inline_mcp(&self) -> Vec<ToolDefinition> {
        self.inventory()
            .iter()
            .filter(|t| t.metadata.tool_namespace() != ToolNamespace::MCP)
            .map(|t| t.definition(true).clone())
            .collect()
    }
    /// Get the resolved contract version for a tool by its client-facing name. Returns `None` if
    /// the tool is not found or is not version-managed. Returns an owned `String` because the
    /// internal `RwLock` read guard cannot outlive this call.
    pub fn get_contract_version(&self, tool_name: &str) -> Option<String> {
        self.inventory()
            .iter()
            .find(|t| t.client_name == tool_name)
            .and_then(|t| t.contract_version.clone())
    }
    /// Look up a tool's metadata by its client-facing name. Returns `None` for unknown tools.
    pub fn get_tool_metadata(&self, tool_name: &str) -> Option<Arc<dyn ToolMetadata>> {
        self.inventory()
            .iter()
            .find(|t| t.client_name == tool_name)
            .map(|t| t.metadata.clone())
    }
    /// The client-facing name of the argument a tool's [`ToolMetadata::lock_path_param`] refers
    /// to, for a tool looked up by its client-facing name. The declaration names the canonical
    /// parameter; a session may have renamed it for the model, and a client keying a per-path
    /// lock must look at the name it actually sends. `None` for unknown tools and tools that
    /// declare no path.
    pub fn lock_path_client_param(&self, tool_name: &str) -> Option<String> {
        let tools = self.tools.read();
        let tool = tools.iter().find(|t| t.client_name == tool_name)?;
        let canonical = tool.metadata.lock_path_param()?;
        Some(
            tool.reverse_params
                .iter()
                .find_map(|(client, canon)| (canon == canonical).then(|| client.clone()))
                .unwrap_or_else(|| canonical.to_string()),
        )
    }
    /// Resolve canonical [`ToolIdentity`] (kind, namespace, presentation label) for a tool by its client-facing wire name.
    /// Drives the first-party `x.ai/*` tool `_meta` contract (tool normalization). Returns `None` for unknown tools (e.g.
    /// uninitialized MCP, backend-only tools).
    pub fn tool_identity(&self, tool_name: &str) -> Option<crate::normalization::ToolIdentity> {
        self.inventory()
            .iter()
            .find(|t| t.client_name == tool_name)
            .map(|t| crate::normalization::tool_identity_of(t.metadata.as_ref()))
    }
    fn tool_not_found_error(tool_name: &str) -> xai_tool_runtime::ToolError {
        let tid = xai_tool_protocol::ToolId::new(tool_name)
            .unwrap_or_else(|_| xai_tool_protocol::ToolId::new("unknown").expect("valid"));
        xai_tool_runtime::ToolError::not_found(tid, format!("Tool not found: {tool_name}"))
    }
    /// Whether a registered target is an MCP tool; absence permits a managed-catalog lookup.
    pub fn is_mcp_target(&self, tool_name: &str) -> Option<bool> {
        self.inventory()
            .iter()
            .find(|tool| tool.client_name == tool_name)
            .map(|tool| tool.metadata.tool_namespace() == ToolNamespace::MCP)
    }
    /// Parse an MCP wrapper from original JSON before key remapping loses duplicates.
    pub fn parse_mcp_wrapper_json(
        &self,
        tool_name: &str,
        arguments: &str,
    ) -> Result<crate::implementations::UseToolInput, xai_tool_runtime::ToolError> {
        self.inventory()
            .parse_mcp_wrapper_json(tool_name, arguments)
    }
    /// Convert only this finalized wrapper's canonical keys into its model-facing keys.
    pub fn model_mcp_arguments(
        &self,
        tool_name: &str,
        input: &crate::implementations::UseToolInput,
    ) -> Result<serde_json::Value, xai_tool_runtime::ToolError> {
        let value = serde_json::to_value(input)
            .map_err(|e| xai_tool_runtime::ToolError::invalid_arguments(e.to_string()))?;
        self.model_facing_arguments(tool_name, value)
    }
    /// Project canonical argument keys onto this tool's model-facing names.
    ///
    /// Same reverse map as [`Self::model_mcp_arguments`].
    pub fn model_facing_arguments(
        &self,
        tool_name: &str,
        canonical: serde_json::Value,
    ) -> Result<serde_json::Value, xai_tool_runtime::ToolError> {
        let tools = self.tools.read();
        let tool = tools
            .iter()
            .find(|t| t.client_name == tool_name)
            .ok_or_else(|| Self::tool_not_found_error(tool_name))?;
        let forward: HashMap<_, _> = tool
            .reverse_params
            .iter()
            .map(|(client, name)| (name.clone(), client.clone()))
            .collect();
        crate::util::remap::remap_json_keys_checked(canonical, &forward)
            .map_err(xai_tool_runtime::ToolError::invalid_arguments)
    }
    pub async fn try_parse(
        &self,
        tool_name: &str,
        tool_params: &serde_json::Value,
    ) -> Result<ToolInput, xai_tool_runtime::ToolError> {
        self.inventory().try_parse(tool_name, tool_params)
    }
    /// Execute a tool, returning only its raw output. Unlike [`call()`], this skips reminders and persistence. Used by `InnerDispatchForToolset` so
    /// that `use_tool`'s dispatch to a target tool does not double-run post-processing: the outer `call("use_tool")` does one round of
    /// post-processing over the target's output. Inner dispatch is intentionally **not** populated in the forwarded context.
    async fn call_raw(
        &self,
        inventory: &Arc<ToolInventory>,
        tool_name: &str,
        tool_args: serde_json::Value,
        parent_ctx: xai_tool_runtime::ToolCallContext,
    ) -> Result<crate::types::output::ToolOutput, xai_tool_runtime::ToolError> {
        if !Arc::ptr_eq(&self.inventory(), inventory) {
            return Err(stale_approval());
        }
        let entry = inventory.lookup(tool_name)?;
        if entry.metadata.tool_namespace() != ToolNamespace::MCP {
            return Err(xai_tool_runtime::ToolError::invalid_arguments(
                "not an MCP target",
            ));
        }
        let canonical_params = entry.canonical_args(tool_args)?;
        let reverse_params = &entry.reverse_params;
        let mut ctx = xai_tool_runtime::ToolCallContext::new(parent_ctx.call_id.clone());
        ctx.extensions.insert(self.resources.clone());
        ctx.extensions.insert_arc(Arc::clone(&self.renderer));
        if let Some(cancellation) = parent_ctx.get::<xai_tool_runtime::Cancellation>() {
            ctx.extensions.insert((*cancellation).clone());
        }
        ctx.extensions.insert(
            crate::types::resources::InvokingToolParamNames::from_reverse_params(reverse_params),
        );
        if let Some(cwd) = parent_ctx.extensions.get::<xai_tool_runtime::Cwd>() {
            ctx.extensions.insert((*cwd).clone());
        }
        crate::types::source_summary::copy_call_facts(&parent_ctx, &mut ctx);
        let stream = entry.handle.execute(ctx, canonical_params).await;
        let value = drain_value_stream(stream).await?;
        (entry.output_converter)(value)
            .map_err(|e| xai_tool_runtime::ToolError::custom("output_decoding", e.to_string()))
    }
    /// Dispatch a tool call by client-facing name with client-facing params. `cwd_override` — optional per-call working
    /// directory. When `Some`, tools will use this instead of the session `Cwd` from Resources. This is stack-local (not
    /// shared state), so concurrent calls with different overrides don't race.
    pub async fn call(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        tool_call_id: &str,
        cwd_override: Option<std::path::PathBuf>,
    ) -> Result<ToolRunResult, xai_tool_runtime::ToolError> {
        self.call_with_cancellation(tool_name, tool_args, tool_call_id, cwd_override, None)
            .await
    }
    /// Dispatch with cooperative cancellation exposed to the tool.
    pub async fn call_with_cancellation(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        tool_call_id: &str,
        cwd_override: Option<std::path::PathBuf>,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<ToolRunResult, xai_tool_runtime::ToolError> {
        self.call_with_context(
            tool_name,
            tool_args,
            context_for_call(tool_call_id, cwd_override, cancellation),
        )
        .await
    }
    /// Dispatch with a caller-built context. Host resources replace anything the caller supplied.
    pub async fn call_with_context(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        ctx: xai_tool_runtime::ToolCallContext,
    ) -> Result<ToolRunResult, xai_tool_runtime::ToolError> {
        use futures::StreamExt;
        let mut stream = self.call_streaming_with_context(tool_name, tool_args, ctx);
        while let Some(item) = stream.next().await {
            match item {
                xai_tool_runtime::ToolStreamItem::Progress(_) => continue,
                xai_tool_runtime::ToolStreamItem::Terminal(result) => return result,
            }
        }
        Err(stream_no_terminal_error())
    }
    /// Streaming sibling of [`call`]. This is a non-`async` inherent method: it synchronously builds and returns a `'static` boxed stream. Because
    /// [`ToolStream`] is `'static`, all `.await` and `Arc::clone(self)` happen *inside* the stream block so nothing borrows `self` across the
    /// stream. [`ToolStream`]: xai_tool_runtime::ToolStream [`ToolStreamItem::Progress`]: xai_tool_runtime::ToolStreamItem::Progress
    pub fn call_streaming(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        tool_call_id: &str,
        cwd_override: Option<std::path::PathBuf>,
    ) -> xai_tool_runtime::ToolStream<ToolRunResult> {
        self.call_streaming_with_cancellation(
            tool_name,
            tool_args,
            tool_call_id,
            cwd_override,
            None,
        )
    }
    /// Streaming dispatch with cooperative cancellation exposed to the tool.
    pub fn call_streaming_with_cancellation(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        tool_call_id: &str,
        cwd_override: Option<std::path::PathBuf>,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> xai_tool_runtime::ToolStream<ToolRunResult> {
        self.call_streaming_with_context(
            tool_name,
            tool_args,
            context_for_call(tool_call_id, cwd_override, cancellation),
        )
    }
    pub fn call_streaming_with_context(
        self: &Arc<Self>,
        tool_name: &str,
        tool_args: serde_json::Value,
        ctx: xai_tool_runtime::ToolCallContext,
    ) -> xai_tool_runtime::ToolStream<ToolRunResult> {
        use futures::StreamExt;
        let this = Arc::clone(self);
        let inventory = self.inventory();
        let tool_name = tool_name.to_owned();
        Box::pin(async_stream::stream! {
            let parts = match this.prepare_dispatch(&inventory, &tool_name, tool_args, ctx) {
                Ok(parts) => parts,
                Err(e) => {
                    yield xai_tool_runtime::ToolStreamItem::Terminal(Err(e));
                    return;
                }
            };
            let DispatchParts {
                workspace_access,
                lr_handle,
                mut ctx,
                canonical_params,
                output_converter,
                effective_tool_name,
            } = parts;

            let permit = match this.acquire_workspace(&inventory, workspace_access, &mut ctx).await {
                Ok(permit) => permit,
                Err(e) => {
                    yield xai_tool_runtime::ToolStreamItem::Terminal(Err(e));
                    return;
                }
            };
            let spill = crate::util::spill::SpillContext::from_call(&ctx);
            let mut inner = lr_handle.execute(ctx, canonical_params).await;
            while let Some(item) = inner.next().await {
                match item {
                    xai_tool_runtime::ToolStreamItem::Progress(p) => {
                        yield xai_tool_runtime::ToolStreamItem::Progress(p);
                    }
                    xai_tool_runtime::ToolStreamItem::Terminal(result) => {
                        drop(inner);
                        drop(permit);
                        let run_result = match result {
                            Ok(typed) => this
                                .finalize_output(typed.value, &output_converter, effective_tool_name, &spill)
                                .await,
                            Err(e) => Err(e),
                        };
                        yield xai_tool_runtime::ToolStreamItem::Terminal(run_result);
                        return;
                    }
                }
            }
            drop(inner);
            drop(permit);
            yield xai_tool_runtime::ToolStreamItem::Terminal(Err(stream_no_terminal_error()));
        })
    }
    async fn acquire_workspace(
        &self,
        inventory: &Arc<ToolInventory>,
        access: Option<Concurrency>,
        ctx: &mut xai_tool_runtime::ToolCallContext,
    ) -> Result<Option<Arc<WorkspacePermit>>, xai_tool_runtime::ToolError> {
        let Some(workspace) = ctx.extensions.remove::<WorkspaceDispatch>() else {
            return Ok(None);
        };
        let cancellation = ctx.get::<xai_tool_runtime::Cancellation>();
        let token = cancellation.as_ref().map(|c| &c.0);
        let permit = if let Some(access) = access {
            let permit = WorkspacePermit::acquire(workspace.lock.clone(), access, token).await?;
            ctx.extensions.insert_arc(permit.clone());
            Some(permit)
        } else {
            None
        };
        // The session binding and the registration can both change while queued.
        if !(workspace.still_bound)() || !Arc::ptr_eq(inventory, &self.inventory()) {
            return Err(stale_approval());
        }
        if token.is_some_and(|token| token.is_cancelled()) {
            return Err(crate::contract::cancelled());
        }
        Ok(permit)
    }

    /// Verify the pinned generation before queuing an approved call.
    fn prepare_dispatch(
        self: &Arc<Self>,
        inventory: &Arc<ToolInventory>,
        tool_name: &str,
        tool_args: serde_json::Value,
        mut ctx: xai_tool_runtime::ToolCallContext,
    ) -> Result<DispatchParts, xai_tool_runtime::ToolError> {
        if !Arc::ptr_eq(inventory, &self.inventory()) {
            return Err(stale_approval());
        }
        let approval = ctx.extensions.remove::<ToolApproval>();
        if let Some(approval) = &approval
            && (!Arc::ptr_eq(&approval.0.inventory, inventory)
                || approval.0.name != tool_name
                || approval.0.arguments != tool_args)
        {
            return Err(stale_approval());
        }
        let entry = inventory.lookup(tool_name)?;
        let canonical_params = entry.canonical_args(tool_args)?;
        let reverse_params = &entry.reverse_params;
        let contract_version = entry.contract_version.clone();
        let effective_tool_name = if entry.metadata.kind() == ToolKind::UseTool {
            let input: crate::implementations::UseToolInput =
                serde_json::from_value(canonical_params.clone())?;
            inventory.validate_target(&input)?;
            input.target_name().map(str::to_owned)
        } else {
            None
        };
        if approval.is_none()
            && (entry.contract.requires_prompt()
                || (entry.metadata.tool_namespace() == ToolNamespace::Codex
                    && entry.metadata.kind() == ToolKind::Edit
                    && ctx.get::<WorkspaceDispatch>().is_some()))
        {
            return Err(prompt_required());
        }
        if let Some(approved) = &approval {
            if let Some(plan) = &approved.0.patch_plan {
                ctx.extensions.insert_arc(plan.clone());
            }
            if let Some(policy) = &approved.0.patch_policy {
                ctx.insert(codex::apply_patch::tool::PatchPolicy(policy.clone()));
            }
        }
        ctx.extensions.insert(self.resources.clone());
        ctx.extensions.insert_arc(Arc::clone(&self.renderer));
        ctx.extensions.insert(
            crate::types::resources::InvokingToolParamNames::from_reverse_params(reverse_params),
        );
        ctx.extensions.remove::<xai_tool_runtime::BehaviorVersion>();
        if let Some(version) = contract_version {
            ctx.extensions
                .insert(xai_tool_runtime::BehaviorVersion(version));
        }
        ctx.extensions.remove::<InnerDispatch>();
        if effective_tool_name.is_some() {
            ctx.extensions.insert_arc(inventory.clone());
            ctx.extensions
                .insert(InnerDispatch(Arc::new(InnerDispatchForToolset {
                    toolset: Arc::clone(self),
                    inventory: inventory.clone(),
                })));
        }
        if let Some(wvc) = self.workspace_viewer_ctx.as_ref() {
            ctx.extensions.insert(wvc.clone());
        } else {
            ctx.extensions
                .remove::<xai_tool_runtime::WorkspaceViewerContext>();
        }
        Ok(DispatchParts {
            workspace_access: entry.contract.workspace_access(&canonical_params),
            lr_handle: entry.handle.clone(),
            ctx,
            canonical_params,
            output_converter: entry.output_converter.clone(),
            effective_tool_name,
        })
    }
    /// Post-dispatch tail shared by [`call`] / [`call_streaming`]. Applies the `output_converter` to the terminal `value`,
    /// collects reminders, renders prompt text, persists resources, and builds the final [`ToolRunResult`]. This is the
    /// single source of truth for terminal-result construction so the streaming and non-streaming paths can never diverge.
    async fn finalize_output(
        &self,
        value: serde_json::Value,
        output_converter: &OutputConverter,
        effective_tool_name: Option<String>,
        spill: &crate::util::spill::SpillContext,
    ) -> Result<ToolRunResult, xai_tool_runtime::ToolError> {
        let output = (output_converter)(value)
            .map_err(|e| xai_tool_runtime::ToolError::custom("output_decoding", e.to_string()))?;
        let reminders_enabled;
        {
            reminders_enabled = self
                .resources
                .lock()
                .await
                .get::<crate::types::resources::SystemRemindersEnabled>()
                .is_none_or(|e| e.0);
        }
        let reminders = if reminders_enabled {
            let mut r = Vec::new();
            for reminder in &self.reminders {
                let extra = reminder
                    .collect_reminders(self.resources.clone(), &output)
                    .await;
                r.extend(extra);
            }
            r
        } else {
            Vec::new()
        };
        let prompt_text = output.to_prompt_format();
        let prompt_text = crate::reminders::format_with_reminders(
            prompt_text,
            reminders,
            self.system_reminder_tag,
        );
        let prompt_text = if matches!(
            &output,
            ToolOutput::TaskOutput(_) | ToolOutput::SubagentCompleted(_)
        ) {
            grok_build::task_output::bounded_worker_response(prompt_text, spill).await
        } else {
            prompt_text
        };
        {
            let res = self.resources.lock().await;
            self.resources_persistence.save(&res);
        }
        Ok(ToolRunResult {
            output,
            prompt_text,
            effective_tool_name,
        })
    }
    /// Reverse-remap client-facing param names to canonical names.
    pub fn remap_params(&self, tool_name: &str, tool_args: serde_json::Value) -> serde_json::Value {
        let reverse_params = {
            let tools = self.tools.read();
            tools
                .iter()
                .find(|t| t.client_name == tool_name)
                .map(|t| t.reverse_params.clone())
                .unwrap_or_default()
        };
        if reverse_params.is_empty() {
            tool_args
        } else {
            remap_json_keys(tool_args, &reverse_params)
        }
    }
    /// Persist resources state to disk.
    pub async fn persist_state(&self) {
        let res = self.resources.lock().await;
        self.resources_persistence.save(&res);
    }
    /// Publish the managed catalog together with its executable and self-contained schemas.
    pub fn publish_gateway(
        &self,
        catalog: &crate::types::resources::ManagedGatewayToolCatalog,
        client: Option<&ManagedGatewayToolClient>,
    ) {
        use crate::contract::*;
        let mut gateway = HashMap::new();
        if let Some(client) = client {
            for (name, source) in &catalog.0 {
                let declaration = ContractDeclaration::new(
                    InputSchema::for_args::<serde_json::Value>(),
                    SchemaProjection::Remote,
                    SideEffects::Unknown,
                    ReplayPolicy::Never,
                    TurnScope::Owned,
                    Concurrency::WriteExclusive,
                    SurfacePolicy::Dynamic,
                );
                if let Ok(contract) = declaration.bind::<serde_json::Value>(
                    ToolNamespace::MCP,
                    Registration::Dynamic(Some(source.input_schema.clone())),
                ) {
                    gateway.insert(
                        name.clone(),
                        GatewayEntry {
                            client: client.clone(),
                            source: source.clone(),
                            contract,
                        },
                    );
                }
            }
        }
        let mut tools = self.tools.write();
        if gateway.is_empty() && tools.gateway.is_empty() {
            return;
        }
        *tools = Arc::new(ToolInventory {
            entries: tools.entries.clone(),
            gateway: Arc::new(gateway),
        });
    }

    /// Only these concrete built-ins may be restored after a memory toggle.
    pub fn register_memory_tools(&self) -> Result<(), xai_tool_runtime::ToolError> {
        use crate::implementations::memory::{MemoryGetImpl, MemorySearchImpl};
        self.register_memory_tool(MemorySearchImpl)?;
        self.register_memory_tool(MemoryGetImpl)
    }

    fn register_memory_tool<T>(&self, tool: T) -> Result<(), xai_tool_runtime::ToolError>
    where
        T: xai_tool_runtime::Tool + ToolMetadata + std::fmt::Debug + 'static,
        T::Args: Into<ToolInput>,
    {
        self.install_runtime_tool(
            tool.id().to_string(),
            tool,
            Registration::BuiltIn(std::any::TypeId::of::<T>()),
            |json| Ok(serde_json::from_value::<T::Args>(json)?.into()),
        )
    }

    /// External registrations always require approval, even for typed arguments.
    pub fn register_tool<T>(
        &self,
        name: String,
        tool: T,
        input_schema_override: Option<serde_json::Value>,
    ) -> Result<(), xai_tool_runtime::ToolError>
    where
        T: xai_tool_runtime::Tool + ToolMetadata + std::fmt::Debug + Send + Sync + 'static,
        T::Output: serde::Serialize,
    {
        let tool_name = name.clone();
        self.install_runtime_tool(
            name,
            tool,
            Registration::Dynamic(input_schema_override),
            move |json| {
                serde_json::from_value::<T::Args>(json.clone())?;
                Ok(ToolInput::MCPTool(crate::types::tool_io::MCPToolInput {
                    tool_name: tool_name.clone(),
                    tool_input: json,
                }))
            },
        )
    }

    fn install_runtime_tool<T>(
        &self,
        name: String,
        tool: T,
        registration: Registration,
        parse_input: impl Fn(serde_json::Value) -> Result<ToolInput, xai_tool_runtime::ToolError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), xai_tool_runtime::ToolError>
    where
        T: xai_tool_runtime::Tool + ToolMetadata + std::fmt::Debug + 'static,
    {
        if name.trim().is_empty() {
            return Err(xai_tool_runtime::ToolError::invalid_arguments(
                "tool name is empty",
            ));
        }
        let tool = Arc::new(tool);
        let namespace = tool.tool_namespace();
        let contract = tool.contract().bind::<T::Args>(namespace, registration)?;
        let namespace = namespace.to_string();
        let registry_id = xai_tool_runtime::Tool::id(tool.as_ref())
            .as_str()
            .to_owned();
        let mut tools = self.tools.write();
        if tools.iter().any(|t| t.client_name == name) {
            return Err(xai_tool_runtime::ToolError::invalid_arguments(format!(
                "Tool already registered: {name}"
            )));
        }
        self.local_registry.register_arc(tool.clone());
        let handle = Arc::new(xai_computer_hub_core::ErasedTool::from_arc(tool.clone()));
        let mut entries = tools.entries.clone();
        entries.push(Arc::new(FinalizedTool {
            namespace,
            id: name.clone(),
            registry_id,
            client_name: name.clone(),
            metadata: tool,
            projection: None,
            output_converter: Arc::new(|value| {
                serde_json::from_value::<ToolOutput>(value.clone()).or_else(|_| match value {
                    serde_json::Value::String(s) => Ok(ToolOutput::Text(s.into())),
                    other => Ok(ToolOutput::Dynamic(other.into())),
                })
            }),
            contract,
            handle,
            effective_params: serde_json::Value::Object(Default::default()),
            reverse_params: HashMap::new(),
            parse_input: Arc::new(parse_input),
            contract_version: None,
        }));
        *tools = Arc::new(ToolInventory {
            entries,
            gateway: tools.gateway.clone(),
        });
        Ok(())
    }
    pub fn unregister_tools_by_prefix(&self, prefix: &str) -> usize {
        self.remove_tools(|name| name.starts_with(prefix))
    }
    pub fn unregister_tool_by_name(&self, name: &str) -> bool {
        self.remove_tools(|candidate| candidate == name) != 0
    }
    fn remove_tools(&self, remove: impl Fn(&str) -> bool) -> usize {
        let mut tools = self.tools.write();
        let mut entries = tools.entries.clone();
        entries.retain(|tool| !remove(&tool.client_name));
        let removed = tools.entries.len() - entries.len();
        if removed != 0 {
            for tool in tools.iter().filter(|tool| remove(&tool.client_name)) {
                if let Ok(id) = xai_tool_protocol::ToolId::new(&tool.registry_id) {
                    self.local_registry.unregister(&id);
                }
            }
            *tools = Arc::new(ToolInventory {
                entries,
                gateway: tools.gateway.clone(),
            });
        }
        removed
    }
    /// Flush any pending persistence writes. Call on graceful shutdown.
    pub async fn flush_persistence(&self) {
        self.resources_persistence.flush().await;
    }
    /// Serialize current in-memory state, write it to disk, and wait for the write to complete. Returns where it landed, or
    /// `None` for a session that persists nothing. Unlike `flush_persistence()`, which only flushes previously queued
    /// snapshots, this takes a fresh snapshot first.
    pub async fn save_and_flush_persistence(&self) -> Option<&std::path::Path> {
        {
            let res = self.resources.lock().await;
            self.resources_persistence.save(&res);
        }
        self.resources_persistence.flush().await;
        self.resources_persistence.state_path()
    }
}
/// Process-global memo of generated tool input schemas, keyed by the exact
/// [`std::any::TypeId`] of the schema type.
fn schema_cache() -> &'static RwLock<HashMap<std::any::TypeId, serde_json::Value>> {
    static CACHE: OnceLock<RwLock<HashMap<std::any::TypeId, serde_json::Value>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}
/// Memoized [`generate_schema`], keyed by `TypeId`. Sound as a process-wide cache
/// because the schema depends on `T` alone, not the agent or toolset; the per-boot
/// toolset rebuild would otherwise regenerate identical schemas across a fan-out.
pub(crate) fn generate_schema_cached<T: schemars::JsonSchema + 'static>() -> serde_json::Value {
    let key = std::any::TypeId::of::<T>();
    if let Some(cached) = schema_cache().read().get(&key) {
        return cached.clone();
    }
    #[cfg(test)]
    {
        *schema_uncached_counts().lock().entry(key).or_insert(0) += 1;
    }
    let value = if key == std::any::TypeId::of::<crate::implementations::UseToolInput>() {
        serde_json::json!(crate::implementations::UseToolInput::input_schema(true))
    } else {
        generate_schema::<T>()
    };
    schema_cache().write().insert(key, value.clone());
    value
}
#[cfg(test)]
fn schema_uncached_counts() -> &'static Mutex<HashMap<std::any::TypeId, u64>> {
    static COUNTS: OnceLock<Mutex<HashMap<std::any::TypeId, u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}
#[cfg(test)]
fn schema_uncached_calls(key: std::any::TypeId) -> u64 {
    schema_uncached_counts()
        .lock()
        .get(&key)
        .copied()
        .unwrap_or(0)
}
/// JSON Schema for `T` with the root `title` and `description` stripped. Pure
/// and uncached; the per-boot hot path uses [`generate_schema_cached`].
pub fn generate_schema<T: schemars::JsonSchema>() -> serde_json::Value {
    let settings = schemars::generate::SchemaSettings::draft07().with(|s| {
        s.inline_subschemas = true;
    });
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<T>();
    let mut value = serde_json::to_value(&schema).unwrap_or_default();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("title");
        obj.remove("description");
    }
    if let Some(obj) = value.as_object_mut()
        && obj.get("type").and_then(|v| v.as_str()) == Some("object")
    {
        obj.entry("properties")
            .or_insert_with(|| serde_json::Value::Object(Default::default()));
        obj.entry("required")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    }
    value
}
fn merge_json(base: &serde_json::Value, overlay: &serde_json::Value) -> serde_json::Value {
    match (base, overlay) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            let mut m = b.clone();
            for (k, v) in o {
                m.insert(k.clone(), v.clone());
            }
            serde_json::Value::Object(m)
        }
        (_, o) => o.clone(),
    }
}
fn explain_requirement_failure(
    entry: &ToolEntry,
    params: &serde_json::Value,
    proposed: &[ProposedTool<'_>],
) -> RequirementError {
    let fq_tool_id = format!("{}:{}", entry.namespace, entry.id);
    match fq_tool_id.as_str() {
        "GrokBuild:run_terminal_cmd" if params
            .get("enabled_background")
            .and_then(|value| value.as_bool())
            .unwrap_or(true) => {
            let mut missing = vec![];
            if !has_tool_kind(proposed, ToolKind::BackgroundTaskAction) {
                missing.push("GrokBuild:get_task_output");
            }
            if !has_tool_kind(proposed, ToolKind::KillTaskAction) {
                missing.push("GrokBuild:kill_task");
            }
            let message = if missing.is_empty() {
                "unsatisfied requirements".to_string()
            } else {
                format!(
                    "enabled_background=true requires {} so background bash tasks can be observed and cancelled",
                    missing.join(" and ")
                )
            };
            RequirementError::new(fq_tool_id, message)
                .with_field_path("params.enabled_background")
                .with_expected(
                    "set enabled_background=false or include get_task_output and kill_task",
                )
                .with_bad_value(serde_json::Value::Bool(true))
                .with_category("requirements")
        }
        "GrokBuild:task" => {
            let mut missing = vec![];
            if !has_tool_kind(proposed, ToolKind::BackgroundTaskAction) {
                missing.push("GrokBuild:get_task_output");
            }
            if !has_tool_kind(proposed, ToolKind::KillTaskAction) {
                missing.push("GrokBuild:kill_task");
            }
            RequirementError::new(
                    fq_tool_id,
                    format!(
                    "task requires {} so spawned background subagents can be monitored and cancelled",
                    missing.join(" and ")
                ),
                )
                .with_field_path("tools")
                .with_expected("include get_task_output and kill_task")
                .with_category("requirements")
        }
        "GrokBuild:get_task_output" => {
            let has_grok_build_bash = has_tool_with_bool_param(
                proposed,
                "GrokBuild",
                "run_terminal_cmd",
                "enabled_background",
                true,
            );
            let has_grok_build_concise_bash = has_tool_with_bool_param(
                proposed,
                "GrokBuildConcise",
                "run_terminal_cmd",
                "enabled_background",
                true,
            );
            let has_opencode_bash = has_tool(proposed, "OpenCode", "bash");
            let has_task = has_tool(proposed, "GrokBuild", "task");
            let mut notes = vec![];
            if has_tool(proposed, "GrokBuild", "run_terminal_cmd")
                && !has_grok_build_bash
            {
                notes
                    .push(
                        "GrokBuild:run_terminal_cmd is present but enabled_background=false",
                    );
            }
            if has_tool(proposed, "GrokBuildConcise", "run_terminal_cmd")
                && !has_grok_build_concise_bash
            {
                notes
                    .push(
                        "GrokBuildConcise:run_terminal_cmd is present but enabled_background=false",
                    );
            }
            let mut message = "get_task_output requires a background-capable bash tool (GrokBuild:run_terminal_cmd or GrokBuildConcise:run_terminal_cmd with enabled_background=true), OpenCode:bash, or GrokBuild:task"
                .to_string();
            let has_provider = has_grok_build_bash || has_grok_build_concise_bash
                || has_opencode_bash || has_task;
            if !has_provider && !notes.is_empty() {
                message.push_str(&format!("; {}", notes.join("; ")));
            }
            RequirementError::new(fq_tool_id, message)
                .with_field_path("tools")
                .with_expected(
                    "include a background-capable bash tool, OpenCode:bash, or GrokBuild:task",
                )
                .with_category("requirements")
        }
        "GrokBuild:search_replace" if !params
            .get("skip_read_before_edit")
            .and_then(|value| value.as_bool())
            .unwrap_or(false) && !has_tool_kind(proposed, ToolKind::Read) => {
            RequirementError::new(
                    fq_tool_id,
                    "skip_read_before_edit=false requires a Read tool in the toolset so files can be read before editing",
                )
                .with_field_path("params.skip_read_before_edit")
                .with_expected(
                    "set skip_read_before_edit=true or include a Read tool such as GrokBuild:read_file",
                )
                .with_bad_value(serde_json::Value::Bool(false))
                .with_category("requirements")
        }
        "GrokBuild:enter_plan_mode" => {
            RequirementError::new(
                    fq_tool_id,
                    "enter_plan_mode requires GrokBuild:exit_plan_mode so plan mode can always be exited",
                )
                .with_field_path("tools")
                .with_expected("include GrokBuild:exit_plan_mode")
                .with_category("requirements")
        }
        "GrokBuild:exit_plan_mode" => {
            RequirementError::new(
                    fq_tool_id,
                    "exit_plan_mode requires GrokBuild:enter_plan_mode so plan mode can be entered before exiting",
                )
                .with_field_path("tools")
                .with_expected("include GrokBuild:enter_plan_mode")
                .with_category("requirements")
        }
        _ => {
            RequirementError::new(fq_tool_id, "unsatisfied requirements")
                .with_category("requirements")
        }
    }
}
fn has_tool(proposed: &[ProposedTool<'_>], namespace: &str, id: &str) -> bool {
    proposed
        .iter()
        .any(|tool| tool.namespace == namespace && tool.id == id)
}
fn has_tool_kind(proposed: &[ProposedTool<'_>], kind: ToolKind) -> bool {
    proposed.iter().any(|tool| tool.kind == kind)
}
fn has_tool_with_bool_param(
    proposed: &[ProposedTool<'_>],
    namespace: &str,
    id: &str,
    param: &str,
    expected: bool,
) -> bool {
    proposed.iter().any(|tool| {
        tool.namespace == namespace
            && tool.id == id
            && tool.params.get(param).and_then(|value| value.as_bool()) == Some(expected)
    })
}
fn compute_effective_params(
    entry: &ToolEntry,
    tool_config: &ToolConfig,
) -> Result<serde_json::Value, ParamValidationError> {
    match &tool_config.params {
        Some(m) => {
            let client_params = serde_json::Value::Object(m.clone());
            (entry.validate_params)(&client_params)?;
            Ok(merge_json(&entry.default_params, &client_params))
        }
        None => Ok(entry.default_params.clone()),
    }
}
fn requirement_error_from_param_error(
    tool_id: &str,
    err: ParamValidationError,
) -> RequirementError {
    let mut out =
        RequirementError::new(tool_id.to_owned(), err.message).with_category(err.category);
    if let Some(path) = err.field_path {
        out = out.with_field_path(format!("params.{path}"));
    }
    if let Some(expected) = err.expected {
        out = out.with_expected(expected);
    }
    if let Some(bad_value) = err.bad_value {
        out = out.with_bad_value(bad_value);
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    /// Build a `SessionContext` for tests using a temp dir and real local
    /// filesystem/terminal backends.
    fn test_session_context(tmp: &TempDir) -> SessionContext {
        SessionContext {
            backend: Arc::new(crate::computer::local::LocalTerminalBackend::new()),
            fs: Arc::new(crate::computer::local::LocalFs),
            cwd: tmp.path().to_path_buf(),
            session_folder: tmp.path().join("session"),
            session_env: Arc::new(HashMap::new()),
            notification_handle: crate::notification::ToolNotificationHandle::noop(),
            owner_session_id: None,
            subagent: None,
            parent_scheduler_handle: None,
            skills: vec![],
            state_path: tmp.path().join("state.json"),
            memory_backend: None,
            web_search_config: crate::implementations::web_search::WebSearchConfig::default(),
            web_fetch_config:
                crate::implementations::grok_build::web_fetch::WebFetchConfig::default(),
            lsp: None,
            image_gen_config:
                crate::implementations::grok_build::image_gen::ImageGenConfig::default(),
            video_gen_config:
                crate::implementations::grok_build::video_gen::VideoGenConfig::default(),
            app_builder_deployer_config:
                crate::implementations::grok_build::app_builder::AppBuilderDeployerConfig::default(),
            api_key_provider: None,
            auth_provider: None,
            attribution_callback: None,
            system_reminder_tag: crate::reminders::DEFAULT_REMINDER_TAG,
        }
    }
    /// Built-in half of the `lock_path_param` guard (a pack that lives in its own crate runs the
    /// same audit next to its tools): every built-in tool with a path-shaped input either
    /// declares the field it locks or is allowlisted with a reason.
    #[test]
    fn every_builtin_path_tool_declares_its_lock_path_param() {
        let problems =
            ToolRegistryBuilder::new().unclassified_path_tools(LOCK_PATH_UNLOCKED_BY_DESIGN);
        assert!(
            problems.is_empty(),
            "unclassified path tools:\n{}",
            problems.join("\n")
        );
    }
    /// The audit catches both failure modes: a missing declaration and a declaration naming a
    /// field the schema does not have.
    #[test]
    fn unclassified_path_tools_flags_missing_and_misnamed_declarations() {
        #[derive(Debug, Default)]
        struct Undeclared;
        impl ToolMetadata for Undeclared {
            fn contract(&self) -> crate::contract::ContractDeclaration {
                use crate::contract::*;
                ContractDeclaration::new(
                    InputSchema::for_args::<serde_json::Value>(),
                    SchemaProjection::Remote,
                    SideEffects::FileWrite,
                    ReplayPolicy::Never,
                    TurnScope::Owned,
                    Concurrency::WriteExclusive,
                    SurfacePolicy::Dynamic,
                )
            }
            fn kind(&self) -> ToolKind {
                ToolKind::Edit
            }
            fn tool_namespace(&self) -> ToolNamespace {
                ToolNamespace::MCP
            }
            fn description_template(&self) -> &str {
                "edits a file"
            }
        }
        #[derive(Debug, Default)]
        struct Misnamed;
        impl ToolMetadata for Misnamed {
            fn contract(&self) -> crate::contract::ContractDeclaration {
                use crate::contract::*;
                ContractDeclaration::new(
                    InputSchema::for_args::<serde_json::Value>(),
                    SchemaProjection::Remote,
                    SideEffects::FileWrite,
                    ReplayPolicy::Never,
                    TurnScope::Owned,
                    Concurrency::WriteExclusive,
                    SurfacePolicy::Dynamic,
                )
            }
            fn kind(&self) -> ToolKind {
                ToolKind::Edit
            }
            fn tool_namespace(&self) -> ToolNamespace {
                ToolNamespace::MCP
            }
            fn description_template(&self) -> &str {
                "edits a file"
            }
            fn lock_path_param(&self) -> Option<&'static str> {
                Some("no_such_field")
            }
        }
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"file_path": {"type": "string"}}
        });
        let mut builder = ToolRegistryBuilder::new();
        for (id, metadata) in [
            (
                "Audit:undeclared",
                Box::new(Undeclared) as Box<dyn ToolMetadata>,
            ),
            ("Audit:misnamed", Box::new(Misnamed)),
        ] {
            builder.tools.insert(
                id.to_string(),
                ToolEntry {
                    namespace: "Audit".to_string(),
                    id: id.to_string(),
                    kind: ToolKind::Edit,
                    requires: Expr::True,
                    default_params: serde_json::Value::Null,
                    contract: metadata
                        .contract()
                        .bind::<serde_json::Value>(
                            ToolNamespace::MCP,
                            Registration::Dynamic(Some(schema.clone())),
                        )
                        .unwrap(),
                    metadata: Arc::from(metadata),
                    output_converter: Box::new(serde_json::from_value),
                    validate_params: Box::new(|_| Ok(())),
                    apply_params: Box::new(|_, _| {}),
                    register_params: Box::new(|_| {}),
                    parse_input: Box::new(|_| {
                        Err(xai_tool_runtime::ToolError::invalid_arguments("audit only"))
                    }),
                    register_in_local: Box::new(|_| unreachable!("audit only")),
                },
            );
        }
        let problems = builder.unclassified_path_tools(LOCK_PATH_UNLOCKED_BY_DESIGN);
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("Audit:undeclared:") && p.contains("\"file_path\"")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("Audit:misnamed:") && p.contains("\"no_such_field\"")),
            "{problems:?}"
        );
        let allowlisted = builder.unclassified_path_tools(&["Audit:undeclared"]);
        assert!(
            !allowlisted
                .iter()
                .any(|p| p.starts_with("Audit:undeclared:"))
        );
        assert!(allowlisted.iter().any(|p| p.starts_with("Audit:misnamed:")));
    }
    /// Regression test: `kind_params` must merge input params from ALL tools that share a `ToolKind`, not just the first one. Before the fix, the
    /// `kind_params` builder used `if map.is_empty()` to seed identity param-name mappings only from the **first** tool of each kind. At runtime,
    /// the template `${{ params.edit.replace_all }}` failed with "undefined value".
    #[tokio::test]
    async fn kind_params_merged_across_multiple_tools_of_same_kind() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "aaa bbb aaa\n").unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "Codex:apply_patch".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:search_replace".to_string(),
                    params: Some(
                        serde_json::json!({ "skip_read_before_edit": true })
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(
            builder
                .finalize(config, ctx)
                .expect("finalize should succeed — InputParam requirements are satisfied"),
        );
        let result = toolset
            .call(
                "search_replace",
                serde_json::json!({
                    "file_path": "test.txt",
                    "old_string": "aaa",
                    "new_string": "ccc",
                    "replace_all": false,
                }),
                "test-call",
                None,
            )
            .await;
        let result = result.expect(
            "search_replace must not fail with template rendering error \
             when codex:apply_patch appears before it in the config",
        );
        assert!(
            result.prompt_text.contains("replace_all"),
            "Should mention replace_all param in error message: {}",
            result.prompt_text
        );
    }
    /// Rendered `search_replace` description: Read tool name substitutes, no leftover placeholders.
    #[tokio::test]
    async fn search_replace_description_renders_minimum_anchor_guidance() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:search_replace".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed");
        let defs = toolset.tool_definitions();
        let sr = defs
            .iter()
            .find(|d| d.function.name == "search_replace")
            .expect("search_replace tool definition not found");
        let desc = sr
            .function
            .description
            .as_deref()
            .expect("description must be present");
        assert!(
            desc.contains("read_file"),
            "read tool name must render: {desc}"
        );
        assert!(
            !desc.contains("${{"),
            "rendered description must not contain raw template placeholders"
        );
    }
    /// Smoke test: finalize the full GrokBuild toolset and verify every tool description is fully
    /// rendered -- no unresolved MiniJinja vars, no stale `{max_*}` placeholders, no empty
    /// tool-name references from missing conditional guards.
    #[tokio::test]
    async fn full_toolset_descriptions_render_cleanly() {
        use crate::implementations::grok_build::{
            IMAGE_GEN_TOOL_NAME, IMAGE_TO_VIDEO_TOOL_NAME, REFERENCE_TO_VIDEO_TOOL_NAME,
            SCHEDULER_CREATE_TOOL_NAME, SCHEDULER_DELETE_TOOL_NAME,
            SEND_SUBAGENT_MESSAGE_TOOL_NAME,
        };
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: [
                "read_file",
                "search_replace",
                "run_terminal_cmd",
                "get_task_output",
                "kill_task",
                "grep",
                "list_dir",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "todo_write",
                "task",
                SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                "web_search",
                "web_fetch",
                "lsp",
                IMAGE_GEN_TOOL_NAME,
                IMAGE_TO_VIDEO_TOOL_NAME,
                REFERENCE_TO_VIDEO_TOOL_NAME,
                "monitor",
                SCHEDULER_CREATE_TOOL_NAME,
                SCHEDULER_DELETE_TOOL_NAME,
                "scheduler_list",
            ]
            .into_iter()
            .map(|id| ToolConfig::from_id(format!("GrokBuild:{id}")))
            .chain(std::iter::empty::<ToolConfig>())
            .chain(std::iter::empty::<ToolConfig>())
            .collect(),
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("full toolset should finalize");
        fn assert_no_render_whitespace_artifacts(name: &str, text: &str) {
            let mut in_code_block = false;
            for line in text.lines() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") {
                    in_code_block = !in_code_block;
                    continue;
                }
                if in_code_block {
                    continue;
                }
                assert!(
                    !trimmed.contains("  "),
                    "{name}: double space (template render artifact?) in line: {line:?}"
                );
                assert!(
                    !trimmed.contains(" , "),
                    "{name}: stranded space before comma in line: {line:?}"
                );
                if let Some((_, roster)) = trimmed.split_once("access to:") {
                    assert!(
                        roster.starts_with(' '),
                        "{name}: roster lost its separators (stripping guard?) in line: {line:?}"
                    );
                }
            }
        }
        fn collect_descriptions(v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::Object(map) => {
                    if let Some(serde_json::Value::String(d)) = map.get("description") {
                        out.push(d.clone());
                    }
                    for val in map.values() {
                        collect_descriptions(val, out);
                    }
                }
                serde_json::Value::Array(arr) => {
                    for val in arr {
                        collect_descriptions(val, out);
                    }
                }
                _ => {}
            }
        }
        let definitions = toolset.tool_definitions();
        for def in definitions {
            let name = &def.function.name;
            let desc = def.function.description.as_deref().unwrap_or_default();
            assert!(
                !desc.contains("${{"),
                "{name}: unresolved ${{{{...}}}} in description"
            );
            assert!(
                !desc.contains("${%"),
                "{name}: unresolved jinja block in description"
            );
            assert!(
                !desc.contains("{max_"),
                "{name}: unresolved {{max_*}} placeholder"
            );
            assert!(
                !desc.contains("the  tool"),
                "{name}: empty tool name (missing conditional guard)"
            );
            assert_no_render_whitespace_artifacts(name, desc);
            let params_str = def.function.parameters.to_string();
            assert!(
                !params_str.contains("${{"),
                "{name}: unresolved ${{{{...}}}} in a field description"
            );
            assert!(
                !params_str.contains("${%"),
                "{name}: unresolved jinja block in a field description"
            );
            let mut field_descs = Vec::new();
            collect_descriptions(&def.function.parameters, &mut field_descs);
            for field_desc in &field_descs {
                assert_no_render_whitespace_artifacts(name, field_desc);
                assert!(
                    !field_desc.contains("{max_"),
                    "{name}: unresolved {{max_*}} placeholder in a field description"
                );
            }
        }
    }
    /// Bash mode resolves the toolset's execute tool by kind, not a hardcoded
    /// name: `run_terminal_cmd` (grok).
    #[tokio::test]
    async fn tool_name_for_kind_resolves_execute() {
        use crate::types::tool::ToolKind;
        let tmp = TempDir::new().unwrap();
        let grok = ToolRegistryBuilder::new()
            .finalize(
                ToolServerConfig {
                    tools: vec![
                        ToolConfig::from_id("GrokBuild:run_terminal_cmd".to_string()),
                        ToolConfig::from_id("GrokBuild:get_task_output".to_string()),
                        ToolConfig::from_id("GrokBuild:kill_task".to_string()),
                    ],
                    behavior_preset: None,
                },
                test_session_context(&tmp),
            )
            .expect("grok toolset should finalize");
        assert_eq!(
            grok.tool_name_for_kind(ToolKind::Execute).as_deref(),
            Some("run_terminal_cmd")
        );
    }
    /// `merge_tool_meta` (the harness emission path) must stamp `x.ai/tool` for a
    /// known tool while preserving existing markers, and leave meta untouched for
    /// an unknown tool.
    #[tokio::test]
    async fn merge_tool_meta_stamps_known_and_preserves_unknown() {
        use crate::normalization::merge_tool_meta;
        use crate::tool_taxonomy::TOOL_META_KEY;
        use crate::types::tool_io::ToolInput;
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::from_id("GrokBuild:run_terminal_cmd".to_string()),
                ToolConfig::from_id("GrokBuild:get_task_output".to_string()),
                ToolConfig::from_id("GrokBuild:kill_task".to_string()),
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(config, test_session_context(&tmp))
            .expect("toolset should finalize");
        let bash = ToolInput::Bash(crate::implementations::BashToolInput {
            command: "ls".into(),
            timeout: None,
            description: "list files".into(),
            is_background: false,
            block_until_ms: None,
        });
        let merged = merge_tool_meta(
            &toolset,
            Some(serde_json::json!({"bash_mode": true})),
            "run_terminal_cmd",
            Some(&bash),
        )
        .unwrap();
        assert_eq!(merged.get("bash_mode"), Some(&serde_json::json!(true)));
        assert_eq!(
            merged.get(TOOL_META_KEY).and_then(|v| v.get("kind")),
            Some(&serde_json::json!("execute"))
        );
        assert_eq!(
            merged
                .get(TOOL_META_KEY)
                .and_then(|v| v.pointer("/input/command")),
            Some(&serde_json::json!("ls"))
        );
        let unchanged = merge_tool_meta(
            &toolset,
            Some(serde_json::json!({"backend": true})),
            "not_a_registered_tool",
            None,
        )
        .unwrap();
        assert_eq!(unchanged.get("backend"), Some(&serde_json::json!(true)));
        assert!(unchanged.get(TOOL_META_KEY).is_none());
    }
    /// The wire (`ToolMetadata::is_read_only`) and doom-loop (`Tool::capabilities().is_read_only`)
    /// must agree for every registered tool. Drift here is a client classifying a tool differently
    /// from in-process loop detection.
    #[test]
    fn capabilities_is_read_only_matches_metadata() {
        let builder = ToolRegistryBuilder::new();
        let mismatches: Vec<String> = builder
            .tools
            .iter()
            .filter_map(|(name, entry)| {
                let lr = xai_computer_hub_sdk::LocalRegistry::new();
                (entry.register_in_local)(&lr);
                let id = xai_tool_protocol::ToolId::new(&entry.id)
                    .unwrap_or_else(|_| panic!("{name}: invalid tool id {:?}", entry.id));
                let caps = lr
                    .find(&id)
                    .unwrap_or_else(|| panic!("{name}: missing from LocalRegistry"))
                    .capabilities()
                    .is_read_only;
                let meta = entry.metadata.is_read_only();
                (meta != caps).then(|| {
                    format!(
                        "{name}: ToolMetadata::is_read_only()={meta} \
                         Tool::capabilities().is_read_only={caps}"
                    )
                })
            })
            .collect();
        assert!(
            mismatches.is_empty(),
            "every registered tool must give the same is_read_only from \
             ToolMetadata and Tool::capabilities(); mismatches:\n{}",
            mismatches.join("\n")
        );
    }
    /// `read_only` must come from the per-tool override, not the kind default:
    /// `get_task_output` is `BackgroundTaskAction` (default mutating) but
    /// overrides to read-only.
    #[tokio::test]
    async fn identity_read_only_honors_per_tool_override() {
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::from_id("GrokBuild:run_terminal_cmd".to_string()),
                ToolConfig::from_id("GrokBuild:get_task_output".to_string()),
                ToolConfig::from_id("GrokBuild:kill_task".to_string()),
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(config, test_session_context(&tmp))
            .expect("toolset should finalize");
        let identity = toolset
            .tool_identity("get_task_output")
            .expect("get_task_output resolves");
        assert!(
            identity.read_only,
            "get_task_output overrides is_read_only to true despite its action kind"
        );
    }
    /// `ToolConfig::kind` parsing: known kinds map, unknown strings sink into
    /// `Other` (with a warn, not an error), absent stays `None`.
    #[test]
    fn tool_config_kind_sinks_unknown_to_other() {
        let parse = |v: serde_json::Value| -> ToolConfig {
            serde_json::from_value(v).expect("ToolConfig deserializes")
        };
        let known = parse(serde_json::json!({"id": "GrokBuild:read_file", "kind": "read"}));
        assert_eq!(known.kind, Some(ToolKind::Read));
        let typo = parse(serde_json::json!({"id": "GrokBuild:read_file", "kind": "raed"}));
        assert_eq!(typo.kind, Some(ToolKind::Other));
        let absent = parse(serde_json::json!({"id": "GrokBuild:read_file"}));
        assert_eq!(absent.kind, None);
    }
    /// End-to-end: a `params_name_overrides` rename of `old_string` must flow
    /// into the per-field descriptions that reference it (`new_string`,
    /// `replace_all`) — not just the property keys.
    #[tokio::test]
    async fn search_replace_field_descriptions_track_param_rename() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                // read_file satisfies search_replace's Read requirement.
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:search_replace".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: Some(std::collections::HashMap::from([(
                        "old_string".to_string(),
                        "find".to_string(),
                    )])),
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed");
        let defs = toolset.tool_definitions();
        let sr = defs
            .iter()
            .find(|d| d.function.name == "search_replace")
            .expect("search_replace tool definition not found");
        let props = sr
            .function
            .parameters
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("schema must have properties");
        assert!(
            props.contains_key("find"),
            "old_string should be renamed to find"
        );
        assert!(!props.contains_key("old_string"));
        let new_desc = props
            .get("new_string")
            .and_then(|v| v.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            new_desc.contains("find") && !new_desc.contains("old_string"),
            "new_string description should reference the renamed param: {new_desc}"
        );
        let replace_all_desc = props
            .get("replace_all")
            .and_then(|v| v.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            replace_all_desc.contains("find") && !replace_all_desc.contains("old_string"),
            "replace_all description should reference the renamed param: {replace_all_desc}"
        );
    }
    /// Bash descriptions under `pre-block-until-ms` and `current` change with the client's system-reminders setting.
    /// With reminders disabled they name the get-output tool when one is served.
    #[tokio::test]
    async fn bash_descriptions_track_system_reminders_setting() {
        let config_with = |ids: &[&str]| ToolServerConfig {
            tools: ids
                .iter()
                .map(|id| {
                    let mut tc = ToolConfig::from_id((*id).to_string());
                    if *id == "GrokBuild:run_terminal_cmd" {
                        tc.behavior_version = Some("pre-block-until-ms".to_string());
                    }
                    tc
                })
                .collect(),
            behavior_preset: None,
        };
        let bash_texts = |toolset: &FinalizedToolset| {
            let defs = toolset.tool_definitions();
            let bash = defs
                .iter()
                .find(|d| d.function.name == "run_terminal_cmd")
                .expect("run_terminal_cmd definition not found")
                .clone();
            let desc = bash.function.description.clone().unwrap_or_default();
            let field_desc = bash
                .function
                .parameters
                .pointer("/properties/is_background/description")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            (desc, field_desc)
        };
        let ids = [
            "GrokBuild:run_terminal_cmd",
            "GrokBuild:get_task_output",
            "GrokBuild:kill_task",
        ];
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(config_with(&ids), test_session_context(&tmp))
            .expect("finalize");
        let (desc_on, field_on) = bash_texts(&toolset);
        let tmp = TempDir::new().unwrap();
        let mut builder = ToolRegistryBuilder::new();
        builder.set_system_reminders_enabled(false);
        let toolset = builder
            .finalize(config_with(&ids), test_session_context(&tmp))
            .expect("finalize");
        let (desc_off, field_off) = bash_texts(&toolset);
        assert_ne!(desc_on, desc_off);
        assert_ne!(field_on, field_off);
        assert!(
            desc_off.contains("get_task_output"),
            "reminders off: description should name get_task_output: {desc_off}"
        );
        assert!(
            field_off.contains("get_task_output"),
            "reminders off: is_background description should name get_task_output: {field_off}"
        );
        let current_config = ToolServerConfig {
            tools: ids
                .iter()
                .map(|id| ToolConfig::from_id((*id).to_string()))
                .collect(),
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(current_config.clone(), test_session_context(&tmp))
            .expect("finalize");
        let (current_on, field_on) = bash_texts(&toolset);
        let tmp = TempDir::new().unwrap();
        let mut builder = ToolRegistryBuilder::new();
        builder.set_system_reminders_enabled(false);
        let toolset = builder
            .finalize(current_config, test_session_context(&tmp))
            .expect("finalize");
        let (current_off, field_off) = bash_texts(&toolset);
        assert_ne!(current_on, current_off);
        for text in [&current_on, &current_off] {
            assert!(
                text.contains("block_until_ms") && !text.contains("is_background"),
                "{text}"
            );
        }
        assert!(
            current_off.contains("Use get_task_output to monitor it or wait for it to finish"),
            "{current_off}"
        );
        assert!(field_on.is_empty() && field_off.is_empty());
    }
    /// Each assertion pattern-matches on the exact `ToolOutput::SearchReplace`
    /// variant so the test fails if the renderer silently returns empty strings
    /// or the tool returns the wrong variant.
    #[tokio::test]
    async fn search_replace_only_edit_tool_template_rendering() {
        use crate::types::output::{SearchReplaceOutput, ToolOutput};
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("dup.txt"), "aaa bbb aaa\n").unwrap();
        std::fs::write(tmp.path().join("no_match.txt"), "hello world\n").unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:search_replace".to_string(),
                    params: None, // default: skip_read_before_edit = false
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(
            builder
                .finalize(config, ctx)
                .expect("finalize should succeed with read_file + search_replace"),
        );
        for fname in &["dup.txt", "no_match.txt"] {
            toolset
                .call(
                    "read_file",
                    serde_json::json!({ "target_file": *fname }),
                    "read-call",
                    None,
                )
                .await
                .expect("read_file should succeed");
        }
        let result = toolset
            .call(
                "search_replace",
                serde_json::json!({
                    "file_path": "dup.txt",
                    "old_string": "aaa",
                    "new_string": "ccc",
                    "replace_all": false,
                }),
                "call-2",
                None,
            )
            .await
            .expect("call should not return ToolError");
        match &result.output {
            ToolOutput::SearchReplace(SearchReplaceOutput::MultipleMatchesFound(msg)) => {
                assert_eq!(
                    msg,
                    "The string to replace was found multiple times in the file. \
                     Use replace_all to replace all occurrences, \
                     or include more context to only edit one occurrence.",
                );
            }
            other => {
                panic!("Expected SearchReplace(MultipleMatchesFound), got: {other:?}")
            }
        }
        let result = toolset
            .call(
                "search_replace",
                serde_json::json!({
                    "file_path": "no_match.txt",
                    "old_string": "nonexistent_string",
                    "new_string": "replacement",
                }),
                "call-3",
                None,
            )
            .await
            .expect("call should not return ToolError");
        match &result.output {
            ToolOutput::SearchReplace(SearchReplaceOutput::NoMatchesFound(e)) => {
                assert_eq!(
                    e.message,
                    "The string to replace was not found in the file, use the read_file tool to see the correct string. \
                     The user may have changed the file since you last read it.",
                );
            }
            other => panic!("Expected SearchReplace(NoMatchesFound), got: {other:?}"),
        }
    }
    /// Verify GrokBuildConcise tools can be finalized and produce concise output.
    #[tokio::test]
    async fn test_concise_namespace_tools() {
        use crate::types::output::{ReadFileOutput, ToolOutput};
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "hello\nworld\n").unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuildConcise:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuildConcise:search_replace".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuildConcise:run_terminal_cmd".to_string(),
                    params: Some(
                        serde_json::json!({ "enabled_background": true })
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig::for_tool::<grok_build::GrepTool>(),
                ToolConfig::for_tool::<grok_build::KillTaskTool>(),
                ToolConfig::for_tool::<grok_build::TaskOutputTool>(),
                ToolConfig {
                    id: "GrokBuild:list_dir".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(
            builder
                .finalize(config, ctx)
                .expect("finalize should succeed for concise config"),
        );
        let result = toolset
            .call(
                "read_file",
                serde_json::json!({ "target_file": "hello.txt" }),
                "call-concise-1",
                None,
            )
            .await
            .expect("read_file concise should succeed");
        match &result.output {
            ToolOutput::ReadFile(ReadFileOutput::FileContent(fc)) => {
                assert_eq!(fc.content, "1→hello\nworld\n");
            }
            other => panic!("Expected ReadFile(FileContent), got: {other:?}"),
        }
        assert!(
            result.prompt_text.starts_with("1→hello"),
            "Prompt text should start with concise format: {}",
            result.prompt_text
        );
    }
    /// Renaming any of these ids strands live tool configs that pin
    /// fully-qualified registry ids (e.g. production toolset manifests).
    #[test]
    fn has_tool_id_knows_pinned_tool_config_ids() {
        let builder = ToolRegistryBuilder::new();
        for id in [
            "GrokBuild:run_terminal_cmd",
            "GrokBuild:read_file",
            "GrokBuild:search_replace",
            "GrokBuild:list_dir",
            "GrokBuild:grep",
            "GrokBuild:get_terminal_command_output",
            "GrokBuild:kill_terminal_command",
        ] {
            assert!(
                builder.has_tool_id(id),
                "registry must know pinned tool-config id `{id}`"
            );
        }
        assert!(
            !builder.has_tool_id("GrokBuild:does_not_exist"),
            "unknown ids must not be reported as known"
        );
        assert!(
            !builder.has_tool_id("run_terminal_cmd"),
            "lookup is by fully-qualified id, not the bare tool id"
        );
    }
    /// Consumers backfill kinds onto kind-less pinned toolsets (hub `session.bind` wire entries)
    /// from this map before capability filtering; a wrong or missing kind here silently changes
    /// which tools a `capability_mode` keeps.
    #[test]
    fn known_tool_kinds_maps_pinned_tool_config_ids() {
        let kinds = ToolRegistryBuilder::new().known_tool_kinds();
        for (id, expected) in [
            ("GrokBuild:run_terminal_cmd", ToolKind::Execute),
            ("GrokBuild:read_file", ToolKind::Read),
            ("GrokBuild:search_replace", ToolKind::Edit),
            ("GrokBuild:grep", ToolKind::Search),
            ("GrokBuild:list_dir", ToolKind::List),
        ] {
            assert_eq!(
                kinds.get(id),
                Some(&expected),
                "registry must map `{id}` to {expected:?}"
            );
        }
        assert!(
            !kinds.contains_key("GrokBuild:does_not_exist"),
            "unknown ids must be absent"
        );
    }
    /// Regression test: `validate_config` must reject configurations where two tools resolve to the same `client_name`. Without `name_override`,
    /// the client_name defaults to `entry.id` (e.g. `"read_file"`). If both `GrokBuild:read_file` and `Codex:read_file` are in the config, both
    /// would get `client_name = "read_file"`, making the second unreachable at dispatch time.
    #[test]
    fn validate_config_rejects_duplicate_client_name() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "Codex:read_file".to_string(),
                    params: None,
                    name_override: None, // both resolve to "read_file"
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(!errors.is_empty(), "Should reject duplicate client_name");
        assert!(
            errors
                .iter()
                .any(|e| e.message.contains("duplicate client_name")),
            "Error should mention duplicate client_name: {errors:?}",
        );
    }
    #[test]
    fn validate_config_reports_param_field_path_and_value() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::from_value(serde_json::json!({
                        "enabled_background": "yes"
                    }))
                    .unwrap(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(errors.len(), 1);
        let Some(error) = errors.first() else {
            panic!("expected one validation error");
        };
        assert_eq!(error.tool, "GrokBuild:run_terminal_cmd");
        assert_eq!(
            error.field_path.as_deref(),
            Some("params.enabled_background")
        );
        assert_eq!(error.category.as_deref(), Some("params_type"));
        assert_eq!(error.bad_value, Some(serde_json::json!("yes")));
    }
    #[test]
    fn validate_config_reports_semantic_hashline_param_error() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuildHashline:hashline_read".to_string(),
                params: Some(
                    serde_json::from_value(serde_json::json!({
                        "hash_len": 0
                    }))
                    .unwrap(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(errors.len(), 1);
        let Some(error) = errors.first() else {
            panic!("expected one validation error");
        };
        assert_eq!(error.field_path.as_deref(), Some("params.hash_len"));
        assert_eq!(error.category.as_deref(), Some("params_constraint"));
        assert_eq!(error.expected.as_deref(), Some("1..=4"));
    }
    /// Verify that `name_override` can be used to disambiguate tools that
    /// would otherwise share the same `client_name`.
    #[tokio::test]
    async fn validate_config_allows_name_override_to_disambiguate() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None, // client_name = "read_file"
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "Codex:read_file".to_string(),
                    params: None,
                    name_override: Some("codex_read_file".to_string()), // disambiguated
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.is_empty(),
            "Should accept disambiguated names: {errors:?}"
        );
        let ctx = test_session_context(&tmp);
        let _toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with disambiguated names");
    }
    /// Verify that `finalize()` propagates the duplicate `client_name` error
    /// from `validate_config()`.
    #[tokio::test]
    async fn finalize_rejects_duplicate_client_name() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "Codex:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let result = builder.finalize(config, ctx);
        let errors = match result {
            Err(e) => e,
            Ok(_) => panic!("finalize should fail for duplicate client_name"),
        };
        assert!(
            errors
                .iter()
                .any(|e| e.message.contains("duplicate client_name")),
            "finalize error should mention duplicate client_name: {errors:?}",
        );
    }
    #[tokio::test]
    async fn mcp_mapping_collisions_fail_validation_and_finalization() {
        let tmp = TempDir::new().unwrap();
        for pairs in [
            vec![("file", "source"), ("unused", "source")],
            vec![("file", "source"), ("tool_input_file", "source")],
            vec![("unused", "file")],
            vec![("unused", "source"), ("another", "source")],
        ] {
            for pairs in [pairs.clone(), pairs.into_iter().rev().collect()] {
                let builder = ToolRegistryBuilder::new();
                let mut tool = ToolConfig::for_tool::<crate::implementations::UseTool>();
                tool.params_name_overrides = Some(
                    pairs
                        .into_iter()
                        .map(|(canonical, client)| (canonical.to_owned(), client.to_owned()))
                        .collect(),
                );
                let config = ToolServerConfig {
                    tools: vec![tool],
                    behavior_preset: None,
                };
                let validated = builder.validate_config(&config);
                assert_eq!(1, validated.len());
                assert_eq!(
                    "ambiguous MCP wrapper parameter mapping",
                    validated.first().unwrap().message
                );
                let finalized = match builder.finalize(config, test_session_context(&tmp)) {
                    Ok(_) => panic!("ambiguous mappings must not finalize"),
                    Err(errors) => errors,
                };
                assert_eq!(
                    serde_json::to_value(validated).unwrap(),
                    serde_json::to_value(finalized).unwrap()
                );
            }
        }
    }
    #[derive(Debug)]
    struct FakeMcpTool {
        description: String,
    }
    fn approved_context(
        toolset: &FinalizedToolset,
        name: &str,
        args: &serde_json::Value,
        id: &str,
    ) -> xai_tool_runtime::ToolCallContext {
        let mut ctx = context_for_call(id, None, None);
        let request = toolset.inventory().validate_call(name, args).unwrap();
        ctx.insert(request.approve(true).unwrap());
        ctx
    }

    async fn approved_call(
        toolset: &Arc<FinalizedToolset>,
        name: &str,
        args: serde_json::Value,
        id: &str,
    ) -> Result<ToolRunResult, xai_tool_runtime::ToolError> {
        let ctx = approved_context(toolset, name, &args, id);
        toolset.call_with_context(name, args, ctx).await
    }

    impl crate::types::tool_metadata::ToolMetadata for FakeMcpTool {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> crate::types::tool::ToolNamespace {
            crate::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            &self.description
        }
    }
    impl xai_tool_runtime::Tool for FakeMcpTool {
        type Args = serde_json::Value;
        type Output = String;
        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new("fake_mcp").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new("fake_mcp", &self.description)
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<String, xai_tool_runtime::ToolError> {
            Ok("ok".into())
        }
    }
    #[tokio::test]
    async fn tool_dispatch_task_output_normalizes_only_supported_id_forms() {
        use serde_json::json;

        let tmp = TempDir::new().unwrap();
        let tools = vec![
            ToolConfig::for_tool::<grok_build::BashTool>().with_param("enabled_background", true),
            ToolConfig::for_tool::<grok_build::TaskOutputTool>(),
            ToolConfig::for_tool::<grok_build::KillTaskTool>(),
        ];
        let toolset = Arc::new(
            ToolRegistryBuilder::new()
                .finalize(
                    ToolServerConfig {
                        tools,
                        behavior_preset: None,
                    },
                    test_session_context(&tmp),
                )
                .unwrap(),
        );
        let name = "get_task_output";
        for (args, id) in [
            (json!({"task_ids": "solo"}), "solo"),
            (json!({"task_id": "alias"}), "alias"),
            (json!({"task_ids": 37}), "37"),
            (json!({"task_id": [42]}), "42"),
        ] {
            let result = approved_call(&toolset, name, args, "task").await.unwrap();
            assert!(
                result.prompt_text.contains(&format!("Task {id} not found")),
                "{result:?}"
            );
        }
        for args in [
            json!({"task_ids": {"id": "bad"}}),
            json!({"task_id": ["ok", {}]}),
            json!({"task_ids": ["one"], "task_id": "other"}),
            json!({"task_ids": "solo", "timeout_ms": "bad"}),
        ] {
            assert!(toolset.inventory().validate_call(name, &args).is_err());
            assert!(
                toolset
                    .call_with_context(name, args, context_for_call("bad", None, None))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn tool_dispatch_only_workflow_controls_bypass_child_writer() {
        use grok_build::workflow::{
            WorkflowControl, WorkflowLaunchAck, WorkflowLaunchHandle, WorkflowSource,
        };
        use serde_json::json;

        let tmp = TempDir::new().unwrap();
        let tools = vec![ToolConfig::for_tool::<grok_build::WorkflowTool>()];
        let toolset = Arc::new(
            ToolRegistryBuilder::new()
                .finalize(
                    ToolServerConfig {
                        tools,
                        behavior_preset: None,
                    },
                    test_session_context(&tmp),
                )
                .unwrap(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        toolset.update_resource(WorkflowLaunchHandle(tx)).await;
        let lock = Arc::new(crate::contract::WorkspaceLock::default());
        let writer = WorkspacePermit::write(lock.clone(), None).await.unwrap();
        let dispatch = async |source: serde_json::Value| {
            let args = json!({"source": source});
            let mut ctx = approved_context(&toolset, "workflow", &args, "control");
            ctx.insert(WorkspaceDispatch {
                lock: lock.clone(),
                still_bound: Box::new(|| true),
            });
            toolset.call_with_context("workflow", args, ctx).await
        };
        for action in ["pause", "stop"] {
            let call = dispatch(json!({"type": action, "run_id": "run"}));
            let acknowledge = async {
                let (request, reply) = rx.recv().await.unwrap();
                let control = match request.input.source {
                    WorkflowSource::Pause { .. } if action == "pause" => WorkflowControl::Pause,
                    WorkflowSource::Stop { .. } if action == "stop" => WorkflowControl::Stop,
                    other => panic!("unexpected {other:?}"),
                };
                reply
                    .send(WorkflowLaunchAck::Controlled {
                        run_id: "run".into(),
                        name: "example".into(),
                        control,
                    })
                    .unwrap();
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(call, acknowledge)
            })
            .await
            .expect("control blocked behind child writer");
            result.unwrap();
            assert!(lock.try_read().is_err());
        }
        writer.background("child");
        let error = dispatch(json!({"type": "name", "name": "example"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("child"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_dispatch_controls_reach_handlers_while_background_shell_holds_writer() {
        use crate::types::output::ToolOutput;
        use serde_json::json;
        let tmp = TempDir::new().unwrap();
        let tools = vec![
            ToolConfig::for_tool::<grok_build::BashTool>().with_param("enabled_background", true),
            ToolConfig::for_tool::<grok_build::GetTerminalCommandOutputTool>(),
            ToolConfig::for_tool::<grok_build::KillTerminalCommandTool>(),
            ToolConfig::for_tool::<grok_build::ListAgentsTool>(),
            ToolConfig::for_tool::<grok_build::WaitAgentTool>(),
        ];
        let toolset = Arc::new(
            ToolRegistryBuilder::new()
                .finalize(
                    ToolServerConfig {
                        tools,
                        behavior_preset: None,
                    },
                    test_session_context(&tmp),
                )
                .unwrap(),
        );
        let lock = Arc::new(crate::contract::WorkspaceLock::default());
        let dispatch = async |name: &str, args: serde_json::Value| {
            let mut ctx = approved_context(&toolset, name, &args, name);
            ctx.insert(WorkspaceDispatch {
                lock: lock.clone(),
                still_bound: Box::new(|| true),
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                toolset.call_with_context(name, args, ctx),
            ).await.unwrap_or_else(|_| panic!("{name} blocked on the workspace writer"))
        };
        let started = dispatch("run_terminal_cmd", json!({
            "command": "exec sleep 30", "description": "hold writer", "is_background": true
        })).await.unwrap();
        let ToolOutput::BackgroundTaskStarted(task) = started.output else {
            panic!("expected a background shell");
        };
        for name in ["wait_agent", "list_agents"] {
            assert!(lock.try_read().is_err());
            // No agent backend is installed. Reaching the handler must still be possible.
            let error = dispatch(name, json!({})).await.unwrap_err();
            assert!(error.to_string().contains("not enabled"), "{error}");
        }
        dispatch("kill_terminal_command", json!({"task_id": task.task_id})).await.unwrap();
        assert!(lock.try_write().is_ok());
    }

    #[test]
    fn every_builtin_has_a_full_contract_before_enablement() {
        use crate::contract::{Concurrency, ReplayPolicy, SideEffects, SurfacePolicy, TurnScope};
        let builder = ToolRegistryBuilder::new();
        for (id, entry) in &builder.tools {
            let contract = &entry.contract;
            assert!(contract.input_schema().is_object(), "{id}");
            assert_eq!(contract.replay_policy(), ReplayPolicy::Never, "{id}");
            if contract.concurrency() == Concurrency::ReadShared {
                assert_eq!(contract.side_effects(), SideEffects::Read, "{id}");
            }
            if entry.kind == ToolKind::TeamCoordination {
                assert_eq!(contract.surface_policy(), SurfacePolicy::TeamCoordination);
                assert_eq!(contract.turn_scope(), TurnScope::OtherAgent);
            }
        }
        for id in [
            "GrokBuild:enter_plan_mode",
            "GrokBuild:wait_agent",
            "GrokBuild:kill_task",
            "GrokBuild:use_tool",
        ] {
            assert_eq!(
                builder.tools.get(id).unwrap().contract.concurrency(),
                Concurrency::WriteExclusive
            );
        }
    }

    #[tokio::test]
    async fn only_a_registered_read_contract_can_classify_erased_input_as_a_read() {
        use crate::implementations::opencode::OpenCodeReadTool;
        use xai_grok_permission_rules::types::AccessKind;
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(
                ToolServerConfig {
                    tools: vec![ToolConfig::for_tool::<OpenCodeReadTool>().with_name("alias")],
                    behavior_preset: None,
                },
                test_session_context(&tmp),
            )
            .unwrap();
        let args = serde_json::json!({"filePath":"file.txt"});
        let trusted = toolset.inventory().validate_call("alias", &args).unwrap();
        assert!(!trusted.requires_prompt());
        assert!(
            matches!(trusted.declared_access(), Some(AccessKind::Read(Some(path))) if path == "file.txt")
        );
        assert!(toolset.unregister_tool_by_name("alias"));
        toolset
            .register_tool(
                "alias".into(),
                FakeMcpTool {
                    description: "remote".into(),
                },
                Some(serde_json::json!({"type":"object"})),
            )
            .unwrap();
        let remote = toolset.inventory().validate_call("alias", &args).unwrap();
        assert!(remote.requires_prompt());
        assert!(remote.declared_access().is_none());
    }

    #[tokio::test]
    async fn dynamic_registration_clamps_a_typed_read_contract_even_in_a_builtin_namespace() {
        use crate::contract::{Concurrency, SideEffects, SurfacePolicy};
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        toolset
            .register_tool(
                "memory_search".into(),
                crate::implementations::memory::MemorySearchImpl,
                None,
            )
            .unwrap();
        let inventory = toolset.inventory();
        let contract = inventory.contract("memory_search").unwrap();
        assert_eq!(contract.surface_policy(), SurfacePolicy::Dynamic);
        assert_eq!(contract.side_effects(), SideEffects::Unknown);
        assert_eq!(contract.concurrency(), Concurrency::WriteExclusive);
        assert!(contract.requires_prompt());
        let args = serde_json::json!({"query":"hello"});
        let call = inventory.validate_call("memory_search", &args).unwrap();
        assert!(call.approve(false).is_err());
        let error = toolset
            .call("memory_search", args, "unapproved", None)
            .await
            .unwrap_err();
        assert!(error.detail.contains("explicit user approval"));
    }

    #[tokio::test]
    async fn approval_cannot_authorize_a_replacement_or_changed_arguments() {
        use crate::contract::{Concurrency, ReplayPolicy};
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        let name = "server__action";
        let register = || {
            let schema = serde_json::json!({
                "type": "object",
                "required": ["value"],
                "properties": {"value": {"type":"integer","minimum":1}}
            });
            toolset
                .register_tool(
                    name.into(),
                    FakeMcpTool {
                        description: "remote".into(),
                    },
                    Some(schema),
                )
                .unwrap()
        };
        register();
        let inventory = toolset.inventory();
        let contract = inventory.contract(name).unwrap();
        assert!(contract.requires_prompt());
        assert_eq!(contract.concurrency(), Concurrency::WriteExclusive);
        assert_eq!(contract.replay_policy(), ReplayPolicy::Never);
        let args = serde_json::json!({"value":1});
        assert!(
            inventory
                .validate_call(name, &serde_json::json!({"value":0}))
                .is_err()
        );
        assert!(
            inventory
                .validate_call(name, &args)
                .unwrap()
                .approve(false)
                .is_err()
        );
        assert!(
            toolset
                .call(name, args.clone(), "without-approval", None)
                .await
                .is_err()
        );
        let approved = approved_context(&toolset, name, &args, "approved");
        assert!(
            toolset
                .call_with_context(name, serde_json::json!({"value":2}), approved.clone())
                .await
                .is_err()
        );
        assert!(toolset.unregister_tool_by_name(name));
        register();
        assert!(!Arc::ptr_eq(&inventory, &toolset.inventory()));
        assert!(
            toolset
                .call_with_context(name, args.clone(), approved)
                .await
                .is_err()
        );
        approved_call(&toolset, name, args, "reapproved")
            .await
            .unwrap();
    }

    #[test]
    fn untyped_tools_require_self_contained_schemas() {
        let toolset = FinalizedToolset::empty_for_test();
        for schema in [
            None,
            Some(serde_json::json!({"type":"invalid"})),
            Some(serde_json::json!({"$ref":"https://example.invalid/input.json"})),
        ] {
            assert!(
                toolset
                    .register_tool(
                        "unbound".into(),
                        FakeMcpTool {
                            description: "remote".into()
                        },
                        schema
                    )
                    .is_err()
            );
        }
        assert!(toolset.inventory().contract("unbound").is_none());
    }

    #[tokio::test]
    async fn lazy_schemas_are_shared_per_variant_and_isolated_between_configurations() {
        let tmp = TempDir::new().unwrap();
        let build = |alias: &str| {
            ToolRegistryBuilder::new()
                .with_mcp_file_input_preparation()
                .finalize(
                    ToolServerConfig {
                        tools: vec![
                            ToolConfig::for_tool::<crate::implementations::UseTool>()
                                .with_param_rename("tool_name", alias),
                        ],
                        behavior_preset: None,
                    },
                    test_session_context(&tmp),
                )
                .unwrap()
        };
        let first = build("action");
        let inventory = first.inventory();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let full = inventory.llm_input_schema("use_tool", false).unwrap();
                        let inline = inventory.llm_input_schema("use_tool", true).unwrap();
                        assert!(full.get("oneOf").is_some());
                        assert!(inline.get("oneOf").is_none());
                        assert!(inline.pointer("/properties/action").is_some());
                        (full, inline)
                    })
                })
                .collect();
            for reader in readers {
                let (full, inline) = reader.join().unwrap();
                assert!(std::ptr::eq(
                    full,
                    inventory.llm_input_schema("use_tool", false).unwrap()
                ));
                assert!(std::ptr::eq(
                    inline,
                    inventory.llm_input_schema("use_tool", true).unwrap()
                ));
            }
        });
        let second = build("target");
        let second_inventory = second.inventory();
        let schema = second_inventory.llm_input_schema("use_tool", true).unwrap();
        assert!(schema.pointer("/properties/target").is_some());
        assert!(schema.pointer("/properties/action").is_none());
    }

    #[tokio::test]
    async fn hidden_parameters_still_use_the_full_schema() {
        let tmp = TempDir::new().unwrap();
        let toolset = Arc::new(
            ToolRegistryBuilder::new()
                .finalize(
                    ToolServerConfig {
                        tools: vec![
                            ToolConfig::for_tool::<grok_build::BashTool>()
                                .with_param("enabled_background", false)
                                .with_param("auto_background_on_timeout", false),
                        ],
                        behavior_preset: None,
                    },
                    test_session_context(&tmp),
                )
                .unwrap(),
        );
        let name = "run_terminal_cmd";
        let inventory = toolset.inventory();
        let full = inventory.contract(name).unwrap().input_schema();
        assert!(full.pointer("/properties/is_background").is_some());
        let slim = inventory.llm_input_schema(name, false).unwrap();
        assert!(slim.pointer("/properties/is_background").is_none());
        let invalid = serde_json::json!({"command":"true","description":"sample","is_background":"not a boolean"});
        assert!(inventory.validate_call(name, &invalid).is_err());
        assert!(toolset.call(name, invalid, "invalid", None).await.is_err());
        let valid =
            serde_json::json!({"command":"true","description":"sample","is_background":false});
        assert!(inventory.validate_call(name, &valid).is_ok());
    }

    #[tokio::test]
    async fn registered_identity_uses_the_qualified_id_not_the_alias() {
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(
                ToolServerConfig {
                    tools: vec![
                        ToolConfig::for_tool::<crate::implementations::grok_build::grep::GrepTool>(
                        )
                        .with_name("search_code"),
                    ],
                    behavior_preset: None,
                },
                test_session_context(&tmp),
            )
            .expect("grep should finalize");
        assert_eq!(
            toolset.registered_identity("search_code"),
            Some(RegisteredToolIdentity {
                tool_id: "GrokBuild:grep".into(),
                version: Some("current".into()),
            })
        );
        assert_eq!(toolset.registered_identity("grep"), None);
        assert_eq!(toolset.registered_identity("not_a_tool"), None);
        toolset
            .register_tool(
                "docs__search".into(),
                FakeMcpTool {
                    description: "d".into(),
                },
                Some(serde_json::json!({"type": "object"})),
            )
            .expect("dynamic tool should register");
        assert_eq!(toolset.registered_identity("docs__search"), None);
    }
    #[tokio::test]
    async fn call_sets_effective_tool_name_for_use_tool_dispatch() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<
                crate::implementations::use_tool::UseTool,
            >()],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(builder.finalize(config, ctx).unwrap());
        toolset
            .register_tool(
                "linear__save_issue".to_string(),
                FakeMcpTool {
                    description: "Create or update a Linear issue".into(),
                },
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .unwrap();
        let result = approved_call(
            &toolset,
            "use_tool",
            serde_json::json!({
                "tool_name": "linear__save_issue",
                "tool_input": {"title": "hello"}
            }),
            "call-1",
        )
        .await
        .expect("use_tool should dispatch to the dynamic MCP tool");
        assert_eq!(
            result.effective_tool_name.as_deref(),
            Some("linear__save_issue")
        );
        assert!(matches!(
            result.output,
            crate::types::output::ToolOutput::Text(_)
        ));
    }
    /// A blocking stub tool (only implements `Tool::run`) used to verify the
    /// non-streaming `call` path stays byte-identical after the streaming
    /// refactor.
    #[derive(Debug)]
    struct NonStreamingStub;
    impl crate::types::tool_metadata::ToolMetadata for NonStreamingStub {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> crate::types::tool::ToolNamespace {
            crate::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "non-streaming stub"
        }
    }
    impl xai_tool_runtime::Tool for NonStreamingStub {
        type Args = serde_json::Value;
        type Output = String;
        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new("non_streaming_stub").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new("non_streaming_stub", "non-streaming stub")
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<String, xai_tool_runtime::ToolError> {
            Ok("stub-output".into())
        }
    }
    /// A streaming stub tool that emits one `Progress` item then a `Terminal`,
    /// used to verify `call_streaming` forwards progress and finalizes the
    /// terminal, while `call` silently drops progress.
    #[derive(Debug)]
    struct StreamingStub;
    impl crate::types::tool_metadata::ToolMetadata for StreamingStub {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> crate::types::tool::ToolNamespace {
            crate::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "streaming stub"
        }
    }
    impl xai_tool_runtime::Tool for StreamingStub {
        type Args = serde_json::Value;
        type Output = String;
        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new("streaming_stub").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new("streaming_stub", "streaming stub")
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<String, xai_tool_runtime::ToolError> {
            Ok("terminal-value".into())
        }
        async fn execute(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> xai_tool_runtime::ToolStream<String> {
            Box::pin(futures::stream::iter(vec![
                xai_tool_runtime::ToolStreamItem::Progress(xai_tool_runtime::ToolProgress::Text {
                    text: "progress-1".into(),
                }),
                xai_tool_runtime::ToolStreamItem::Terminal(Ok("terminal-value".to_string())),
            ]))
        }
    }
    /// Back-compat: a non-streaming stub tool driven through `call` yields a
    /// `ToolRunResult` whose `prompt_text` (with reminders applied) is intact.
    #[tokio::test]
    async fn call_non_streaming_stub_back_compat() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<grok_build::ReadFileTool>()],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(builder.finalize(config, ctx).unwrap());
        toolset
            .register_tool(
                "stub".to_string(),
                NonStreamingStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .unwrap();
        let result = approved_call(&toolset, "stub", serde_json::json!({}), "call-a")
            .await
            .expect("call should succeed for the non-streaming stub");
        assert!(
            result.prompt_text.contains("stub-output"),
            "prompt_text should carry the rendered output: {}",
            result.prompt_text
        );
        assert!(result.effective_tool_name.is_none());
    }
    /// `call_streaming` forwards the inner `Progress` item(s) in order and then yields exactly one
    /// `Terminal` whose `ToolRunResult` still carries `prompt_text`. Driving the same tool through
    /// `call` drops the progress and produces a result of the same shape.
    #[tokio::test]
    async fn call_streaming_forwards_progress_and_finalizes_terminal() {
        use futures::StreamExt;
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<grok_build::ReadFileTool>()],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(builder.finalize(config, ctx).unwrap());
        toolset
            .register_tool(
                "streamer".to_string(),
                StreamingStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .unwrap();
        let args = serde_json::json!({});
        let mut ctx = approved_context(&toolset, "streamer", &args, "call-b");
        let lock = Arc::new(crate::contract::WorkspaceLock::default());
        ctx.insert(WorkspaceDispatch {
            lock: lock.clone(),
            still_bound: Box::new(|| true),
        });
        let mut stream = toolset.call_streaming_with_context("streamer", args, ctx);
        let mut progress_count = 0;
        let mut terminal: Option<ToolRunResult> = None;
        while let Some(item) = stream.next().await {
            match item {
                xai_tool_runtime::ToolStreamItem::Progress(p) => {
                    assert!(
                        terminal.is_none(),
                        "progress must arrive before the terminal"
                    );
                    assert!(lock.try_read().is_err(), "still exclusive during progress");
                    assert!(matches!(p, xai_tool_runtime::ToolProgress::Text { .. }));
                    progress_count += 1;
                }
                xai_tool_runtime::ToolStreamItem::Terminal(result) => {
                    assert!(
                        lock.try_write().is_ok(),
                        "released before terminal delivery"
                    );
                    assert!(terminal.is_none(), "exactly one terminal");
                    terminal = Some(result.expect("terminal should be Ok"));
                }
            }
        }
        assert_eq!(progress_count, 1, "the single progress item is forwarded");
        let streamed = terminal.expect("a terminal must be produced");
        assert!(
            streamed.prompt_text.contains("terminal-value"),
            "terminal prompt_text should carry the rendered output: {}",
            streamed.prompt_text
        );
        let via_call = approved_call(&toolset, "streamer", serde_json::json!({}), "call-b2")
            .await
            .expect("call should succeed and drain progress silently");
        assert_eq!(via_call.prompt_text, streamed.prompt_text);
        assert_eq!(via_call.effective_tool_name, streamed.effective_tool_name);
    }
    /// A misbehaving tool whose `execute` returns an *empty* stream — no `Progress`, no `Terminal`. This breaks the `Tool`
    /// streaming contract; the registry's drain in `call` must surface the violation as a `stream_no_terminal` error rather
    /// than panicking. Defends against a single buggy tool implementation tearing down the workspace process.
    #[derive(Debug)]
    struct NoTerminalStub;
    impl crate::types::tool_metadata::ToolMetadata for NoTerminalStub {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> crate::types::tool::ToolNamespace {
            crate::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "no-terminal stub"
        }
    }
    impl xai_tool_runtime::Tool for NoTerminalStub {
        type Args = serde_json::Value;
        type Output = String;
        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new("no_terminal_stub").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new("no_terminal_stub", "no-terminal stub")
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<String, xai_tool_runtime::ToolError> {
            Ok("unused".into())
        }
        async fn execute(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> xai_tool_runtime::ToolStream<String> {
            Box::pin(futures::stream::empty())
        }
    }
    /// End-to-end "no panic on misbehaving tool" guard: a tool whose `execute` emits an empty stream (zero `Progress`, zero `Terminal`) must
    /// surface through `call` as `Err(stream_no_terminal)` — never a panic. Both layers raise the same `stream_no_terminal` error kind so consumers
    /// see one consistent shape regardless of which layer caught the violation.
    #[tokio::test]
    async fn call_returns_error_when_inner_stream_has_no_terminal() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<grok_build::ReadFileTool>()],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(builder.finalize(config, ctx).unwrap());
        toolset
            .register_tool(
                "no_terminal".to_string(),
                NoTerminalStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .unwrap();
        let err = approved_call(
            &toolset,
            "no_terminal",
            serde_json::json!({}),
            "call-no-term",
        )
        .await
        .expect_err("empty inner stream must produce an Err, not panic");
        let msg = err.to_string();
        assert!(
            msg.contains("stream_no_terminal") || msg.contains("without a terminal"),
            "error must surface the no-terminal violation, got: {msg}"
        );
    }
    #[tokio::test]
    async fn non_pi_finalized_contract_snapshot_is_unchanged() {
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(
                ToolServerConfig {
                    tools: vec![
                        ToolConfig::for_tool::<grok_build::TodoWriteTool>(),
                        ToolConfig::for_tool::<opencode::OpenCodeWriteTool>(),
                    ],
                    behavior_preset: None,
                },
                test_session_context(&tmp),
            )
            .unwrap();
        let mut contracts: Vec<serde_json::Value> = toolset
            .tool_definitions()
            .into_iter()
            .map(|definition| {
                serde_json::json!({
                    "name": definition.function.name,
                    "description": definition.function.description,
                    "parameters": definition.function.parameters,
                })
            })
            .collect();
        contracts.sort_by(|a, b| {
            a.get("name")
                .and_then(|v| v.as_str())
                .cmp(&b.get("name").and_then(|v| v.as_str()))
        });
        let expected: serde_json::Value = serde_json::from_str(
                r##"
        [
          {
            "name": "todo_write",
            "description": "Create and manage a structured task list. The user sees this list live — it is your primary way to show progress.\n\nUse for any task with 3+ steps. Skip for trivial single-step work.",
            "parameters": {
              "$schema": "http://json-schema.org/draft-07/schema#",
              "required": [
                "todos"
              ],
              "type": "object",
              "properties": {
                "merge": {
                  "description": "Optional. When true (default), merges the provided todos into the existing list by id — send only the items you are changing, and to flip status without changing content send just id + status. When false, the provided todos replace the existing list.",
                  "type": "boolean",
                  "default": true
                },
                "todos": {
                  "description": "Array of todo items to write to the workspace",
                  "type": "array",
                  "items": {
                    "type": "object",
                    "properties": {
                      "id": {
                        "description": "Unique identifier for the todo item",
                        "type": "string"
                      },
                      "content": {
                        "description": "The description/content of the todo item",
                        "type": [
                          "string",
                          "null"
                        ]
                      },
                      "status": {
                        "description": "The status of the todo item: pending, in_progress, completed, or cancelled",
                        "type": [
                          "string",
                          "null"
                        ],
                        "enum": [
                          "pending",
                          "in_progress",
                          "completed",
                          "cancelled",
                          null
                        ]
                      }
                    },
                    "required": [
                      "id"
                    ]
                  }
                }
              }
            }
          },
          {
            "name": "write",
            "description": "Create or overwrite a file.\n\n- Writing to an existing path replaces the file.\n- Parent directories are created for you.",
            "parameters": {
              "$schema": "http://json-schema.org/draft-07/schema#",
              "required": [
                "file_path",
                "content"
              ],
              "properties": {
                "file_path": {
                  "description": "The absolute path to the file to write.",
                  "type": "string"
                },
                "content": {
                  "description": "The full file content to write.",
                  "type": "string"
                }
              },
              "type": "object"
            }
          }
        ]
"##,
            )
            .expect("checked-in snapshot parses");
        assert_eq!(expected, serde_json::Value::Array(contracts));
    }
    #[tokio::test]
    async fn inline_mcp_definitions_use_registered_namespace() {
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .with_mcp_file_input_preparation()
            .finalize(
                ToolServerConfig {
                    tools: vec![
                        ToolConfig::for_tool::<grok_build::ReadFileTool>()
                            .with_name("builtin__renamed"),
                        ToolConfig::for_tool::<crate::implementations::UseTool>(),
                    ],
                    behavior_preset: None,
                },
                test_session_context(&tmp),
            )
            .unwrap();
        toolset
            .register_tool(
                "remote_without_separator".into(),
                FakeMcpTool {
                    description: "Typed MCP entry".into(),
                },
                Some(serde_json::json!({"type": "object"})),
            )
            .unwrap();
        let full = toolset.tool_definitions_builtins_only();
        let inline = toolset.tool_definitions_builtins_only_inline_mcp();
        assert_eq!(
            inline
                .iter()
                .map(|definition| definition.function.name.as_str())
                .collect::<Vec<_>>(),
            ["builtin__renamed", "use_tool"]
        );
        assert_eq!(
            serde_json::to_value(&inline[0]).unwrap(),
            serde_json::to_value(&full[0]).unwrap()
        );
        assert!(full[1].function.parameters.get("oneOf").is_some());
        assert!(inline[1].function.parameters.get("oneOf").is_none());
        assert_eq!(
            inline[1].function.parameters["required"],
            serde_json::json!(["tool_name", "tool_input"])
        );
        let variants = toolset.tool_definition_variants();
        assert_eq!(
            serde_json::to_value(
                variants
                    .iter()
                    .map(|entry| (&entry.definition, entry.namespace, entry.kind))
                    .collect::<Vec<_>>()
            )
            .unwrap(),
            serde_json::to_value(toolset.tools_with_identity()).unwrap()
        );
        let selected: Vec<_> = variants
            .iter()
            .filter(|entry| entry.namespace != ToolNamespace::MCP)
            .map(|entry| &entry.inline_mcp_definition)
            .collect();
        assert_eq!(
            serde_json::to_value(&selected).unwrap(),
            serde_json::to_value(&inline).unwrap()
        );
        println!(
            "INLINE_MCP_DECLARATION {}",
            serde_json::to_string(&inline[1]).unwrap()
        );
    }

    #[tokio::test]
    async fn tool_definitions_builtins_only_hides_mcp_tools() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ReadFileTool>(),
                ToolConfig::for_tool::<grok_build::GrepTool>(),
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = builder.finalize(config, ctx).unwrap();
        toolset
            .register_tool(
                "linear__save_issue".to_string(),
                FakeMcpTool {
                    description: "Create or update a Linear issue".into(),
                },
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .unwrap();
        assert_eq!(toolset.tool_definitions().len(), 3);
        let builtins = toolset.tool_definitions_builtins_only();
        assert_eq!(
            builtins
                .iter()
                .map(|def| def.function.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file", "grep"]
        );
    }
    /// `task` tool must be rejected when neither `get_task_output` nor
    /// `kill_task` are present in the toolset.
    #[test]
    fn task_tool_rejected_without_get_task_output_and_kill_task() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:task".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            !errors.is_empty(),
            "task tool should be rejected without get_task_output and kill_task"
        );
        assert!(
            errors.iter().any(|e| e.tool == "GrokBuild:task"
                && e.message.contains("GrokBuild:get_task_output")
                && e.message.contains("GrokBuild:kill_task")),
            "error should mention missing background task tools: {errors:?}",
        );
    }
    /// `task` tool must be rejected when only `get_task_output` is present
    /// (missing `kill_task`).
    #[test]
    fn task_tool_rejected_with_only_get_task_output() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:get_task_output".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors
                .iter()
                .any(|e| e.tool == "GrokBuild:task" && e.message.contains("GrokBuild:kill_task")),
            "task tool should be rejected without kill_task: {errors:?}",
        );
    }
    /// `task` tool must be rejected when only `kill_task` is present
    /// (missing `get_task_output`).
    #[test]
    fn task_tool_rejected_with_only_kill_task() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:kill_task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors
                .iter()
                .any(|e| e.tool == "GrokBuild:task"
                    && e.message.contains("GrokBuild:get_task_output")),
            "task tool should be rejected without get_task_output: {errors:?}",
        );
    }
    /// `task` tool must be accepted when both `get_task_output` and
    /// `kill_task` are present in the toolset.
    #[tokio::test]
    async fn task_tool_accepted_with_both_get_task_output_and_kill_task() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:get_task_output".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:kill_task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.is_empty(),
            "task tool should be accepted with get_task_output and kill_task: {errors:?}"
        );
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with task + get_task_output + kill_task");
        let defs = toolset.tool_definitions();
        let task_def = defs.iter().find(|d| d.function.name == "task");
        assert!(task_def.is_some(), "task tool should be in definitions");
    }
    fn scheduler_validate(ids: &[&str]) -> Vec<RequirementError> {
        ToolRegistryBuilder::new().validate_config(&ToolServerConfig {
            tools: ids
                .iter()
                .map(|id| ToolConfig::from_id((*id).to_string()))
                .collect(),
            behavior_preset: None,
        })
    }
    #[test]
    fn scheduler_create_rejected_without_delete_list_and_poll() {
        let errors = scheduler_validate(&["GrokBuild:scheduler_create"]);
        assert!(
            errors
                .iter()
                .any(|e| e.tool == "GrokBuild:scheduler_create"),
            "{errors:?}"
        );
    }
    #[test]
    fn scheduler_trio_rejected_without_poll_tool() {
        let errors = scheduler_validate(&[
            "GrokBuild:scheduler_create",
            "GrokBuild:scheduler_delete",
            "GrokBuild:scheduler_list",
        ]);
        assert!(!errors.is_empty(), "{errors:?}");
    }
    #[test]
    fn scheduler_bundle_accepted_with_get_task_output() {
        let errors = scheduler_validate(&[
            "GrokBuild:scheduler_create",
            "GrokBuild:scheduler_delete",
            "GrokBuild:scheduler_list",
            "GrokBuild:get_task_output",
            "GrokBuild:kill_task",
            "GrokBuild:run_terminal_cmd",
        ]);
        assert!(errors.is_empty(), "{errors:?}");
    }
    #[test]
    fn scheduler_bundle_accepted_with_terminal_command_output() {
        let errors = scheduler_validate(&[
            "GrokBuild:scheduler_create",
            "GrokBuild:scheduler_delete",
            "GrokBuild:scheduler_list",
            "GrokBuild:get_terminal_command_output",
            "GrokBuild:kill_terminal_command",
            "GrokBuild:run_terminal_cmd",
        ]);
        assert!(errors.is_empty(), "{errors:?}");
    }
    /// Verify that the task tool description renders correctly with the default
    /// grok-build agent config (all tools present) and that the new examples
    /// section is included with no unresolved template placeholders.
    #[tokio::test]
    async fn bash_definition_hides_is_background_when_disabled() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::json!({ "enabled_background": false })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with disabled background");
        let defs = toolset.tool_definitions();
        let bash_def = defs
            .iter()
            .find(|d| d.function.name == "run_terminal_cmd")
            .expect("bash tool definition not found");
        let properties = bash_def
            .function
            .parameters
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("bash schema must have properties");
        assert!(
            !properties.contains_key("background"),
            "disabled background should hide is_background from exported schema"
        );
        let desc = bash_def
            .function
            .description
            .as_deref()
            .expect("description must be present");
        assert!(
            !desc.contains("background"),
            "disabled background should remove is_background guidance from default description"
        );
    }
    #[tokio::test]
    async fn bash_definition_advertises_block_until_ms_when_background_enabled() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:run_terminal_cmd".to_string(),
                    params: Some(
                        serde_json::json!({ "enabled_background": true })
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:get_task_output".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:kill_task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with enabled background");
        let defs = toolset.tool_definitions();
        let bash_def = defs
            .iter()
            .find(|d| d.function.name == "run_terminal_cmd")
            .expect("bash tool definition not found");
        let properties = bash_def
            .function
            .parameters
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("bash schema must have properties");
        assert!(
            properties.contains_key("block_until_ms"),
            "enabled background should advertise block_until_ms in exported schema"
        );
        assert!(
            !properties.contains_key("is_background") && !properties.contains_key("timeout"),
            "current must not advertise the retired knobs: {properties:?}"
        );
        let desc = bash_def
            .function
            .description
            .as_deref()
            .expect("description must be present");
        assert!(
            desc.contains("background") && desc.contains("block_until_ms"),
            "enabled background should keep the backgrounding sentence in the default description"
        );
    }
    /// Regression guard: background-param template references must use the real input-schema property names — `${{ params.execute.is_background }}`
    /// and `${{ params.task.run_in_background }}`. A mistyped key (e.g. the old `params.execute.background`) has no entry in `kind_params`, so the
    /// renderer silently emits "" — producing prompt text like "set =true" or "=true commands".
    #[tokio::test]
    async fn background_param_templates_reference_real_schema_keys() {
        let builder = ToolRegistryBuilder::new();
        let tool = |id: &str| ToolConfig {
            id: id.to_string(),
            params: None,
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: None,
        };
        let config = ToolServerConfig {
            tools: vec![
                tool("GrokBuild:run_terminal_cmd"),
                tool("GrokBuild:task"),
                tool("GrokBuild:get_task_output"),
                tool("GrokBuild:wait_tasks"),
                tool("GrokBuild:wait_for"),
                tool("GrokBuild:kill_task"),
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed");
        let defs = toolset.tool_definitions();
        for d in &defs {
            let desc = d.function.description.as_deref().unwrap_or("");
            assert!(
                !desc.contains(" =true"),
                "tool `{}` renders a blank background param (mistyped `params.*` key?):\n{desc}",
                d.function.name
            );
            assert!(
                !desc.contains("${{ params"),
                "tool `{}` has an unrendered param template:\n{desc}",
                d.function.name
            );
        }
        let desc_of = |name: &str| -> String {
            defs.iter()
                .find(|d| d.function.name == name)
                .and_then(|d| d.function.description.clone())
                .unwrap_or_default()
        };
        assert!(
            desc_of("run_terminal_cmd").contains("`block_until_ms`"),
            "bash description must resolve params.execute.block_until_ms"
        );
        let worker = defs
            .iter()
            .find(|d| d.function.name == "wait_for")
            .expect("worker controls registered");
        let schema = &worker.function.parameters;
        assert_eq!(
            schema.pointer("/properties/timeout_ms/maximum").and_then(|v| v.as_u64()),
            Some(xai_tool_types::max_wait_block_ms())
        );
        for field in ["action", "scope", "target"] {
            assert!(schema["properties"].get(field).is_some());
        }
        assert!(!desc_of("wait_for").contains("{max_wait_ms}"));
        for name in ["get_task_output", "wait_tasks"] {
            let desc = desc_of(name);
            assert!(
                desc.contains("block_until_ms=0 commands"),
                "`{name}` description must resolve params.execute.block_until_ms: {desc}"
            );
            assert!(
                !desc.contains("is_background"),
                "`{name}` must not name a parameter bash no longer advertises: {desc}"
            );
            assert!(
                desc.contains("run_in_background"),
                "`{name}` description must resolve params.task.run_in_background"
            );
            let timeout = defs
                .iter()
                .find(|d| d.function.name == name)
                .and_then(|d| d.function.parameters.pointer("/properties/timeout_ms"))
                .unwrap_or_else(|| panic!("`{name}` should expose timeout_ms"));
            assert!(
                timeout.get("maximum").is_some(),
                "`{name}`.timeout_ms must carry the resolved wait ceiling: {timeout}"
            );
            assert!(
                !timeout
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .contains("{max_"),
                "`{name}`.timeout_ms has an unresolved placeholder: {timeout}"
            );
        }
    }
    /// With bash at `pre-block-until-ms`, the task tools still say `is_background=true`.
    #[tokio::test]
    async fn task_tools_name_is_background_under_pre_block_until_ms_bash() {
        let mut bash = ToolConfig::from_id("GrokBuild:run_terminal_cmd");
        bash.behavior_version = Some("pre-block-until-ms".to_string());
        let config = ToolServerConfig {
            tools: vec![
                bash,
                ToolConfig::from_id("GrokBuild:get_task_output"),
                ToolConfig::from_id("GrokBuild:wait_tasks"),
                ToolConfig::from_id("GrokBuild:kill_task"),
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let toolset = ToolRegistryBuilder::new()
            .finalize(config, test_session_context(&tmp))
            .expect("finalize should succeed");
        let defs = toolset.tool_definitions();
        for name in ["get_task_output", "wait_tasks"] {
            let desc = defs
                .iter()
                .find(|d| d.function.name == name)
                .and_then(|d| d.function.description.clone())
                .unwrap_or_default();
            assert!(
                desc.contains("is_background=true commands"),
                "`{name}` under the pinned bash must name is_background: {desc}"
            );
            assert!(!desc.contains("block_until_ms"), "{name}: {desc}");
        }
    }
    #[test]
    fn validate_config_rejects_auto_bg_without_background_enabled() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::json!({ "enabled_background": false, "auto_background_on_timeout": true })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(errors.len(), 1, "expected exactly one validation error");
        let Some(error) = errors.first() else {
            panic!("expected one validation error");
        };
        assert_eq!(
            error.field_path.as_deref(),
            Some("params.auto_background_on_timeout")
        );
        assert_eq!(error.category.as_deref(), Some("params_constraint"));
        assert!(
            error
                .message
                .contains("auto_background_on_timeout requires enabled_background"),
            "error message should explain the invariant, got: {}",
            error.message
        );
    }
    #[tokio::test]
    async fn bash_definition_preserves_override_and_hides_is_background_when_disabled() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::json!({ "enabled_background": false, "auto_background_on_timeout": false })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: Some("custom bash description".to_string()),
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with description override");
        let defs = toolset.tool_definitions();
        let bash_def = defs
            .iter()
            .find(|d| d.function.name == "run_terminal_cmd")
            .expect("bash tool definition not found");
        let properties = bash_def
            .function
            .parameters
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("bash schema must have properties");
        assert!(
            !properties.contains_key("background"),
            "disabled background should hide is_background from exported schema even with override"
        );
        assert_eq!(
            bash_def.function.description.as_deref(),
            Some("custom bash description")
        );
    }
    #[test]
    fn bash_with_disabled_background_does_not_require_task_tools() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::json!({ "enabled_background": false, "auto_background_on_timeout": false })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.is_empty(),
            "bash with disabled background should not require get_task_output/kill_task: {errors:?}"
        );
    }
    #[test]
    fn bash_with_enabled_background_reports_missing_task_tools() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(
            errors.len(),
            1,
            "expected one bash requirement error: {errors:?}"
        );
        let Some(error) = errors.first() else {
            panic!("expected one bash requirement error: {errors:?}");
        };
        assert_eq!(error.tool, "GrokBuild:run_terminal_cmd");
        assert_eq!(error.category.as_deref(), Some("requirements"));
        assert_eq!(
            error.field_path.as_deref(),
            Some("params.enabled_background")
        );
        assert_eq!(error.bad_value, Some(serde_json::json!(true)));
        assert!(error.message.contains("GrokBuild:get_task_output"));
        assert!(error.message.contains("GrokBuild:kill_task"));
        assert!(
            error
                .expected
                .as_deref()
                .unwrap_or_default()
                .contains("enabled_background=false")
        );
    }
    #[test]
    fn task_requirement_error_lists_missing_background_tools() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:task".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(
            errors.len(),
            1,
            "expected one task requirement error: {errors:?}"
        );
        let Some(error) = errors.first() else {
            panic!("expected one task requirement error: {errors:?}");
        };
        assert_eq!(error.tool, "GrokBuild:task");
        assert!(error.message.contains("GrokBuild:get_task_output"));
        assert!(error.message.contains("GrokBuild:kill_task"));
        assert_eq!(error.field_path.as_deref(), Some("tools"));
    }
    #[test]
    fn get_task_output_requirement_error_mentions_supported_providers() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:get_task_output".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert_eq!(
            errors.len(),
            1,
            "expected one get_task_output requirement error: {errors:?}"
        );
        let Some(error) = errors.first() else {
            panic!("expected one get_task_output requirement error: {errors:?}");
        };
        assert_eq!(error.tool, "GrokBuild:get_task_output");
        assert!(error.message.contains("background-capable bash tool"));
        assert!(error.message.contains("OpenCode:bash"));
        assert!(error.message.contains("GrokBuild:task"));
    }
    #[test]
    fn search_replace_requirement_error_mentions_read_tool() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:search_replace".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            !errors.is_empty(),
            "expected search_replace requirement error"
        );
        let error = errors
            .iter()
            .find(|error| error.tool == "GrokBuild:search_replace")
            .expect("search_replace error should be present");
        assert!(error.message.contains("Read tool"));
        assert_eq!(
            error.field_path.as_deref(),
            Some("params.skip_read_before_edit")
        );
    }
    /// AskUserQuestion validates without the plan-mode tools, matching
    /// the reference agent (its plan-mode prompt note is `${% if %}`-guarded).
    #[test]
    fn ask_user_question_validates_standalone() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:ask_user_question".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.is_empty(),
            "ask_user_question should validate without plan-mode tools: {errors:?}"
        );
    }
    #[tokio::test]
    async fn task_description_renders_with_default_agent_config() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuild:run_terminal_cmd".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:read_file".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:search_replace".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:list_dir".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:grep".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:web_search".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:get_task_output".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig {
                    id: "GrokBuild:kill_task".to_string(),
                    params: None,
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
            ],
            behavior_preset: None,
        };
        let tmp = TempDir::new().unwrap();
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with default grok-build tools");
        let defs = toolset.tool_definitions();
        let task_def = defs
            .iter()
            .find(|d| d.function.name == "task")
            .expect("task tool definition not found");
        let desc = task_def
            .function
            .description
            .as_deref()
            .expect("description must be present");
        assert!(
            !desc.contains("${{"),
            "rendered description must not contain raw template placeholders, got:\n{desc}"
        );
        assert!(!desc.is_empty(), "task tool description must be non-empty");
    }
    fn hashline_tool_config(id: &str) -> ToolConfig {
        ToolConfig {
            id: id.to_string(),
            params: None,
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: None,
        }
    }
    #[test]
    fn hashline_tools_registered_in_builder() {
        let builder = ToolRegistryBuilder::new();
        assert!(
            builder
                .tools
                .contains_key("GrokBuildHashline:hashline_read"),
            "hashline_read should be registered"
        );
        assert!(
            builder
                .tools
                .contains_key("GrokBuildHashline:hashline_edit"),
            "hashline_edit should be registered"
        );
        assert!(
            builder
                .tools
                .contains_key("GrokBuildHashline:hashline_grep"),
            "hashline_grep should be registered"
        );
    }
    #[tokio::test]
    async fn hashline_config_finalizes_successfully() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                hashline_tool_config("GrokBuildHashline:hashline_read"),
                hashline_tool_config("GrokBuildHashline:hashline_edit"),
                hashline_tool_config("GrokBuildHashline:hashline_grep"),
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("all-hashline config should finalize");
        let defs = toolset.tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(names.contains(&"hashline_read"), "defs: {names:?}");
        assert!(names.contains(&"hashline_edit"), "defs: {names:?}");
        assert!(names.contains(&"hashline_grep"), "defs: {names:?}");
    }
    /// Mutual exclusion between standard and hashline toolsets is enforced
    /// by the client config layer (which sends a coherent toolset config).
    /// The registry accepts both toolsets independently.
    #[tokio::test]
    async fn standard_and_hashline_each_finalize_independently() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let standard_config = ToolServerConfig {
            tools: vec![
                hashline_tool_config("GrokBuild:read_file"),
                hashline_tool_config("GrokBuild:search_replace"),
                hashline_tool_config("GrokBuild:grep"),
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        builder
            .finalize(standard_config, ctx)
            .expect("standard config should finalize");
        let builder2 = ToolRegistryBuilder::new();
        let hashline_config = ToolServerConfig {
            tools: vec![
                hashline_tool_config("GrokBuildHashline:hashline_read"),
                hashline_tool_config("GrokBuildHashline:hashline_edit"),
                hashline_tool_config("GrokBuildHashline:hashline_grep"),
            ],
            behavior_preset: None,
        };
        let ctx2 = test_session_context(&tmp);
        builder2
            .finalize(hashline_config, ctx2)
            .expect("hashline config should finalize");
    }
    #[tokio::test]
    async fn hashline_tool_kinds_are_correct() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                hashline_tool_config("GrokBuildHashline:hashline_read"),
                hashline_tool_config("GrokBuildHashline:hashline_edit"),
                hashline_tool_config("GrokBuildHashline:hashline_grep"),
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = builder.finalize(config, ctx).unwrap();
        let defs = toolset.tool_definitions();
        assert_eq!(defs.len(), 3);
        let mut names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["hashline_edit", "hashline_grep", "hashline_read"]
        );
    }
    #[test]
    fn mixed_standard_and_hashline_rejected() {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                hashline_tool_config("GrokBuild:read_file"),
                hashline_tool_config("GrokBuildHashline:hashline_edit"),
                hashline_tool_config("GrokBuild:grep"),
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.iter().any(|e| e.message.contains("mixed")),
            "mixed file-toolset should be rejected: {errors:?}"
        );
    }
    /// Empty-struct tool inputs produce schemas with explicit `properties: {}` and `required: []`
    #[tokio::test]
    async fn empty_struct_schema_has_properties_and_required() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::EnterPlanModeTool>(),
                ToolConfig::for_tool::<grok_build::ExitPlanModeTool>(),
            ],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("finalize should succeed with plan mode tools");
        let defs = toolset.tool_definitions();
        for tool_name in &["enter_plan_mode", "exit_plan_mode"] {
            let def = defs
                .iter()
                .find(|d| d.function.name == *tool_name)
                .unwrap_or_else(|| panic!("{tool_name} definition not found"));
            let params = &def.function.parameters;
            assert_eq!(
                params.get("properties"),
                Some(&serde_json::json!({})),
                "{tool_name}: schema must have `properties: {{}}`",
            );
            assert_eq!(
                params.get("required"),
                Some(&serde_json::json!([])),
                "{tool_name}: schema must have `required: []`",
            );
        }
    }
    /// End-to-end: construct a hashline ToolServerConfig with custom
    /// params + shared utilities, finalize, and verify the resulting
    /// toolset contains hashline trio + utilities, not standard file tools.
    #[tokio::test]
    async fn hashline_toolset_e2e_with_utilities() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig {
                    id: "GrokBuildHashline:hashline_read".to_owned(),
                    params: Some(
                        serde_json::json!({"scheme": "chunk", "hash_len": 2, "chunk_size": 16})
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    name_override: None,
                    params_name_overrides: None,
                    description_override: None,
                    behavior_version: None,
                    kind: None,
                },
                ToolConfig::for_tool::<grok_build_hashline::HashlineEditTool>(),
                ToolConfig::for_tool::<grok_build_hashline::HashlineGrepTool>(),
                ToolConfig::for_tool::<grok_build::ListDirTool>(),
            ],
            behavior_preset: None,
        };
        let errors = builder.validate_config(&config);
        assert!(
            errors.is_empty(),
            "hashline toolset should validate: {errors:?}"
        );
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize(config, ctx)
            .expect("hashline toolset should finalize");
        let defs = toolset.tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(names.contains(&"hashline_read"), "defs: {names:?}");
        assert!(names.contains(&"hashline_edit"), "defs: {names:?}");
        assert!(names.contains(&"hashline_grep"), "defs: {names:?}");
        assert!(!names.contains(&"read_file"), "defs: {names:?}");
        assert!(!names.contains(&"search_replace"), "defs: {names:?}");
        assert!(names.contains(&"list_dir"), "defs: {names:?}");
    }
    fn bash_config_with_background() -> ToolConfig {
        ToolConfig {
            id: "GrokBuild:run_terminal_cmd".to_owned(),
            params: Some(
                serde_json::json!({ "enabled_background": true })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: None,
        }
    }
    async fn grok_build_bridge(tmp: &TempDir) -> crate::bridge::ToolBridge {
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ListDirTool>(),
                ToolConfig::for_tool::<grok_build::ReadFileTool>(),
                ToolConfig::for_tool::<grok_build::SearchReplaceTool>(),
                bash_config_with_background(),
                ToolConfig::for_tool::<grok_build::TaskOutputTool>(),
                ToolConfig::for_tool::<grok_build::KillTaskTool>(),
                ToolConfig::for_tool::<grok_build::GrepTool>(),
                ToolConfig::for_tool::<grok_build::TodoWriteTool>(),
            ],
            behavior_preset: None,
        };
        crate::bridge::ToolBridge::finalize_builder(builder, config, test_session_context(tmp))
            .await
            .expect("finalize")
    }
    /// list_dir through the hub dispatch path returns valid output.
    #[tokio::test]
    async fn hub_dispatch_list_dir() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "world").unwrap();
        let bridge = grok_build_bridge(&tmp).await;
        let result = bridge
            .call(
                "list_dir",
                serde_json::json!({ "target_directory": tmp.path().to_str().unwrap() }),
                "test-call-id",
            )
            .await
            .expect("call should succeed");
        assert!(
            result.prompt_text.contains("hello.txt"),
            "output should contain test file, got: {}",
            result.prompt_text
        );
    }
    /// Parity: list_dir through hub dispatch produces the same prompt_text
    /// as the legacy path (FinalizedToolset::call).
    #[tokio::test]
    async fn hub_dispatch_parity_list_dir() {
        let tmp = TempDir::new().unwrap();
        let test_dir = tmp.path().join("testdir");
        std::fs::create_dir_all(&test_dir).unwrap();
        std::fs::write(test_dir.join("parity.txt"), "test").unwrap();
        let args = serde_json::json!({ "target_directory": test_dir.to_str().unwrap() });
        let hub_bridge = grok_build_bridge(&tmp).await;
        let hub_result = hub_bridge
            .call("list_dir", args.clone(), "hub-call")
            .await
            .expect("hub call");
        let legacy_tmp = TempDir::new().unwrap();
        let legacy_test_dir = legacy_tmp.path().join("testdir");
        std::fs::create_dir_all(&legacy_test_dir).unwrap();
        std::fs::write(legacy_test_dir.join("parity.txt"), "test").unwrap();
        let legacy_args =
            serde_json::json!({ "target_directory": legacy_test_dir.to_str().unwrap() });
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<grok_build::ListDirTool>()],
            behavior_preset: None,
        };
        let legacy_toolset = Arc::new(
            builder
                .finalize(config, test_session_context(&legacy_tmp))
                .expect("finalize"),
        );
        let legacy_result = legacy_toolset
            .call("list_dir", legacy_args, "legacy-call", None)
            .await
            .expect("legacy call");
        assert!(
            hub_result.prompt_text.contains("parity.txt"),
            "hub output should contain parity.txt"
        );
        assert!(
            legacy_result.prompt_text.contains("parity.txt"),
            "legacy output should contain parity.txt"
        );
    }
    /// search_replace (a write tool) works through hub dispatch.
    #[tokio::test]
    async fn hub_dispatch_search_replace() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("editable.txt");
        std::fs::write(&file, "hello world").unwrap();
        let bridge = grok_build_bridge(&tmp).await;
        bridge
            .call(
                "read_file",
                serde_json::json!({ "target_file": file.to_str().unwrap() }),
                "read-call",
            )
            .await
            .expect("read_file");
        let result = bridge
            .call(
                "search_replace",
                serde_json::json!({
                    "file_path": file.to_str().unwrap(),
                    "old_string": "hello",
                    "new_string": "goodbye"
                }),
                "edit-call",
            )
            .await
            .expect("search_replace should succeed");
        assert!(
            !result.prompt_text.contains("error"),
            "search_replace should not error, got: {}",
            result.prompt_text
        );
        let contents = std::fs::read_to_string(&file).unwrap();
        assert_eq!(contents, "goodbye world");
    }
    /// bash (run_terminal_cmd) works through hub dispatch.
    #[tokio::test]
    async fn hub_dispatch_bash() {
        let tmp = TempDir::new().unwrap();
        let bridge = grok_build_bridge(&tmp).await;
        let result = bridge
            .call(
                "run_terminal_cmd",
                serde_json::json!({
                    "command": "echo hub_dispatch_test_sentinel",
                    "description": "test"
                }),
                "bash-call",
            )
            .await
            .expect("bash should succeed");
        assert!(
            result.prompt_text.contains("hub_dispatch_test_sentinel"),
            "bash output should contain sentinel, got: {}",
            result.prompt_text
        );
    }
    /// Invalid arguments through hub dispatch produce an error (not a panic).
    #[tokio::test]
    async fn hub_dispatch_invalid_args() {
        let tmp = TempDir::new().unwrap();
        let bridge = grok_build_bridge(&tmp).await;
        let result = bridge.call("grep", serde_json::json!({}), "bad-call").await;
        assert!(
            result.is_err(),
            "call with missing required args should return an error"
        );
    }
    /// `finalize()` must seed a `SkillManager` so the inline flush in
    /// `call()` and `SkillDiscoveryReminder` work for hosts that don't
    /// use `ToolBridge`.
    #[tokio::test]
    async fn test_finalize_seeds_skill_manager() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig::for_tool::<grok_build::ListDirTool>()],
            behavior_preset: None,
        };
        let toolset = builder
            .finalize(config, test_session_context(&tmp))
            .expect("finalize");
        let res = toolset.resources.lock().await;
        let mgr = res
            .get::<crate::types::skill_discovery_tracker::SkillManager>()
            .expect("finalize should seed SkillManager");
        assert!(
            mgr.cwd.is_some(),
            "SkillManager.cwd must be set for discovery to work"
        );
    }
    /// Startup skills passed via `SessionContext.skills` must survive a dynamic discovery. Before the fix, `SkillManager`
    /// was seeded with `startup_skills: vec![]`, so `take_pending()` would compute `dedup_by_canonical_path(discovered,
    /// [])` and overwrite `AvailableSkills` with only the new discoveries, dropping boot skills.
    #[tokio::test]
    async fn test_startup_skills_survive_dynamic_discovery() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("probe.txt"), "hello\n").unwrap();
        let boot_skill = crate::implementations::skills::types::SkillInfo {
            name: "boot-skill".to_string(),
            description: "Discovered at finalize time".to_string(),
            path: "/boot/SKILL.md".to_string(),
            ..Default::default()
        };
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ListDirTool>(),
                ToolConfig::for_tool::<grok_build::ReadFileTool>(),
            ],
            behavior_preset: None,
        };
        let mut ctx = test_session_context(&tmp);
        ctx.skills = vec![boot_skill.clone()];
        let toolset = builder.finalize(config, ctx).expect("finalize");
        {
            let res = toolset.resources.lock().await;
            let skills = res
                .get::<crate::types::resources::AvailableSkills>()
                .unwrap();
            assert_eq!(skills.0.len(), 1);
            assert_eq!(
                skills.0.first().map(|s| s.name.as_str()),
                Some("boot-skill")
            );
        }
        {
            let mut res = toolset.resources.lock().await;
            let mgr = res
                .get_mut::<crate::types::skill_discovery_tracker::SkillManager>()
                .expect("finalize should have seeded SkillManager");
            mgr.add_discovered(vec![crate::implementations::skills::types::SkillInfo {
                name: "dynamic-skill".to_string(),
                description: "Found mid-session".to_string(),
                path: "/dynamic/SKILL.md".to_string(),
                ..Default::default()
            }]);
        }
        {
            let mut res = toolset.resources.lock().await;
            let mgr = res
                .get_mut::<crate::types::skill_discovery_tracker::SkillManager>()
                .unwrap();
            if let Some((runtime_skills, _effects)) = mgr.take_pending() {
                res.insert(crate::types::resources::AvailableSkills(runtime_skills));
            }
        }
        {
            let res = toolset.resources.lock().await;
            let skills = res
                .get::<crate::types::resources::AvailableSkills>()
                .expect("AvailableSkills should exist after flush");
            let names: Vec<&str> = skills.0.iter().map(|s| s.name.as_str()).collect();
            assert!(
                names.contains(&"boot-skill"),
                "boot skill must survive dynamic discovery, got: {:?}",
                names
            );
            assert!(
                names.contains(&"dynamic-skill"),
                "dynamic skill must be present after flush, got: {:?}",
                names
            );
            assert_eq!(skills.0.len(), 2, "should have exactly 2 skills");
        }
    }
    /// generate_schema strips the boilerplate root `title` (struct name) and root `description` (struct doc "Input for the
    /// <canonical> tool") so the canonical name can't leak via parameters.description after randomization renames the tool.
    /// $schema and per-property descriptions are retained.
    #[test]
    fn generate_schema_strips_root_title_and_description() {
        let schema = generate_schema::<crate::implementations::grok_build::bash::BashToolInput>();
        assert!(
            schema.get("title").is_none(),
            "root title (struct name) must be stripped: {schema}"
        );
        assert!(
            schema.get("description").is_none(),
            "root description (leaks canonical tool name) must be stripped: {schema}"
        );
        assert!(schema.get("$schema").is_some(), "$schema must be retained");
        assert!(
            schema
                .get("properties")
                .and_then(|v| v.as_object())
                .is_some_and(|p| !p.is_empty()),
            "per-property schema must be retained: {schema}"
        );
    }
    #[test]
    fn generate_schema_memoizes_per_type() {
        #[derive(schemars::JsonSchema)]
        #[allow(dead_code)]
        struct SchemaMemoProbe {
            field: String,
        }
        let key = std::any::TypeId::of::<SchemaMemoProbe>();
        let first = generate_schema_cached::<SchemaMemoProbe>();
        let second = generate_schema_cached::<SchemaMemoProbe>();
        assert_eq!(first, second);
        assert_eq!(
            schema_uncached_calls(key),
            1,
            "a type's schema must be generated at most once per process"
        );
    }
    fn toolset_with_viewer_ctx(
        viewer_ctx: Option<xai_tool_runtime::WorkspaceViewerContext>,
        truncation: crate::types::context::TruncationConfig,
    ) -> (Arc<FinalizedToolset>, TempDir) {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:read_file".to_string(),
                params: None,
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = builder
            .finalize_with_trunc_config(config, ctx, truncation, viewer_ctx)
            .expect("finalize succeeds");
        (Arc::new(toolset), tmp)
    }
    #[tokio::test]
    async fn prepare_dispatch_stamps_workspace_viewer_ctx_when_present() {
        let (toolset, _tmp) = toolset_with_viewer_ctx(
            Some(xai_tool_runtime::WorkspaceViewerContext {
                stream_tool_progress: true,
            }),
            crate::types::context::TruncationConfig::default(),
        );
        let parts = toolset
            .prepare_dispatch(
                &toolset.inventory(),
                "read_file",
                serde_json::json!({"target_file": "noop"}),
                context_for_call("test-call", None, None),
            )
            .expect("prepare_dispatch succeeds");
        let wvc = parts
            .ctx
            .extensions
            .get::<xai_tool_runtime::WorkspaceViewerContext>()
            .expect("WorkspaceViewerContext must be stamped on the ctx");
        assert!(wvc.stream_tool_progress);
    }
    #[tokio::test]
    async fn prepare_dispatch_omits_workspace_viewer_ctx_when_none() {
        let (toolset, _tmp) =
            toolset_with_viewer_ctx(None, crate::types::context::TruncationConfig::default());
        let parts = toolset
            .prepare_dispatch(
                &toolset.inventory(),
                "read_file",
                serde_json::json!({"target_file": "noop"}),
                context_for_call("test-call", None, None),
            )
            .expect("prepare_dispatch succeeds");
        assert!(
            parts
                .ctx
                .extensions
                .get::<xai_tool_runtime::WorkspaceViewerContext>()
                .is_none(),
            "no extension must be stamped when workspace_viewer_ctx is None",
        );
    }
    #[tokio::test]
    async fn finalize_installs_per_tool_caps_into_resources() {
        let caps = HashMap::from([("get_command_or_subagent_output".to_owned(), 5_000)]);
        let (toolset, _tmp) = toolset_with_viewer_ctx(
            None,
            crate::types::context::TruncationConfig {
                per_tool_max_output_bytes: caps.clone(),
                ..crate::types::context::TruncationConfig::default()
            },
        );
        let installed = toolset
            .resources
            .lock()
            .await
            .get::<crate::types::resources::TruncationCfg>()
            .map(|cfg| cfg.0.per_tool_max_output_bytes.clone());
        assert_eq!(Some(caps), installed);
    }
    #[tokio::test]
    async fn finalize_without_per_tool_caps_installs_empty_cap_map() {
        let (toolset, _tmp) =
            toolset_with_viewer_ctx(None, crate::types::context::TruncationConfig::default());
        let installed = toolset
            .resources
            .lock()
            .await
            .get::<crate::types::resources::TruncationCfg>()
            .map(|cfg| cfg.0.per_tool_max_output_bytes.clone());
        assert_eq!(Some(HashMap::new()), installed);
    }
    #[tokio::test]
    async fn prepare_dispatch_keeps_the_source_slot_and_replaces_resources() {
        let (toolset, _tmp) =
            toolset_with_viewer_ctx(None, crate::types::context::TruncationConfig::default());
        let slot = crate::types::source_summary::SourceSummarySlot::new();
        let incoming = crate::types::resources::Resources::new().into_shared();
        let mut ctx = context_for_call("test-call", None, None);
        ctx.insert(slot.clone());
        ctx.insert(incoming.clone());
        let parts = toolset
            .prepare_dispatch(
                &toolset.inventory(),
                "read_file",
                serde_json::json!({"target_file": "noop"}),
                ctx,
            )
            .expect("prepare_dispatch succeeds");
        let kept = parts
            .ctx
            .get::<crate::types::source_summary::SourceSummarySlot>()
            .expect("slot");
        let mut detail = crate::types::source_summary::ReadDetail::unknown();
        detail.role = crate::types::source_summary::ReadRole::SkillEntry;
        slot.record(crate::types::source_summary::ToolSourceSummary {
            result: crate::types::source_summary::ToolSourceResult::Failed(None),
            output_limit: crate::types::source_summary::ToolOutputLimit::Unobserved,
            detail: crate::types::source_summary::ToolSourceDetail::Read(detail),
        });
        assert_eq!(
            kept.snapshot().read().map(|read| read.role),
            Some(crate::types::source_summary::ReadRole::SkillEntry)
        );
        let host = parts
            .ctx
            .get::<crate::types::resources::SharedResources>()
            .expect("resources");
        assert!(std::sync::Arc::ptr_eq(host.as_ref(), &toolset.resources));
        assert!(!std::sync::Arc::ptr_eq(host.as_ref(), &incoming));
    }
    /// End-to-end: `FinalizedToolset` with `stream_tool_progress: true`
    /// produces `bash_output_chunk` Progress frames via `call_streaming`.
    #[tokio::test]
    async fn bash_streaming_progress_emitted_via_finalized_toolset_when_gate_on() {
        use futures::StreamExt;
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![ToolConfig {
                id: "GrokBuild:run_terminal_cmd".to_string(),
                params: Some(
                    serde_json::json!({"enabled_background": false})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            }],
            behavior_preset: None,
        };
        let ctx = test_session_context(&tmp);
        let toolset = Arc::new(
            builder
                .finalize_with_trunc_config(
                    config,
                    ctx,
                    crate::types::context::TruncationConfig::default(),
                    Some(xai_tool_runtime::WorkspaceViewerContext {
                        stream_tool_progress: true,
                    }),
                )
                .expect("finalize"),
        );
        let mut stream = toolset.call_streaming(
            "run_terminal_cmd",
            serde_json::json!({
                "command": "for i in 1 2 3; do echo $i; sleep 0.1; done",
                "description": "stream progress test"
            }),
            "test-call",
            None,
        );
        let mut progress_count = 0usize;
        let mut got_terminal = false;
        while let Some(item) = stream.next().await {
            match item {
                xai_tool_runtime::ToolStreamItem::Progress(_) => progress_count += 1,
                xai_tool_runtime::ToolStreamItem::Terminal(r) => {
                    r.expect("terminal must succeed");
                    got_terminal = true;
                }
            }
        }
        assert!(
            progress_count >= 1,
            "gate ON must produce ≥ 1 Progress frame via workspace dispatch, got {progress_count}",
        );
        assert!(got_terminal, "must observe terminal");
    }
    #[derive(Debug)]
    struct NamespaceRuntimeFixture {
        id: &'static str,
        namespace: ToolNamespace,
        label: &'static str,
        notifications: &'static [&'static str],
        calls: Arc<std::sync::atomic::AtomicUsize>,
        dispatch_address: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ToolMetadata for NamespaceRuntimeFixture {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> ToolNamespace {
            self.namespace
        }
        fn description_template(&self) -> &str {
            self.label
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn emitted_notifications(&self) -> &'static [&'static str] {
            self.notifications
        }
    }

    impl xai_tool_runtime::Tool for NamespaceRuntimeFixture {
        type Args = serde_json::Value;
        type Output = String;

        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new(self.id).expect("valid namespace fixture id")
        }
        fn description(
            &self,
            _ctx: &xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new(self.id, self.label)
        }
        fn capabilities(&self) -> xai_tool_protocol::ToolCapabilities {
            xai_tool_protocol::ToolCapabilities {
                is_read_only: true,
                tool_scope: Some(xai_tool_protocol::ToolScope::Read),
                ..Default::default()
            }
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            input: serde_json::Value,
        ) -> Result<String, xai_tool_runtime::ToolError> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.dispatch_address
                .store(self as *const Self as usize, Ordering::SeqCst);
            Ok(format!("{}:{}", self.label, input))
        }
    }

    fn namespace_runtime_fixture(
        id: &'static str,
        namespace: ToolNamespace,
        label: &'static str,
        notifications: &'static [&'static str],
    ) -> NamespaceRuntimeFixture {
        NamespaceRuntimeFixture {
            id,
            namespace,
            label,
            notifications,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            dispatch_address: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    #[tokio::test]
    async fn runtime_registry_id_replacement_preserves_existing_dispatch() {
        use std::sync::atomic::Ordering;
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        let first = namespace_runtime_fixture(
            "namespace_replaced_id",
            ToolNamespace::GrokBuild,
            "entry-a",
            &["FileWritten"],
        );
        let first_calls = Arc::clone(&first.calls);
        let second = namespace_runtime_fixture(
            "namespace_replaced_id",
            ToolNamespace::MCP,
            "entry-b",
            &["BashExecutionComplete"],
        );
        let second_calls = Arc::clone(&second.calls);
        toolset
            .register_tool(
                "namespace-first".into(),
                first,
                Some(serde_json::json!({"type":"object"})),
            )
            .unwrap();
        toolset
            .register_tool(
                "namespace-second".into(),
                second,
                Some(serde_json::json!({"type":"object"})),
            )
            .unwrap();
        let result = approved_call(
            &toolset,
            "namespace-first",
            serde_json::json!({"value": 7}),
            "namespace-replacement-call",
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(result.output).unwrap(),
            serde_json::to_value(ToolOutput::Text("entry-a:{\"value\":7}".into())).unwrap()
        );
        assert_eq!(
            (
                first_calls.load(Ordering::SeqCst),
                second_calls.load(Ordering::SeqCst)
            ),
            (1, 0)
        );
        assert_eq!(
            toolset
                .tools
                .read()
                .iter()
                .map(|t| t.registry_id.as_str())
                .collect::<Vec<_>>(),
            ["namespace_replaced_id", "namespace_replaced_id"]
        );
        let first_metadata = toolset.get_tool_metadata("namespace-first").unwrap();
        assert_eq!(
            first_metadata.emitted_notifications(),
            ["FileWritten"],
            "the older client entry retains its metadata and executable"
        );
    }

    #[tokio::test]
    async fn runtime_metadata_overrides_share_dispatch_instance() {
        use std::sync::atomic::Ordering;
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        let fixture = namespace_runtime_fixture(
            "namespace_unique_dispatch",
            ToolNamespace::GrokBuild,
            "unique-entry",
            &["FileWritten"],
        );
        let calls = Arc::clone(&fixture.calls);
        let address = Arc::clone(&fixture.dispatch_address);
        let schema = serde_json::json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]});
        toolset
            .register_tool(
                "namespace_unique_client".into(),
                fixture,
                Some(schema.clone()),
            )
            .unwrap();
        let metadata = toolset
            .get_tool_metadata("namespace_unique_client")
            .unwrap();
        assert!(
            metadata.is_read_only(),
            "actual runtime read-only override must be retained, not derived from Other"
        );
        assert_eq!(
            metadata.emitted_notifications(),
            ["FileWritten"],
            "actual runtime emitted-notification override must be retained"
        );
        assert_eq!(metadata.tool_namespace(), ToolNamespace::GrokBuild);
        let identity = toolset.tool_identity("namespace_unique_client").unwrap();
        assert_eq!(
            (identity.tool_kind, identity.namespace, identity.read_only),
            (ToolKind::Other, ToolNamespace::GrokBuild, true)
        );
        let expected =
            ToolDefinition::function("namespace_unique_client", Some("unique-entry"), schema);
        assert_eq!(
            serde_json::to_value(toolset.tool_definitions()).unwrap(),
            serde_json::to_value(vec![expected]).unwrap()
        );
        let input = serde_json::json!({"query": "needle"});
        let parsed = toolset
            .try_parse("namespace_unique_client", &input)
            .await
            .unwrap();
        match parsed {
            ToolInput::MCPTool(parsed) => {
                assert_eq!(
                    (parsed.tool_name.as_str(), parsed.tool_input),
                    ("namespace_unique_client", input.clone())
                );
            }
            other => panic!("runtime parse representation changed: {other:?}"),
        }
        let result = approved_call(
            &toolset,
            "namespace_unique_client",
            input,
            "namespace-unique-call",
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(result.output).unwrap(),
            serde_json::to_value(ToolOutput::Text(
                "unique-entry:{\"query\":\"needle\"}".into()
            ))
            .unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            address.load(Ordering::SeqCst),
            Arc::as_ptr(&metadata) as *const () as usize,
            "metadata and dispatch must share the actual unique-ID instance"
        );
        let duplicate = namespace_runtime_fixture(
            "namespace_duplicate_id",
            ToolNamespace::MCP,
            "duplicate",
            &[],
        );
        assert!(
            toolset
                .register_tool("namespace_unique_client".into(), duplicate, None)
                .is_err()
        );
        assert_eq!(
            toolset
                .tools
                .read()
                .iter()
                .map(|t| (t.registry_id.as_str(), t.client_name.as_str()))
                .collect::<Vec<_>>(),
            [("namespace_unique_dispatch", "namespace_unique_client")]
        );
    }

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct NamespaceConfiguredArgs {
        value: String,
    }

    impl From<NamespaceConfiguredArgs> for ToolInput {
        fn from(input: NamespaceConfiguredArgs) -> Self {
            ToolInput::MCPTool(crate::types::tool_io::MCPToolInput {
                tool_name: "namespace_configured".into(),
                tool_input: serde_json::json!({"value": input.value}),
            })
        }
    }

    #[derive(Debug, Default)]
    struct NamespaceConfiguredFixture<const N: u8>;

    impl<const N: u8> ToolMetadata for NamespaceConfiguredFixture<N> {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Versioned,
            side_effects: Read,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Configured,
        }

        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> ToolNamespace {
            match N {
                0 => ToolNamespace::GrokBuild,
                1 => ToolNamespace::GrokBuildConcise,
                2 => ToolNamespace::GrokBuildHashline,
                3 => ToolNamespace::Codex,
                4 => ToolNamespace::OpenCode,
                5 => ToolNamespace::MCP,
                _ => panic!("unsupported namespace fixture"),
            }
        }
        fn description_template(&self) -> &str {
            "configured namespace fixture"
        }
    }

    impl<const N: u8> xai_tool_runtime::Tool for NamespaceConfiguredFixture<N> {
        type Args = NamespaceConfiguredArgs;
        type Output = ToolOutput;

        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new(format!("namespace_configured_{N}"))
                .expect("valid configured fixture id")
        }
        fn description(
            &self,
            _ctx: &xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new(
                format!("namespace_configured_{N}"),
                "configured namespace fixture",
            )
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            input: NamespaceConfiguredArgs,
        ) -> Result<ToolOutput, xai_tool_runtime::ToolError> {
            Ok(ToolOutput::Text(input.value.into()))
        }
    }

    #[tokio::test]
    async fn namespace_view_separates_a_qualified_builtin_from_an_mcp_tool() {
        let tmp = TempDir::new().unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ReadFileTool>()
                    .with_name("read_file__renamed")
                    .with_description("read from the fixture"),
            ],
            behavior_preset: None,
        };
        let toolset = builder
            .finalize(config, test_session_context(&tmp))
            .unwrap();
        let builtin = toolset.tool_definitions()[0].clone();
        toolset
            .register_tool(
                "memory_search".into(),
                crate::implementations::memory::MemorySearchImpl,
                None,
            )
            .unwrap();
        let mcp_schema =
            serde_json::json!({"type": "object", "properties": {"value": {"type": "string"}}});
        toolset
            .register_tool(
                "server__namespace_mcp".into(),
                namespace_runtime_fixture(
                    "namespace_separation_mcp",
                    ToolNamespace::MCP,
                    "typed mcp fixture",
                    &[],
                ),
                Some(mcp_schema.clone()),
            )
            .unwrap();
        let definitions = toolset.tool_definitions();
        let expected = vec![
            (builtin.clone(), ToolNamespace::GrokBuild),
            (definitions[1].clone(), ToolNamespace::GrokBuild),
            (
                ToolDefinition::function(
                    "server__namespace_mcp",
                    Some("typed mcp fixture"),
                    mcp_schema,
                ),
                ToolNamespace::MCP,
            ),
        ];
        assert_eq!(
            serde_json::to_value(toolset.tools_namespaced()).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "namespace inventory must pair exact definitions with actual registered metadata"
        );
        assert_eq!(
            serde_json::to_value(toolset.tool_definitions_builtins_only()).unwrap(),
            serde_json::to_value(vec![builtin, definitions[1].clone()]).unwrap(),
            "qualified builtin and runtime memory remain builtins; typed MCP is excluded"
        );
        assert_eq!(
            toolset.tool_name_for_registry_id("read_file").as_deref(),
            Some("read_file__renamed")
        );
    }

    #[tokio::test]
    async fn namespace_view_preserves_all_six_variants() {
        let tmp = TempDir::new().unwrap();
        let mut builder = ToolRegistryBuilder::new();
        builder.register::<NamespaceConfiguredFixture<0>>();
        builder.register::<NamespaceConfiguredFixture<1>>();
        builder.register::<NamespaceConfiguredFixture<2>>();
        builder.register::<NamespaceConfiguredFixture<3>>();
        builder.register::<NamespaceConfiguredFixture<4>>();
        builder.register::<NamespaceConfiguredFixture<5>>();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<NamespaceConfiguredFixture<0>>(),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<1>>(),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<2>>(),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<3>>(),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<4>>(),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<5>>(),
            ],
            behavior_preset: None,
        };
        let toolset = toolset_from_namespace_fixture(builder, config, &tmp);
        let expected_namespaces = [
            ToolNamespace::GrokBuild,
            ToolNamespace::GrokBuildConcise,
            ToolNamespace::GrokBuildHashline,
            ToolNamespace::Codex,
            ToolNamespace::OpenCode,
            ToolNamespace::MCP,
        ];
        let definitions = toolset.tool_definitions();
        for (i, expected) in expected_namespaces.iter().enumerate() {
            let name = format!("namespace_configured_{i}");
            assert_eq!(
                toolset.get_tool_metadata(&name).unwrap().tool_namespace(),
                *expected,
                "configured metadata is the actual existing namespace control"
            );
        }
        let expected: Vec<_> = definitions.into_iter().zip(expected_namespaces).collect();
        assert_eq!(
            serde_json::to_value(toolset.tools_namespaced()).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "namespace inventory must retain all six enum variants in registry order"
        );
    }

    fn toolset_from_namespace_fixture(
        builder: ToolRegistryBuilder,
        config: ToolServerConfig,
        tmp: &TempDir,
    ) -> FinalizedToolset {
        builder.finalize(config, test_session_context(tmp)).unwrap()
    }

    #[tokio::test]
    async fn native_name_resources_use_namespace_not_delimiter() {
        let tmp = TempDir::new().unwrap();
        let mut builder = ToolRegistryBuilder::new();
        builder.register::<NamespaceConfiguredFixture<5>>();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ReadFileTool>().with_name("read_file__renamed"),
                ToolConfig::for_tool::<NamespaceConfiguredFixture<5>>()
                    .with_name("namespace_plain_mcp"),
            ],
            behavior_preset: None,
        };
        let toolset = builder
            .finalize(config, test_session_context(&tmp))
            .unwrap();
        let definitions = toolset.tool_definitions();
        let resources = toolset.resources.lock().await;
        let names = resources
            .get::<crate::types::resources::EnabledNativeToolNames>()
            .unwrap();
        assert_eq!(
            names.0,
            std::collections::HashSet::from(["read_file__renamed".to_string()]),
            "native names use actual MCP metadata, not delimiter spelling"
        );
        let clients = resources
            .get::<crate::types::resources::NativeToolClientNames>()
            .unwrap();
        assert_eq!(
            clients.0,
            HashMap::from([("read_file".to_string(), "read_file__renamed".to_string())]),
            "native canonical-ID/client-name map must preserve the renamed builtin and exclude typed MCP"
        );
        assert_eq!(
            definitions
                .iter()
                .map(|d| d.function.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file__renamed", "namespace_plain_mcp"]
        );
    }

    #[test]
    fn typed_mcp_without_delimiter_is_excluded_from_builtins() {
        let toolset = FinalizedToolset::empty_for_test();
        let schema =
            serde_json::json!({"type": "object", "properties": {"value": {"type": "string"}}});
        toolset
            .register_tool(
                "namespace_plain_mcp".into(),
                namespace_runtime_fixture(
                    "namespace_plain_mcp_registry",
                    ToolNamespace::MCP,
                    "plain typed mcp",
                    &[],
                ),
                Some(schema.clone()),
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(toolset.tools_namespaced()).unwrap(),
            serde_json::to_value(vec![(
                ToolDefinition::function("namespace_plain_mcp", Some("plain typed mcp"), schema),
                ToolNamespace::MCP
            )])
            .unwrap(),
            "typed MCP without delimiter remains MCP in the registry-only inventory"
        );
        assert!(
            toolset.tool_definitions_builtins_only().is_empty(),
            "typed MCP must not be directly declared by the builtins-only view"
        );
    }

    #[tokio::test]
    async fn namespace_snapshot_is_owned_across_remove_and_reregister() {
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        let first_schema =
            serde_json::json!({"type": "object", "properties": {"value": {"type": "string"}}});
        let second_schema =
            serde_json::json!({"type": "object", "properties": {"value": {"type": "integer"}}});
        toolset
            .register_tool(
                "namespace_lifecycle".into(),
                namespace_runtime_fixture(
                    "namespace_lifecycle_a",
                    ToolNamespace::GrokBuild,
                    "first-life",
                    &[],
                ),
                Some(first_schema.clone()),
            )
            .unwrap();
        let old = toolset.tools_namespaced();
        let old_json = serde_json::to_value(&old).unwrap();
        assert_eq!(
            old_json,
            serde_json::to_value(vec![(
                ToolDefinition::function("namespace_lifecycle", Some("first-life"), first_schema),
                ToolNamespace::GrokBuild
            )])
            .unwrap()
        );
        assert!(toolset.unregister_tool_by_name("namespace_lifecycle"));
        assert!(!toolset.unregister_tool_by_name("namespace_lifecycle"));
        assert!(toolset.tools_namespaced().is_empty());
        assert!(toolset.get_tool_metadata("namespace_lifecycle").is_none());
        assert!(
            !toolset
                .local_registry()
                .contains(&xai_tool_protocol::ToolId::new("namespace_lifecycle_a").unwrap())
        );
        toolset
            .register_tool(
                "namespace_lifecycle".into(),
                namespace_runtime_fixture(
                    "namespace_lifecycle_b",
                    ToolNamespace::MCP,
                    "second-life",
                    &[],
                ),
                Some(second_schema.clone()),
            )
            .unwrap();
        assert_eq!(serde_json::to_value(&old).unwrap(), old_json);
        assert_eq!(
            serde_json::to_value(toolset.tools_namespaced()).unwrap(),
            serde_json::to_value(vec![(
                ToolDefinition::function("namespace_lifecycle", Some("second-life"), second_schema),
                ToolNamespace::MCP
            )])
            .unwrap()
        );
        let duplicate = namespace_runtime_fixture(
            "namespace_lifecycle_duplicate",
            ToolNamespace::Codex,
            "duplicate",
            &[],
        );
        assert!(
            toolset
                .register_tool("namespace_lifecycle".into(), duplicate, None)
                .is_err()
        );
        assert_eq!(toolset.tools_namespaced().len(), 1);
        assert_eq!(toolset.unregister_tools_by_prefix("namespace_"), 1);
        assert!(toolset.tools_namespaced().is_empty());
        assert!(
            !toolset
                .local_registry()
                .contains(&xai_tool_protocol::ToolId::new("namespace_lifecycle_b").unwrap())
        );
        assert_eq!(serde_json::to_value(old).unwrap(), old_json);
    }

    #[tokio::test]
    async fn namespace_definition_and_dispatch_preserve_configured_overrides() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("namespace.txt"), "namespace fixture\n").unwrap();
        let builder = ToolRegistryBuilder::new();
        let config = ToolServerConfig {
            tools: vec![
                ToolConfig::for_tool::<grok_build::ReadFileTool>()
                    .with_name("read_file__namespace")
                    .with_description("namespace fixture description")
                    .with_param_rename("target_file", "fixture_path"),
            ],
            behavior_preset: None,
        };
        let toolset = Arc::new(
            builder
                .finalize(config, test_session_context(&tmp))
                .unwrap(),
        );
        let definition = toolset.tool_definitions()[0].clone();
        assert_eq!(definition.function.name, "read_file__namespace");
        assert_eq!(
            definition.function.description.as_deref(),
            Some("namespace fixture description")
        );
        let mut expected_schema =
            generate_schema_cached::<<grok_build::ReadFileTool as xai_tool_runtime::Tool>::Args>();
        expected_schema = crate::util::remap::remap_schema_properties(
            &expected_schema,
            &HashMap::from([("target_file".into(), "fixture_path".into())]),
        );
        assert_eq!(definition.function.parameters, expected_schema);
        assert_eq!(
            serde_json::to_value(toolset.tools_namespaced()).unwrap(),
            serde_json::to_value(vec![(definition.clone(), ToolNamespace::GrokBuild)]).unwrap()
        );
        assert_eq!(
            serde_json::to_value(toolset.tool_definitions_builtins_only()).unwrap(),
            serde_json::to_value(vec![definition]).unwrap()
        );
        let args = serde_json::json!({"fixture_path": "namespace.txt"});
        match toolset
            .try_parse("read_file__namespace", &args)
            .await
            .unwrap()
        {
            ToolInput::ReadFile(input) => assert_eq!(input.path, "namespace.txt"),
            other => panic!("configured parse-input representation changed: {other:?}"),
        }
        let result = toolset
            .call(
                "read_file__namespace",
                args,
                "namespace-configured-call",
                None,
            )
            .await
            .unwrap();
        assert!(result.prompt_text.contains("namespace fixture"));
        assert_eq!(toolset.tools.read().entries[0].registry_id, "read_file");
        assert_eq!(
            toolset.tools.read().entries[0].reverse_params,
            HashMap::from([("fixture_path".to_string(), "target_file".to_string())])
        );
        assert_eq!(
            toolset
                .get_contract_version("read_file__namespace")
                .as_deref(),
            Some("current")
        );
    }

    thread_local! {
        static BRIDGE_INVENTORY_BARRIER: std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn bridge_inventory_read_barrier() {
        BRIDGE_INVENTORY_BARRIER.with(|slot| {
            if let Some((start, reached)) = slot.borrow_mut().take() {
                start.send(()).unwrap();
                reached
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        });
    }

    #[derive(Debug, Clone)]
    struct BridgeInventoryFixture {
        kind: ToolKind,
        namespace: ToolNamespace,
        description: &'static str,
    }

    impl ToolMetadata for BridgeInventoryFixture {
        crate::tool_contract! {
            input_schema: Self,
            llm_input_schema: Remote,
            side_effects: Unknown,
            replay_policy: Never,
            turn_scope: Owned,
            concurrency: WriteExclusive,
            surface_policy: Dynamic,
        }

        fn kind(&self) -> ToolKind {
            self.kind
        }
        fn tool_namespace(&self) -> ToolNamespace {
            self.namespace
        }
        fn description_template(&self) -> &str {
            self.description
        }
    }

    impl xai_tool_runtime::Tool for BridgeInventoryFixture {
        type Args = serde_json::Value;
        type Output = ToolOutput;

        fn id(&self) -> xai_tool_protocol::ToolId {
            xai_tool_protocol::ToolId::new("identity_fixture").unwrap()
        }
        fn description(
            &self,
            _ctx: &xai_tool_runtime::ListToolsContext,
        ) -> xai_tool_types::ToolDescription {
            xai_tool_types::ToolDescription::new("identity_fixture", self.description)
        }
        async fn run(
            &self,
            _ctx: xai_tool_runtime::ToolCallContext,
            _args: Self::Args,
        ) -> Result<Self::Output, xai_tool_runtime::ToolError> {
            panic!("inventory fixtures do not execute")
        }
    }

    #[test]
    fn bridge_identity_snapshot_is_one_inventory() {
        let toolset = Arc::new(FinalizedToolset::empty_for_test());
        let old_schema = serde_json::json!({"type":"object","properties":{"generation":{"const":"old"}},"required":["generation"],"additionalProperties":false});
        let new_schema = serde_json::json!({"type":"object","properties":{"generation":{"const":"new"}},"required":["generation"],"additionalProperties":false});
        toolset
            .register_tool(
                "renamed__bridge".into(),
                BridgeInventoryFixture {
                    kind: ToolKind::SearchTool,
                    namespace: ToolNamespace::GrokBuild,
                    description: "old generation",
                },
                Some(old_schema.clone()),
            )
            .unwrap();
        let old = vec![(
            ToolDefinition::function("renamed__bridge", Some("old generation"), old_schema),
            ToolNamespace::GrokBuild,
            ToolKind::SearchTool,
        )];
        assert_eq!(
            serde_json::to_value(toolset.tools_with_identity()).unwrap(),
            serde_json::to_value(&old).unwrap()
        );
        let (start, wait_start) = std::sync::mpsc::channel();
        let (reached, wait_reached) = std::sync::mpsc::channel();
        let writer_toolset = toolset.clone();
        let writer_schema = new_schema.clone();
        let writer = std::thread::spawn(move || {
            wait_start
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let locked = writer_toolset.tools.try_write().is_none();
            if locked {
                reached.send(()).unwrap();
            }
            assert!(writer_toolset.unregister_tool_by_name("renamed__bridge"));
            writer_toolset
                .register_tool(
                    "renamed__bridge".into(),
                    BridgeInventoryFixture {
                        kind: ToolKind::UseTool,
                        namespace: ToolNamespace::MCP,
                        description: "new generation",
                    },
                    Some(writer_schema),
                )
                .unwrap();
            writer_toolset
                .register_tool(
                    "new_member".into(),
                    BridgeInventoryFixture {
                        kind: ToolKind::Other,
                        namespace: ToolNamespace::Codex,
                        description: "new member",
                    },
                    Some(serde_json::json!({"type":"object"})),
                )
                .unwrap();
            if !locked {
                reached.send(()).unwrap();
            }
        });
        BRIDGE_INVENTORY_BARRIER.with(|slot| *slot.borrow_mut() = Some((start, wait_reached)));
        let variants = toolset.tool_definition_variants();
        let captured: Vec<_> = variants
            .iter()
            .map(|entry| (entry.definition.clone(), entry.namespace, entry.kind))
            .collect();
        writer.join().unwrap();
        assert_eq!(
            serde_json::to_value(
                variants
                    .iter()
                    .map(|entry| (&entry.inline_mcp_definition, entry.namespace, entry.kind))
                    .collect::<Vec<_>>()
            )
            .unwrap(),
            serde_json::to_value(&captured).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&captured).unwrap(),
            serde_json::to_value(&old).unwrap(),
            "A1 coherent inventory generation and schema"
        );
        let new = vec![
            (
                ToolDefinition::function("renamed__bridge", Some("new generation"), new_schema),
                ToolNamespace::MCP,
                ToolKind::UseTool,
            ),
            (
                ToolDefinition::function(
                    "new_member",
                    Some("new member"),
                    serde_json::json!({"type":"object"}),
                ),
                ToolNamespace::Codex,
                ToolKind::Other,
            ),
        ];
        assert_eq!(
            serde_json::to_value(toolset.tools_with_identity()).unwrap(),
            serde_json::to_value(&new).unwrap(),
            "later inventory sees complete replacement and registration"
        );
        assert_eq!(
            serde_json::to_value(&captured).unwrap(),
            serde_json::to_value(&old).unwrap(),
            "owned snapshot survives replacement"
        );
    }
}
