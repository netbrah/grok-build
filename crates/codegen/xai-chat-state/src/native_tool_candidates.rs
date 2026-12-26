//! Owned, nonserialized tool inputs for a bound request build.

use std::collections::BTreeSet;

use xai_grok_sampling_types::{
    ApiBackend, SamplingConfig, ToolExposure, ToolSpec, catalog_key_from_mcp_namespace,
    hosted_mcp_combined_len, hosted_mcp_name_within_budget, mcp_namespace_for_server,
    split_mcp_catalog_key,
};

/// One MCP member omitted from an eligible hosted-search namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedMcpNameDrop {
    pub server_name: String,
    pub tool_name: String,
    pub reason: String,
}

/// Emits each `(server, tool)` once per catalog generation.
#[derive(Debug, Default)]
pub struct HostedMcpDropLedger {
    generation: u64,
    seen: BTreeSet<(String, String)>,
}

impl HostedMcpDropLedger {
    /// A generation change clears the set, so the same over-budget tool is
    /// named again after `tools/list_changed` even when its bytes are unchanged.
    pub fn observe(
        &mut self,
        generation: u64,
        drops: &[HostedMcpNameDrop],
    ) -> Vec<HostedMcpNameDrop> {
        if self.generation != generation {
            self.generation = generation;
            self.seen.clear();
        }
        let mut fresh = Vec::new();
        for notice in drops {
            let key = (notice.server_name.clone(), notice.tool_name.clone());
            if self.seen.insert(key) {
                fresh.push(notice.clone());
            }
        }
        fresh
    }
}

fn colliding_namespace_servers(
    specs: &[ToolSpec],
    mcp_membership: &BTreeSet<String>,
) -> BTreeSet<String> {
    let occupied: BTreeSet<&str> = specs
        .iter()
        .filter(|spec| !mcp_membership.contains(&spec.name))
        .map(|spec| spec.name.as_str())
        .collect();
    let mut dropped = BTreeSet::new();
    for spec in specs {
        if !mcp_membership.contains(&spec.name) {
            continue;
        }
        let Some((server, _)) = split_mcp_catalog_key(&spec.name) else {
            continue;
        };
        let namespace = mcp_namespace_for_server(server);
        if occupied.contains(namespace.as_str()) {
            dropped.insert(server.to_owned());
        }
    }
    dropped
}

fn admit_hosted_mcp_member(
    catalog_key: &str,
    dropped_servers: &BTreeSet<String>,
) -> Result<String, HostedMcpNameDrop> {
    let Some((server, tool)) = split_mcp_catalog_key(catalog_key) else {
        return Err(HostedMcpNameDrop {
            server_name: String::new(),
            tool_name: catalog_key.to_owned(),
            reason: "MCP catalog key is not server__tool".to_owned(),
        });
    };
    if dropped_servers.contains(server) {
        return Err(HostedMcpNameDrop {
            server_name: server.to_owned(),
            tool_name: tool.to_owned(),
            reason: format!("namespace name {} collides on hosted-search rows", mcp_namespace_for_server(server)),
        });
    }
    if !hosted_mcp_name_within_budget(server, tool) {
        let len = hosted_mcp_combined_len(server, tool);
        return Err(HostedMcpNameDrop {
            server_name: server.to_owned(),
            tool_name: tool.to_owned(),
            reason: format!("combined namespace+name length {len} > 128 on hosted-search rows"),
        });
    }
    let namespace = mcp_namespace_for_server(server);
    if catalog_key_from_mcp_namespace(&namespace, tool).as_deref() != Some(catalog_key) {
        return Err(HostedMcpNameDrop {
            server_name: server.to_owned(),
            tool_name: tool.to_owned(),
            reason: "MCP catalog key failed namespace validation".to_owned(),
        });
    }
    Ok(namespace)
}

#[derive(Debug, Clone)]
pub struct NativeToolCandidates {
    pub(crate) specs: Vec<ToolSpec>,
    pub(crate) mcp_membership: BTreeSet<String>,
    native_inputs: Option<
        std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
        >,
    >,
    /// Explicitly captured requirement/intent for one bound build. `None` means
    /// UNCAPTURED transport input, which is not `Inactive`; the guarded build
    /// entrypoint refuses it. It lives beside, never inside, `native_inputs`.
    history_entry: Option<crate::types::NativeHistoryEntry>,
    messages_variant: Option<Box<Self>>,
    /// Bumped on MCP connect, reconnect, `tools/list_changed`, and disconnect.
    /// Drop notices fire once per value, not once per request.
    catalog_generation: u64,
}

impl NativeToolCandidates {
    /// The specs this build will declare. The native-history predicate reads this
    /// list once, through `has_searchable_tools`, and does not invent a second surface.
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// Preserve prepared builtin specs without adding MCP membership.
    pub fn builtins_only(specs: Vec<ToolSpec>) -> Self {
        Self {
            specs,
            mcp_membership: BTreeSet::new(),
            native_inputs: None,
            history_entry: None,
            messages_variant: None,
            catalog_generation: 0,
        }
    }

    /// The shell supplies membership from its qualified, typed MCP snapshot.
    pub fn with_mcp_membership(specs: Vec<ToolSpec>, mcp_membership: BTreeSet<String>) -> Self {
        Self {
            specs,
            mcp_membership,
            native_inputs: None,
            history_entry: None,
            messages_variant: None,
            catalog_generation: 0,
        }
    }

    /// Stamp the session's MCP catalog generation onto this snapshot and its Messages variant.
    #[must_use]
    pub fn with_catalog_generation(mut self, generation: u64) -> Self {
        self.catalog_generation = generation;
        if let Some(variant) = self.messages_variant.as_mut() {
            variant.catalog_generation = generation;
        }
        self
    }

    #[must_use]
    pub fn catalog_generation(&self) -> u64 {
        self.catalog_generation
    }

    /// Attach the same snapshot's inline-only declaration form; the root keeps its captured history entry.
    pub fn with_messages_variant(mut self, variant: Self) -> Self {
        self.messages_variant = Some(Box::new(variant));
        self
    }

    /// Select MCP exposure using the captured request row.
    pub fn select_for_row(self, config: &SamplingConfig) -> Vec<ToolSpec> {
        self.select_with_identity(config).0
    }

    /// Drop named tools and keep the eligible-input positions aligned.
    pub fn without_names(self, names: &[&str]) -> Self {
        let positions: Vec<usize> = self
            .specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| !names.contains(&spec.name.as_str()))
            .map(|(position, _)| position)
            .collect();
        self.filter_positions(&positions)
    }

    /// Transform prepared specs, preserving membership only for surviving tools.
    pub fn map_specs(self, mut transform: impl FnMut(Vec<ToolSpec>) -> Vec<ToolSpec>) -> Self {
        self.map_specs_inner(&mut transform)
    }

    fn map_specs_inner(
        mut self,
        transform: &mut dyn FnMut(Vec<ToolSpec>) -> Vec<ToolSpec>,
    ) -> Self {
        if let Some(variant) = self.messages_variant.take() {
            self.messages_variant = Some(Box::new(variant.map_specs_inner(transform)));
        }
        self.specs = transform(self.specs);
        self.native_inputs = None;
        // `history_entry` is deliberately untouched: an arbitrary spec map may
        // drop the identity backing, but it never erases a captured decision.
        let surviving_names: BTreeSet<_> =
            self.specs.iter().map(|spec| spec.name.as_str()).collect();
        self.mcp_membership
            .retain(|name| surviving_names.contains(name.as_str()));
        self
    }
    /// Preserve the shell-owned envelope without interpreting tool namespaces.
    pub fn with_native_inputs(
        mut self,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
    ) -> Self {
        self.native_inputs = inputs
            .and_then(|inputs| inputs.with_appended(&self.specs).ok())
            .map(std::sync::Arc::new);
        self
    }

    /// Attach the explicitly captured entry exactly once. A second attachment,
    /// even the same value, refuses: the capture is write-once per build.
    pub fn with_history_entry(
        mut self,
        entry: crate::types::NativeHistoryEntry,
    ) -> Result<Self, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        if self.history_entry.is_some() {
            return Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::InvalidReference);
        }
        self.history_entry = Some(entry);
        Ok(self)
    }

    /// The captured entry, or a refusal when nothing was captured. The refusal is
    /// not `Inactive` — callers must not collapse the two.
    pub fn history_entry(
        &self,
    ) -> Result<
        &crate::types::NativeHistoryEntry,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.history_entry.as_ref().ok_or(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Incomplete,
        )
    }

    /// Fork transfer: consume the candidates, keep the captured entry
    /// byte-for-byte, and drop membership and identity for the new specs.
    pub fn replace_specs_without_identity(self, specs: Vec<ToolSpec>) -> Self {
        Self {
            specs,
            mcp_membership: BTreeSet::new(),
            native_inputs: None,
            history_entry: self.history_entry,
            messages_variant: None,
            catalog_generation: self.catalog_generation,
        }
    }

    /// Transfer projected declarations without replacing the caller's captured history entry.
    pub fn replace_declarations(self, mut projected: Self) -> Self {
        projected.history_entry = self.history_entry;
        projected
    }

    /// Guarded bound-build entrypoint: the row selection plus the retained
    /// captured entry. Refuses when nothing was captured, before any effect.
    pub fn select_for_bound_build(
        self,
        config: &SamplingConfig,
    ) -> Result<
        (
            Vec<ToolSpec>,
            Option<
                std::sync::Arc<
                    xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
                >,
            >,
            crate::types::NativeHistoryEntry,
            u64,
            Vec<HostedMcpNameDrop>,
        ),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    >{
        let entry = self.history_entry().cloned()?;
        let generation = self.catalog_generation();
        let (specs, identity, drops) = self.select_with_drops(config);
        Ok((specs, identity, entry, generation, drops))
    }

    pub fn select_with_identity(
        self,
        config: &SamplingConfig,
    ) -> (
        Vec<ToolSpec>,
        Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
    ) {
        let (specs, identity, _) = self.select_with_drops(config);
        (specs, identity)
    }

    /// Same selection as [`Self::select_with_identity`], plus the members dropped
    /// by the hosted-search name budget or a namespace-name collision.
    pub fn select_with_drops(
        mut self,
        config: &SamplingConfig,
    ) -> (
        Vec<ToolSpec>,
        Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
        Vec<HostedMcpNameDrop>,
    ) {
        if config.api_backend == ApiBackend::Messages
            && let Some(variant) = self.messages_variant.take()
        {
            self = *variant;
        }
        let eligible = config.mcp_namespace_defer_eligible();
        // Retain the permission-filtered registry on the request copy for
        // every client wire. The send projection controls which schemas are
        // actually declared. Hosted rows retain their namespace admission.
        let include_mcp = config.tool_search != xai_grok_sampling_types::ToolSearchMode::Server
            || config.api_backend == ApiBackend::Messages
            || eligible;
        let dropped_servers = if eligible {
            colliding_namespace_servers(&self.specs, &self.mcp_membership)
        } else {
            BTreeSet::new()
        };
        let mut positions = Vec::new();
        let mut specs = Vec::new();
        let mut drops = Vec::new();
        for (position, mut spec) in self.specs.into_iter().enumerate() {
            if self.mcp_membership.contains(&spec.name) {
                if !include_mcp {
                    continue;
                }
                if eligible {
                    match admit_hosted_mcp_member(&spec.name, &dropped_servers) {
                        Ok(namespace) => {
                            spec.namespace = Some(namespace);
                            spec.exposure = ToolExposure::Deferred;
                        }
                        Err(notice) => {
                            drops.push(notice);
                            continue;
                        }
                    }
                } else {
                    spec.exposure = ToolExposure::Deferred;
                }
            }
            positions.push(position);
            specs.push(spec);
        }
        let inputs = self
            .native_inputs
            .and_then(|inputs| {
                let selected = inputs.select_exposure(&positions, &specs).ok()?;
                if config.api_backend == ApiBackend::Messages
                    && xai_grok_sampling_types::SearchAdmission::for_row(
                        config.supports_search_tool,
                        &specs,
                    )
                    .admitted()
                {
                    selected.for_messages_carrier(&mut specs).ok()
                } else {
                    Some(selected)
                }
            })
            .map(std::sync::Arc::new);
        (specs, inputs, drops)
    }

    pub fn filter_positions(mut self, positions: &[usize]) -> Self {
        if let Some(variant) = self.messages_variant.take() {
            self.messages_variant = Some(Box::new(variant.filter_positions(positions)));
        }
        let specs: Option<Vec<_>> = positions
            .iter()
            .map(|position| self.specs.get(*position).cloned())
            .collect();
        if let Some(specs) = specs {
            self.native_inputs = self
                .native_inputs
                .and_then(|inputs| inputs.select(positions, &specs).ok())
                .map(std::sync::Arc::new);
            self.specs = specs;
            let names: BTreeSet<_> = self.specs.iter().map(|spec| spec.name.as_str()).collect();
            self.mcp_membership
                .retain(|name| names.contains(name.as_str()));
        } else {
            self.native_inputs = None;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use xai_grok_sampling_types::{ApiBackend, ToolExposure};

    use super::*;

    #[test]
    fn native_identity_companion_tracks_surviving_specs() {
        use crate::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let (builtins, mcp) = prepared_specs();
        let specs: Vec<_> = builtins.iter().chain(&mcp).cloned().collect();
        let entries = specs
            .iter()
            .enumerate()
            .map(|(position, spec)| {
                let (kind, namespace, child) = if position < builtins.len() {
                    (
                        NativeNamespaceKind::GrokBuild,
                        "grok_build",
                        spec.name.as_str(),
                    )
                } else {
                    let (namespace, child) = spec.name.split_once("__").unwrap();
                    (NativeNamespaceKind::Mcp, namespace, child)
                };
                let schema = encode_native(&spec.parameters, NATIVE_SOURCE_BYTES).unwrap();
                NativeEligibleEntry::checked(
                    position,
                    kind,
                    namespace.into(),
                    child.into(),
                    spec.clone(),
                    schema.clone().into(),
                    digest(&schema),
                )
                .unwrap()
            })
            .collect();
        let inputs =
            std::sync::Arc::new(NativeEligibleInputs::checked(entries, specs.len()).unwrap());
        let candidates = candidates(&builtins, &mcp).with_native_inputs(Some(inputs.clone()));
        let mut config: SamplingConfig = serde_json::from_value(json!({
            "base_url":"https://u3.invalid", "model":"u3", "context_window":128000,
            "api_backend":"messages", "supports_search_tool":true
        }))
        .unwrap();
        let (selected, identity) = candidates.clone().select_with_identity(&config);
        let identity = identity.unwrap();
        assert!(identity.matches_specs(&selected));
        assert_eq!(identity.entries().len(), specs.len());
        assert_eq!(
            identity.entries()[2].namespace_kind(),
            NativeNamespaceKind::Mcp
        );
        assert_eq!(identity.entries()[2].qualified_namespace(), "alpha");
        assert_eq!(identity.entries()[2].child_name(), "lookup");
        assert_eq!(
            identity.entries()[2].schema_bytes(),
            serde_json::to_vec(&mcp[0].parameters).unwrap()
        );
        assert_eq!(
            identity.entries()[2].declaration().exposure,
            ToolExposure::Deferred
        );
        let (reordered, identity) = candidates
            .clone()
            .filter_positions(&[3, 0, 2])
            .select_with_identity(&config);
        let identity = identity.unwrap();
        assert!(identity.matches_specs(&reordered));
        assert_eq!(
            identity
                .entries()
                .iter()
                .map(|entry| (entry.position(), entry.child_name()))
                .collect::<Vec<_>>(),
            vec![(0, "fetch"), (1, "z_builtin"), (2, "lookup")]
        );
        assert_eq!(
            identity.entries()[0].schema_digest(),
            inputs.entries()[3].schema_digest()
        );
        let (_, ambiguous) = candidates
            .clone()
            .filter_positions(&[2, 2])
            .select_with_identity(&config);
        assert!(
            ambiguous.is_none(),
            "duplicate original positions cannot inherit identity"
        );
        let mut appended = specs.clone();
        appended.push(mcp[0].clone());
        let appended_inputs = inputs.with_appended(&appended).unwrap();
        assert!(appended_inputs.matches_specs(&appended));
        assert_eq!(appended_inputs.entries().len(), specs.len());
        assert!(
            !appended_inputs
                .entries()
                .iter()
                .any(|entry| entry.position() == specs.len())
        );
        let (_, mapped) = candidates
            .clone()
            .map_specs(|mut values| {
                values.push(values[2].clone());
                values
            })
            .select_with_identity(&config);
        assert!(
            mapped.is_none(),
            "arbitrary maps cannot back appended equal-valued stubs"
        );
        for change in 0..3 {
            let mut changed = specs.clone();
            match change {
                0 => changed[2].parameters["properties"]["query"]["default"] = json!("changed"),
                1 => changed[2].description = Some("changed declaration".into()),
                _ => changed[2].parameters["description"] = json!("changed schema description"),
            }
            let filtered = inputs
                .select(&(0..specs.len()).collect::<Vec<_>>(), &changed)
                .unwrap();
            assert_eq!(filtered.entries().len(), specs.len() - 1);
            assert!(!filtered.entries().iter().any(|entry| entry.position() == 2));
        }
        config.supports_search_tool = false;
        let (selected, identity) = candidates.select_with_identity(&config);
        assert_eq!(selected.len(), specs.len());
        assert!(selected.iter().skip(builtins.len()).all(|t| t.exposure == ToolExposure::Deferred));
        assert!(identity.unwrap().matches_specs(&selected));
        let empty = inputs.select(&[], &[]).unwrap();
        assert!(empty.entries().is_empty());
        assert!(empty.matches_specs(&[]));
        let (_, legacy) = NativeToolCandidates::builtins_only(specs).select_with_identity(&config);
        assert!(legacy.is_none());
        assert!(!format!("{inputs:?}").contains("alpha__lookup"));
    }

    fn prepared_specs() -> (Vec<ToolSpec>, Vec<ToolSpec>) {
        let builtins = vec![
            ToolSpec {
                name: "z_builtin".into(),
                description: None,
                parameters: json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false,
                }),
                exposure: ToolExposure::Immediate,

                namespace: None,
            },
            ToolSpec {
                name: "operator__deferred".into(),
                description: Some("Operator-prepared deferred builtin".into()),
                parameters: json!({
                    "type": "object",
                    "properties": {"enabled": {"type": "boolean", "default": true}},
                    "required": [],
                    "additionalProperties": false,
                }),
                exposure: ToolExposure::Deferred,

                namespace: None,
            },
        ];
        let mcp = vec![
            ToolSpec {
                name: "alpha__lookup".into(),
                description: Some("Qualified lookup candidate".into()),
                parameters: json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"],
                    "additionalProperties": false,
                }),
                exposure: ToolExposure::Immediate,

                namespace: None,
            },
            ToolSpec {
                name: "zeta__fetch".into(),
                description: Some("Qualified fetch candidate".into()),
                parameters: json!({
                    "type": "object",
                    "properties": {"url": {"type": "string"}, "limit": {"type": "integer"}},
                    "required": ["url"],
                    "additionalProperties": false,
                }),
                exposure: ToolExposure::Immediate,

                namespace: None,
            },
        ];
        (builtins, mcp)
    }

    fn candidates(builtins: &[ToolSpec], mcp: &[ToolSpec]) -> NativeToolCandidates {
        let mut specs = builtins.to_vec();
        specs.extend_from_slice(mcp);
        NativeToolCandidates::with_mcp_membership(
            specs,
            mcp.iter().map(|spec| spec.name.clone()).collect(),
        )
    }

    fn assert_selection_matrix(
        candidates: &NativeToolCandidates,
        admitted: &[ToolSpec],
        _excluded: &[ToolSpec],
        context: &str,
    ) {
        for (api_backend, supports_search_tool, expected) in [
            (ApiBackend::Messages, true, admitted),
            (ApiBackend::Messages, false, admitted),
            (ApiBackend::Responses, true, admitted),
            (ApiBackend::Responses, false, admitted),
            (ApiBackend::ChatCompletions, true, admitted),
            (ApiBackend::ChatCompletions, false, admitted),
        ] {
            let config = SamplingConfig {
                api_backend,
                supports_search_tool,
                tool_search: Default::default(),
                tool_search_variants: None,
                base_url: "https://row.invalid/v1".into(),
                mtls_cert_dir: None,
                model: "candidate-test".into(),
                max_request_bytes: None,
                reasoning_summary: None,
                max_completion_tokens: None,
                temperature: None,
                top_p: None,
                max_retries: None,
                rate_limit_retry_threshold: None,
                extra_headers: Default::default(),
                conversation_group_id: None,
                query_params: Default::default(),
                env_http_headers: Default::default(),
                context_window: std::num::NonZeroU64::new(128_000).unwrap(),
                reasoning_effort: None,
                ultra_wire_effort: None,
                stream_tool_calls: None,
                cache_ttl: None,
                thinking_replay: None,
                top_k: None,
                stop_sequences: None,
                disable_parallel_tool_use: None,
                tool_cache_breakpoint: None,
                server_tools: None,
                mcp_servers: None,
                mcp_toolset_server: None,
                responses_dialect: None,
            };
            let selected = candidates.clone().select_for_row(&config);
            assert_eq!(
                serde_json::to_value(&selected).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "{context}: {:?}, supports_search_tool={supports_search_tool}",
                config.api_backend,
            );
        }
    }

    #[test]
    fn typed_candidates_keep_deferred_registry_for_every_client_wire() {
        let (builtins, mcp) = prepared_specs();
        let candidates = candidates(&builtins, &mcp);
        let mut admitted = builtins.clone();
        admitted.extend(mcp.into_iter().map(|mut spec| {
            spec.exposure = ToolExposure::Deferred;
            spec
        }));
        assert_selection_matrix(
            &candidates,
            &admitted,
            &builtins,
            "opaque membership selection preserves the ordered complete specs",
        );
    }

    #[test]
    fn builtin_candidates_have_empty_membership() {
        let (mut builtins, qualified_names) = prepared_specs();
        builtins.extend(qualified_names);
        assert_selection_matrix(
            &NativeToolCandidates::builtins_only(builtins.clone()),
            &builtins,
            &builtins,
            "bare specs never acquire membership from names or exposure",
        );
        assert_selection_matrix(
            &NativeToolCandidates::builtins_only(Vec::new()),
            &[],
            &[],
            "empty builtin input stays empty",
        );
    }

    #[test]
    fn selection_preserves_non_mcp_preparation_snapshot() {
        let (builtins, mcp) = prepared_specs();
        let structured_output = ToolSpec {
            name: "structured_output".into(),
            description: Some("Prepared structured answer".into()),
            parameters: json!({
                "type": "object",
                "properties": {"answer": {"type": "array", "items": {"type": "integer"}}},
                "required": ["answer"],
                "additionalProperties": false,
            }),
            exposure: ToolExposure::Immediate,

            namespace: None,
        };
        let filtered = candidates(&builtins, &mcp).map_specs(|mut specs| {
            specs.retain(|spec| spec.name != mcp[1].name);
            specs.push(structured_output.clone());
            specs
        });
        let mut survivor = mcp[0].clone();
        survivor.exposure = ToolExposure::Deferred;
        let mut admitted = builtins.clone();
        admitted.extend([survivor, structured_output.clone()]);
        let mut excluded = builtins;
        excluded.push(structured_output);
        assert_selection_matrix(
            &filtered,
            &admitted,
            &excluded,
            "filtered survivor and appended structured output preserve the snapshot",
        );

        let replacement = ToolSpec {
            name: mcp[1].name.clone(),
            description: Some("Non-MCP reuse after membership was removed".into()),
            parameters: json!({
                "type": "object",
                "properties": {"confirmed": {"type": "boolean"}},
                "required": ["confirmed"],
                "additionalProperties": false,
            }),
            exposure: ToolExposure::Immediate,

            namespace: None,
        };
        let reused_name = filtered.map_specs(|mut specs| {
            specs.push(replacement.clone());
            specs
        });
        admitted.push(replacement.clone());
        excluded.push(replacement);
        assert_selection_matrix(
            &reused_name,
            &admitted,
            &excluded,
            "pruned membership stays pruned when a later non-MCP spec reuses its name",
        );
    }

    fn row(dialect: Option<xai_grok_sampling_types::ResponsesReplayDialect>, mode: xai_grok_sampling_types::ToolSearchMode, model: &str) -> SamplingConfig {
        SamplingConfig {
            api_backend: ApiBackend::Responses,
            supports_search_tool: false,
            tool_search: mode,
            responses_dialect: dialect,
            model: model.to_owned(),
            base_url: "https://row.invalid/v1".into(),
            ..Default::default()
        }
    }

    fn mcp_spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: Some(format!("{name} description")),
            parameters: json!({"type": "object", "properties": {}}),
            exposure: ToolExposure::Immediate,
            namespace: None,
        }
    }

    fn bridge_specs() -> Vec<ToolSpec> {
        vec![mcp_spec("search_tool"), mcp_spec("use_tool"), mcp_spec("read_file")]
    }

    fn select_named(
        specs: Vec<ToolSpec>,
        members: &[&str],
        config: &SamplingConfig,
    ) -> (Vec<ToolSpec>, Vec<HostedMcpNameDrop>) {
        let membership = members.iter().map(|name| (*name).to_owned()).collect();
        let (selected, _, drops) =
            NativeToolCandidates::with_mcp_membership(specs, membership).select_with_drops(config);
        (selected, drops)
    }

    #[test]
    fn eligible_codex_server_stamps_namespaces_and_defers_members() {
        let mut specs = bridge_specs();
        specs.push(mcp_spec("crm__list"));
        specs.push(mcp_spec("ops__ping"));
        let config = row(
            Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex),
            xai_grok_sampling_types::ToolSearchMode::Server,
            "gpt-oss-120b",
        );
        assert!(config.mcp_namespace_defer_eligible());
        let (selected, drops) = select_named(specs, &["crm__list", "ops__ping"], &config);
        assert!(drops.is_empty());
        let crm = selected.iter().find(|spec| spec.name == "crm__list").expect("crm");
        assert_eq!(crm.namespace.as_deref(), Some("mcp__crm"));
        assert_eq!(crm.exposure, ToolExposure::Deferred);
        let ops = selected.iter().find(|spec| spec.name == "ops__ping").expect("ops");
        assert_eq!(ops.namespace.as_deref(), Some("mcp__ops"));
        assert!(selected.iter().any(|spec| spec.name == "search_tool" && spec.namespace.is_none()));
    }

    #[test]
    fn only_ineligible_hosted_rows_omit_the_registry() {
        let mut specs = bridge_specs();
        specs.push(mcp_spec("crm__list"));
        let cases = [
            row(Some(xai_grok_sampling_types::ResponsesReplayDialect::Xai), xai_grok_sampling_types::ToolSearchMode::Server, "grok-row"),
            row(Some(xai_grok_sampling_types::ResponsesReplayDialect::Other), xai_grok_sampling_types::ToolSearchMode::Server, "strict-row"),
            row(None, xai_grok_sampling_types::ToolSearchMode::Server, "unset-row"),
            row(Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex), xai_grok_sampling_types::ToolSearchMode::Client, "gpt-oss-120b"),
            row(Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex), xai_grok_sampling_types::ToolSearchMode::Off, "gpt-oss-120b"),
        ];
        for config in cases {
            assert!(!config.mcp_namespace_defer_eligible(), "{}", config.model);
            let (selected, drops) = select_named(specs.clone(), &["crm__list"], &config);
            assert!(drops.is_empty());
            assert!(selected.iter().all(|spec| spec.namespace.is_none()));
            assert_eq!(
                selected.iter().any(|spec| spec.name == "crm__list" && spec.exposure == ToolExposure::Deferred),
                config.tool_search != xai_grok_sampling_types::ToolSearchMode::Server,
            );
            assert!(selected.iter().any(|spec| spec.name == "search_tool"));
            assert!(selected.iter().any(|spec| spec.name == "use_tool"));
        }
    }

    #[test]
    fn namespace_name_collision_drops_the_server() {
        let mut specs = bridge_specs();
        specs.push(mcp_spec("mcp__crm"));
        specs.push(mcp_spec("crm__list"));
        specs.push(mcp_spec("crm__get"));
        let config = row(
            Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex),
            xai_grok_sampling_types::ToolSearchMode::Server,
            "codex-row",
        );
        let (selected, drops) = select_named(specs, &["crm__list", "crm__get"], &config);
        assert!(selected.iter().all(|spec| spec.name != "crm__list" && spec.name != "crm__get"));
        assert!(selected.iter().any(|spec| spec.name == "mcp__crm"));
        assert_eq!(drops.len(), 2);
        assert!(selected.iter().all(|spec| spec.namespace.is_none()));
    }

    #[test]
    fn hosted_name_budget_keeps_127_and_128_and_drops_129_once_per_generation() {
        let kept_127 = "a".repeat(119);
        let kept_128 = "b".repeat(120);
        let dropped_129 = "c".repeat(121);
        let overflow_server = "d".repeat(124);
        let name_127 = format!("crm__{kept_127}");
        let name_128 = format!("crm__{kept_128}");
        let name_129 = format!("crm__{dropped_129}");
        let name_overflow = format!("{overflow_server}__t");
        let mut specs = bridge_specs();
        specs.push(mcp_spec(&name_127));
        specs.push(mcp_spec(&name_128));
        specs.push(mcp_spec(&name_129));
        specs.push(mcp_spec(&name_overflow));
        specs.push(mcp_spec("bad.server__tool"));
        let config = row(
            Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex),
            xai_grok_sampling_types::ToolSearchMode::Server,
            "codex-row",
        );
        let (selected, drops) = select_named(
            specs,
            &[
                name_127.as_str(),
                name_128.as_str(),
                name_129.as_str(),
                name_overflow.as_str(),
                "bad.server__tool",
            ],
            &config,
        );
        assert!(selected.iter().any(|spec| spec.name == format!("crm__{kept_127}") && spec.namespace.as_deref() == Some("mcp__crm")));
        assert!(selected.iter().any(|spec| spec.name == format!("crm__{kept_128}")));
        assert!(selected.iter().all(|spec| !spec.name.ends_with(&dropped_129)));
        assert!(selected.iter().all(|spec| !spec.name.starts_with(&overflow_server)));
        assert!(selected.iter().all(|spec| spec.name != "bad.server__tool"));
        assert!(drops.iter().any(|drop| drop.tool_name == dropped_129 && drop.reason.contains("129 > 128")));
        assert!(drops.iter().any(|drop| drop.server_name == overflow_server));
        assert!(drops.iter().any(|drop| drop.tool_name == "tool" && drop.reason.contains("validation")));

        let only = vec![mcp_spec("search_tool"), mcp_spec("use_tool"), mcp_spec(&format!("crm__{dropped_129}"))];
        let dropped_name = format!("crm__{dropped_129}");
        let (only_selected, only_drops) = select_named(only, &[dropped_name.as_str()], &config);
        assert_eq!(only_drops.len(), 1);
        assert!(only_selected.iter().all(|spec| spec.namespace.is_none()));
        assert!(only_selected.iter().any(|spec| spec.name == "search_tool"));

        let mut ledger = HostedMcpDropLedger::default();
        assert_eq!(ledger.observe(7, &only_drops).len(), 1);
        assert!(ledger.observe(7, &only_drops).is_empty());
        assert!(ledger.observe(7, &only_drops).is_empty());
        assert_eq!(ledger.observe(8, &only_drops).len(), 1);
        assert!(ledger.observe(8, &only_drops).is_empty());
    }
}
