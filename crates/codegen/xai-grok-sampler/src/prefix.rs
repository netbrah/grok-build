//! Capture only accepted main requests. A compact call compares the actual
//! transport bytes after projection, framing, defaults and beta negotiation.
use std::borrow::Cow;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::value::RawValue;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use xai_grok_sampling_types::{PrefixPurpose, ReplayAffinity};
use xai_grok_shell_base::provider::RouteProfile;

use super::*;

type Freshness = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// Never format these bytes. They include the actual conversation, MCP
/// declarations and tool definitions. The caller owns the TTL policy.
pub struct PrefixComparison<'a> {
    pub cached: &'a [u8],
    pub candidate: &'a [u8],
    pub cached_tools: &'a [u8],
    pub tools: &'a [u8],
    pub remaining: Duration,
    pub vertex: bool,
}

#[derive(Clone, Default)]
pub(crate) struct SessionPrefix(Arc<Mutex<Slot>>);

#[derive(Default)]
struct Slot {
    epoch: CancellationToken,
    accepted: Option<Arc<WireRequest>>,
}

impl SessionPrefix {
    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn request_token(&self, request: &ConversationRequest) -> CancellationToken {
        if matches!(
            request.prefix_purpose,
            Some(PrefixPurpose::Main | PrefixPurpose::Compact)
        ) {
            self.lock().epoch.child_token()
        } else {
            CancellationToken::new()
        }
    }

    pub(crate) fn publish_if_current(&self, token: &CancellationToken, update: impl FnOnce()) {
        let _slot = self.lock();
        if !token.is_cancelled() {
            update();
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut slot = self.lock();
        slot.epoch.cancel();
        *slot = Slot::default();
    }
}

const TRANSCRIPT_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, PartialEq, Eq)]
struct Binding {
    route: ReplayAffinity,
    lineage: String,
    conversation: Option<String>,
    watermark: u64,
    cache_ttl: Option<String>,
}

struct WireRequest {
    binding: Arc<Binding>,
    anchor: Option<MultiAgentModeAnchor>,
    endpoint: reqwest::Url,
    betas: Option<HeaderValue>,
    body: Vec<u8>,
    compressed: bool,
    sent: Instant,
}

impl WireRequest {
    fn fresh(&self) -> bool {
        TRANSCRIPT_TTL.saturating_sub(self.sent.elapsed()) > Duration::from_secs(60)
    }
}

type ComparePrefix = fn(PrefixComparison<'_>) -> bool;

#[derive(Clone, Default)]
pub(super) struct Delivery {
    check: Option<Freshness>,
    warm: Option<(u64, ComparePrefix)>,
    attempt: Attempt,
}

#[derive(Clone, Default)]
enum Attempt {
    #[default]
    Ordinary,
    Main(
        Arc<Binding>,
        Arc<Mutex<Option<WireRequest>>>,
        CancellationToken,
    ),
    Compact {
        binding: Option<Arc<Binding>>,
        spent: Arc<AtomicBool>,
    },
}

impl SamplingClient {
    pub fn with_compaction_check(mut self, check: Freshness) -> Self {
        self.delivery.check = Some(check);
        self
    }

    pub fn with_prefix_reuse(
        mut self,
        binding: u64,
        compare: fn(PrefixComparison<'_>) -> bool,
    ) -> Self {
        self.delivery.warm = Some((binding, compare));
        self
    }

    /// Cheap eligibility hint. Only the final wire comparison permits a send.
    pub fn has_compaction_prefix(&self) -> bool {
        self.provider.profile != RouteProfile::Vertex
            && self
                .betas
                .session
                .prefix
                .lock()
                .accepted
                .as_deref()
                .is_some_and(WireRequest::fresh)
    }

    pub fn requires_prefix_reuse(&self) -> bool {
        self.delivery.warm.is_some()
    }

    pub(super) fn compact_anchor(&self) -> Option<MultiAgentModeAnchor> {
        self.delivery.warm?;
        self.betas
            .session
            .prefix
            .lock()
            .accepted
            .as_ref()?
            .anchor
            .clone()
    }

    pub(super) fn is_compaction(&self) -> bool {
        matches!(self.delivery.attempt, Attempt::Compact { .. })
    }

    pub(crate) fn track_prefix(
        &mut self,
        request: &ConversationRequest,
        route: &ReplayAffinity,
        watermark: u64,
        cancel: &CancellationToken,
    ) {
        // Wires without prompt_cache_key route on the conversation ID.
        let forwarded = self.defaults.api_backend.forwards_prompt_cache_key();
        let binding = || {
            Some(Arc::new(Binding {
                route: route.clone(),
                lineage: request.prompt_cache_key.clone().filter(|s| !s.is_empty())?,
                conversation: request.x_grok_conv_id.clone().filter(|_| !forwarded),
                watermark,
                cache_ttl: request.cache_ttl.clone(),
            }))
        };
        self.delivery.attempt = match request.prefix_purpose {
            Some(PrefixPurpose::Main) if self.provider.profile != RouteProfile::Vertex => binding()
                .map(|b| Attempt::Main(b, Default::default(), cancel.clone()))
                .unwrap_or_default(),
            Some(PrefixPurpose::Compact) => {
                self.cap_compaction();
                Attempt::Compact {
                    binding: self.delivery.warm.and_then(|_| binding()),
                    spent: Default::default(),
                }
            }
            _ => Attempt::Ordinary,
        };
    }

    pub(crate) fn accept_prefix(
        &self,
        token: &CancellationToken,
        sample: Option<crate::cache_monitor::Sample>,
        anchor: Option<&MultiAgentModeAnchor>,
    ) {
        let mut cache = self.betas.session.prefix.lock();
        if token.is_cancelled() {
            return;
        }
        if let Attempt::Main(_, pending, _) = &self.delivery.attempt
            && let Some(mut main) = pending.lock().unwrap_or_else(|e| e.into_inner()).take()
            && cache
                .accepted
                .as_ref()
                .is_none_or(|old| old.sent <= main.sent)
        {
            main.anchor = anchor.cloned();
            cache.accepted = Some(Arc::new(main));
        }
        crate::cache_monitor::PromptCacheBreakMonitor::completed(sample);
    }

    pub(super) async fn before_send(&self, request: &reqwest::Request) -> Result<()> {
        const MISS: SamplingError =
            SamplingError::InvalidConfiguration("no reusable prompt prefix");
        let mut compared = None;
        let bytes = || request.body().and_then(reqwest::Body::as_bytes);
        let compressed = request
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|v| v == "zstd");
        let betas = request.headers().get("anthropic-beta");
        match &self.delivery.attempt {
            Attempt::Ordinary => {}
            Attempt::Main(binding, pending, token) => {
                if token.is_cancelled() {
                    return Err(SamplingError::InvalidConfiguration(
                        "cancelled main request",
                    ));
                }
                *pending.lock().unwrap_or_else(|e| e.into_inner()) =
                    bytes().map(|body| WireRequest {
                        binding: binding.clone(),
                        anchor: None,
                        endpoint: request.url().clone(),
                        betas: betas.cloned(),
                        body: body.to_vec(),
                        compressed,
                        sent: Instant::now(),
                    });
            }
            Attempt::Compact { binding, spent } => {
                if spent.swap(true, Ordering::AcqRel) {
                    return Err(SamplingError::InvalidConfiguration(
                        "compaction request already sent",
                    ));
                }
                if let Some((watermark, compare)) = self.delivery.warm {
                    let cache = self
                        .betas
                        .session
                        .prefix
                        .lock()
                        .accepted
                        .clone()
                        .ok_or(MISS)?;
                    if !cache.fresh()
                        || binding.as_ref() != Some(&cache.binding)
                        || watermark != cache.binding.watermark
                        || request.url() != &cache.endpoint
                        || betas != cache.betas.as_ref()
                    {
                        return Err(MISS);
                    }
                    let main = uncompressed(&cache.body, cache.compressed).ok_or(MISS)?;
                    let candidate = uncompressed(bytes().ok_or(MISS)?, compressed).ok_or(MISS)?;
                    let comparison = compare_bodies(
                        &main,
                        &candidate,
                        self.api_backend(),
                        cache.sent,
                        self.provider.profile == RouteProfile::Vertex,
                    )
                    .ok_or(MISS)?;
                    if !compare(comparison) {
                        return Err(MISS);
                    }
                    compared = Some(Arc::clone(&cache));
                }
            }
        }
        // Projection and comparison can be expensive. Recheck the owner last,
        // then reject a stopped, expired or superseded prefix across that await.
        if let Some(check) = &self.delivery.check
            && !check().await
        {
            return Err(SamplingError::InvalidConfiguration(
                "compaction is no longer current",
            ));
        }
        if let Some(main) = compared
            && self
                .betas
                .session
                .prefix
                .lock()
                .accepted
                .as_ref()
                .is_none_or(|current| !Arc::ptr_eq(&main, current) || !current.fresh())
        {
            return Err(MISS);
        }
        Ok(())
    }
}

fn uncompressed(bytes: &[u8], compressed: bool) -> Option<Cow<'_, [u8]>> {
    if compressed {
        Some(Cow::Owned(zstd::decode_all(bytes).ok()?))
    } else {
        Some(Cow::Borrowed(bytes))
    }
}

// Preserve spelling and order down to individual JSON string escapes. Only the
// request-specific attribution and the suffix after the last cached row differ.
fn compare_bodies<'a>(
    main: &'a [u8],
    candidate: &'a [u8],
    backend: ApiBackend,
    sent: Instant,
    vertex: bool,
) -> Option<PrefixComparison<'a>> {
    let history_key = match backend {
        ApiBackend::Responses | ApiBackend::Interactions => "input",
        ApiBackend::ChatCompletions | ApiBackend::Messages => "messages",
        ApiBackend::GenerateContent => "contents",
    };
    let parse = |bytes: &'a [u8]| {
        let mut fields: IndexMap<String, &'a RawValue> = serde_json::from_slice(bytes).ok()?;
        let rows = fields.shift_remove(history_key)?.get().as_bytes();
        let tools = fields
            .shift_remove("tools")
            .map_or(&[][..], |t| t.get().as_bytes());
        fields.shift_remove("metadata");
        fields.shift_remove("user");
        Some((fields, rows, tools))
    };
    let (old, rows, cached_tools) = parse(main)?;
    let (new, input, tools) = parse(candidate)?;
    if !old
        .iter()
        .map(|(k, v)| (k, v.get()))
        .eq(new.iter().map(|(k, v)| (k, v.get())))
    {
        return None;
    }
    let cached = rows.strip_suffix(b"]")?;
    if !cached.starts_with(b"[")
        || cached.len() == 1
        || !matches!(input.get(cached.len()), Some(b',' | b']'))
    {
        return None;
    }
    // The transcript marker has a five-minute TTL even when the stable
    // system block requests an hour. Use the shorter lifetime for the whole prefix.
    Some(PrefixComparison {
        cached,
        candidate: input.get(..cached.len())?,
        cached_tools,
        tools,
        remaining: TRANSCRIPT_TTL.saturating_sub(sent.elapsed()),
        vertex,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn prefix_reuse_keeps_exact_serialization_and_remaining_ttl() {
        let main = r#"{"messages":[{"content":"same","cache_control":{"type":"ephemeral"}}],"tools":[{"name":"read","defer_loading":true}],"mcp_servers":[{"name":"docs"}],"thinking":{"type":"adaptive"}}"#;
        let candidate = main.replace("}],\"tools\"", "},{\"content\":\"summarize\"}],\"tools\"");
        let sent = Instant::now();
        let matches = |body: &str| {
            compare_bodies(
                main.as_bytes(),
                body.as_bytes(),
                ApiBackend::Messages,
                sent,
                false,
            )
            .is_some_and(|p| {
                p.cached == p.candidate
                    && p.cached_tools == p.tools
                    && p.remaining > Duration::from_secs(60)
            })
        };
        assert!(matches(&candidate));
        assert!(!matches(&candidate.replace("same", r#"sa\u006de"#)));
        assert!(!matches(&candidate.replace("ephemeral", "changed")));
        assert!(!matches(&candidate.replace("docs", "other")));
        assert!(!matches(&candidate.replace("adaptive", "disabled")));
        assert!(!matches(&candidate.replace("true", "false")));
        tokio::time::advance(Duration::from_secs(239)).await;
        assert!(matches(&candidate));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!matches(&candidate));
    }
}
