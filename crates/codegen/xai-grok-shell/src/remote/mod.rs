//! Remote storage client for the backend.
pub mod agent;
pub(crate) mod chat_models_client;
pub(crate) mod fork_barrier;
pub mod client;
pub mod conversations_client;
pub(crate) mod model_source;
pub mod pull;
#[cfg(test)]
mod pull_smoke_test;
pub(crate) mod skills_client;
pub mod sync;
pub mod workspaces_client;
pub use agent::{
    SandboxClient, SandboxCreateEnvironmentRequest, SandboxEnvironment, SandboxEnvironmentResponse,
    SandboxEnvironmentVariable, SandboxEnvironmentWithMetadata, SandboxForkRequest,
    SandboxForkResponse, SandboxForkedSession, SandboxHibernateResponse,
    SandboxListEnvironmentsRequest, SandboxListEnvironmentsResponse,
    SandboxListPreinstalledPackagesResponse, SandboxLogsExitCodes, SandboxLogsResponse,
    SandboxMode, SandboxPreinstalledPackage, SandboxRestoreRequest, SandboxRestoreResponse,
    SandboxSecretInput, SandboxStartRequest, SandboxStartResponse, SandboxStatusResponse,
    SandboxTerminateRequest, SandboxUpdateEnvironmentRequest,
};
pub use chat_models_client::{
    ChatModelsClient, ChatModelsError, ListModesResponse, Mode, ModeAvailability,
};
pub(crate) use client::DEFAULT_CONTEXT_WINDOW;
pub use client::{
    BackendClient, BackendError, FetchModelsResult, FetchedBundle, fetch_bundle,
    fetch_subagent_bundle, share_url,
};
pub use conversations_client::{
    ConvError, ConvQuery, Conversation, ConversationsClient, ListConversationsPage,
    UpdateConversationBody,
};
pub(crate) use model_source::{ModelSource, active_model_source};
pub use pull::{PullResult, pull_session_to_local};
pub use skills_client::{
    BundledSkill, CHAT_PRODUCT_META_KEY, CHAT_PRODUCT_META_VALUE, ListBundledSkillsResponse,
    ListUserSkillsResponse, ProductSkillsCatalog, SkillsClient, SkillsError, UserSkill,
};
pub use sync::RemoteSync;
pub use workspaces_client::{ListWorkspacesPage, Workspace, WorkspacesClient, WsError, WsQuery};
pub use xai_grok_cloud_config::{SettingsFetch, fetch_settings_blocking};

#[cfg(test)]
pub(crate) fn writeback_test_auth_manager(
    auth_dir: &std::path::Path,
) -> std::sync::Arc<xai_grok_login::AuthManager> {
    let mgr = xai_grok_login::AuthManager::new(auth_dir, xai_grok_login::GrokComConfig::default());
    mgr.hot_swap(xai_grok_login::GrokAuth {
        key: uuid::Uuid::new_v4().to_string(),
        user_id: "user-1".into(),
        email: None,
        coding_data_retention_opt_out: false,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..xai_grok_login::GrokAuth::default()
    });
    std::sync::Arc::new(mgr)
}
