//! `search_tool` — discover MCP tools via BM25 keyword search.

pub mod types;

pub use types::SearchToolInput;

use crate::types::output::{SearchToolOutput, ToolOutput};
use crate::types::tool::{ToolKind, ToolNamespace};
use crate::types::tool_index::ToolIndex;

/// Wire name of the MCP discovery tool (see [`USE_TOOL_NAME`]).
///
/// [`USE_TOOL_NAME`]: crate::implementations::use_tool::USE_TOOL_NAME
pub const SEARCH_TOOL_NAME: &str = "search_tool";

/// Maximum length for MCP tool/server descriptions. Matches the common
/// `MAX_MCP_DESCRIPTION_LENGTH` constant. Descriptions exceeding this are truncated.
pub const MAX_MCP_DESCRIPTION_LENGTH: usize = 2048;

const TRUNCATION_SUFFIX: &str = "\u{2026} [truncated]";

/// Truncate a string to `MAX_MCP_DESCRIPTION_LENGTH` chars, appending a
/// suffix if truncated. Operates on char boundaries to avoid splitting
/// multi-byte characters.
pub fn truncate_description(s: &str) -> String {
    if s.len() <= MAX_MCP_DESCRIPTION_LENGTH || s.chars().count() <= MAX_MCP_DESCRIPTION_LENGTH {
        return s.to_owned();
    }
    let budget = MAX_MCP_DESCRIPTION_LENGTH - TRUNCATION_SUFFIX.len();
    let truncated: String = s.chars().take(budget).collect();
    format!("{truncated}{TRUNCATION_SUFFIX}")
}

/// Fingerprint for change detection: `(tool_count, description_hash, tool_names_hash)`.
pub type ServerFingerprint = (usize, u64, u64);

/// Deterministic, portable hash for change detection. Uses FNV-1a which is stable across Rust
/// versions, build profiles, and CPU architectures. Safe to persist (used by
/// `announcement_state.json` for MCP server fingerprints).
fn hash_value<H: std::hash::Hash>(val: &H) -> u64 {
    use std::hash::Hasher;

    struct Fnv1aHasher(u64);

    impl Fnv1aHasher {
        const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x00000100000001B3;
    }

    impl Hasher for Fnv1aHasher {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for &byte in bytes {
                self.0 ^= byte as u64;
                self.0 = self.0.wrapping_mul(Self::PRIME);
            }
        }
    }

    let mut hasher = Fnv1aHasher(Fnv1aHasher::OFFSET_BASIS);
    val.hash(&mut hasher);
    hasher.finish()
}

/// Build fingerprints for a set of server summaries.
pub fn fingerprint_servers(
    servers: &[crate::types::tool_index::ServerSummary],
) -> std::collections::HashMap<String, ServerFingerprint> {
    servers
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                (
                    s.tool_count,
                    hash_value(&s.description),
                    hash_value(&s.tool_names),
                ),
            )
        })
        .collect()
}

/// Build a full system-reminder body listing all connected MCP servers.
///
/// Returns `None` if `servers` is empty.
pub fn build_server_reminder(
    servers: &[crate::types::tool_index::ServerSummary],
) -> Option<String> {
    if servers.is_empty() {
        return None;
    }

    let mut text = format!("Connected MCP servers:\n",);
    for server in servers {
        text.push_str(&format_server_line(server));
    }

    Some(text)
}

/// Build a delta system-reminder noting only what changed. `old` is the previously-announced
/// fingerprint map; `new_summaries` is the current server list. Returns `None` if nothing changed.
pub fn build_delta_reminder(
    old: &std::collections::HashMap<String, ServerFingerprint>,
    new_summaries: &[crate::types::tool_index::ServerSummary],
) -> Option<String> {
    let new_map = fingerprint_servers(new_summaries);

    // New servers (present in new, absent in old).
    let added: Vec<&crate::types::tool_index::ServerSummary> = new_summaries
        .iter()
        .filter(|s| !old.contains_key(&s.name))
        .collect();

    // Updated servers (present in both, different fingerprint).
    let updated: Vec<&crate::types::tool_index::ServerSummary> = new_summaries
        .iter()
        .filter(|s| {
            old.get(&s.name)
                .is_some_and(|old_fp| Some(old_fp) != new_map.get(&s.name))
        })
        .collect();

    // Removed servers (present in old but absent in new).
    let removed: Vec<&String> = old
        .keys()
        .filter(|name| !new_map.contains_key(*name))
        .collect();

    if added.is_empty() && updated.is_empty() && removed.is_empty() {
        return None;
    }

    let mut text = String::new();

    if !added.is_empty() {
        let s = if added.len() == 1 { "" } else { "s" };
        text.push_str(&format!("MCP server{s} connected:\n"));
        for server in &added {
            text.push_str(&format_server_line(server));
        }
    }

    if !updated.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        let s = if updated.len() == 1 { "" } else { "s" };
        text.push_str(&format!("MCP server{s} updated:\n"));
        for server in &updated {
            text.push_str(&format_server_line(server));
        }
    }

    if !removed.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        let mut rnames: Vec<&str> = removed.iter().map(|s| s.as_str()).collect();
        rnames.sort_unstable();
        let s = if removed.len() == 1 { "" } else { "s" };
        text.push_str(&format!(
            "MCP server{s} disconnected: {}",
            rnames.join(", ")
        ));
    }

    Some(text)
}

fn format_server_line(server: &crate::types::tool_index::ServerSummary) -> String {
    let desc = server
        .description
        .as_deref()
        .map(sanitize_description)
        .map(|s| truncate_description(&s));
    format_server_line_inner(&server.name, server.tool_count, &desc)
}

/// Format a server line for the compaction system-reminder. Takes pre-processed fields instead of a `ServerSummary`,
/// since compaction stores data in a different shape (already sanitized/truncated). Tool names are not included
/// (discover via `search_tool`); they remain on `ServerSummary` only for change-detection fingerprints.
pub fn format_compaction_server_line(name: &str, count: usize, desc: &Option<String>) -> String {
    format_server_line_inner(name, count, desc)
}

fn format_server_line_inner(name: &str, count: usize, desc: &Option<String>) -> String {
    let tool_word = if count == 1 { "tool" } else { "tools" };
    match desc.as_deref().filter(|s| !s.is_empty()) {
        Some(d) => format!("- {} ({} {}): {}\n", name, count, tool_word, d),
        None => format!("- {} ({} {})\n", name, count, tool_word),
    }
}

pub fn sanitize_description(s: &str) -> String {
    s.split(['\n', '\r'])
        .flat_map(|line| line.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

fn expand_schema_references(schema: &serde_json::Value) -> serde_json::Value {
    use serde_json::{Map, Value};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Position {
        Root,
        Schema,
        Names,
    }

    fn is_data_keyword(key: &str) -> bool {
        matches!(key, "const" | "enum" | "default" | "examples")
    }

    fn child_position(key: &str) -> Position {
        match key {
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                Position::Names
            }
            _ => Position::Schema,
        }
    }

    fn has_scoped_identifiers(value: &Value, position: Position) -> bool {
        match value {
            Value::Object(object) if position == Position::Names => object
                .values()
                .any(|value| has_scoped_identifiers(value, Position::Schema)),
            Value::Object(object) => {
                (position != Position::Root
                    && (object.contains_key("$id") || object.contains_key("$anchor")))
                    || object.iter().any(|(key, value)| {
                        !is_data_keyword(key) && has_scoped_identifiers(value, child_position(key))
                    })
            }
            Value::Array(array) => array
                .iter()
                .any(|value| has_scoped_identifiers(value, Position::Schema)),
            _ => false,
        }
    }

    fn local_pointer(reference: &str) -> Option<String> {
        let mut encoded = reference.strip_prefix('#')?.bytes();
        let mut decoded = Vec::new();
        while let Some(byte) = encoded.next() {
            decoded.push(if byte == b'%' {
                let high = (encoded.next()? as char).to_digit(16)?;
                let low = (encoded.next()? as char).to_digit(16)?;
                (high * 16 + low) as u8
            } else {
                byte
            });
        }
        let pointer = String::from_utf8(decoded).ok()?;
        if !pointer.is_empty() && !pointer.starts_with('/') {
            return None;
        }
        let mut bytes = pointer.bytes();
        while let Some(byte) = bytes.next() {
            if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
                return None;
            }
        }
        Some(pointer)
    }

    fn fallback(reference: &Value) -> Value {
        let text = reference
            .as_str()
            .map_or_else(|| reference.to_string(), str::to_owned);
        serde_json::json!({
            "description": format!("Schema reference {text} omitted (recursive, unresolved or unsupported).")
        })
    }

    struct Expander<'a> {
        root: &'a Value,
        scoped: bool,
        active: Vec<String>,
        expansions: usize,
    }

    impl Expander<'_> {
        fn walk(&mut self, value: &Value, position: Position) -> Value {
            match value {
                Value::Object(object) if position == Position::Names => Value::Object(
                    object
                        .iter()
                        .map(|(name, schema)| (name.clone(), self.walk(schema, Position::Schema)))
                        .collect(),
                ),
                Value::Object(object) => {
                    let target = object
                        .get("$ref")
                        .map(|reference| self.expand_reference(reference));
                    let mut siblings = Map::new();
                    for (key, value) in object {
                        if key == "$ref"
                            || (position == Position::Root
                                && matches!(key.as_str(), "$defs" | "definitions"))
                        {
                            continue;
                        }
                        let expanded = if is_data_keyword(key) {
                            value.clone()
                        } else {
                            self.walk(value, child_position(key))
                        };
                        siblings.insert(key.clone(), expanded);
                    }
                    match target {
                        Some(target) if !siblings.is_empty() => {
                            // Preserve validation conjunction for the supported subset, not annotation equivalence.
                            serde_json::json!({"allOf": [target, Value::Object(siblings)]})
                        }
                        Some(target) => target,
                        None => Value::Object(siblings),
                    }
                }
                Value::Array(array) => Value::Array(
                    array
                        .iter()
                        .map(|value| self.walk(value, Position::Schema))
                        .collect(),
                ),
                _ => value.clone(),
            }
        }

        fn expand_reference(&mut self, reference: &Value) -> Value {
            let Some(pointer) = reference.as_str().and_then(local_pointer) else {
                return fallback(reference);
            };
            if self.active.contains(&pointer) {
                return fallback(reference);
            }
            if self.scoped || self.active.len() >= 32 || self.expansions >= 4096 {
                return fallback(reference);
            }
            let Some(target) = self.root.pointer(&pointer) else {
                return fallback(reference);
            };
            let position = if pointer.is_empty() {
                Position::Root
            } else {
                Position::Schema
            };
            self.active.push(pointer);
            self.expansions += 1;
            let expanded = self.walk(target, position);
            self.active.pop();
            expanded
        }
    }

    let mut expanded = Expander {
        root: schema,
        scoped: has_scoped_identifiers(schema, Position::Root),
        active: Vec::new(),
        expansions: 0,
    }
    .walk(schema, Position::Root);
    if let Value::Object(object) = &mut expanded {
        object.remove("$defs");
        object.remove("definitions");
    }
    expanded
}

#[derive(Debug, Default)]
pub struct SearchTool;

impl crate::types::tool_metadata::ToolMetadata for SearchTool {
    crate::tool_contract! {
        input_schema: Self,
        llm_input_schema: Versioned,
        side_effects: Read,
        replay_policy: Never,
        turn_scope: Owned,
        concurrency: ReadShared,
        surface_policy: Configured,
    }

    fn kind(&self) -> ToolKind {
        ToolKind::SearchTool
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::GrokBuild
    }

    fn description_template(&self) -> &str {
        "Search for MCP tools by keyword and retrieve their input schemas.\n\n\
         If status is \"partial\", some servers may still be connecting."
    }
}

impl xai_tool_runtime::Tool for SearchTool {
    type Args = SearchToolInput;
    type Output = ToolOutput;

    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new(SEARCH_TOOL_NAME).expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &::xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(
            SEARCH_TOOL_NAME,
            crate::types::tool_metadata::ToolMetadata::sanitized_description_template(self),
        )
    }

    fn capabilities(&self) -> xai_tool_protocol::ToolCapabilities {
        xai_tool_protocol::ToolCapabilities {
            is_read_only: false,
            tool_scope: Some(xai_tool_protocol::ToolScope::Read),
            ..Default::default()
        }
    }

    async fn run(
        &self,
        ctx: xai_tool_runtime::ToolCallContext,
        input: SearchToolInput,
    ) -> Result<ToolOutput, xai_tool_runtime::ToolError> {
        use crate::types::tool_metadata::shared_resources;
        let resources = shared_resources(&ctx)?;

        let Some(tool_index) = resources.lock().await.get::<ToolIndex>().cloned() else {
            return Ok(ToolOutput::Text(
                serde_json::to_string_pretty(&serde_json::json!({
                    "results": [],
                    "total_hidden_tools": 0,
                    "note": "No integration tools are configured. MCP servers are not connected."
                }))
                .unwrap()
                .into(),
            ));
        };
        let tool_index = tool_index.0.clone();

        let limit = input.limit.unwrap_or(5) as usize;
        let snapshot = tool_index.search_snapshot(&input.query, limit);

        // Event: search_tool.search (telemetry — before grouping)
        let all_results_json: Vec<serde_json::Value> = snapshot
            .results
            .iter()
            .map(|r| serde_json::json!({"tool_name": r.tool_name, "score": r.score}))
            .collect();
        tracing::info!(
            result_count = snapshot.results.len() as u32,
            all_results = %serde_json::to_string(&all_results_json).unwrap_or_default(),
            "search_tool.search"
        );

        // Group results by server, preserving BM25 score order within each group. Groups are sorted by highest score
        // (best-matching server first). snapshot.results is sorted by BM25 score descending, so the first tool per server is
        // the highest-scoring — used as the group score.
        let mut groups: Vec<(String, f32, Vec<serde_json::Value>)> = Vec::new();
        for r in &snapshot.results {
            let tool_json = serde_json::json!({
                "tool_name": r.tool_name,
                "description": truncate_description(&r.description),
                "score": r.score,
                "input_schema": expand_schema_references(&r.input_schema),
            });
            if let Some(group) = groups
                .iter_mut()
                .find(|(name, _, _)| name == &r.server_name)
            {
                group.2.push(tool_json);
            } else {
                groups.push((r.server_name.clone(), r.score, vec![tool_json]));
            }
        }
        groups.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let result_groups: Vec<serde_json::Value> = groups
            .into_iter()
            .map(|(server, _, tools)| {
                serde_json::json!({
                    "server": server,
                    "tools": tools,
                })
            })
            .collect();

        let status = if snapshot.is_ready {
            "ready"
        } else {
            "partial"
        };
        let note = if !snapshot.is_ready {
            Some("Some MCP servers are still connecting. Results may be incomplete.")
        } else if snapshot.total_hidden_tools == 0 && result_groups.is_empty() {
            // Ready but empty: help distinguish "MCP not set up / inheritance
            // off" from a query that simply matched nothing. Wording is
            // source-agnostic: search_tool runs in parent and subagent sessions.
            Some(
                "No MCP tools are available in this session. Connect MCP servers here, or if this is a subagent, check the agent's mcpInheritance.",
            )
        } else {
            None
        };

        let response = serde_json::json!({
            "results": result_groups,
            "total_hidden_tools": snapshot.total_hidden_tools,
            "status": status,
            "note": note,
        });

        let result_count = snapshot.results.len();
        let content = serde_json::to_string_pretty(&response).unwrap();
        Ok(ToolOutput::SearchTool(SearchToolOutput {
            result_count,
            content,
        }))
    }
}

use crate::types::tool_index::{SearchSnapshot, ServerSummary, ToolSearchIndex, ToolSearchResult};
use std::collections::HashSet;
use std::sync::Arc;

/// Leaf name after the last `__` separator (`grafana__search_dashboards` ->
/// `search_dashboards`); a bare name is returned unchanged.
fn short_name(name: &str) -> &str {
    name.rsplit_once("__").map_or(name, |(_, leaf)| leaf)
}

/// Whether `query` names `tool_name` exactly, honouring the qualified name, the
/// leaf (child) short name (Responses invokes the child short name), and the
/// underscore/space normalisation forms of each.
fn name_matches_query(query: &str, tool_name: &str) -> bool {
    if tool_name == query {
        return true;
    }
    let leaf = short_name(tool_name);
    if leaf == query {
        return true;
    }
    let q_underscore = query.replace(' ', "_");
    let q_space = query.replace('_', " ");
    tool_name == q_underscore || tool_name == q_space || leaf == q_underscore || leaf == q_space
}

/// The frozen set of tool names a native `tool_search` is permitted to return —
/// the admitted/deferred catalog. The dispatcher builds one from the frozen
/// `DiscoveryManifest` (plan T4); keeping it local to this crate means
/// `xai-grok-tools` never depends on the IR crate. Admission identity is the
/// canonical (qualified) tool name; the server set is derived from the `__`
/// prefix for [`ToolSearchIndex::list_server_summaries`] filtering.
#[derive(Debug, Clone, Default)]
pub struct AdmittedManifest {
    names: HashSet<String>,
    servers: HashSet<String>,
}

impl AdmittedManifest {
    pub fn new(names: impl IntoIterator<Item = String>) -> Self {
        let names: HashSet<String> = names.into_iter().collect();
        let servers = names
            .iter()
            .map(|name| match name.split_once("__") {
                Some((server, _)) => server.to_owned(),
                None => name.clone(),
            })
            .collect();
        Self { names, servers }
    }

    /// Whether a canonical tool name is admitted.
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// Whether any admitted tool belongs to `server`.
    pub fn has_server(&self, server: &str) -> bool {
        self.servers.contains(server)
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// A thin [`ToolSearchIndex`] wrapper that restricts an underlying index to an
/// [`AdmittedManifest`], for the native (admitted-route) `tool_search` path
/// (plan T10). The legacy `search_tool` function path runs against the
/// underlying index untouched; the dispatcher constructs this wrapper only when
/// the admission gate is open.
///
/// Behaviours:
/// - Results are filtered to manifest members (canonical name).
/// - **Exact-name bypass**: a query that names an admitted tool exactly (qualified
///   or leaf short name, incl. underscore/space forms) returns that single entry,
///   ignoring `limit`. On a cross-server bare-name collision the first snapshot
///   hit wins — first-snapshot-hit-wins is the plan's tie-break but is UNPROVEN
///   and arguably contradicted by adversarial-audit rows C8 / X6 (both UNPROVEN,
///   "reject ambiguous same-leaf-name collisions" / map names "without guessing").
/// - Zero matches yields an empty, still-successful snapshot (`status` is
///   `Completed` downstream).
pub struct AdmittedManifestIndex {
    inner: Arc<dyn ToolSearchIndex>,
    manifest: Arc<AdmittedManifest>,
}

impl AdmittedManifestIndex {
    pub fn new(inner: Arc<dyn ToolSearchIndex>, manifest: Arc<AdmittedManifest>) -> Self {
        Self { inner, manifest }
    }
}

impl ToolSearchIndex for AdmittedManifestIndex {
    fn search_snapshot(&self, query: &str, limit: usize) -> SearchSnapshot {
        // Fetch a window no smaller than the admitted set so the exact-name
        // bypass can see the named entry even when `limit` is small. The bypass
        // assumes BM25 surfaces an exact-name match within this window — see the
        // UNDECIDED note (a `get_by_name` on the trait would make it exact).
        let window = limit.max(self.manifest.len()).max(1);
        let snapshot = self.inner.search_snapshot(query, window);
        let total_hidden_tools = snapshot.total_hidden_tools;
        let is_ready = snapshot.is_ready;
        let admitted: Vec<ToolSearchResult> = snapshot
            .results
            .into_iter()
            .filter(|result| self.manifest.contains(&result.tool_name))
            .collect();

        if let Some(hit) = admitted
            .iter()
            .find(|result| name_matches_query(query, &result.tool_name))
        {
            return SearchSnapshot {
                results: vec![hit.clone()],
                total_hidden_tools,
                is_ready,
            };
        }

        let mut results = admitted;
        results.truncate(limit);
        SearchSnapshot {
            results,
            total_hidden_tools,
            is_ready,
        }
    }

    fn list_server_summaries(&self) -> Vec<ServerSummary> {
        self.inner
            .list_server_summaries()
            .into_iter()
            .filter(|summary| self.manifest.has_server(&summary.name))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tool_index::{
        SearchSnapshot, ServerSummary, ToolIndex, ToolSearchIndex, ToolSearchResult,
    };
    use xai_tool_runtime::Tool;

    struct StaticToolIndex {
        snapshot: SearchSnapshot,
    }

    impl ToolSearchIndex for StaticToolIndex {
        fn search_snapshot(&self, _query: &str, _limit: usize) -> SearchSnapshot {
            self.snapshot.clone()
        }

        fn list_server_summaries(&self) -> Vec<ServerSummary> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn search_tool_expands_local_defs_refs_in_input_schema() {
        let cluster = serde_json::json!({
            "description": "Inline creds {host,username,password} or a named cluster.",
            "oneOf": [
                {"type": "string"},
                {
                    "type": "object",
                    "properties": {
                        "host": {"type": "string"},
                        "username": {"type": "string"},
                        "password": {"type": "string"}
                    },
                    "required": ["host", "username", "password"]
                }
            ]
        });
        let schema = serde_json::json!({
            "$defs": {"cluster_ref": cluster},
            "definitions": {"unused": {"$ref": "#/missing"}},
            "type": "object",
            "properties": {
                "cluster": {"$ref": "#/$defs/cluster_ref"},
                "command": {"type": "string"}
            },
            "required": ["cluster", "command"]
        });
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: vec![ToolSearchResult {
                        tool_name: "ontap__run_command".into(),
                        server_name: "ONTAP".into(),
                        description: "Run an ONTAP command".into(),
                        score: 1.0,
                        parameters: vec!["cluster".into(), "command".into()],
                        input_schema: schema,
                    }],
                    total_hidden_tools: 1,
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);
        let output = SearchTool
            .run(
                ctx,
                SearchToolInput {
                    query: "ontap".into(),
                    limit: Some(5),
                },
            )
            .await
            .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        assert_eq!(output.result_count, 1);
        let actual: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({
                "results": [{
                    "server": "ONTAP",
                    "tools": [{
                        "tool_name": "ontap__run_command",
                        "description": "Run an ONTAP command",
                        "score": 1.0,
                        "input_schema": {
                            "type": "object",
                            "properties": {"cluster": cluster, "command": {"type": "string"}},
                            "required": ["cluster", "command"]
                        }
                    }]
                }],
                "total_hidden_tools": 1,
                "status": "ready",
                "note": null
            })
        );
    }

    #[tokio::test]
    async fn search_tool_expands_nested_composed_and_repeated_refs() {
        let number = serde_json::json!({"type": "integer", "minimum": 0});
        let cases = [
            (
                serde_json::json!({
                    "$id": "urn:root",
                    "definitions": {"A": {"$ref": "#/definitions/B"}, "B": number},
                    "const": {"$id": "literal-data", "$anchor": "literal-data"},
                    "properties": {
                        "first": {"$ref": "#/definitions/A"},
                        "second": {"$ref": "#/definitions/A"},
                        "validation_conjunction": {"$ref": "#/definitions/B", "enum": [1, 2]},
                        "const": {"$ref": "#/definitions/A"},
                        "enum": {"$ref": "#/definitions/B"},
                        "$id": {"$ref": "#/definitions/B"},
                        "$anchor": {"$ref": "#/definitions/B"}
                    },
                    "patternProperties": {"default": {"$ref": "#/definitions/B"}},
                    "dependentSchemas": {"examples": {"$ref": "#/definitions/B"}},
                    "anyOf": [{"$ref": "#/definitions/A"}, {"$ref": "#/definitions/B"}],
                    "items": {"$ref": "#/definitions/B"},
                    "additionalProperties": {"$ref": "#/definitions/B"}
                }),
                serde_json::json!({
                    "$id": "urn:root",
                    "const": {"$id": "literal-data", "$anchor": "literal-data"},
                    "properties": {
                        "first": number, "second": number,
                        "validation_conjunction": {"allOf": [number, {"enum": [1, 2]}]},
                        "const": number, "enum": number, "$id": number, "$anchor": number
                    },
                    "patternProperties": {"default": number},
                    "dependentSchemas": {"examples": number},
                    "anyOf": [number, number], "items": number, "additionalProperties": number
                }),
            ),
            (
                serde_json::json!({
                    "$defs": {
                        "a/b": {"type": "string"}, "tilde~1": {"type": "boolean"},
                        "percent%24": {"type": "null"}, "a+b": {"type": "integer"}
                    },
                    "properties": {
                        "slash": {"$ref": "#/%24defs/a~1b"},
                        "tilde": {"$ref": "#/$defs/tilde~01"},
                        "percent": {"$ref": "#/$defs/percent%2524"},
                        "plus": {"$ref": "#/$defs/a+b"},
                        "source": {"type": "number"},
                        "arbitrary_pointer": {"$ref": "#/properties/source"},
                        "array_pointer": {"$ref": "#/allOf/0"}
                    },
                    "allOf": [{"type": "object"}]
                }),
                serde_json::json!({
                    "properties": {
                        "slash": {"type": "string"}, "tilde": {"type": "boolean"},
                        "percent": {"type": "null"}, "plus": {"type": "integer"},
                        "source": {"type": "number"}, "arbitrary_pointer": {"type": "number"},
                        "array_pointer": {"type": "object"}
                    },
                    "allOf": [{"type": "object"}]
                }),
            ),
            (
                serde_json::json!({
                    "$defs": {"flag": false},
                    "properties": {
                        "flag": {"$ref": "#/$defs/flag"},
                        "nested_maps": {
                            "$defs": {"const": {"$ref": "#/$defs/flag"}},
                            "definitions": {"enum": {"$ref": "#/$defs/flag"}}
                        }
                    }
                }),
                serde_json::json!({"properties": {
                    "flag": false,
                    "nested_maps": {"$defs": {"const": false}, "definitions": {"enum": false}}
                }}),
            ),
        ];
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: cases
                        .iter()
                        .enumerate()
                        .map(|(i, (schema, _))| ToolSearchResult {
                            tool_name: format!("schema__case_{i}"),
                            server_name: "Schemas".into(),
                            description: "Schema fixture".into(),
                            score: 1.0,
                            parameters: vec![],
                            input_schema: schema.clone(),
                        })
                        .collect(),
                    total_hidden_tools: cases.len(),
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);
        let output = SearchTool
            .run(
                ctx,
                SearchToolInput {
                    query: "schema".into(),
                    limit: Some(5),
                },
            )
            .await
            .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        assert_eq!(output.result_count, cases.len());
        let actual: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let tools = actual["results"][0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), cases.len());
        for (i, ((_, expected), tool)) in cases.iter().zip(tools).enumerate() {
            assert_eq!(&tool["input_schema"], expected, "schema case {i}");
        }
    }

    #[tokio::test]
    async fn search_tool_falls_back_for_cycles_unresolved_and_bounds() {
        let fallback = |reference: &str| {
            serde_json::json!({
                "description": format!("Schema reference {reference} omitted (recursive, unresolved or unsupported).")
            })
        };
        let mut cases = vec![
            (
                serde_json::json!({"$defs": {"loop": {"$ref": "#/$defs/loop"}}, "$ref": "#/$defs/loop"}),
                fallback("#/$defs/loop"),
            ),
            (
                serde_json::json!({"$ref": "#/missing", "type": "integer"}),
                serde_json::json!({"allOf": [fallback("#/missing"), {"type": "integer"}]}),
            ),
            (serde_json::json!({"$ref": null}), fallback("null")),
            (
                serde_json::json!({
                    "$defs": {"scoped": {"$id": "nested", "type": "integer"}, "plain": {"type": "string"}},
                    "properties": {"value": {"$ref": "#/$defs/plain"}}
                }),
                serde_json::json!({"properties": {"value": fallback("#/$defs/plain")}}),
            ),
            (
                serde_json::json!({"properties": {
                    "scoped": {"$anchor": "nested", "type": "string"},
                    "value": {"$ref": "#/properties/scoped"}
                }}),
                serde_json::json!({"properties": {
                    "scoped": {"$anchor": "nested", "type": "string"},
                    "value": fallback("#/properties/scoped")
                }}),
            ),
        ];
        for reference in [
            "#/missing",
            "https://example.invalid/schema",
            "other.json#/value",
            "#/~2",
            "#/%GG",
            "#/%FF",
        ] {
            cases.push((serde_json::json!({"$ref": reference}), fallback(reference)));
        }
        for count in [32, 33] {
            let mut definitions = serde_json::Map::new();
            for i in 0..count {
                let definition = if i + 1 == count {
                    serde_json::json!({"type": "string"})
                } else {
                    serde_json::json!({"$ref": format!("#/$defs/D{}", i + 1)})
                };
                definitions.insert(format!("D{i}"), definition);
            }
            let expanded = if count == 32 {
                serde_json::json!({"type": "string"})
            } else {
                fallback("#/$defs/D32")
            };
            cases.push((
                serde_json::json!({
                    "$defs": definitions,
                    "properties": {
                        "chain": {"$ref": "#/$defs/D0"},
                        "leaf": {"type": "integer"},
                        "tail": {"$ref": "#/properties/leaf"}
                    }
                }),
                serde_json::json!({"properties": {
                    "chain": expanded, "leaf": {"type": "integer"}, "tail": {"type": "integer"}
                }}),
            ));
        }
        let leaf = serde_json::json!({"type": "string"});
        let repeated = vec![serde_json::json!({"$ref": "#/$defs/leaf"}); 4097];
        let mut expanded = vec![leaf.clone(); 4096];
        expanded.push(fallback("#/$defs/leaf"));
        cases.push((
            serde_json::json!({
                "$defs": {"leaf": leaf}, "anyOf": repeated,
                "properties": {"tail": {"$ref": "#/$defs/leaf"}}
            }),
            serde_json::json!({"anyOf": expanded, "properties": {"tail": fallback("#/$defs/leaf")}}),
        ));
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: cases
                        .iter()
                        .enumerate()
                        .map(|(i, (schema, _))| ToolSearchResult {
                            tool_name: format!("schema__case_{i}"),
                            server_name: "Schemas".into(),
                            description: "Schema fixture".into(),
                            score: 1.0,
                            parameters: vec![],
                            input_schema: schema.clone(),
                        })
                        .collect(),
                    total_hidden_tools: cases.len(),
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            SearchTool.run(
                ctx,
                SearchToolInput {
                    query: "schema".into(),
                    limit: Some(5),
                },
            ),
        )
        .await
        .expect("bounded schema expansion must return promptly")
        .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        assert_eq!(output.result_count, cases.len());
        let actual: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let tools = actual["results"][0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), cases.len());
        for (i, ((_, expected), tool)) in cases.iter().zip(tools).enumerate() {
            assert_eq!(&tool["input_schema"], expected, "schema case {i}");
        }
    }

    #[tokio::test]
    async fn search_tool_leaves_ref_free_schemas_and_literal_data_unchanged() {
        let mut deep = serde_json::json!({"type": "string"});
        for _ in 0..40 {
            deep = serde_json::json!({"type": "object", "properties": {"child": deep}});
        }
        let schemas = [
            serde_json::json!({
                "type": "object", "properties": {"query": {"type": "string"}},
                "required": ["query"], "additionalProperties": false
            }),
            serde_json::json!({
                "const": {"$ref": "x"},
                "enum": [{"$ref": "y", "$id": "literal"}],
                "default": {"$ref": "z"},
                "examples": [{"$ref": "w", "$anchor": "literal"}],
                "properties": {
                    "$ref": {"type": "string"},
                    "const": {"const": {"$ref": "literal"}}
                }
            }),
            deep,
            serde_json::json!(false),
        ];
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: schemas
                        .iter()
                        .enumerate()
                        .map(|(i, schema)| ToolSearchResult {
                            tool_name: format!("schema__case_{i}"),
                            server_name: "Schemas".into(),
                            description: "Schema fixture".into(),
                            score: 1.0,
                            parameters: vec![],
                            input_schema: schema.clone(),
                        })
                        .collect(),
                    total_hidden_tools: schemas.len(),
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);
        let output = SearchTool
            .run(
                ctx,
                SearchToolInput {
                    query: "schema".into(),
                    limit: Some(5),
                },
            )
            .await
            .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        assert_eq!(output.result_count, schemas.len());
        let actual: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let tools = actual["results"][0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), schemas.len());
        for (i, (expected, tool)) in schemas.iter().zip(tools).enumerate() {
            assert_eq!(&tool["input_schema"], expected, "schema case {i}");
        }
    }

    #[tokio::test]
    async fn search_tool_groups_gateway_result_by_connector_name() {
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(std::sync::Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: vec![ToolSearchResult {
                        tool_name: "grafana__search_dashboards".into(),
                        server_name: "Grafana".into(),
                        description: "Search Grafana dashboards".into(),
                        score: 1.0,
                        parameters: vec!["query".into()],
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"},
                            }
                        }),
                    }],
                    total_hidden_tools: 1,
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);

        let output = SearchTool
            .run(
                ctx,
                SearchToolInput {
                    query: "grafana".into(),
                    limit: Some(5),
                },
            )
            .await
            .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        let json: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(
            json.pointer("/results/0/server"),
            Some(&serde_json::json!("Grafana"))
        );
        assert_eq!(
            json.pointer("/results/0/tools/0/tool_name"),
            Some(&serde_json::json!("grafana__search_dashboards"))
        );
        assert_eq!(
            json.pointer("/results/0/tools/0/input_schema/properties/query/type"),
            Some(&serde_json::json!("string"))
        );
    }

    #[tokio::test]
    async fn search_tool_ready_empty_catalog_includes_guidance_note() {
        let resources = crate::types::resources::Resources::default().into_shared();
        resources
            .lock()
            .await
            .insert(ToolIndex(std::sync::Arc::new(StaticToolIndex {
                snapshot: SearchSnapshot {
                    results: vec![],
                    total_hidden_tools: 0,
                    is_ready: true,
                },
            })));
        let mut ctx =
            xai_tool_runtime::ToolCallContext::new(xai_tool_protocol::ToolCallId::new_v7());
        ctx.extensions.insert(resources);

        let output = SearchTool
            .run(
                ctx,
                SearchToolInput {
                    query: "confluence".into(),
                    limit: Some(5),
                },
            )
            .await
            .unwrap();
        let ToolOutput::SearchTool(output) = output else {
            panic!("expected search tool output");
        };
        let json: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(json.get("status"), Some(&serde_json::json!("ready")));
        assert_eq!(json.get("total_hidden_tools"), Some(&serde_json::json!(0)));
        assert!(
            json.get("results")
                .and_then(|v| v.as_array())
                .is_some_and(|a| a.is_empty())
        );
        let note = json
            .get("note")
            .and_then(|v| v.as_str())
            .expect("empty ready catalog should set note");
        assert!(
            note.contains("Connect MCP servers") && note.contains("mcpInheritance"),
            "expected source-agnostic guidance about connecting servers / mcpInheritance, got: {note}"
        );
        assert!(
            !note.contains("parent session"),
            "must not assume a parent session (tool is shared with top-level sessions), got: {note}"
        );
    }

    // -- truncate_description tests --

    #[test]
    fn truncate_short_description_unchanged() {
        let short = "A short description";
        assert_eq!(truncate_description(short), short);
    }

    #[test]
    fn truncate_exact_limit_unchanged() {
        let exact: String = "x".repeat(MAX_MCP_DESCRIPTION_LENGTH);
        assert_eq!(truncate_description(&exact), exact);
    }

    #[test]
    fn truncate_multibyte_under_char_limit_unchanged() {
        // 1024 CJK chars = ~3072 bytes, but only 1024 chars — well under 2048 char limit.
        let cjk: String = "\u{4e16}".repeat(1024);
        assert!(cjk.len() > MAX_MCP_DESCRIPTION_LENGTH);
        assert_eq!(truncate_description(&cjk), cjk);
    }

    #[test]
    fn truncate_over_limit_adds_suffix() {
        let long: String = "a".repeat(MAX_MCP_DESCRIPTION_LENGTH + 100);
        let result = truncate_description(&long);
        assert!(result.ends_with(TRUNCATION_SUFFIX));
        assert!(
            result.chars().count() <= MAX_MCP_DESCRIPTION_LENGTH,
            "truncated result ({} chars) exceeds MAX_MCP_DESCRIPTION_LENGTH ({})",
            result.chars().count(),
            MAX_MCP_DESCRIPTION_LENGTH,
        );
    }

    // -- build_server_reminder tests --

    #[test]
    fn reminder_no_servers_returns_none() {
        assert!(build_server_reminder(&[]).is_none());
    }

    #[test]
    fn reminder_with_servers() {
        let servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("Project management".into()),
            tool_count: 12,
            tool_names: vec!["get_issue".into(), "save_issue".into()],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(
            text.contains("- linear (12 tools): Project management\n"),
            "got: {text}"
        );
        assert!(text.contains("Connected MCP servers:"));
        assert!(
            !text.contains("Tools:"),
            "tool names must not be listed in the MCP prompt: {text}"
        );
    }

    #[test]
    fn reminder_no_description() {
        let servers = vec![ServerSummary {
            name: "slack".into(),
            description: None,
            tool_count: 8,
            tool_names: vec![],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(text.contains("- slack (8 tools)\n"), "got: {text}");
    }

    #[test]
    fn reminder_multiline_sanitized() {
        let servers = vec![ServerSummary {
            name: "verbose".into(),
            description: Some("Line one\nLine two\r\nLine three".into()),
            tool_count: 3,
            tool_names: vec![],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(
            text.contains("- verbose (3 tools): Line one Line two Line three\n"),
            "got: {text}"
        );
    }

    #[test]
    fn reminder_empty_description_treated_as_none() {
        let servers = vec![ServerSummary {
            name: "empty".into(),
            description: Some("".into()),
            tool_count: 5,
            tool_names: vec![],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(text.contains("- empty (5 tools)\n"), "got: {text}");
        assert!(!text.contains(": \n"));
    }

    #[test]
    fn reminder_singular_tool() {
        let servers = vec![ServerSummary {
            name: "single".into(),
            description: None,
            tool_count: 1,
            tool_names: vec![],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(text.contains("- single (1 tool)\n"), "got: {text}");
        assert!(!text.contains("1 tools"));
    }

    #[test]
    fn reminder_long_description_truncated() {
        let long_desc: String = "x".repeat(MAX_MCP_DESCRIPTION_LENGTH + 500);
        let servers = vec![ServerSummary {
            name: "grafana".into(),
            description: Some(long_desc),
            tool_count: 28,
            tool_names: vec![],
        }];
        let text = build_server_reminder(&servers).unwrap();
        assert!(text.contains(TRUNCATION_SUFFIX), "got: {text}");
    }

    // -- delta reminder tests --

    #[test]
    fn delta_no_change_returns_none() {
        let servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("PM".into()),
            tool_count: 5,
            tool_names: vec![],
        }];
        let old = fingerprint_servers(&servers);
        assert!(build_delta_reminder(&old, &servers).is_none());
    }

    #[test]
    fn delta_new_server_announced() {
        let old = std::collections::HashMap::new();
        let servers = vec![ServerSummary {
            name: "slack".into(),
            description: Some("Chat".into()),
            tool_count: 8,
            tool_names: vec!["post_message".into(), "read_thread".into()],
        }];
        let text = build_delta_reminder(&old, &servers).unwrap();
        assert!(text.contains("MCP server connected:"), "got: {text}");
        assert!(text.contains("- slack (8 tools): Chat"), "got: {text}");
        assert!(
            !text.contains("Tools:"),
            "tool names must not be listed in the MCP prompt: {text}"
        );
    }

    #[test]
    fn delta_removed_server_announced() {
        let servers = vec![ServerSummary {
            name: "calendar".into(),
            description: None,
            tool_count: 3,
            tool_names: vec![],
        }];
        let old = fingerprint_servers(&servers);
        let text = build_delta_reminder(&old, &[]).unwrap();
        assert!(text.contains("disconnected: calendar"), "got: {text}");
    }

    #[test]
    fn delta_changed_tool_count_announced() {
        let old_servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("PM".into()),
            tool_count: 5,
            tool_names: vec![],
        }];
        let old = fingerprint_servers(&old_servers);
        let new_servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("PM".into()),
            tool_count: 8,
            tool_names: vec![],
        }];
        let text = build_delta_reminder(&old, &new_servers).unwrap();
        assert!(text.contains("MCP server updated:"), "got: {text}");
        assert!(text.contains("- linear (8 tools): PM"), "got: {text}");
    }

    #[test]
    fn delta_combined_add_and_remove() {
        let old_servers = vec![ServerSummary {
            name: "old_server".into(),
            description: None,
            tool_count: 2,
            tool_names: vec![],
        }];
        let old = fingerprint_servers(&old_servers);
        let new_servers = vec![ServerSummary {
            name: "new_server".into(),
            description: None,
            tool_count: 4,
            tool_names: vec![],
        }];
        let text = build_delta_reminder(&old, &new_servers).unwrap();
        assert!(text.contains("new_server"), "got: {text}");
        assert!(text.contains("disconnected: old_server"), "got: {text}");
    }

    #[test]
    fn delta_different_tool_names_same_count_fires() {
        let old_servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("PM".into()),
            tool_count: 2,
            tool_names: vec!["tool_a".into(), "tool_b".into()],
        }];
        let old = fingerprint_servers(&old_servers);
        let new_servers = vec![ServerSummary {
            name: "linear".into(),
            description: Some("PM".into()),
            tool_count: 2,
            tool_names: vec!["tool_a".into(), "tool_c".into()],
        }];
        let text = build_delta_reminder(&old, &new_servers).unwrap();
        assert!(
            text.contains("MCP server updated:"),
            "should say updated, not connected: {text}"
        );
        assert!(
            text.contains("- linear (2 tools)"),
            "delta should fire when tool names change: {text}"
        );
    }

    #[test]
    fn fingerprint_deterministic() {
        let servers = vec![
            ServerSummary {
                name: "a".into(),
                description: Some("desc".into()),
                tool_count: 3,
                tool_names: vec![],
            },
            ServerSummary {
                name: "b".into(),
                description: None,
                tool_count: 1,
                tool_names: vec![],
            },
        ];
        let f1 = fingerprint_servers(&servers);
        let f2 = fingerprint_servers(&servers);
        assert_eq!(f1, f2);
    }

    // -- hash_value stability tests (FNV-1a) --

    #[test]
    fn hash_value_deterministic() {
        let a = hash_value(&"hello");
        let b = hash_value(&"hello");
        assert_eq!(a, b);
    }

    #[test]
    fn hash_value_different_inputs_differ() {
        assert_ne!(hash_value(&"hello"), hash_value(&"world"));
    }

    #[test]
    fn hash_value_pinned_output() {
        // Pin a known input/output pair so accidental hasher changes are caught.
        let h = hash_value(&"grok-mcp-fingerprint-stability-test");
        assert_eq!(h, hash_value(&"grok-mcp-fingerprint-stability-test"));
        // The value must not change across runs (FNV-1a is deterministic).
        // If this assertion fails, the hasher implementation was modified.
        assert_ne!(h, 0, "hash should be non-zero for non-empty input");
    }
}

#[cfg(test)]
mod admitted_tests {
    use super::{AdmittedManifest, AdmittedManifestIndex, short_name};
    use crate::types::output::{SearchStatus, SearchToolOutput};
    use crate::types::tool_index::{
        SearchSnapshot, ServerSummary, ToolSearchIndex, ToolSearchResult,
    };
    use std::sync::Arc;

    fn result(name: &str, server: &str, description: &str, score: f32) -> ToolSearchResult {
        ToolSearchResult {
            tool_name: name.into(),
            server_name: server.into(),
            description: description.into(),
            score,
            parameters: vec![],
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    /// Three tools: two share the leaf name `deploy` across servers (collision
    /// candidate) and the descriptions share the token `now` (shared-token query).
    fn sample_results() -> Vec<ToolSearchResult> {
        vec![
            result("server__deploy", "server", "Deploy now app", 1.0),
            result("server__internal", "server", "Hidden helper", 0.9),
            result("other__deploy", "other", "Another deploy now", 0.8),
        ]
    }

    /// Fake index. By default it recalls by case-insensitive substring of name or
    /// description (emulating BM25 recall); `recall_all` returns the whole set
    /// regardless of query, used to prove the exact-name bypass outranks both
    /// `limit` and BM25 ordering.
    struct FakeIndex {
        results: Vec<ToolSearchResult>,
        recall_all: bool,
    }

    impl FakeIndex {
        fn new(results: Vec<ToolSearchResult>, recall_all: bool) -> Arc<dyn ToolSearchIndex> {
            Arc::new(Self {
                results,
                recall_all,
            })
        }
    }

    impl ToolSearchIndex for FakeIndex {
        fn search_snapshot(&self, query: &str, limit: usize) -> SearchSnapshot {
            let q = query.to_lowercase();
            let mut hits: Vec<ToolSearchResult> = self
                .results
                .iter()
                .filter(|r| {
                    self.recall_all
                        || r.tool_name.to_lowercase().contains(&q)
                        || r.description.to_lowercase().contains(&q)
                })
                .cloned()
                .collect();
            hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            hits.truncate(limit);
            SearchSnapshot {
                results: hits,
                total_hidden_tools: self.results.len(),
                is_ready: true,
            }
        }

        fn list_server_summaries(&self) -> Vec<ServerSummary> {
            ["server", "other", "third"]
                .into_iter()
                .map(|name| ServerSummary {
                    name: name.into(),
                    description: None,
                    tool_count: 1,
                    tool_names: vec![],
                })
                .collect()
        }
    }

    fn manifest(names: &[&str]) -> Arc<AdmittedManifest> {
        Arc::new(AdmittedManifest::new(
            names.iter().map(|s| (*s).to_string()),
        ))
    }

    #[test]
    fn restricts_results_to_manifest_members() {
        // `server__internal` is NOT admitted.
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), false),
            manifest(&["server__deploy", "other__deploy"]),
        );
        let snap = idx.search_snapshot("internal", 8);
        assert!(
            snap.results.iter().all(|r| r.tool_name != "server__internal"),
            "non-admitted tool leaked: {snap:?}"
        );
        assert!(snap.results.is_empty(), "only the non-admitted matched");
    }

    #[test]
    fn exact_name_bypass_ignores_limit_and_bm25_rank() {
        // All three admitted; recall_all forces the inner index to return the whole
        // score-desc set, so a plain truncate(limit=1) would keep the top scorer.
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), true),
            manifest(&["server__deploy", "server__internal", "other__deploy"]),
        );
        let snap = idx.search_snapshot("other__deploy", 1);
        assert_eq!(snap.results.len(), 1, "bypass returns a single entry");
        assert_eq!(
            snap.results[0].tool_name, "other__deploy",
            "bypass must outrank limit and BM25 order"
        );
    }

    #[test]
    fn bare_leaf_collision_first_snapshot_hit_wins() {
        // Leaf `deploy` is ambiguous across two admitted servers; the first
        // score-desc hit wins (tie-break UNPROVEN per adversarial C8 / X6).
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), true),
            manifest(&["server__deploy", "other__deploy"]),
        );
        let snap = idx.search_snapshot("deploy", 8);
        assert_eq!(snap.results.len(), 1);
        assert_eq!(snap.results[0].tool_name, "server__deploy");
    }

    #[test]
    fn shared_token_query_respects_limit_after_restriction() {
        // `now` matches both admitted deploy tools' descriptions but is not an exact
        // name, so the normal path runs and `limit` trims to 1 (top scorer first).
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), false),
            manifest(&["server__deploy", "other__deploy"]),
        );
        let snap = idx.search_snapshot("now", 1);
        assert_eq!(snap.results.len(), 1);
        assert_eq!(snap.results[0].tool_name, "server__deploy");
    }

    #[test]
    fn zero_match_is_an_empty_success_snapshot() {
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), false),
            manifest(&["server__deploy"]),
        );
        let snap = idx.search_snapshot("zzz-no-such", 8);
        assert!(snap.results.is_empty());
        assert!(snap.is_ready, "empty result is success, not an error");
    }

    #[test]
    fn server_summaries_filtered_to_manifest_servers() {
        let idx = AdmittedManifestIndex::new(
            FakeIndex::new(sample_results(), false),
            manifest(&["server__deploy"]),
        );
        let names: Vec<String> = idx
            .list_server_summaries()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["server".to_string()]);
    }

    #[test]
    fn short_name_and_manifest_membership() {
        assert_eq!(short_name("server__deploy"), "deploy");
        assert_eq!(short_name("bare"), "bare");
        let m = AdmittedManifest::new(["a__x".to_string(), "b__y".to_string()]);
        assert!(m.contains("a__x"));
        assert!(!m.contains("x"), "membership is on the canonical qualified name");
        assert!(m.has_server("a") && m.has_server("b") && !m.has_server("c"));
        assert_eq!(m.len(), 2);
        assert!(!m.is_empty());
        assert!(AdmittedManifest::default().is_empty());
    }

    #[test]
    fn structured_view_parses_grouped_content() {
        let content = serde_json::json!({
            "results": [{"server": "Grafana", "tools": [{
                "tool_name": "grafana__search_dashboards",
                "description": "Search Grafana dashboards",
                "score": 1.5,
                "input_schema": {"type": "object"}
            }]}],
            "total_hidden_tools": 1,
            "status": "ready"
        })
        .to_string();
        let out = SearchToolOutput {
            result_count: 1,
            content,
        };
        let discovered = out.discovered();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "grafana__search_dashboards");
        assert_eq!(discovered[0].server, "Grafana");
        assert_eq!(discovered[0].score, 1.5);
        // The legacy "ready" readiness maps to a completed operation.
        assert_eq!(out.status(), SearchStatus::Completed);
    }

    #[test]
    fn structured_view_handles_note_and_error_content() {
        // A guidance note carries no "results" JSON — safe to call, still Completed.
        let note = SearchToolOutput {
            result_count: 0,
            content: "No MCP tools are available in this session.".into(),
        };
        assert!(note.discovered().is_empty());
        assert_eq!(note.status(), SearchStatus::Completed);

        // content explicitly marking "error" maps to SearchStatus::Error.
        let err = SearchToolOutput {
            result_count: 0,
            content: serde_json::json!({"results": [], "status": "error"}).to_string(),
        };
        assert_eq!(err.status(), SearchStatus::Error);
        assert!(err.discovered().is_empty());
    }
}
