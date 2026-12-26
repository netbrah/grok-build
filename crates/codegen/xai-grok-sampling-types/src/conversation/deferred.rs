//! Discovery is branch data. Only a successful result joined to its preceding
//! call is evidence. All schemas come from this attempt's permission-filtered
//! registry, including on replay of a legacy session.
use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xai_grok_session_kernel::pairing::{
    DeferredContext, DeferredProjection as Projection, DeferredToolsLoaded, project_deferred,
};

use super::{
    ConversationItem as Item, ConversationRequest, ReplayWire, SearchAdmission, ToolCall,
    ToolExposure, ToolSpec,
    messages::TOOL_SEARCH_CARRIER_NAME,
    tool_search::{DiscoveredToolKind, ToolSearchItem, ToolSearchKind},
};
use crate::{ApiBackend, ToolSearchMode};

const PREFIX: &str = "tool-search-v1 ";

/// Request-local facts for the encoder. Reference keys are the original
/// indices returned by WireHistory, never user-supplied call IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferredProjection {
    Responses,
    Messages {
        placeholder: bool,
        references: BTreeMap<usize, Vec<String>>,
    },
    Eager,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Dependency {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, tag = "event", rename_all = "snake_case")]
enum Record {
    Call {
        query: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    Result {
        tool_deps: Vec<Dependency>,
        mixed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

/// Prevent a mismatched historical pair from gaining authority after reload.
/// New calls use Client. The remaining variants classify legacy join domains.
#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(super) enum SearchSource {
    #[default]
    Client,
    Hosted,
    Reference,
    Function,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SearchRecord {
    #[serde(default)]
    source: SearchSource,
    call_id: String,
    #[serde(default)]
    instance: u64,
    success: bool,
    #[serde(flatten)]
    event: Record,
}

fn dependencies(item: &ToolSearchItem) -> Vec<Dependency> {
    if item.kind() == ToolSearchKind::ToolSearchToolResult {
        return super::discovery_reference_names(item)
            .into_iter()
            .map(|name| Dependency {
                name,
                namespace: None,
                description: None,
            })
            .collect();
    }
    let mut deps = Vec::new();
    for tool in item.tools() {
        let namespace = match tool.kind() {
            DiscoveredToolKind::Namespace => {
                let Some(name) = tool.name() else { continue };
                Some(name.to_owned())
            }
            _ => None,
        };
        for child in tool.callable_definitions() {
            if let Some(name) = child
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
            {
                deps.push(Dependency {
                    name: name.to_owned(),
                    namespace: namespace.clone(),
                    description: child
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
    }
    deps
}

fn is_call(item: &ToolSearchItem) -> bool {
    matches!(
        item.kind(),
        ToolSearchKind::Call | ToolSearchKind::ServerToolUse | ToolSearchKind::InteractionsCall
    )
}

fn completed(item: &ToolSearchItem) -> bool {
    match item.kind() {
        ToolSearchKind::ServerToolUse => item.raw().get("input").is_some_and(Value::is_object),
        ToolSearchKind::ToolSearchToolResult => item
            .raw()
            .pointer("/content/tool_references")
            .is_some_and(Value::is_array),
        ToolSearchKind::Call if item.raw().get("status").is_none() => true,
        _ => item.is_completed(),
    }
}

impl ToolSearchItem {
    fn source(&self) -> SearchSource {
        self.record_source.unwrap_or_else(|| match self.kind() {
            ToolSearchKind::Call | ToolSearchKind::Output if self.is_client_executed() => {
                SearchSource::Client
            }
            ToolSearchKind::Call | ToolSearchKind::Output if self.is_server_executed() => {
                SearchSource::Hosted
            }
            ToolSearchKind::ServerToolUse | ToolSearchKind::ToolSearchToolResult => {
                SearchSource::Reference
            }
            ToolSearchKind::InteractionsCall | ToolSearchKind::InteractionsOutput
                if self.is_client_executed() =>
            {
                SearchSource::Function
            }
            _ => SearchSource::Unknown,
        })
    }

    /// Bind both halves at acceptance. A reused provider ID is not an instance.
    pub fn with_instance(mut self, instance: u64) -> Self {
        self.instance = instance;
        self
    }

    pub fn with_search_text(mut self, text: impl Into<String>) -> Self {
        self.mixed = true;
        self.portable_text = Some(text.into());
        self
    }

    pub fn search_call(call_id: &str, query: &str, limit: Option<u64>) -> Self {
        let mut arguments = json!({"query": query});
        if let Some(limit) = limit
            && let Some(fields) = arguments.as_object_mut()
        {
            fields.insert("limit".into(), limit.into());
        }
        Self::from_wire(json!({
            "type": "tool_search_call", "call_id": call_id, "status": "completed",
            "execution": "client", "arguments": arguments,
        }))
        .expect("typed search call")
    }

    /// A legacy proof still authenticates the original block and its final
    /// carrier. Compare a decoded branch record with the exact projection
    /// of that block. Live blocks and old raw rows must match verbatim.
    pub fn matches_discovery_evidence(&self, raw: &Value) -> bool {
        if self.record_source.is_none() {
            return self.raw() == raw;
        }
        let Ok(expected) = Self::from_wire(raw.clone()) else {
            return false;
        };
        matches!((self.encode_record(), expected.encode_record()),
            (Ok(actual), Ok(original)) if actual == original)
    }

    /// The session codec excludes provider JSON, signatures and input schemas.
    pub(super) fn encode_record(&self) -> Result<String, serde_json::Error> {
        let event = if is_call(self) {
            Record::Call {
                query: self.query().unwrap_or_default().to_owned(),
                limit: self.limit(),
            }
        } else {
            Record::Result {
                tool_deps: dependencies(self),
                mixed: self.mixed,
                text: self.portable_text.clone(),
            }
        };
        let line = serde_json::to_string(&SearchRecord {
            source: self.source(),
            call_id: self.call_id().unwrap_or_default().to_owned(),
            instance: self.instance,
            success: completed(self),
            event,
        })?;
        Ok(format!("{PREFIX}{line}"))
    }

    pub(super) fn decode_record(line: &str) -> Result<Self, String> {
        let record: SearchRecord = serde_json::from_str(
            line.strip_prefix(PREFIX)
                .ok_or("unknown tool search record version")?,
        )
        .map_err(|e| e.to_string())?;
        let mut item = match record.event {
            Record::Call { query, limit } => Self::search_call(&record.call_id, &query, limit),
            Record::Result {
                tool_deps,
                mixed,
                text,
            } => {
                let tools: Vec<_> = tool_deps
                    .into_iter()
                    .map(|dep| {
                        let mut tool = json!({"type": "function", "name": dep.name});
                        if let Some(description) = dep.description
                            && let Some(fields) = tool.as_object_mut()
                        {
                            fields.insert("description".into(), description.into());
                        }
                        if let Some(namespace) = dep.namespace {
                            json!({"type":"namespace", "name":namespace, "tools":[tool]})
                        } else {
                            tool
                        }
                    })
                    .collect();
                let mut output = Self::from_wire(json!({
                    "type":"tool_search_output", "call_id":record.call_id,
                    "status":"completed", "execution":"client", "tools":tools,
                }))
                .map_err(|e| e.to_string())?;
                output.mixed = mixed;
                output.portable_text = text;
                output
            }
        };
        item.record_source = Some(record.source);
        if let Some(fields) = item.raw.as_object_mut() {
            // Keep execution provenance when reading the neutral representation.
            // The original provider blocks live only in authenticated legacy evidence.
            match record.source {
                SearchSource::Hosted | SearchSource::Reference => {
                    fields.insert("execution".into(), "server".into());
                }
                SearchSource::Unknown => {
                    fields.remove("execution");
                }
                SearchSource::Client | SearchSource::Function => {}
            }
            if !record.success {
                fields.insert("status".into(), "error".into());
            }
        }
        Ok(item.with_instance(record.instance))
    }
}

type IndexedSearch<'a> = (usize, &'a ToolSearchItem);

/// One pass in accepted result order. Reject unmatched, crossed, incomplete or
/// ambiguous halves. An error consumes the open call but grants no tools.
pub(super) fn accepted_pairs<'a>(
    items: impl IntoIterator<Item = IndexedSearch<'a>>,
) -> Vec<(IndexedSearch<'a>, IndexedSearch<'a>)> {
    let mut pending = HashMap::new();
    let mut closed = HashSet::new();
    let mut pairs = Vec::new();
    for (i, item) in items {
        let Some(id) = item.call_id() else { continue };
        let key = (id, item.instance);
        if is_call(item) {
            pending
                .entry(key)
                .and_modify(|v| *v = None)
                .or_insert(Some((i, item)));
            continue;
        }
        let Some(Some((index, call))) = pending.remove(&key) else {
            continue;
        };
        if (item.instance == 0 || closed.insert(key))
            && call.source() != SearchSource::Unknown
            && call.source() == item.source()
            && completed(call)
            && completed(item)
        {
            pairs.push(((index, call), (i, item)));
        }
    }
    pairs
}

impl ToolSpec {
    fn child_name(&self) -> &str {
        if let Some(server) = self
            .namespace
            .as_deref()
            .and_then(|ns| ns.strip_prefix("mcp__"))
            && let Some((owner, bare)) = self.name.split_once("__")
            && owner == server
        {
            return bare;
        }
        &self.name
    }

    /// Flat client wires and the search index must use the same name that
    /// the runtime will execute. Namespaced Responses keeps the split.
    pub fn deferred_name(&self) -> String {
        let ns = self.namespace.as_deref();
        super::tool_name::executed_catalog_key(ns, self.child_name())
            .unwrap_or_else(|| super::tool_name::flat_tool_name(self.child_name(), ns).to_string())
    }
}

fn as_function(tool: &ToolSpec) -> Value {
    let mut value =
        json!({"type": "function", "name":tool.child_name(), "parameters": tool.parameters});
    if let Some(description) = &tool.description
        && let Some(fields) = value.as_object_mut()
    {
        fields.insert("description".into(), description.clone().into());
    }
    if let Some(namespace) = &tool.namespace {
        json!({"type":"namespace", "name":namespace, "tools":[value]})
    } else {
        value
    }
}

fn search_spec() -> ToolSpec {
    ToolSpec {
        name: TOOL_SEARCH_CARRIER_NAME.to_owned(),
        description: Some("Search for available tools by keyword or select:<tool_name>.".into()),
        parameters: json!({
            "type":"object",
            "properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":0}},
            "required":["query"], "additionalProperties":false
        }),
        exposure: ToolExposure::Immediate,
        namespace: None,
    }
}

fn lookup<'a>(registry: &'a [ToolSpec], dep: &Dependency) -> Option<&'a ToolSpec> {
    let mut candidates = registry
        .iter()
        .filter(|spec| spec.child_name() == dep.name && spec.namespace == dep.namespace);
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn portable_text(item: &ToolSearchItem, tools: &[&ToolSpec]) -> String {
    let mut lines = Vec::new();
    if let Some(note) = &item.portable_text {
        lines.push(note.clone());
    }
    for tool in tools {
        let description = tool.description.as_deref().unwrap_or_default();
        lines.push(
            format!("{} {description}", tool.deferred_name())
                .trim_end()
                .to_owned(),
        );
    }
    if lines.is_empty() {
        "No matching tools.".into()
    } else {
        lines.join("\n")
    }
}

fn first_turn(items: &[Item]) -> bool {
    !items.iter().any(|item| matches!(item,
        Item::Assistant(_) | Item::Discovery { .. } | Item::ToolResult(_) | Item::BackendToolCall(_)
    )) && items.iter().filter(|item| matches!(item, Item::User(u) if u.synthetic_reason == super::SyntheticReason::Human)).count() <= 1
}

impl ConversationRequest {
    pub(super) fn fallback_projection(&self, backend: &ApiBackend) -> Option<Self> {
        if self.deferred_projection.is_some()
            || (self.tool_search == ToolSearchMode::Off
                && !self.tools.iter().any(|tool| {
                    tool.exposure == ToolExposure::Deferred || tool.name == TOOL_SEARCH_CARRIER_NAME
                })
                && !self.items.iter().any(|item| item.discovery().is_some()))
        {
            return None;
        }
        let mut request = self.clone();
        request.project_deferred_tools(backend, false, false, false);
        Some(request)
    }

    /// Bind typed index hits back to the pinned definitions before applying
    /// the wire byte cap. A flat name collision is never resolved by order.
    pub fn deferred_answer<'a>(
        &self,
        call: &ToolSearchItem,
        names: impl IntoIterator<Item = &'a str>,
    ) -> ToolSearchItem {
        let tools = names
            .into_iter()
            .take(8)
            .filter_map(|name| {
                let mut matches = self.tools.iter().filter(|spec| {
                    spec.exposure == ToolExposure::Deferred && spec.deferred_name() == name
                });
                let tool = matches.next()?;
                matches.next().is_none().then(|| as_function(tool))
            })
            .collect();
        ToolSearchItem::client_answer(call.call_id().unwrap_or_default(), tools)
            .with_instance(call.search_instance())
    }

    /// Resolve only names still eligible on this branch of this request.
    pub fn visible_deferred_tools(&self) -> IndexSet<String> {
        let mut visible = IndexSet::new();
        for seed in &self.deferred_seeds {
            if self.tools.iter().any(|tool| {
                tool.exposure == ToolExposure::Deferred
                    && tool.name == seed.name
                    && tool.namespace == seed.namespace
            }) {
                visible.insert(seed.deferred_name());
            }
        }
        for (_, (_, output)) in accepted_pairs(super::tool_search::discovery_items(&self.items)) {
            for dep in dependencies(output) {
                if let Some(tool) = lookup(&self.tools, &dep)
                    && tool.exposure == ToolExposure::Deferred
                {
                    visible.insert(tool.deferred_name());
                }
            }
        }
        visible
    }

    /// Only projected Tier 1 requests use the minimal client declaration.
    /// Older hosted transports retain their own declaration dialect.
    pub fn responses_tool_entries(&self) -> Vec<Value> {
        if self.deferred_projection == Some(DeferredProjection::Responses) {
            return super::responses::extra_tool_entries_with_declaration(
                &self.hosted_tools,
                Some(json!({"type":"tool_search","execution":"client"})),
            );
        }
        super::responses::extra_tool_entries_for_route(
            &self.hosted_tools,
            self.search_admission,
            self.tool_search,
            &self.tools,
        )
    }

    pub fn deferred_seed_entries(&self) -> Vec<Value> {
        self.deferred_seeds.iter().map(as_function).collect()
    }

    /// Called on a send-owned copy. Tier 1 eligibility is decided from the
    /// authenticated deployment and version. Tier 2 receives the actual beta
    /// attempt after session demotions. No discovery state survives this copy.
    pub fn project_deferred_tools(
        &mut self,
        backend: &ApiBackend,
        tier1: bool,
        tier2: bool,
        lite: bool,
    ) {
        if self.deferred_projection.is_some() {
            return;
        }
        // Preserve explicit legacy hosted-search deployments. They own their
        // declarations and are distinct from client-side search.
        if self.tool_search == ToolSearchMode::Server {
            return;
        }
        let discovery = super::tool_search::discovery_items(&self.items);
        let mut counts = HashMap::new();
        for spec in &self.tools {
            *counts.entry(spec.deferred_name()).or_insert(0usize) += 1;
        }
        let registry: Vec<_> = self
            .tools
            .iter()
            .filter(|spec| {
                spec.exposure == ToolExposure::Deferred
                    && counts.get(&spec.deferred_name()) == Some(&1)
            })
            .cloned()
            .collect();
        let names: Vec<_> = registry.iter().map(ToolSpec::deferred_name).collect();
        let pairs = accepted_pairs(discovery.iter().copied());
        let mut by_pair = Vec::new();
        let mut events = Vec::new();
        let mut discovered = HashSet::new();
        for ((call_index, call), (result_index, result)) in pairs {
            let mut seen = HashSet::new();
            let tools: Vec<_> = dependencies(result)
                .iter()
                .filter_map(|dep| lookup(&registry, dep))
                .filter(|tool| seen.insert(tool.deferred_name()))
                .collect();
            let retained = tools
                .iter()
                .map(|tool| tool.deferred_name())
                .collect::<Vec<_>>();
            discovered.extend(retained.iter().cloned());
            events.push(DeferredToolsLoaded { names: retained });
            by_pair.push((call_index, call, result_index, result, tools));
        }

        let mut seeds = IndexSet::new();
        for seed in std::mem::take(&mut self.deferred_seeds) {
            if !discovered.contains(&seed.deferred_name())
                && let Some(tool) = registry
                    .iter()
                    .find(|tool| tool.name == seed.name && tool.namespace == seed.namespace)
                && seeds.insert(tool.deferred_name())
            {
                self.deferred_seeds.push(tool.clone());
            }
        }
        events.insert(
            0,
            DeferredToolsLoaded {
                names: seeds.iter().cloned().collect(),
            },
        );
        let loaded = DeferredToolsLoaded::fold(&events);
        let context = if first_turn(&self.items) {
            DeferredContext::FirstTurn
        } else {
            DeferredContext::Continuing
        };
        let client = !registry.is_empty() && self.tool_search == ToolSearchMode::Client;
        let wire = match backend {
            ApiBackend::Responses if client && tier1 && (lite || seeds.is_empty()) => {
                ReplayWire::Responses
            }
            ApiBackend::Messages if client && tier2 => ReplayWire::Messages,
            _ => ReplayWire::Chat,
        };
        let mut refs = BTreeMap::new();
        let mut changes = BTreeMap::new();
        let mut used_ids: HashSet<String> = self
            .items
            .iter()
            .filter_map(|row| match row {
                Item::Assistant(a) => Some(&a.tool_calls),
                _ => None,
            })
            .flatten()
            .map(|call| call.id.to_string())
            .collect();
        for (call_index, call, result_index, result, tools) in by_pair {
            let Some(original) = call.call_id() else {
                continue;
            };
            // Hosted handles cannot be used for a client result. A reused
            // call ID receives one stable alias for this pair.
            let mut id = original.to_owned();
            if id.starts_with("srvtoolu_") || !used_ids.insert(id.clone()) {
                id = format!("call_search_{call_index}");
                while !used_ids.insert(id.clone()) {
                    id.push('_');
                }
            }
            let id = id.as_str();
            let query = call.query().unwrap_or_default();
            if wire == ReplayWire::Responses {
                let replay =
                    ToolSearchItem::search_call(id, query, call.query().and_then(|_| call.limit()));
                let answer = ToolSearchItem::client_answer(
                    id,
                    tools.iter().map(|t| as_function(t)).collect(),
                );
                changes.insert(call_index, Item::Discovery { item: replay });
                changes.insert(result_index, Item::Discovery { item: answer });
            } else {
                let args = if wire == ReplayWire::Messages {
                    if !result.mixed && !tools.is_empty() {
                        refs.insert(
                            result_index,
                            tools.iter().map(|t| t.deferred_name()).collect(),
                        );
                    }
                    json!({"query":query, "max_results":call.limit().unwrap_or(5)})
                } else if let Some(limit) = call.limit() {
                    json!({"query":query, "limit":limit})
                } else {
                    json!({"query":query})
                };
                changes.insert(
                    call_index,
                    Item::assistant_tool_calls(vec![ToolCall {
                        id: id.into(),
                        namespace: None,
                        name: TOOL_SEARCH_CARRIER_NAME.to_owned(),
                        arguments: args.to_string().into(),
                    }]),
                );
                changes.insert(
                    result_index,
                    Item::tool_result(id, portable_text(result, &tools)),
                );
            }
        }
        for (index, item) in discovery {
            changes
                .entry(index)
                .or_insert_with(|| Item::assistant(item.text_summary()));
        }
        if wire == ReplayWire::Chat && !changes.is_empty() {
            let mut projected = Vec::with_capacity(self.items.len());
            for (index, row) in std::mem::take(&mut self.items).into_iter().enumerate() {
                let Some(mut replacement) = changes.remove(&index) else {
                    projected.push(row);
                    continue;
                };
                if let Item::Assistant(search) = &mut replacement
                    && !search.tool_calls.is_empty()
                    && let Some(Item::Assistant(sibling)) = projected.last_mut()
                    && (!sibling.tool_calls.is_empty() || sibling.content.is_empty())
                {
                    sibling.tool_calls.append(&mut search.tool_calls);
                } else {
                    projected.push(replacement);
                }
            }
            self.items = projected;
        } else {
            for (index, replacement) in changes {
                if let Some(item) = self.items.get_mut(index) {
                    *item = replacement;
                }
            }
        }

        self.tools
            .retain(|tool| tool.exposure == ToolExposure::Immediate);
        let search_admission = SearchAdmission::for_row(!registry.is_empty(), &registry);
        self.search_admission = Some(search_admission);
        let shape = project_deferred(wire, &names, &loaded, context);
        let (schemas, projection) = match shape {
            Projection::ClientSearch { .. } => (Vec::new(), DeferredProjection::Responses),
            Projection::Messages {
                placeholder,
                schemas,
            } => (
                schemas,
                DeferredProjection::Messages {
                    placeholder,
                    references: refs,
                },
            ),
            Projection::Eager { schemas, .. } => {
                self.tool_search = ToolSearchMode::Off;
                self.search_admission = None;
                (schemas, DeferredProjection::Eager)
            }
        };
        if registry.is_empty() || wire == ReplayWire::Responses {
            self.tools.retain(|t| t.name != TOOL_SEARCH_CARRIER_NAME);
        } else if !self
            .tools
            .iter()
            .any(|t| t.name == TOOL_SEARCH_CARRIER_NAME)
        {
            self.tools.push(search_spec());
        }
        for name in schemas {
            if let Some((_, tool)) = names.iter().zip(&registry).find(|(key, _)| **key == name) {
                let mut tool = tool.clone();
                tool.name = name;
                tool.namespace = None;
                if wire != ReplayWire::Messages {
                    tool.exposure = ToolExposure::Immediate;
                }
                self.tools.push(tool);
            }
        }
        if wire != ReplayWire::Responses {
            self.deferred_seeds.clear();
        }
        self.deferred_projection = Some(projection);
        self.invalidate_encoded();
    }
}
impl ConversationRequest {
    /// The local guard runs before the sampler chooses a route. Normalize
    /// historical discovery on a guard-only copy, retaining ordinary calls.
    pub fn deferred_guard_view(&self) -> std::borrow::Cow<'_, Self> {
        if self.tool_search == ToolSearchMode::Server
            || !self.items.iter().any(|row| row.discovery().is_some())
        {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut copy = self.clone();
        copy.project_deferred_tools(&ApiBackend::ChatCompletions, false, false, false);
        std::borrow::Cow::Owned(copy)
    }

    /// Normalize ordinary and native discovery before the actor accepts a
    /// response. Only the local executor can author a client result. A stale
    /// or ambiguous response cannot promote tools by echoing a payload.
    pub fn normalize_client_search_calls(&self, items: &mut Vec<Item>, start: usize) {
        if self.tool_search == ToolSearchMode::Server {
            return;
        }
        let enabled = self
            .tools
            .iter()
            .any(|tool| tool.exposure == ToolExposure::Deferred);
        let mut searches = Vec::new();
        for item in items.iter_mut() {
            if let Item::Assistant(assistant) = item {
                let mut ordinal = 0;
                let mut kept = Vec::new();
                assistant.tool_calls.retain(|call| {
                    let prior = ordinal;
                    ordinal += 1;
                    if call
                        .namespace
                        .as_deref()
                        .is_some_and(|ns| !ns.is_empty() && ns != "functions")
                        || call.name != TOOL_SEARCH_CARRIER_NAME
                    {
                        kept.push(prior);
                        return true;
                    }
                    let args = serde_json::from_str::<Value>(&call.arguments).unwrap_or_default();
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let limit = args
                        .get("limit")
                        .or_else(|| args.get("max_results"))
                        .and_then(Value::as_u64)
                        .unwrap_or(5);
                    searches.push(Item::Discovery {
                        item: ToolSearchItem::search_call(&call.id, query, Some(limit)),
                    });
                    false
                });
                if ordinal != kept.len()
                    && let Some(meta) = &mut assistant.replay
                {
                    let mut ids = std::mem::take(&mut meta.item_ids);
                    let mut calls = std::mem::take(&mut meta.calls);
                    let custom = std::mem::take(&mut meta.custom_calls);
                    let composite = std::mem::take(&mut meta.composite_calls);
                    for (new, old) in kept.into_iter().enumerate() {
                        if let Some(id) = ids.remove(&old) {
                            meta.item_ids.insert(new, id);
                        }
                        if let Some(call) = calls.remove(&old) {
                            meta.calls.insert(new, call);
                        }
                        if custom.contains(&old) {
                            meta.custom_calls.insert(new);
                        }
                        if composite.contains(&old) {
                            meta.composite_calls.insert(new);
                        }
                    }
                }
            }
        }
        items.extend(searches);
        let mut counts = HashMap::new();
        for row in items.iter() {
            match row {
                Item::Assistant(a) => {
                    for call in &a.tool_calls {
                        *counts.entry(call.id.to_string()).or_insert(0usize) += 1;
                    }
                }
                Item::Discovery { item } if item.is_client_call() => {
                    if let Some(id) = item.call_id() {
                        *counts.entry(id.to_owned()).or_insert(0usize) += 1;
                    }
                }
                _ => {}
            }
        }
        for (offset, row) in items.iter_mut().enumerate() {
            if let Item::Discovery { item } = row {
                if item.is_client_output() {
                    *row = Item::assistant("[Ignored provider-authored client search result]");
                } else if item.is_client_call() {
                    if !enabled
                        || !completed(item)
                        || item.call_id().is_none_or(|id| counts.get(id) != Some(&1))
                    {
                        *row = Item::assistant("[Unaccepted tool search]");
                    } else {
                        item.instance = (start + offset + 1) as u64;
                        item.record_source = Some(SearchSource::Client);
                    }
                } else {
                    *row = Item::assistant("[Ignored unexpected server tool search]");
                }
            }
        }
    }
}

impl ToolSearchItem {
    pub fn search_instance(&self) -> u64 {
        self.instance
    }
}
#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{AnthropicBeta, ToolCacheBreakpoint};

    fn spec(name: &str, exposure: ToolExposure) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            namespace: None,
            exposure,
            description: Some(format!("live {name}")),
            parameters: json!({"type":"object","properties":{"live":{"type":"string"}}}),
        }
    }

    fn request() -> ConversationRequest {
        ConversationRequest {
            model: Some("fixture".into()),
            tool_search: ToolSearchMode::Client,
            tools: vec![
                spec("static", ToolExposure::Immediate),
                spec("b", ToolExposure::Deferred),
                spec("a", ToolExposure::Deferred),
                spec("unused", ToolExposure::Deferred),
            ],
            items: vec![Item::user("find tools")],
            tool_cache_breakpoint: Some(ToolCacheBreakpoint::Last),
            ..Default::default()
        }
    }

    fn pair(id: &str, names: &[&str]) -> [Item; 2] {
        let tools = names
            .iter()
            .map(|name| {
                json!({
                    "type": "function", "name":name,
                    "description":"portable\ntext",
                    "parameters":{"type":"object","properties":{"stale_schema":{}}},
                })
            })
            .collect();
        [
            Item::Discovery {
                item: ToolSearchItem::search_call(id, "quoted \"a\"\nwith newline", None),
            },
            Item::Discovery {
                item: ToolSearchItem::client_answer(id, tools),
            },
        ]
    }

    fn msgs(request: &ConversationRequest, enabled: bool) -> Value {
        let token = AnthropicBeta::MidConversationToolChanges;
        let demoted = if enabled { vec![] } else { vec![token] };
        let body = super::super::build_messages_request_for_route(
            request,
            &demoted,
            &[token],
            Default::default(),
        );
        serde_json::to_value(body).unwrap()
    }

    fn names(tools: &Value) -> Vec<&str> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn legacy_evidence_checks_the_record_without_recreating_provider_bytes() {
        use crate::conversation::has_non_raw_messages_discovery;
        let mut rows = Vec::new();
        for raw in [
            json!({"type":"server_tool_use","id":"srvtoolu_1","name":"tool_search_tool_bm25",
                "input":{"query":"weather"}}),
            json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_1",
                "content":{"type":"tool_search_tool_search_result","tool_references":[
                    {"type":"tool_reference","tool_name":"weather__forecast"}]}}),
        ] {
            let live = ToolSearchItem::from_wire(raw.clone()).unwrap();
            let row = ToolSearchItem::decode_record(&live.encode_record().unwrap()).unwrap();
            assert!(live.matches_discovery_evidence(&raw));
            assert!(row.matches_discovery_evidence(&raw));
            let mut wrong = raw.clone();
            if wrong["type"] == "server_tool_use" {
                wrong["input"]["query"] = "changed".into();
            } else {
                wrong["content"]["tool_references"][0]["tool_name"] = "other".into();
            }
            assert!(!live.matches_discovery_evidence(&wrong));
            assert!(!row.matches_discovery_evidence(&wrong));
            assert!(row.is_server_executed());
            assert!(!row.is_client_executed());
            assert_eq!(row.encode_record().unwrap(), live.encode_record().unwrap());
            rows.push(Item::Discovery { item: row });
        }
        assert!(!has_non_raw_messages_discovery(&rows));
        assert!(has_non_raw_messages_discovery(&rows[..1]));
        assert!(has_non_raw_messages_discovery(&rows[1..]));
        rows.push(rows[1].clone());
        assert!(has_non_raw_messages_discovery(&rows));
    }

    #[test]
    fn neutral_record_roundtrip_preserves_only_accepted_dependencies() {
        let mut req = request();
        let [call, output] = pair("search-id", &["a", "b"]);
        req.items.extend([call.clone(), output.clone()]);
        let bytes = serde_json::to_string(&req.items).unwrap();
        for forbidden in [
            "stale_schema",
            "tool_search_output",
            "tool_search_call",
            "parameters",
        ] {
            assert!(!bytes.contains(forbidden), "{bytes}");
        }
        req.items = serde_json::from_str(&bytes).unwrap();
        assert_eq!(serde_json::to_string(&req.items).unwrap(), bytes);
        assert_eq!(
            req.visible_deferred_tools().into_iter().collect::<Vec<_>>(),
            ["a", "b"]
        );
        req.tools.retain(|t| t.name != "b");
        assert_eq!(
            req.visible_deferred_tools().into_iter().collect::<Vec<_>>(),
            ["a"]
        );
        req.items.truncate(2);
        assert!(
            req.visible_deferred_tools().is_empty(),
            "rewind revokes a load"
        );
        for invalid in [
            vec![output.clone()],
            vec![output.clone(), call.clone()],
            vec![call.clone(), call.clone(), output.clone()],
            vec![Item::user(&bytes)],
        ] {
            req.items = invalid;
            assert!(req.visible_deferred_tools().is_empty());
        }
        let mut failed = output.clone();
        if let Item::Discovery { item } = &mut failed {
            item.raw["status"] = "error".into();
        }
        req.items = vec![call, failed, output];
        assert!(
            req.visible_deferred_tools().is_empty(),
            "failed calls cannot be answered twice"
        );
    }

    #[test]
    fn responses_deferred_surface_is_byte_stable_with_per_pair_definitions() {
        let mut req = request();
        let mut initial = req.clone();
        initial.project_deferred_tools(&ApiBackend::Responses, true, false, false);
        req.items.extend(pair("a1", &["a"]));
        req.items.extend(pair("b1", &["b", "removed"]));
        if let Item::Discovery { item } = &mut req.items[1] {
            item.raw["arguments"] = "malformed".into();
        }
        req.project_deferred_tools(&ApiBackend::Responses, true, false, false);
        assert_eq!(
            serde_json::to_vec(&initial.tools).unwrap(),
            serde_json::to_vec(&req.tools).unwrap()
        );
        assert_eq!(req.tools.len(), 1);
        assert_eq!(
            req.responses_tool_entries(),
            vec![json!({"type":"tool_search","execution":"client"})]
        );
        let replay: Vec<_> = req
            .items
            .iter()
            .filter_map(Item::discovery)
            .map(ToolSearchItem::responses_replay_value)
            .collect();
        assert_eq!(replay[0]["arguments"], json!({"query":""}));
        assert_eq!(names(&replay[1]["tools"]), ["a"]);
        assert_eq!(names(&replay[3]["tools"]), ["b"]);
        assert!(replay[3]["tools"][0]["parameters"]["properties"]["live"].is_object());
        assert!(req.deferred_seed_entries().is_empty());
    }

    #[test]
    fn only_lite_seeds_unrepresented_loads() {
        let mut req = request();
        req.deferred_seeds = req.tools[1..3].to_vec();
        req.items.extend(pair("a1", &["a"]));
        let mut standard = req.clone();
        req.project_deferred_tools(&ApiBackend::Responses, true, false, true);
        assert_eq!(names(&Value::Array(req.deferred_seed_entries())), ["b"]);
        standard.project_deferred_tools(&ApiBackend::Responses, true, false, false);
        assert!(standard.deferred_seed_entries().is_empty());
        assert_eq!(
            standard
                .tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["static", "search_tool", "b", "a"]
        );
    }

    #[test]
    fn messages_first_turn_placeholder_and_last_static_cache_boundary() {
        let mut req = request();
        let first = msgs(&req, true);
        assert_eq!(
            names(&first["tools"]),
            ["static", "search_tool", "DeferredToolPlaceholder"]
        );
        let placeholder = &first["tools"][2];
        assert_eq!(placeholder["defer_loading"], true);
        assert!(placeholder.get("eager_input_streaming").is_none());
        assert!(placeholder.get("cache_control").is_none());
        assert!(first["tools"][1]["cache_control"].is_object());
        req.items.extend(pair("empty", &[]));
        let next = msgs(&req, true);
        assert_eq!(names(&next["tools"]), ["static", "search_tool"]);
        req.items.extend(pair("call-2", &["a", "b"]));
        let loaded = msgs(&req, true);
        assert_eq!(names(&loaded["tools"]), ["static", "search_tool", "b", "a"]);
        assert_eq!(loaded["tools"][1], first["tools"][1]);
        assert!(loaded["tools"][3].get("cache_control").is_none());
        let text = loaded.to_string();
        assert!(text.contains("tool_reference"), "{text}");
        assert!(!text.contains("stale_schema"));
        assert!(!text.contains("tool_search_tool_bm25"));
        let demoted = msgs(&req, false);
        assert_eq!(
            names(&demoted["tools"]),
            ["static", "search_tool", "a", "b"]
        );
        assert!(!demoted.to_string().contains("tool_reference"));
        assert!(!demoted.to_string().contains("defer_loading"));
    }

    #[test]
    fn messages_mixed_load_uses_text_and_zero_registry_never_claims_search() {
        let mut req = request();
        let [call, result] = pair("mixed", &["a"]);
        let Item::Discovery { item } = result else {
            unreachable!()
        };
        req.items.extend([
            call,
            Item::Discovery {
                item: item.with_search_text("additional notes"),
            },
        ]);
        let mixed = msgs(&req, true);
        assert!(mixed.to_string().contains("additional notes"));
        assert!(!mixed.to_string().contains("tool_reference"));
        req.tools.truncate(1);
        assert_eq!(names(&msgs(&req, true)["tools"]), ["static"]);
        req.tools.clear();
        assert!(msgs(&req, true).get("tools").is_none());
    }

    #[test]
    fn all_fallbacks_use_first_load_order_and_portable_calls() {
        let mut req = request();
        req.items.extend(pair("first", &["a"]));
        req.items.extend(pair("second", &["b", "a"]));
        for wire in [
            ApiBackend::ChatCompletions,
            ApiBackend::Interactions,
            ApiBackend::GenerateContent,
            ApiBackend::Messages,
            ApiBackend::Responses,
        ] {
            let mut copy = req.clone();
            copy.project_deferred_tools(&wire, false, false, false);
            assert_eq!(
                copy.tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                ["static", "search_tool", "a", "b"]
            );
            assert!(copy.items.iter().all(|row| row.discovery().is_none()));
            assert!(matches!(&copy.items[2],Item::ToolResult(t) if t.content.contains("live a")));
        }
    }

    #[test]
    fn large_registry_does_not_enter_the_static_prefix() {
        let mut req = request();
        req.tools
            .extend((0..300).map(|index| spec(&format!("tool_{index}"), ToolExposure::Deferred)));
        let cold = msgs(&req, true);
        req.items.extend(pair("select", &["tool_287"]));
        let hot = msgs(&req, true);
        assert_eq!(hot["tools"][0], cold["tools"][0]);
        assert_eq!(hot["tools"][1], cold["tools"][1]);
        assert_eq!(names(&hot["tools"]), ["static", "search_tool", "tool_287"]);
    }

    #[test]
    fn empty_and_static_only_surfaces_never_admit_search_on_any_wire() {
        for count in [0, 1] {
            for backend in [
                ApiBackend::ChatCompletions,
                ApiBackend::Responses,
                ApiBackend::Messages,
                ApiBackend::GenerateContent,
                ApiBackend::Interactions,
            ] {
                let mut req = request();
                req.tools.truncate(count);
                req.search_admission = Some(SearchAdmission {
                    supports_search_tool: true,
                    has_searchable_tools: true,
                });
                req.tools.push(search_spec());
                req.project_deferred_tools(&backend, true, true, true);
                assert_eq!(req.tools.len(), count);
                assert_eq!(req.deferred_projection, Some(DeferredProjection::Eager));
                assert!(req.responses_tool_entries().is_empty());
                assert!(req.deferred_seeds.is_empty());
            }
        }
    }

    #[test]
    fn messages_off_does_not_retain_a_search_bridge_without_a_registry() {
        let mut req = request();
        req.tool_search = ToolSearchMode::Off;
        req.tools.truncate(1);
        req.tools.push(search_spec());
        req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
        for beta in [true, false] {
            let body = msgs(&req, beta);
            assert_eq!(names(&body["tools"]), ["static"]);
        }
    }

    #[test]
    fn namespace_is_part_of_every_load_and_cannot_migrate_to_its_sibling() {
        let mut req = request();
        req.tools.truncate(1);
        for ns in ["one", "two"] {
            let mut tool = spec("lookup", ToolExposure::Deferred);
            tool.namespace = Some(ns.into());
            tool.description = Some(format!("from {ns}"));
            req.tools.push(tool);
        }
        let call = ToolSearchItem::search_call("id", "lookup", Some(2)).with_instance(9);
        let result = req.deferred_answer(&call, ["two__lookup", "one__lookup"]);
        req.items.extend([
            Item::Discovery { item: call },
            Item::Discovery { item: result },
        ]);
        req.items = serde_json::from_slice(&serde_json::to_vec(&req.items).unwrap()).unwrap();
        assert_eq!(
            req.visible_deferred_tools().into_iter().collect::<Vec<_>>(),
            ["two__lookup", "one__lookup"]
        );
        let mut tier1 = req.clone();
        tier1.project_deferred_tools(&ApiBackend::Responses, true, false, false);
        let tools = &tier1.items[2].discovery().unwrap().raw()["tools"];
        assert_eq!(tools[0]["name"], "two");
        assert_eq!(tools[0]["tools"][0]["name"], "lookup");
        assert_eq!(tools[1]["name"], "one");
        let messages = msgs(&req, true);
        assert_eq!(
            names(&messages["tools"]),
            ["static", "search_tool", "one__lookup", "two__lookup"]
        );
        let demoted = msgs(&req, false);
        assert_eq!(
            names(&demoted["tools"]),
            ["static", "search_tool", "two__lookup", "one__lookup"]
        );
        req.tools
            .retain(|tool| tool.namespace.as_deref() != Some("two"));
        let removed = msgs(&req, true);
        assert_eq!(
            names(&removed["tools"]),
            ["static", "search_tool", "one__lookup"]
        );
        assert!(!removed.to_string().contains("two__lookup"));
    }

    #[test]
    fn compacted_and_rewound_branches_derive_only_reachable_loads() {
        let mut req = request();
        req.items.extend(pair("before-cut", &["a"]));
        let before = req.items.clone();
        req.items.extend(pair("after-cut", &["b"]));
        assert_eq!(req.visible_deferred_tools().len(), 2);
        let summary = Item::assistant(crate::codex_cross_provider_fallback(&before, 4096));
        req.items.splice(..before.len(), [summary]);
        assert_eq!(
            req.visible_deferred_tools().into_iter().collect::<Vec<_>>(),
            ["b"]
        );
        let mut compacted = req.clone();
        compacted.items.truncate(1);
        assert!(compacted.visible_deferred_tools().is_empty());
        assert_eq!(
            names(&msgs(&compacted, true)["tools"]),
            ["static", "search_tool"]
        );
        req.items = before;
        assert_eq!(
            req.visible_deferred_tools().into_iter().collect::<Vec<_>>(),
            ["a"]
        );
    }

    #[test]
    fn mismatched_legacy_join_domain_or_instance_stays_inert_after_reload() {
        let [call, output] = pair("shared", &["a"]);
        let mut hosted = output.clone();
        let Item::Discovery { item } = &mut hosted else {
            unreachable!()
        };
        item.raw["execution"] = json!("server");
        let mut stale = output;
        let Item::Discovery { item } = &mut stale else {
            unreachable!()
        };
        item.instance = 7;
        for result in [hosted, stale] {
            let mut req = request();
            req.items.extend([call.clone(), result]);
            assert!(req.visible_deferred_tools().is_empty());
            req.items = serde_json::from_slice(&serde_json::to_vec(&req.items).unwrap()).unwrap();
            assert!(req.visible_deferred_tools().is_empty());
            req.project_deferred_tools(&ApiBackend::Responses, true, false, false);
            assert!(req.items.iter().all(|row| row.discovery().is_none()));
        }
    }

    #[test]
    fn ordinary_search_is_normalized_once_and_preserves_adjacent_call_metadata() {
        let make_call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            namespace: None,
            arguments: r#"{"query":"lookup","limit":1}"#.into(),
        };
        let req = request();
        let mut items = vec![Item::assistant_tool_calls(vec![
            make_call("search", "search_tool"),
            make_call("edit", "apply_patch"),
        ])];
        let Item::Assistant(assistant) = &mut items[0] else {
            unreachable!()
        };
        let meta = assistant.replay.get_or_insert_with(Default::default);
        meta.custom_calls.insert(1);
        meta.item_ids.insert(1, "item_edit".into());
        req.normalize_client_search_calls(&mut items, 42);
        let Item::Assistant(assistant) = &items[0] else {
            unreachable!()
        };
        let meta = assistant.replay.as_ref().unwrap();
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(meta.item_ids.get(&0).unwrap(), "item_edit");
        assert!(meta.custom_calls.contains(&0));
        let search = items[1].discovery().unwrap();
        assert_eq!(search.query(), Some("lookup"));
        assert_eq!(search.limit(), Some(1));
        assert_eq!(search.search_instance(), 44);
        let mut duplicate = vec![Item::assistant_tool_calls(vec![
            make_call("same", "search_tool"),
            make_call("same", "search_tool"),
        ])];
        req.normalize_client_search_calls(&mut duplicate, 0);
        assert!(duplicate.iter().all(|row| row.discovery().is_none()));
    }

    #[test]
    fn provider_search_pairs_are_inert_on_client_and_off_routes_after_reload() {
        let mut hosted = pair("hosted", &["b"]);
        for row in &mut hosted {
            let Item::Discovery { item } = row else {
                unreachable!()
            };
            item.raw["execution"] = json!("server");
        }
        let messages = [
            json!({"type":"server_tool_use", "id":"srvtoolu_1", "name":"tool_search_tool_regex",
                "input":{"query":"lookup"}}),
            json!({"type":"tool_search_tool_result", "tool_use_id":"srvtoolu_1",
                "content":{"type":"tool_search_tool_search_result","tool_references":[
                    {"type":"tool_reference","tool_name":"b"}]}}),
        ]
        .map(|raw| Item::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        });

        for incoming in [hosted, messages] {
            for mode in [
                ToolSearchMode::Client,
                ToolSearchMode::Off,
                ToolSearchMode::Server,
            ] {
                let mut req = request();
                req.tool_search = mode;
                req.items.extend(pair("local", &["a"]));
                let mut response = incoming.to_vec();
                req.normalize_client_search_calls(&mut response, req.items.len());
                let server = mode == ToolSearchMode::Server;
                assert!(
                    response
                        .iter()
                        .all(|row| row.discovery().is_some() == server)
                );
                req.items.extend(response);
                assert!(req.visible_deferred_tools().contains("a"));
                assert_eq!(req.visible_deferred_tools().contains("b"), server);
                req.items =
                    serde_json::from_slice(&serde_json::to_vec(&req.items).unwrap()).unwrap();
                assert!(req.visible_deferred_tools().contains("a"));
                assert_eq!(req.visible_deferred_tools().contains("b"), server);
                if !server {
                    req.project_deferred_tools(&ApiBackend::ChatCompletions, false, false, false);
                    assert!(req.tools.iter().any(|tool| tool.name == "a"));
                    assert!(!req.tools.iter().any(|tool| tool.name == "b"));
                }
            }
        }
    }

    #[test]
    fn parallel_search_replays_as_one_chat_turn_and_one_signed_interactions_group() {
        use crate::conversation::{
            HistoryProjector, ReasoningItemStore, build_interactions_request,
            conversation_to_chat_messages,
        };
        use crate::interactions::Step;

        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            namespace: None,
            arguments: r#"{"query":"lookup"}"#.into(),
        };
        let mut req = request();
        req.model = Some("gemini-helium".into());
        req.items.push(Item::Reasoning(ReasoningItemStore {
            item: crate::rs::ReasoningItem {
                id: None,
                summary: Vec::new(),
                content: None,
                encrypted_content: Some("signed_thought".into()),
                status: None,
            },
            mint_tag: None,
            source_backend: Some(ApiBackend::Interactions),
        }));
        let mut response = vec![Item::assistant_tool_calls(vec![
            call("search_1", TOOL_SEARCH_CARRIER_NAME),
            call("read", "read_file"),
            call("search_2", TOOL_SEARCH_CARRIER_NAME),
        ])];
        HistoryProjector::bind_calls(&req.items, &mut response);
        let Item::Assistant(assistant) = &mut response[0] else {
            unreachable!()
        };
        assistant.model_id = req.model.clone();
        let replay = assistant.replay.as_mut().unwrap();
        replay.item_ids.insert(1, "item_read".into());
        replay.custom_calls.insert(1);
        req.normalize_client_search_calls(&mut response, req.items.len());
        let answers = response
            .iter()
            .filter_map(Item::discovery)
            .map(|call| Item::Discovery {
                item: req.deferred_answer(call, ["a"]),
            })
            .collect::<Vec<_>>();
        req.items.extend(response);
        req.items.extend(answers);
        req.items.push(Item::tool_result("read", "ok"));
        req.items = serde_json::from_slice(&serde_json::to_vec(&req.items).unwrap()).unwrap();
        let original = serde_json::to_vec(&req.items).unwrap();

        let interactions = build_interactions_request(&req);
        assert!(
            matches!(&interactions.input[..], [
            Step::UserInput { .. },
            Step::Thought { signature: Some(signature), .. },
            Step::FunctionCall { name: read, .. },
            Step::FunctionCall { name: first, .. },
            Step::FunctionCall { name: second, .. },
            Step::FunctionResult { .. },
            Step::FunctionResult { .. },
            Step::FunctionResult { .. },
        ] if signature == "signed_thought" && read == "read_file"
            && first == TOOL_SEARCH_CARRIER_NAME && second == TOOL_SEARCH_CARRIER_NAME),
            "{:?}",
            interactions.input
        );
        assert_eq!(serde_json::to_vec(&req.items).unwrap(), original);
        req.project_deferred_tools(&ApiBackend::ChatCompletions, false, false, false);
        let Item::Assistant(assistant) = &req.items[2] else {
            unreachable!()
        };
        let replay = assistant.replay.as_ref().unwrap();
        assert_eq!(replay.item_ids.len(), 1);
        assert_eq!(replay.item_ids[&0], "item_read");
        assert_eq!(replay.calls.len(), 1);
        assert_eq!(replay.calls[&0].provider_id, "read");
        assert_eq!(replay.custom_calls.iter().copied().collect::<Vec<_>>(), [0]);
        let chat = serde_json::to_value(conversation_to_chat_messages(req.items)).unwrap();
        let messages = chat.as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1]["role"], "assistant");
        let calls = messages[1]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 3);
        for (index, id) in ["read", "search_1", "search_2"].iter().enumerate() {
            assert_eq!(calls[index]["id"], *id);
            assert!(
                messages[2..]
                    .iter()
                    .any(|row| row["role"] == "tool" && row["tool_call_id"] == *id)
            );
        }
    }
}
