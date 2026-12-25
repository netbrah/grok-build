//! Auth traits shared between `xai-file-utils` (the holder) and `xai-grok-shell` (the implementer).
//! Keeps shell types out of data-collector's import graph while still letting refresh-aware token resolution drive HTTP requests.

#![deny(clippy::indexing_slicing)]

pub mod auth_provider;
pub mod bearer_fragment;
pub mod leased_routes;
#[cfg(feature = "middleware")]
pub mod retry_middleware;
pub mod visibility;

pub use auth_provider::{AuthCredentialProvider, CredentialSnapshot, StaticAuthCredentialProvider};
pub use bearer_fragment::{BEARER_SUFFIX_LEN, bearer_suffix};
pub use leased_routes::{
    CHATGPT_PLAN_ORIGIN, CHATGPT_PLAN_STRIPPED_RESPONSES_KEYS, COPILOT_INTEGRATION_ID_HEADER,
    COPILOT_INTEGRATION_ID_VALUE, COPILOT_PLAN_ORIGIN, CopilotWireBackend,
    LeasedCredentialProvider, LeasedRouteError, LeasedRouteKind, SubscriptionSharingRefusal,
    copilot_backend_for_model, strip_chatgpt_plan_responses_keys, validate_leased_destination,
};
#[cfg(feature = "middleware")]
pub use retry_middleware::{AuthRetryMiddleware, GuardMiddleware, StampedBearerSuffix, execute_with_stamp};
pub use visibility::HttpAuth;
