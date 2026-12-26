// P1 param-gate shared logic (apex-ayl.130 ZC-PARAMSCHEMA-GATE-1).
//
// Compiled into two contexts:
//   - `build.rs` — the compile-time gate (param drift = build failure);
//   - the `#[cfg(test)]` selftest — runs the same logic against real and
//     mutated schemas and asserts the expected failures.
//
// The host build and tests deserialize the same wire types as the sampler.
//
// Source of truth: `crates/codegen/xai-grok-shell/config.schema.json`
// (the sibling Python gate, apex-ayl.128, reads the same schema).

use serde_json::Value;

/// The struct whose fields the gate pins against the schema.
pub const STRUCT_NAME: &str = "DefaultModelEntry";

/// Struct fields allowed WITHOUT a `ConfigModelOverride` schema definition:
/// - `id`: row identity — config rows are keyed by the `[model.<id>]` table
///   name, so the schema has no `id` property;
/// - `max_input_tokens` / `max_output_tokens`: generated cap aliases (the
///   proxy's `/model_group/info` naming, see the `DefaultModelEntry` doc) —
///   the schema intentionally defines no aliases.
pub const STRUCT_ONLY_ALLOWED: &[&str] = &["id", "max_input_tokens", "max_output_tokens"];

/// `ConfigModelOverride` schema properties intentionally NOT modeled by
/// `DefaultModelEntry` (the config-only surface: credentials are forbidden
/// on baked rows, transport/sampling fields are resolver-level config).
///
/// Maintenance contract (fail-closed drift, apex-ayl.126): when a new
/// `[model.<id>]` field lands in `ConfigModelOverride`, either model it in
/// `DefaultModelEntry` (if the catalog row should carry it) or classify it
/// here with a reason. Unclassified additions fail the build.
pub const SCHEMA_ONLY_ALLOWED: &[&str] = &[
    // Credential / identity — never baked (Python gate forbids in overlays).
    "api_key",
    "auth_provider",
    "env_key",
    "mtls_cert_dir",
    // Transport / routing — session-level config, not row curation.
    "agent_type",
    "api_base_url",
    "env_http_headers",
    "model_provider",
    "query_params",
    // Sampling / session behavior — config.toml resolver level.
    "disable_parallel_tool_use",
    // Responses summary policy is an operator request override.
    "reasoning_summary",
    "stop_sequences",
    "stream_tool_calls",
    "temperature",
    // Messages-wire replay policy (MSGW-THINKREPLAY-1, apex-ayl.108.1) — per-user
    // closed-set knob {None, "off"}; no baked per-model default (SDD D2: no
    // model-specific behavior in the harness; the row key resolves in config).
    "thinking_replay",
    "tools_cache_breakpoint",
    "top_k",
    "top_p",
    "use_concise",
    // Retry / limit tuning.
    "inference_idle_timeout_secs",
    // Request-body budget, not a provider token cap.
    "max_request_bytes",
    "max_retries",
    "rate_limit_retry_threshold",
    "subagent_rate_limit_max_attempts",
    // Display / visibility.
    "hidden",
    // Config notice override; the embedded catalog carries no notice payload.
    "notice",
    "show_model_fingerprint",
    "supported_in_api",
    // MCP tool-set bindings remain config-only.
    "mcp_servers",
    "mcp_toolset_server",
    // Hosted tool search deferral (apex-waj.86, S3a) — the operator's per-row
    // list of tool NAMES to withhold (`defer_loading`) on the admitted route.
    // Probe-evidence driven: no model ships with tools pre-withheld, so it is
    // never a baked catalog parameter (the `ModelInfo` default is empty and is
    // `skip_serializing_if = is_empty`). Config-only, like the sampling knobs.
    "deferred_tools",
    // Responses content-part rewrite (opt-in only). No shipped baked row is
    // on a text-only shim, so the catalog default stays false and the flag
    // is set from config.toml `[model.<id>]` when a shim still needs "text".
    "normalize_content_types",
];

/// `struct ∩ schema` members excluded from the curation-required set:
/// - `model`: row identity (the config table name);
/// - `description`: free-form prose, explicitly optional in curation;
/// - `context_window` / `max_completion_tokens`: C-class generated caps —
///   the proxy is truth (the Python gate forbids them on on-proxy overlay
///   rows, `FORBIDDEN_OVERLAY_FIELDS`);
/// - `auth_scheme`: optional credential transport; absent preserves the
///   resolver's bearer default without a catalog-wide null field.
pub const CATALOG_REQUIRED_EXCLUDES: &[&str] = &[
    "model",
    "description",
    "context_window",
    "max_completion_tokens",
    "auth_scheme",
    // Per-row tool search mode. Absent means off, or the legacy
    // `supports_search_tool` mapping when that flag is set. Not
    // curation-required: spelling the key on every baked row would rewrite
    // the catalogue, and grok rows ship off through that absence.
    "tool_search",
    // Optional per-row menus and native transport settings.
    "context_windows",
    "base_url",
    "server_tools",
    "tool_search_variants",
];

/// Outcome of a gate run: every drift error (empty = pass) + the derived
/// constants (single source of truth = the schema, no hardcoded copies).
pub struct GateReport {
    pub errors: Vec<String>,
    /// `DefaultModelEntry` fields, declaration order.
    pub struct_fields: Vec<String>,
    /// `ConfigModelOverride` properties, sorted.
    pub schema_properties: Vec<String>,
    /// Curation-required fields = (struct ∩ schema) −
    /// `CATALOG_REQUIRED_EXCLUDES`, struct declaration order.
    pub required_fields: Vec<String>,
    /// Canonical effort values = `#/definitions/ReasoningEffort.enum`,
    /// schema order.
    pub effort_values: Vec<String>,
}

/// `ConfigModelOverride` property names (sorted), or a schema-shape error.
pub fn schema_override_properties(schema_text: &str) -> Result<Vec<String>, String> {
    let schema: Value = serde_json::from_str(schema_text)
        .map_err(|e| format!("config.schema.json: invalid JSON: {e}"))?;
    let props = schema
        .get("definitions")
        .and_then(|d| d.get("ConfigModelOverride"))
        .and_then(|c| c.get("properties"))
        .and_then(|p| p.as_object())
        .ok_or_else(|| {
            "config.schema.json: missing #/definitions/ConfigModelOverride/properties".to_string()
        })?;
    let mut names: Vec<String> = props.keys().cloned().collect();
    names.sort();
    Ok(names)
}

/// `#/definitions/ReasoningEffort.enum` values, schema order.
pub fn schema_effort_values(schema_text: &str) -> Result<Vec<String>, String> {
    let schema: Value = serde_json::from_str(schema_text)
        .map_err(|e| format!("config.schema.json: invalid JSON: {e}"))?;
    let entries = schema
        .get("definitions")
        .and_then(|d| d.get("ReasoningEffort"))
        .and_then(|r| r.get("enum"))
        .and_then(|e| e.as_array())
        .ok_or_else(|| {
            "config.schema.json: missing #/definitions/ReasoningEffort/enum".to_string()
        })?;
    entries
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()
        .ok_or_else(|| {
            "config.schema.json: ReasoningEffort.enum entries must be strings".to_string()
        })
}

/// `DefaultModelEntry` field names from `src/lib.rs` source, declaration
/// order. Strict and fail-loud: a missing struct or an unparseable body
/// line is an error — the gate must never silently pass.
pub fn parse_struct_fields(lib_text: &str) -> Result<Vec<String>, String> {
    let mut fields: Vec<String> = Vec::new();
    let mut in_struct = false;
    let mut depth = 0usize;
    for line in lib_text.lines() {
        let trimmed = line.trim();
        if !in_struct {
            if trimmed.starts_with(&format!("pub struct {STRUCT_NAME}")) && trimmed.ends_with('{') {
                in_struct = true;
                depth = 1;
            }
            continue;
        }
        for ch in trimmed.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(fields);
                    }
                }
                _ => {}
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("///")
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with('(')
            || trimmed.starts_with(')')
        {
            continue;
        }
        let rest = trimmed
            .strip_prefix("pub")
            .ok_or_else(|| format!("param-gate: unexpected line in {STRUCT_NAME}: {trimmed}"))?;
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("(crate)").unwrap_or(rest);
        let rest = rest.trim_start();
        let ident = rest
            .split(|c: char| c == ':' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        let first = ident.chars().next();
        let valid = first.is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!(
                "param-gate: unexpected line in {STRUCT_NAME}: {trimmed}"
            ));
        }
        fields.push(ident.to_string());
    }
    Err(format!(
        "param-gate: {STRUCT_NAME} struct not found (or unterminated) in src/lib.rs — the gate cannot verify drift"
    ))
}

/// Distinct keys across `default_models.json` `models[*]` rows, sorted.
pub fn baked_row_keys(baked_text: &str) -> Result<Vec<String>, String> {
    let baked: Value = serde_json::from_str(baked_text)
        .map_err(|e| format!("default_models.json: invalid JSON: {e}"))?;
    let models = baked
        .get("models")
        .and_then(|m| m.as_array())
        .ok_or_else(|| "default_models.json: missing 'models' array".to_string())?;
    let mut keys = std::collections::BTreeSet::new();
    for row in models {
        if let Some(obj) = row.as_object() {
            for key in obj.keys() {
                keys.insert(key.clone());
            }
        }
    }
    Ok(keys.into_iter().collect())
}

/// Run the full P1 gate. Empty `errors` = pass. All drift is reported, not
/// just the first hit (both directions, per the contract).
pub fn run_gate(schema_text: &str, lib_text: &str, baked_text: &str) -> GateReport {
    let mut errors: Vec<String> = Vec::new();

    // Record the shape error and continue with an empty set: the recorded
    // error already fails the gate, and empty sets add no false positives.
    fn collect<T: Default>(errors: &mut Vec<String>, result: Result<T, String>) -> T {
        match result {
            Ok(value) => value,
            Err(e) => {
                errors.push(e);
                T::default()
            }
        }
    }

    let struct_fields = collect(&mut errors, parse_struct_fields(lib_text));
    let schema_properties = collect(&mut errors, schema_override_properties(schema_text));
    let effort_values = collect(&mut errors, schema_effort_values(schema_text));
    let baked_keys = collect(&mut errors, baked_row_keys(baked_text));

    // Direction A: every struct field needs a schema definition (or a
    // documented exception). A new struct field without one = build failure.
    for field in &struct_fields {
        if !schema_properties.contains(field) && !STRUCT_ONLY_ALLOWED.contains(&field.as_str()) {
            errors.push(format!(
                "param-gate: {STRUCT_NAME} field '{field}' has no definition in config.schema.json #/definitions/ConfigModelOverride/properties — add the schema property (and regenerate the schema) or classify it in STRUCT_ONLY_ALLOWED with a reason"
            ));
        }
    }
    // Direction B: every schema property is either modeled by the struct or
    // explicitly classified config-only. A new schema property without a
    // struct field = build failure (fail-closed curation decision).
    for prop in &schema_properties {
        if !struct_fields.contains(prop) && !SCHEMA_ONLY_ALLOWED.contains(&prop.as_str()) {
            errors.push(format!(
                "param-gate: config.schema.json ConfigModelOverride property '{prop}' has no {STRUCT_NAME} field — model it in the struct or classify it in SCHEMA_ONLY_ALLOWED with a reason"
            ));
        }
    }
    // Direction C: baked row keys must be modeled by the struct (serde would
    // silently drop unknown keys — the offline fallback must not lose them)
    // and schema-defined (the row surface is the config surface).
    for key in &baked_keys {
        if !struct_fields.contains(key) {
            errors.push(format!(
                "param-gate: default_models.json row key '{key}' is not modeled by {STRUCT_NAME} — serde would silently drop it from the baked catalog"
            ));
        }
        if !schema_properties.contains(key) && !STRUCT_ONLY_ALLOWED.contains(&key.as_str()) {
            errors.push(format!(
                "param-gate: default_models.json row key '{key}' has no definition in config.schema.json ConfigModelOverride/properties"
            ));
        }
    }

    // Derived constants (the single-source-of-truth artifacts):
    // REQUIRED_FIELDS = (struct ∩ schema) − CATALOG_REQUIRED_EXCLUDES,
    // EFFORT_VALUES = #/definitions/ReasoningEffort.enum.
    let mut required_fields: Vec<String> = Vec::new();
    for field in &struct_fields {
        if schema_properties.contains(field) && !CATALOG_REQUIRED_EXCLUDES.contains(&field.as_str())
        {
            required_fields.push(field.clone());
        }
    }

    GateReport {
        errors,
        struct_fields,
        schema_properties,
        required_fields,
        effort_values,
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use serde::Deserialize;
use serde_json::Map;
use xai_grok_sampling_types::{
    ApiBackend, ModelFamily, MultiAgentMode, ReasoningEffortOption, ResponsesFraming,
    ToolSearchMode, WireCapabilities,
};

#[derive(Deserialize)]
struct Overlay {
    #[serde(deserialize_with = "unique_models")]
    models: BTreeMap<String, Value>,
    #[serde(default)]
    bake: Vec<String>,
    #[serde(flatten)]
    pins: Map<String, Value>,
}

// Parsing directly into a JSON object would silently keep only the last
// declaration of a repeated model id.
fn unique_models<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Value>, D::Error> {
    struct UniqueModels;
    impl<'de> serde::de::Visitor<'de> for UniqueModels {
        type Value = BTreeMap<String, Value>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map keyed by model id")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut models = BTreeMap::new();
            while let Some((id, row)) = map.next_entry::<String, Value>()? {
                if models.insert(id.clone(), row).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate models id {id}"
                    )));
                }
            }
            Ok(models)
        }
    }
    d.deserialize_map(UniqueModels)
}

#[derive(Deserialize)]
struct PolicyRow {
    model_family: ModelFamily,
    api_backend: ApiBackend,
    wire_capabilities: WireCapabilities,
    tool_search: Option<ToolSearchMode>,
    supports_search_tool: bool,
    supports_backend_search: bool,
    supports_reasoning_effort: bool,
    multi_agent_v2: bool,
    server_tools: Option<String>,
    extra_headers: BTreeMap<String, String>,
    context_window: Option<NonZeroU64>,
    max_completion_tokens: Option<NonZeroU32>,
}

fn check_complete(path: &str, declaration: &Value, resolved: &Value, errors: &mut Vec<String>) {
    if let Some(fields) = resolved.as_object() {
        for (field, value) in fields {
            let name = format!("{path}.{field}");
            match declaration.get(field) {
                None => errors.push(format!("{name} is missing")),
                Some(child) => check_complete(&name, child, value, errors),
            }
        }
    }
}

impl GateReport {
    fn check_row(&mut self, path: &str, row: &Value, baked: bool) {
        let Some(fields) = row.as_object() else {
            self.errors.push(format!("{path} must be an object"));
            return;
        };
        for key in fields.keys() {
            if !self.struct_fields.contains(key)
                || matches!(key.as_str(), "max_output_tokens" | "max_input_tokens")
            {
                self.errors
                    .push(format!("{path}.{key} is not a catalog field"));
            }
        }
        for key in &self.required_fields {
            if !fields.contains_key(key) {
                self.errors.push(format!("{path}.{key} is missing"));
            }
        }
        let policy: PolicyRow = match serde_path_to_error::deserialize(row) {
            Ok(row) => row,
            Err(error) => {
                self.errors.push(format!("{path}.{error}"));
                return;
            }
        };
        let caps = &policy.wire_capabilities;
        let wire = &row["wire_capabilities"];
        let prefix = format!("{path}.wire_capabilities");
        check_complete(
            &prefix,
            wire,
            &serde_json::to_value(caps).expect("serializable capabilities"),
            &mut self.errors,
        );
        if wire["input_modalities"]
            .as_array()
            .is_some_and(|values| values.len() != caps.input_modalities.len())
        {
            self.errors
                .push(format!("{prefix}.input_modalities contains duplicates"));
        }
        if let Err(problem) = caps.validate(&policy.api_backend) {
            self.errors.push(format!("{prefix}.{problem}"));
        }
        if caps.responses_framing != ResponsesFraming::Standard {
            self.errors.push(format!(
                "{prefix}.responses_framing must be standard on catalog routes"
            ));
        }
        let search = policy.tool_search.unwrap_or_else(|| {
            ToolSearchMode::from_legacy_flag(
                policy.supports_search_tool,
                policy.api_backend.clone(),
            )
        });
        if caps.tool_search != search {
            self.errors.push(format!(
                "{prefix}.tool_search disagrees with the effective search mode"
            ));
        }
        if caps.hosted_tools.backend_search != policy.supports_backend_search {
            self.errors.push(format!(
                "{prefix}.hosted_tools.backend_search disagrees with supports_backend_search"
            ));
        }
        if caps.hosted_tools.code_execution
            != (policy.server_tools.as_deref() == Some("code_execution"))
        {
            self.errors.push(format!(
                "{prefix}.hosted_tools.code_execution disagrees with server_tools"
            ));
        }
        if caps.thinking != policy.supports_reasoning_effort {
            self.errors.push(format!(
                "{prefix}.thinking disagrees with supports_reasoning_effort"
            ));
        }
        if caps.multi_agent.mode == MultiAgentMode::XaiModelHosted
            && policy.model_family != ModelFamily::Xai
        {
            self.errors.push(format!(
                "{prefix}.multi_agent.mode requires the xai model family"
            ));
        }
        if (policy.api_backend == ApiBackend::Messages
            || policy.model_family == ModelFamily::Anthropic)
            && policy.multi_agent_v2
        {
            self.errors.push(format!(
                "{path}.multi_agent_v2 is quarantined on Anthropic and Messages rows"
            ));
        }
        for key in policy.extra_headers.keys() {
            if matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "anthropic-beta"
                    | "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "x-api-key"
                    | "x-goog-api-key"
                    | "api-key"
            ) {
                self.errors
                    .push(format!("{path}.extra_headers.{key} is reserved"));
            }
        }
        if baked {
            if policy.context_window.is_none() {
                self.errors
                    .push(format!("{path}.context_window requires a positive limit"));
            }
            if policy.max_completion_tokens.is_none() {
                self.errors.push(format!(
                    "{path}.max_completion_tokens requires a positive limit"
                ));
            }
        }
    }

    /// Check both sides of the bake, including output ceilings which only
    /// exist in the generated capture until the Python merge runs.
    pub fn check_catalog(&mut self, baked_text: &str, overlay_text: &str, generated_text: &str) {
        let overlay: Overlay = match serde_json::from_str(overlay_text) {
            Ok(overlay) => overlay,
            Err(error) => {
                self.errors.push(format!("catalog_overlay.json: {error}"));
                return;
            }
        };
        let Ok(baked) = serde_json::from_str::<Value>(baked_text) else {
            // run_gate has already reported invalid baked JSON.
            return;
        };
        let Some(rows) = baked["models"].as_array() else {
            return;
        };
        let generated = serde_json::from_str::<Value>(generated_text).unwrap_or_default();
        let Some(generated) = generated["models"]
            .as_object()
            .filter(|map| !map.is_empty())
        else {
            self.errors
                .push("catalog_generated.json: missing or invalid models map".into());
            return;
        };
        let mut by_id = BTreeMap::new();
        for (index, row) in rows.iter().enumerate() {
            let Some(id) = row["id"].as_str().filter(|s| !s.is_empty()) else {
                self.errors
                    .push(format!("default_models.json.models[{index}].id is missing"));
                continue;
            };
            let path = format!("default_models.json.models.{id}");
            if by_id.insert(id, row).is_some() {
                self.errors.push(format!("{path}.id is duplicated"));
            }
            if !overlay.models.contains_key(id) {
                self.errors
                    .push(format!("{path}.id has no catalog_overlay.json declaration"));
            }
            self.check_row(&path, row, true);
        }
        for key in [
            "default",
            "web_search",
            "web_fetch",
            "image_description",
            "session_summary",
        ] {
            if overlay.pins.get(key) != baked.get(key)
                || ((key == "default" || baked.get(key).is_some())
                    && !baked[key].as_str().is_some_and(|id| by_id.contains_key(id)))
            {
                self.errors.push(format!(
                    "default_models.json.{key} must match a catalog_overlay.json pin and a baked id"
                ));
            }
        }
        let mut listed = BTreeSet::new();
        for id in &overlay.bake {
            if !listed.insert(id) || !overlay.models.contains_key(id) {
                self.errors.push(format!(
                    "catalog_overlay.json.bake: duplicate or missing models id {id}"
                ));
            }
        }
        for (id, row) in &overlay.models {
            let path = format!("catalog_overlay.json.models.{id}");
            self.check_row(&path, row, false);
            let slug = row.get("model").map_or(Some(id.as_str()), Value::as_str);
            let Some(slug) = slug.filter(|s| !s.is_empty()) else {
                self.errors
                    .push(format!("{path}.model must be a nonempty wire slug"));
                continue;
            };
            if id.is_empty() || row.get("id").is_some_and(|v| v != id) {
                self.errors
                    .push(format!("{path}.id must match the overlay key"));
            }
            let source = generated.get(slug);
            let required = source.is_some() || generated.contains_key(id) || listed.contains(id);
            if required != by_id.contains_key(id.as_str()) {
                self.errors.push(format!("default_models.json.models.{id}.id disagrees with catalog_overlay.json and bake list"));
                continue;
            }
            let Some(&actual) = by_id.get(id.as_str()) else {
                continue;
            };
            if source.is_some() && row.get("max_completion_tokens").is_some() {
                self.errors.push(format!(
                    "{path}.max_completion_tokens must come from catalog_generated.json"
                ));
            }
            if actual["model"] != slug {
                self.errors.push(format!(
                    "default_models.json.models.{id}.model disagrees with {path}.model"
                ));
            }
            for field in &self.struct_fields {
                let expected = match field.as_str() {
                    "id" | "model" => continue,
                    "max_completion_tokens" => source
                        .map(|s| &s["max_output_tokens"])
                        .or_else(|| row.get(field)),
                    "context_window" => row
                        .get(field)
                        .or_else(|| source.map(|s| &s["max_input_tokens"])),
                    "reasoning_efforts" => {
                        let parse = |row: &Value| {
                            serde_json::from_value::<Vec<ReasoningEffortOption>>(row[field].clone())
                        };
                        if matches!((parse(row), parse(actual)), (Ok(left), Ok(right)) if left == right)
                        {
                            continue;
                        }
                        None
                    }
                    _ => row.get(field),
                };
                if expected != actual.get(field) {
                    self.errors.push(format!("default_models.json.models.{id}.{field} disagrees with {path} and the generated capture"));
                }
            }
        }
    }
}
