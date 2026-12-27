//! A registration fixes the full input schema and execution policy before type erasure.
//! A finalized inventory owns the lazy, model-facing projections.

use std::any::TypeId;
use std::sync::{Arc, OnceLock};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio_util::sync::CancellationToken;

use serde_json::Value;
use xai_tool_runtime::ToolError;

pub use crate::registry::types::ToolInventory;
use crate::types::definition::ToolDefinition;
use crate::types::tool::ToolNamespace;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffects {
    Read,
    FileWrite,
    Process,
    SessionMutation,
    TaskControl,
    AgentMessage,
    Network,
    NetworkAndFiles,
    LanguageServer,
    Dialog,
    Schedule,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayPolicy {
    Never,
    Safe,
}

impl ReplayPolicy {
    pub const fn allows_safe_replay(self) -> bool {
        matches!(self, Self::Safe)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnScope {
    Owned,
    OtherAgent,
    UserDialog,
    LaterTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    ReadShared,
    WriteExclusive,
}

/// Per-workspace admission queue and the task that currently owns it in
/// the background. The owner can only be published by the exclusive guard.
#[derive(Debug)]
pub struct WorkspaceLock {
    access: Arc<RwLock<()>>,
    background: tokio::sync::watch::Sender<Option<String>>,
}

impl Default for WorkspaceLock {
    fn default() -> Self {
        Self {
            access: Arc::default(),
            background: tokio::sync::watch::channel(None).0,
        }
    }
}

impl std::ops::Deref for WorkspaceLock {
    type Target = RwLock<()>;

    fn deref(&self) -> &Self::Target {
        &self.access
    }
}

/// Attached by the workspace that owns execution, never serialized over RPC.
pub struct WorkspaceDispatch {
    pub lock: Arc<WorkspaceLock>,
    pub still_bound: Box<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Debug)]
enum Guard {
    Read {
        _guard: OwnedRwLockReadGuard<()>,
    },
    Write {
        lock: Arc<WorkspaceLock>,
        _guard: OwnedRwLockWriteGuard<()>,
    },
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Clear while still exclusive, before another writer can publish.
        if let Guard::Write { lock, .. } = self {
            lock.background
                .send_if_modified(|owner| owner.take().is_some());
        }
    }
}

/// Held through the terminal stream item, or through process teardown if
/// a terminal supervisor keeps a copy. Only built-in handlers can release it.
#[derive(Debug)]
pub struct WorkspacePermit(parking_lot::Mutex<Option<Guard>>);

impl WorkspacePermit {
    pub async fn write(
        lock: Arc<WorkspaceLock>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Arc<Self>, ToolError> {
        Self::acquire(lock, Concurrency::WriteExclusive, cancellation).await
    }

    pub(crate) async fn acquire(
        lock: Arc<WorkspaceLock>,
        access: Concurrency,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Arc<Self>, ToolError> {
        // Subscribe before joining the queue so the transition to background
        // cannot be missed, even by readers queued behind another writer.
        let mut background = lock.background.subscribe();
        let cancellation_requested = async {
            match cancellation {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let acquire = async {
            match access {
                Concurrency::ReadShared => Guard::Read {
                    _guard: lock.access.clone().read_owned().await,
                },
                Concurrency::WriteExclusive => Guard::Write {
                    _guard: lock.access.clone().write_owned().await,
                    lock: lock.clone(),
                },
            }
        };
        let guard = tokio::select! {
            biased;
            _ = cancellation_requested => return Err(cancelled()),
            owner = background.wait_for(Option::is_some) => {
                let owner = owner.map_err(|_| cancelled())?;
                let task_id = owner.as_deref().ok_or_else(cancelled)?;
                return Err(ToolError::custom(
                    "workspace_busy",
                    format!("Workspace busy with background task {task_id}. Wait for it to finish or stop it before retrying."),
                ));
            }
            guard = acquire => guard,
        };
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(cancelled());
        }
        Ok(Arc::new(Self(parking_lot::Mutex::new(Some(guard)))))
    }

    /// The supervisor retains the same permit until process teardown.
    pub fn background(&self, task_id: &str) {
        if let Some(Guard::Write { lock, .. }) = self.0.lock().as_ref() {
            lock.background.send_replace(Some(task_id.to_owned()));
        }
    }

    pub(crate) fn release_for_wait(ctx: &xai_tool_runtime::ToolCallContext) {
        if let Some(permit) = ctx.get::<Self>() {
            permit.0.lock().take();
        }
    }
}

pub(crate) fn cancelled() -> ToolError {
    ToolError::new(
        xai_tool_runtime::ToolErrorKind::Cancelled,
        "Tool dispatch cancelled",
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfacePolicy {
    /// Exposed only by the calling session's filtered and versioned configuration.
    Configured,
    /// Subject to the native team capability and child visibility gates.
    TeamCoordination,
    /// Exposed only after the host registers a remote tool or enables its wrapper.
    Dynamic,
}

/// Deferred projection of a configured tool or a server-supplied definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaProjection {
    Versioned,
    Remote,
}

/// The source of a canonical schema is the registered Rust argument type.
pub struct InputSchema {
    args: TypeId,
    generate: fn() -> Value,
}

impl InputSchema {
    pub fn for_args<A: schemars::JsonSchema + 'static>() -> Self {
        Self {
            args: TypeId::of::<A>(),
            generate: crate::registry::types::generate_schema_cached::<A>,
        }
    }

    pub fn for_tool<T: xai_tool_runtime::Tool>() -> Self {
        Self::for_args::<T::Args>()
    }
}

/// Even a metadata-only implementation must declare its contract.
///
/// ```compile_fail,E0046
/// use xai_grok_tools::types::{tool::{ToolKind, ToolNamespace}, tool_metadata::ToolMetadata};
/// struct Incomplete;
/// impl ToolMetadata for Incomplete {
///     fn kind(&self) -> ToolKind { ToolKind::Other }
///     fn tool_namespace(&self) -> ToolNamespace { ToolNamespace::MCP }
///     fn description_template(&self) -> &str { "missing contract" }
/// }
/// ```
///
/// A pack cannot bypass metadata at either registration API.
///
/// ```compile_fail,E0277
/// use xai_grok_tools::registry::types::ToolRegistryBuilder;
/// fn pack<T: xai_tool_runtime::Tool + std::fmt::Debug + Default + 'static>(builder: &mut ToolRegistryBuilder)
/// where T::Args: Into<xai_grok_tools::types::ToolInput>,
///       T::Output: serde::de::DeserializeOwned + Into<xai_grok_tools::types::output::ToolOutput>
/// {
///     builder.register::<T>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// use xai_grok_tools::registry::types::ToolRegistryBuilder;
/// fn pack<T: xai_tool_runtime::Tool + std::fmt::Debug + Default + 'static>(builder: &mut ToolRegistryBuilder)
/// where T::Args: Into<xai_grok_tools::types::ToolInput>,
///       T::Output: serde::de::DeserializeOwned + Into<xai_grok_tools::types::output::ToolOutput>
/// {
///     builder.register_with_params::<T, ()>();
/// }
/// ```
///
/// The named declaration requires an explicit surface policy.
///
/// ```compile_fail
/// xai_grok_tools::tool_contract! {
///     input_schema: Self,
///     llm_input_schema: Versioned,
///     side_effects: Read,
///     replay_policy: Never,
///     turn_scope: Owned,
///     concurrency: ReadShared,
/// }
/// ```
///
/// Each omitted constructor argument must be a compilation error.
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(SchemaProjection::Versioned, SideEffects::Read, ReplayPolicy::Never,
///     TurnScope::Owned, Concurrency::ReadShared, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SideEffects::Read, ReplayPolicy::Never,
///     TurnScope::Owned, Concurrency::ReadShared, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SchemaProjection::Versioned, ReplayPolicy::Never,
///     TurnScope::Owned, Concurrency::ReadShared, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SchemaProjection::Versioned, SideEffects::Read,
///     TurnScope::Owned, Concurrency::ReadShared, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SchemaProjection::Versioned, SideEffects::Read,
///     ReplayPolicy::Never, Concurrency::ReadShared, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SchemaProjection::Versioned, SideEffects::Read,
///     ReplayPolicy::Never, TurnScope::Owned, SurfacePolicy::Configured);
/// ```
///
/// ```compile_fail,E0061
/// use xai_grok_tools::contract::*;
/// ContractDeclaration::new(InputSchema::for_args::<String>(), SchemaProjection::Versioned, SideEffects::Read,
///     ReplayPolicy::Never, TurnScope::Owned, Concurrency::ReadShared);
/// ```
pub struct ContractDeclaration {
    input_schema: InputSchema,
    llm_input_schema: SchemaProjection,
    side_effects: SideEffects,
    replay_policy: ReplayPolicy,
    turn_scope: TurnScope,
    concurrency: Concurrency,
    surface_policy: SurfacePolicy,
}

impl ContractDeclaration {
    pub fn new(
        input_schema: InputSchema,
        llm_input_schema: SchemaProjection,
        side_effects: SideEffects,
        replay_policy: ReplayPolicy,
        turn_scope: TurnScope,
        concurrency: Concurrency,
        surface_policy: SurfacePolicy,
    ) -> Self {
        Self {
            input_schema,
            llm_input_schema,
            side_effects,
            replay_policy,
            turn_scope,
            concurrency,
            surface_policy,
        }
    }

    pub(crate) fn bind<A: 'static>(
        mut self,
        namespace: ToolNamespace,
        registration: Registration,
    ) -> Result<ToolContract, ToolError> {
        if self.input_schema.args != TypeId::of::<A>() {
            return Err(ToolError::invalid_arguments(
                "contract schema does not match tool arguments",
            ));
        }
        let dynamic = matches!(registration, Registration::Dynamic(_));
        let builtin = match &registration {
            Registration::BuiltIn(id) => Some(*id),
            Registration::Dynamic(_) => None,
        };
        let input_schema = match registration {
            Registration::Dynamic(schema) => {
                self.llm_input_schema = SchemaProjection::Remote;
                match schema {
                    Some(schema) => schema,
                    None if self.input_schema.args == TypeId::of::<Value>() => {
                        return Err(ToolError::invalid_arguments(
                            "dynamic tool has no input schema",
                        ));
                    }
                    None => (self.input_schema.generate)(),
                }
            }
            Registration::BuiltIn(_) if self.input_schema.args == TypeId::of::<Value>() => {
                return Err(ToolError::invalid_arguments(
                    "untyped tools require a registered input schema",
                ));
            }
            Registration::BuiltIn(_) => (self.input_schema.generate)(),
        };
        if dynamic
            || namespace == ToolNamespace::MCP
            || self.surface_policy == SurfacePolicy::Dynamic
            || self.input_schema.args == TypeId::of::<Value>()
        {
            self.side_effects = SideEffects::Unknown;
            self.surface_policy = SurfacePolicy::Dynamic;
        }
        if self.side_effects != SideEffects::Read {
            self.concurrency = Concurrency::WriteExclusive;
        }
        let contract = ToolContract {
            builtin,
            declaration: self,
            input_schema,
            validator: OnceLock::new(),
            llm_input_schema: OnceLock::new(),
            inline_mcp: OnceLock::new(),
        };
        if contract.declaration.llm_input_schema == SchemaProjection::Remote {
            contract.validator()?;
        }
        Ok(contract)
    }
}

pub(crate) enum Registration {
    BuiltIn(TypeId),
    Dynamic(Option<Value>),
}

#[derive(Debug)]
struct LocalReferencesOnly;

impl jsonschema::Retrieve for LocalReferencesOnly {
    fn retrieve(
        &self,
        _uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("tool schemas must be self-contained".into())
    }
}

// These handlers only observe or stop work. Queuing them behind the
// process they control would make it impossible to terminate a writer.
fn is_process_control(id: TypeId, args: &Value) -> bool {
    use crate::implementations::grok_build::{kill_task, native_agents, task_output, workflow};
    if id == TypeId::of::<workflow::WorkflowTool>() {
        return matches!(
            args.pointer("/source/type").and_then(Value::as_str),
            Some("pause" | "stop")
        );
    }
    [
        TypeId::of::<kill_task::KillTaskTool>(),
        TypeId::of::<kill_task::KillTerminalCommandTool>(),
        TypeId::of::<native_agents::WaitAgentTool>(),
        TypeId::of::<native_agents::ListAgentsTool>(),
        TypeId::of::<task_output::TaskOutputTool>(),
        TypeId::of::<task_output::GetTerminalCommandOutputTool>(),
        TypeId::of::<task_output::WaitTasksTool>(),
        TypeId::of::<native_agents::InterruptAgentTool>(),
    ]
    .contains(&id)
}

pub struct ToolContract {
    builtin: Option<TypeId>,
    declaration: ContractDeclaration,
    input_schema: Value,
    validator: OnceLock<Result<jsonschema::Validator, String>>,
    llm_input_schema: OnceLock<ToolDefinition>,
    inline_mcp: OnceLock<ToolDefinition>,
}

impl ToolContract {
    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }

    pub fn side_effects(&self) -> SideEffects {
        self.declaration.side_effects
    }

    pub fn replay_policy(&self) -> ReplayPolicy {
        self.declaration.replay_policy
    }

    pub fn turn_scope(&self) -> TurnScope {
        self.declaration.turn_scope
    }

    pub fn concurrency(&self) -> Concurrency {
        self.declaration.concurrency
    }

    pub fn surface_policy(&self) -> SurfacePolicy {
        self.declaration.surface_policy
    }

    pub(crate) fn workspace_access(&self, args: &Value) -> Option<Concurrency> {
        let control = self.side_effects() != SideEffects::Unknown
            && self.builtin.is_some_and(|id| is_process_control(id, args));
        (!control).then(|| self.concurrency())
    }

    pub(crate) fn normalize_task_ids(&self, args: &mut Value) -> Result<(), ToolError> {
        use crate::implementations::grok_build::task_output::TaskOutputTool;
        if self.builtin != Some(TypeId::of::<TaskOutputTool>()) {
            return Ok(());
        }
        let Some(fields) = args.as_object_mut() else {
            return Ok(());
        };
        if fields.contains_key("task_ids") && fields.contains_key("task_id") {
            return Err(ToolError::invalid_arguments(
                "Provide only one of task_ids or task_id",
            ));
        }
        if let Some(ids) = fields
            .remove("task_ids")
            .or_else(|| fields.remove("task_id"))
        {
            let ids = xai_tool_types::serde_lenient::lenient_string_list_from_json(&ids)
                .ok_or_else(|| {
                    ToolError::invalid_arguments("Expected a task ID or an array of task IDs")
                })?;
            fields.insert("task_ids".into(), serde_json::json!(ids));
        }
        Ok(())
    }

    pub fn requires_prompt(&self) -> bool {
        self.side_effects() == SideEffects::Unknown
    }

    pub(crate) fn definition(
        &self,
        inline_only: bool,
        render: impl FnOnce(SchemaProjection) -> ToolDefinition,
    ) -> &ToolDefinition {
        let cell = if inline_only {
            &self.inline_mcp
        } else {
            &self.llm_input_schema
        };
        cell.get_or_init(|| render(self.declaration.llm_input_schema))
    }

    fn validator(&self) -> Result<&jsonschema::Validator, ToolError> {
        self.validator
            .get_or_init(|| {
                jsonschema::options()
                    .with_retriever(LocalReferencesOnly)
                    .with_pattern_options(
                        jsonschema::PatternOptions::regex()
                            .size_limit(256 * 1024)
                            .dfa_size_limit(2 * 1024 * 1024),
                    )
                    .build(&self.input_schema)
                    .map_err(|error| format!("invalid tool schema: {error}"))
            })
            .as_ref()
            .map_err(|error| ToolError::invalid_arguments(error.clone()))
    }

    pub(crate) fn validate(&self, arguments: &Value) -> Result<(), ToolError> {
        self.validator()?.validate(arguments).map_err(|error| {
            ToolError::invalid_arguments(format!(
                "argument at '{}' does not match the tool schema at '{}'",
                error.instance_path, error.schema_path
            ))
        })
    }
}

/// Declare all policy fields alongside a tool's metadata. The argument type follows the runtime tool.
#[macro_export]
macro_rules! tool_contract {
    (
        input_schema: $tool:ty,
        llm_input_schema: $projection:ident,
        side_effects: $effects:ident,
        replay_policy: $replay:ident,
        turn_scope: $scope:ident,
        concurrency: $concurrency:ident,
        surface_policy: $surface:ident,
    ) => {
        fn contract(&self) -> $crate::contract::ContractDeclaration {
            use $crate::contract as policy;
            policy::ContractDeclaration::new(
                policy::InputSchema::for_tool::<$tool>(),
                policy::SchemaProjection::$projection,
                policy::SideEffects::$effects,
                policy::ReplayPolicy::$replay,
                policy::TurnScope::$scope,
                policy::Concurrency::$concurrency,
                policy::SurfacePolicy::$surface,
            )
        }
    };
}
