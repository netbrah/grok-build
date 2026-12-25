//! Cache diagnostics are computed from typed, allowlisted encoder inputs.
//! Content, descriptions, values, URLs and authentication never enter a digest.
//! Partition and registry identities are compared locally and never logged.
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use xai_grok_sampling_types::{
    ConversationItem, ConversationRequest, PrefixPurpose, ReplayAffinity, ToolExposure,
    discovery_reference_names, messages::ThinkingConfig, messages_thinking_config,
};

const CAPACITY: usize = 128;

#[derive(PartialEq, Eq)]
struct Partition {
    lineage: String,
    branch: Option<String>,
    purpose: Option<PrefixPurpose>,
    route: ReplayAffinity,
}

// Only these fixed tags and typed numeric fields ever reach the hasher.
#[derive(Default)]
struct Structure(blake3::Hasher);

impl Structure {
    fn tag(&mut self, value: u32) {
        self.0.update(&value.to_le_bytes());
    }

    fn schema(&mut self, schema: &Value) {
        self.tag(match schema.get("type").and_then(Value::as_str) {
            Some("null") => 1,
            Some("boolean") => 2,
            Some("number") => 3,
            Some("integer") => 4,
            Some("string") => 5,
            Some("array") => 6,
            Some("object") => 7,
            _ => 0,
        });
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, property) in properties {
                let required = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(key)));
                self.tag(if required { 8 } else { 9 });
                self.schema(property);
            }
        }
        if let Some(items) = schema.get("items") {
            self.tag(10);
            self.schema(items);
        }
        for (tag, keyword) in [(11, "oneOf"), (12, "allOf"), (13, "anyOf")] {
            if let Some(children) = schema.get(keyword).and_then(Value::as_array) {
                self.tag(tag);
                for child in children {
                    self.schema(child);
                }
            }
        }
        self.tag(14);
    }
}

#[derive(PartialEq, Eq)]
struct Header {
    system: blake3::Hash,
    tools: blake3::Hash,
    identities: Vec<String>,
    thinking: blake3::Hash,
    betas: BTreeSet<String>,
}

impl Header {
    fn capture(request: &ConversationRequest, route: &ReplayAffinity) -> Self {
        let mut system = Structure::default();
        system.tag(u32::from(request.cache_ttl.as_deref() == Some("1h")));
        for row in request
            .items
            .iter()
            .take_while(|row| matches!(row, ConversationItem::System(_)))
        {
            if let ConversationItem::System(s) = row {
                system.tag(if s.synthetic_reason.is_primary() {
                    1
                } else {
                    2
                });
            }
        }

        // Expand only typed discovery outputs against the pinned inventory.
        // Equivalent deferred loads collapse into one group after the static cut.
        let mut references: BTreeSet<_> = request
            .items
            .iter()
            .filter_map(ConversationItem::discovery)
            .flat_map(discovery_reference_names)
            .collect();
        let mut tools = Structure::default();
        let mut identities = Vec::new();
        let mut deferred = false;
        for tool in &request.tools {
            if tool.exposure == ToolExposure::Deferred || tool.name == "search_tool" {
                deferred = true;
                continue;
            }
            references.remove(&tool.name);
            identities.push(tool.name.clone());
            tools.tag(20);
            tools.schema(&tool.parameters);
        }
        tools.tag(request.tool_cache_breakpoint.map_or(0, |b| b as u32 + 1));
        tools.tag(u32::from(deferred));
        for tool in &request.tools {
            if references.remove(&tool.name) {
                identities.push(tool.name.clone());
                tools.tag(21);
                tools.schema(&tool.parameters);
            }
        }
        tools.tag(u32::from(!references.is_empty()));
        for tool in &request.hosted_tools {
            tools.tag(22);
            identities.push(tool.wire_name().into());
        }
        for name in request.server_tools.iter().flatten() {
            tools.tag(23);
            identities.push(name.clone());
        }
        for server in request.mcp_servers.iter().flatten() {
            tools.tag(24);
            identities.push(server.name.clone());
        }

        let mut thinking = Structure::default();
        thinking.tag(u32::from(route.thinking_enabled));
        thinking.tag(request.reasoning_effort.map_or(0, |e| e as u32 + 1));
        thinking.tag(request.ultra_wire_effort.map_or(0, |e| e as u32 + 1));
        thinking.tag(u32::from(request.thinking_replay.as_deref() == Some("off")));
        match messages_thinking_config(&route.wire_model_id, request.reasoning_effort) {
            Some(ThinkingConfig::Enabled { budget_tokens }) => {
                thinking.tag(1);
                thinking.tag(budget_tokens);
            }
            Some(ThinkingConfig::Adaptive { .. }) => thinking.tag(2),
            _ => thinking.tag(0),
        }
        Self {
            system: system.0.finalize(),
            tools: tools.0.finalize(),
            identities,
            thinking: thinking.0.finalize(),
            betas: route.replay_affecting_betas.clone(),
        }
    }
}

pub struct Sample(Partition, Header);

#[derive(Default)]
pub struct PromptCacheBreakMonitor {
    accepted: VecDeque<Sample>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    System,
    Tools,
    Thinking,
}

impl PromptCacheBreakMonitor {
    pub fn capture(request: &ConversationRequest, route: &ReplayAffinity) -> Option<Sample> {
        let lineage = request
            .prompt_cache_key
            .as_ref()
            .filter(|key| !key.is_empty())?;
        if !route.opaque_compatible(route) {
            return None;
        }
        let mut partition = route.clone();
        partition.replay_affecting_betas.clear();
        partition.thinking_enabled = false;
        Some(Sample(
            Partition {
                lineage: lineage.clone(),
                branch: request.x_grok_session_id.clone(),
                purpose: request.prefix_purpose,
                route: partition,
            },
            Header::capture(request, route),
        ))
    }

    pub fn accept(&mut self, sample: Sample) -> Vec<Region> {
        let mut changed = Vec::new();
        if let Some(i) = self.accepted.iter().position(|old| old.0 == sample.0)
            && let Some(Sample(_, old)) = self.accepted.remove(i)
        {
            let current = &sample.1;
            if old.system != current.system {
                changed.push(Region::System);
            }
            if old.tools != current.tools || old.identities != current.identities {
                changed.push(Region::Tools);
            }
            if old.thinking != current.thinking || old.betas != current.betas {
                changed.push(Region::Thinking);
            }
        }
        if self.accepted.len() == CAPACITY {
            self.accepted.pop_front();
        }
        self.accepted.push_back(sample);
        changed
    }

    pub(crate) fn completed(sample: Option<Sample>) {
        static MONITOR: OnceLock<Mutex<PromptCacheBreakMonitor>> = OnceLock::new();
        let Some(sample) = sample else {
            return;
        };
        let changed = MONITOR
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept(sample);
        if !changed.is_empty() {
            tracing::debug!(regions = ?changed, count = changed.len(), "prompt cache prefix changed");
        }
    }
}

struct Cohort {
    generation: Weak<()>,
    sample: Sample,
    ready: watch::Sender<bool>,
}

/// A leader holds this permit only through the first output of one send.
/// Dropping a failed/cancelled leader wakes all existing followers.
pub struct PromptCacheFanout(Option<Arc<Cohort>>);

tokio::task_local! { pub(crate) static FANOUT: PromptCacheFanout; }

impl PromptCacheFanout {
    fn register(
        request: &ConversationRequest,
        route: &ReplayAffinity,
    ) -> (Self, Option<watch::Receiver<bool>>) {
        static GROUPS: Mutex<Vec<Weak<Cohort>>> = Mutex::new(Vec::new());
        let Some(generation) = &request.prefix_generation else {
            return (Self(None), None);
        };
        let Some(sample) = PromptCacheBreakMonitor::capture(request, route) else {
            return (Self(None), None);
        };
        let generation = Arc::downgrade(generation);
        let mut groups = GROUPS.lock().unwrap_or_else(|e| e.into_inner());
        groups.retain(|g| g.strong_count() > 0);
        if let Some(group) = groups.iter().filter_map(Weak::upgrade).find(|g| {
            g.generation.ptr_eq(&generation) && g.sample.0 == sample.0 && g.sample.1 == sample.1
        }) {
            return (Self(None), Some(group.ready.subscribe()));
        }
        if groups.len() >= CAPACITY {
            return (Self(None), None);
        }
        let group = Arc::new(Cohort {
            generation,
            sample,
            ready: watch::channel(false).0,
        });
        groups.push(Arc::downgrade(&group));
        (Self(Some(group)), None)
    }

    pub async fn join(request: &ConversationRequest, route: &ReplayAffinity) -> Self {
        let (permit, listener) = Self::register(request, route);
        if let Some(mut listener) = listener {
            let _ = tokio::time::timeout(Duration::from_secs(5), listener.wait_for(|ready| *ready))
                .await;
        }
        permit
    }

    pub fn first_output(&self) {
        if let Some(group) = &self.0 {
            group.ready.send_replace(true);
        }
    }

    pub(crate) fn release() {
        let _ = FANOUT.try_with(Self::first_output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use xai_grok_sampling_types::{ToolCacheBreakpoint, ToolSpec, messages::McpServerDecl};

    fn fixture(text: &str) -> ConversationRequest {
        ConversationRequest {
            prefix_generation: Some(Default::default()),
            prompt_cache_key: Some("lineage".into()),
            items: vec![
                ConversationItem::system(text),
                ConversationItem::user(text),
                ConversationItem::tool_result("call", text),
            ],
            tools: vec![ToolSpec {
                name: "static".into(),
                namespace: None,
                description: Some(text.into()),
                parameters: json!({"type":"object","properties":{(text):{"type":"string","default":text,"description":text}}}),
                exposure: ToolExposure::Immediate,
            }],
            mcp_servers: Some(vec![McpServerDecl {
                name: "configured".into(),
                url: text.into(),
                authorization_token: Some(text.into()),
                tool_configuration: None,
            }]),
            ..Default::default()
        }
    }

    fn route() -> ReplayAffinity {
        crate::SamplerConfig {
            api_key: Some("fixture".into()),
            model: "test".into(),
            base_url: "https://example.invalid".into(),
            ..Default::default()
        }
        .replay_affinity(&Default::default())
    }

    #[test]
    fn cache_monitor_excludes_dynamic_canaries_and_compares_only_accepted_headers() {
        let mut monitor = PromptCacheBreakMonitor::default();
        let mut route = route();
        let capture = |req: &ConversationRequest, binding: &ReplayAffinity| {
            PromptCacheBreakMonitor::capture(req, binding).unwrap()
        };
        let first = fixture("a");
        let mut second = fixture("canary with a different length");
        assert!(monitor.accept(capture(&first, &route)).is_empty());
        assert!(monitor.accept(capture(&second, &route)).is_empty());
        second.cache_ttl = Some("1h".into());
        drop(capture(&second, &route));
        assert_eq!(monitor.accept(capture(&second, &route)), [Region::System]);
        second.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
        assert_eq!(monitor.accept(capture(&second, &route)), [Region::Tools]);
        second.tools.first_mut().unwrap().parameters = json!({"type":"array"});
        assert_eq!(monitor.accept(capture(&second, &route)), [Region::Tools]);
        route.replay_affecting_betas.insert("thinking".into());
        assert_eq!(monitor.accept(capture(&second, &route)), [Region::Thinking]);
        route.account_scope.push('2');
        assert!(monitor.accept(capture(&first, &route)).is_empty());
        for index in 0..=CAPACITY {
            second.prompt_cache_key = Some(index.to_string());
            assert!(monitor.accept(capture(&second, &route)).is_empty());
        }
        assert_eq!(monitor.accepted.len(), CAPACITY);
    }

    #[tokio::test]
    async fn cache_monitor_fanout_waits_for_output_and_releases_on_drop() {
        let route = route();
        let request = fixture("prompt");
        let leader = PromptCacheFanout::join(&request, &route).await;
        let follower = PromptCacheFanout::join(&request, &route);
        tokio::pin!(follower);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut follower)
                .await
                .is_err()
        );
        let independent = fixture("another");
        let (other, waiter) = PromptCacheFanout::register(&independent, &route);
        assert!(other.0.is_some() && waiter.is_none());
        leader.first_output();
        tokio::time::timeout(Duration::from_millis(100), follower)
            .await
            .unwrap();
        drop(leader);
        let (leader, waiter) = PromptCacheFanout::register(&request, &route);
        assert!(waiter.is_none());
        let (_, waiter) = PromptCacheFanout::register(&request, &route);
        let mut waiter = waiter.unwrap();
        drop(leader);
        assert!(waiter.changed().await.is_err());
    }
}
