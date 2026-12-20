//! Layer-2 stream transforms: turn raw HTTP chunk streams into [`SamplingEvent`](crate::events::SamplingEvent) streams.
//!
//! Each backend has its own transform because the raw chunk types differ.
//! Dispatch lives in [`actor::request_task`](crate::actor::request_task), which reads `SamplerConfig.api_backend`.
//! It calls the matching `SamplingClient::conversation_stream*` method and hands the raw stream to the transform here.

pub mod chat_completions;
pub mod collect;
pub mod gemini;
pub mod interactions;
pub mod messages;
pub mod responses;

/// R2 stream-invariant guards consulted by the messages transform (private
/// helper; re-expressed from xli — see the module's doc).
mod messages_invariants;

pub use chat_completions::stream_chat_completions;
pub use collect::collect_response;
pub use gemini::stream_generate_content;
pub use interactions::stream_interactions;
pub use messages::stream_messages;
pub use responses::stream_responses;
