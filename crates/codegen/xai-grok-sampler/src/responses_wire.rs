//! Final Responses projection. Offset-sensitive repairs and policy insertion
//! are complete before this module changes an item's shape or adds a prefix.
use super::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
use xai_grok_sampling_types::{
    CustomTools, PatchMode, PromptProfile, ResponsesFraming, gpt_at_least,
    patch_parser::{
        ApplyPatchInput, FREEFORM_PATCH_EXAMPLE, JSON_PATCH_EXAMPLE, V4A_GRAMMAR, parse_patch,
    },
};
use xai_grok_shell_base::provider::{AuthMethod, Deployment, RouteProfile};

const LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
pub(crate) const OPENAI_SUBAGENT_HEADER_VALUE: &str = "collab_spawn";
const RESERVED: [&str; 4] = ["web_search", "tool_search", "search_files", "clock"];

#[derive(Default)]
pub(crate) struct Attempt {
    patch: Option<PatchMode>,
    lite: bool,
    aliases: BTreeMap<String, String>,
    custom: BTreeMap<u32, PatchStream>,
    hosted: BTreeMap<u32, String>,
}

struct PatchStream {
    item_id: String,
    call_id: String,
    input: String,
    input_done: bool,
    item_done: bool,
}

impl SamplingClient {
    pub(super) fn openai_responses(&self) -> bool {
        self.defaults.api_backend == ApiBackend::Responses
            && self.provider.admits_openai(&self.base_url)
    }

    pub(super) fn responses_lite(&self) -> bool {
        self.defaults.api_backend == ApiBackend::Responses
            && self.wire.responses_framing == ResponsesFraming::Lite
            && self.provider.admits_lite(&self.base_url)
    }

    pub(super) fn stamp_responses_headers(&self, request: &mut reqwest::Request) -> Result<()> {
        if !self.openai_responses() || !request.url().path().ends_with("/responses") {
            return Ok(());
        }
        let headers = request.headers_mut();
        if self.responses_lite() {
            headers.insert(LITE_HEADER, HeaderValue::from_static("true"));
        }
        if let Some(child) = &self.codex_child
            && self.wire.multi_agent.supports_subagent_headers
        {
            if self.provider.auth_method == AuthMethod::SessionToken {
                let bounded = |id: &str| {
                    HeaderValue::from_str(id)
                        .ok()
                        .filter(|_| (1..=128).contains(&id.len()))
                        .ok_or(SamplingError::InvalidConfiguration(
                            "invalid child session identifier",
                        ))
                };
                headers.insert(
                    "x-openai-subagent",
                    HeaderValue::from_static(OPENAI_SUBAGENT_HEADER_VALUE),
                );
                headers.insert(
                    "x-codex-parent-thread-id",
                    bounded(&child.parent_thread_id)?,
                );
                headers.insert("x-codex-window-id", bounded(&child.window_id)?);
                let metadata = json!({
                    "thread_id": child.window_id,
                    "parent_thread_id": child.parent_thread_id
                });
                headers.insert(
                    "x-codex-turn-metadata",
                    HeaderValue::from_str(&metadata.to_string()).map_err(|_| {
                        SamplingError::InvalidConfiguration("invalid child turn metadata")
                    })?,
                );
            } else if self.provider.profile == RouteProfile::OpenAiPublicApi {
                headers.insert(
                    "x-openai-subagent",
                    HeaderValue::from_static(OPENAI_SUBAGENT_HEADER_VALUE),
                );
            }
        }
        Ok(())
    }

    pub(super) fn allow_24h(&self) -> bool {
        self.openai_responses()
            && self.provider.profile == RouteProfile::OpenAiProxy
            && self.provider.deployment == Deployment::ManagedProxy
            && self.provider.auth_method == AuthMethod::SessionToken
            && self.provider.quirks.allow_24h_cache_retention
            && self.wire.supports_prompt_cache_options
    }

    pub(crate) fn reject_patch_grammar(
        &self,
        mode: PatchMode,
        status: reqwest::StatusCode,
        bytes: &[u8],
        body: &Value,
    ) -> bool {
        mode == PatchMode::Freeform
            && status.as_u16() == 422
            && grammar_rejection(bytes, body)
            && self.betas.reject_grammar(mode, status)
    }

    pub(crate) fn patch_mode(&self) -> PatchMode {
        if self.openai_responses() && self.wire.custom_tools == CustomTools::ResponsesCustomGrammar
        {
            self.betas.patch_mode()
        } else {
            PatchMode::Json
        }
    }

    /// Resolve effective patch mode for a request body + deferred seeds.
    pub(crate) fn effective_patch_mode(
        &self,
        body: &Value,
        seeds: &[Value],
        mode: PatchMode,
    ) -> PatchMode {
        if mode == PatchMode::Freeform
            && !body
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .chain(seeds)
                .any(|tool| {
                    tool.get("name").and_then(Value::as_str) == Some("apply_patch") && flat(tool)
                })
        {
            PatchMode::Json
        } else {
            mode
        }
    }

    /// Shared pre-send Responses framing and validation executed identically by
    /// HTTP SSE (`post_responses`) and Responses WebSocket v2 (`ws_responses`).
    /// Runs `apply_route_options`, tool aliasing, developer prompt placement,
    /// Lite wrapping, `guard_native_responses`, and `outbound_lint_gate`.
    pub(crate) fn prepare_responses_attempt(
        &self,
        mut body: Value,
        headers: &GrokRequestHeaders<'_>,
        seeds: &[Value],
        mode: PatchMode,
        streaming: bool,
    ) -> Result<(Value, Attempt)> {
        let effective_mode = self.effective_patch_mode(&body, seeds, mode);
        let thread = if headers.conv_id.is_empty() {
            headers.session_id
        } else {
            headers.conv_id
        };
        let attempt = self.frame_responses(&mut body, thread, seeds, effective_mode)?;
        self.outbound_lint_gate(headers.model_id, &body, streaming)?;
        Ok((body, attempt))
    }

    pub(super) fn frame_responses(
        &self,
        body: &mut Value,
        thread: &str,
        seeds: &[Value],
        mode: PatchMode,
    ) -> Result<Attempt> {
        self.apply_route_options(body)?;
        let lite = self.responses_lite();
        let developer = lite
            || (self.openai_responses()
                && (self.wire.prompt_profile == PromptProfile::Developer
                    || body
                        .get("model")
                        .and_then(Value::as_str)
                        .is_some_and(|m| gpt_at_least(m, 6, 2))));
        let mut attempt = Attempt {
            lite,
            ..Default::default()
        };
        let object = body
            .as_object_mut()
            .ok_or(SamplingError::InvalidConfiguration(
                "invalid Responses request",
            ))?;
        let model = object
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&self.defaults.model);
        let slug = model.rsplit('/').next().unwrap_or(model);
        let known_openai = xai_grok_sampling_types::catalog_family(slug)
            == xai_grok_sampling_types::CatalogFamily::OpenAi;
        if !xai_grok_sampling_types::catalog_wire::openai_reasoning_slug(slug)
            && (known_openai
                || (self.provider.profile == RouteProfile::OpenAiPublicApi
                    && !self.wire.thinking
                    && object
                        .get("reasoning")
                        .and_then(|r| r.get("effort"))
                        .is_none()))
        {
            object.remove("reasoning");
            if let Some(include) = object.get_mut("include").and_then(Value::as_array_mut) {
                include.retain(|v| v != "reasoning.encrypted_content");
            }
        }
        if !self.wire.supports_service_tier {
            object.remove("service_tier");
        }
        if !self.wire.supports_verbosity
            && let Some(text) = object.get_mut("text").and_then(Value::as_object_mut)
        {
            text.remove("verbosity");
        }
        if !self.wire.supports_prompt_cache_options {
            object.remove("prompt_cache_options");
        }
        if lite && !seeds.is_empty() {
            object
                .entry("tools")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or(SamplingError::InvalidConfiguration(
                    "invalid Responses tools",
                ))?
                .extend_from_slice(seeds);
        }
        attempt.project_tools(body, mode)?;
        let ns = Uuid::new_v5(&Uuid::NAMESPACE_OID, thread.as_bytes());
        let overrides = if developer {
            body.as_object_mut()
                .and_then(|o| o.remove("instructions"))
                .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        } else {
            None
        };
        if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
            attempt.project_history(input, self.wire.supports_phase)?;
            let head = input
                .first()
                .filter(|v| v.get("role").and_then(Value::as_str) == Some("system"))
                .and_then(|v| v.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(mut prompt) = overrides.or_else(|| head.clone()) {
                match attempt.patch {
                    Some(PatchMode::Freeform) => {
                        prompt = prompt.replacen(JSON_PATCH_EXAMPLE, FREEFORM_PATCH_EXAMPLE, 1);
                    }
                    Some(PatchMode::Json) => {
                        prompt = prompt.replacen(FREEFORM_PATCH_EXAMPLE, JSON_PATCH_EXAMPLE, 1);
                    }
                    None => {}
                }
                if developer {
                    let msg = json!({"type":"message","id":wire_id("msg", &ns, prompt.as_bytes()),
                        "role":"developer","content":[{"type":"input_text","text":prompt}]});
                    if let Some(first) = input.first_mut().filter(|_| head.is_some()) {
                        *first = msg;
                    } else {
                        input.insert(0, msg);
                    }
                } else if attempt.patch.is_some()
                    && let Some(first) = input.first_mut()
                {
                    set_field(first, "content", prompt.into())?;
                }
            }
        } else if developer && let Some(prompt) = overrides {
            let user = body
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let messages = json!([
                {"type":"message","role":"developer","id":wire_id("msg",&ns,prompt.as_bytes()),
                    "content":[{"type":"input_text","text":prompt}]},
                {"type":"message","role":"user","content":user}
            ]);
            set_field(body, "input", messages)?;
        }
        if lite {
            frame_lite(body, &ns)?;
        }
        match self.provider.profile {
            RouteProfile::ChatGptPlan => {
                self.validate_responses_budget(body)?;
                xai_grok_auth::strip_chatgpt_plan_responses_keys(body);
            }
            RouteProfile::CopilotPlan => {
                if body
                    .get("model")
                    .and_then(Value::as_str)
                    .is_some_and(|model| {
                        matches!(
                            xai_grok_auth::copilot_backend_for_model(model),
                            xai_grok_auth::CopilotWireBackend::Responses {
                                omit_reasoning_summary: true
                            }
                        )
                    })
                    && let Some(reasoning) =
                        body.get_mut("reasoning").and_then(Value::as_object_mut)
                {
                    reasoning.remove("summary");
                }
            }
            _ => {}
        }
        Ok(attempt)
    }
}

// Responses requires an object at the root of each function schema. Constraints
// within a property (including nested unions) are valid and must survive.
fn normalize_function_schema(tool: &mut Value) {
    match tool.get("type").and_then(Value::as_str) {
        Some("namespace") => {
            if let Some(tools) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                tools.iter_mut().for_each(normalize_function_schema);
            }
        }
        Some("function") => {
            let Some(schema) = tool.get_mut("parameters").and_then(Value::as_object_mut) else {
                return;
            };
            for key in ["enum", "const", "not"] {
                schema.remove(key);
            }
            for key in ["oneOf", "anyOf", "allOf"] {
                let Some(Value::Array(branches)) = schema.remove(key) else {
                    continue;
                };
                for mut branch in branches {
                    let Some(Value::Object(fields)) = branch.get_mut("properties").map(Value::take)
                    else {
                        continue;
                    };
                    if let Some(properties) = schema
                        .entry("properties")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                    {
                        for (name, field) in fields {
                            properties.entry(name).or_insert(field);
                        }
                    }
                }
            }
            schema.insert("type".into(), "object".into());
        }
        _ => {}
    }
}

fn set_field(object: &mut Value, key: &str, value: Value) -> Result<()> {
    object
        .as_object_mut()
        .ok_or(SamplingError::InvalidConfiguration(
            "expected a Responses object",
        ))?
        .insert(key.to_owned(), value);
    Ok(())
}

fn wire_id(prefix: &str, namespace: &Uuid, bytes: &[u8]) -> String {
    format!("{prefix}_{}", Uuid::new_v5(namespace, bytes).simple())
}

fn frame_lite(body: &mut Value, ns: &Uuid) -> Result<()> {
    let tools = body.as_object_mut().and_then(|obj| obj.remove("tools"));
    let mut functions = Vec::new();
    let mut siblings = Vec::new();
    for tool in tools.into_iter().flat_map(|v| match v {
        Value::Array(tools) => tools,
        _ => Vec::new(),
    }) {
        match tool.get("type").and_then(Value::as_str) {
            Some("function" | "custom") => functions.push(tool),
            Some("namespace") if tool.get("name").and_then(Value::as_str) == Some("functions") => {
                functions.extend(
                    tool.get("tools")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
            }
            _ => siblings.push(tool),
        }
    }
    if !functions.is_empty() {
        siblings.insert(
            0,
            json!({"type":"namespace","name":"functions","tools":functions}),
        );
    }
    if let Some(prompt) = body.get("input").and_then(Value::as_str) {
        let messages = json!([{"type":"message","role":"user","content":prompt}]);
        set_field(body, "input", messages)?;
    }
    let input = body.get_mut("input").and_then(Value::as_array_mut).ok_or(
        SamplingError::InvalidConfiguration("Lite requires an input array"),
    )?;
    if !siblings.is_empty() {
        let id = wire_id("at", ns, &serde_json::to_vec(&siblings)?);
        input.insert(
            0,
            json!({"type":"additional_tools","role":"developer","id":id,"tools":siblings}),
        );
    }
    set_field(body, "parallel_tool_calls", false.into())?;
    if body
        .get("reasoning")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(SamplingError::InvalidConfiguration(
            "invalid Lite reasoning options",
        ));
    }
    if let Some(reasoning) = body.get_mut("reasoning").filter(|v| v.is_object()) {
        set_field(reasoning, "context", "all_turns".into())?;
    } else {
        set_field(body, "reasoning", json!({"context":"all_turns"}))?;
    }
    Ok(())
}

fn flat(item: &Value) -> bool {
    item.get("namespace")
        .and_then(Value::as_str)
        .is_none_or(|ns| ns == "functions")
}

impl Attempt {
    fn project_tools(&mut self, body: &mut Value, mode: PatchMode) -> Result<()> {
        let mut used = BTreeSet::new();
        if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
            self.project_group(tools, &mut used, Some(mode))?;
        }
        // Fix the static catalog first. Later search results cannot rename an
        // earlier tool, even when a new tool is named like its wire alias.
        for item in body
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if item.get("type").and_then(Value::as_str) == Some("tool_search_output")
                && let Some(tools) = item.get_mut("tools").and_then(Value::as_array_mut)
            {
                self.project_group(tools, &mut used, None)?;
            }
        }
        if let Some(choice) = body
            .get_mut("tool_choice")
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("function"))
        {
            self.alias(choice);
            if self.patch == Some(PatchMode::Freeform)
                && choice.get("name").and_then(Value::as_str) == Some("apply_patch")
            {
                set_field(choice, "type", "custom".into())?;
            }
        }
        Ok(())
    }

    fn project_group(
        &mut self,
        tools: &mut [Value],
        used: &mut BTreeSet<String>,
        patch_mode: Option<PatchMode>,
    ) -> Result<()> {
        used.extend(
            tools
                .iter()
                .filter_map(|tool| tool.get("name")?.as_str().map(str::to_owned)),
        );
        for tool in tools {
            normalize_function_schema(tool);
            if tool.get("type").and_then(Value::as_str) != Some("function") || !flat(tool) {
                continue;
            }
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name == "apply_patch"
                && let Some(mode) = patch_mode
            {
                if self.patch.replace(mode).is_some() {
                    return Err(SamplingError::InvalidConfiguration(
                        "duplicate apply_patch declaration",
                    ));
                }
                if mode == PatchMode::Freeform {
                    *tool = json!({"type":"custom","name":"apply_patch",
                        "description":"Edit files with a V4A patch. Pass the raw patch text.",
                        "format":{"type":"grammar","syntax":"lark","definition":V4A_GRAMMAR}});
                } else {
                    set_field(
                        tool,
                        "parameters",
                        json!({"type":"object","properties":{"patch":{"type":"string"}},
                        "required":["patch"],"additionalProperties":false}),
                    )?;
                }
            } else if self.aliases.values().any(|original| original == name) {
                self.alias(tool);
            } else if RESERVED.contains(&name) || self.aliases.contains_key(name) {
                let mut alias = format!("client_{name}");
                while !used.insert(alias.clone()) {
                    alias.push('_');
                }
                self.aliases.insert(alias.clone(), name.to_owned());
                set_field(tool, "name", alias.into())?;
            }
        }
        Ok(())
    }

    fn alias(&self, item: &mut Value) {
        if let Some(name) = item.get("name").and_then(Value::as_str)
            && let Some((alias, _)) = self
                .aliases
                .iter()
                .find(|(_, origin)| origin.as_str() == name)
            && let Some(name) = item.get_mut("name")
        {
            *name = alias.clone().into();
        }
    }

    fn project_history(&self, input: &mut [Value], phase: bool) -> Result<()> {
        let mut patch_outputs = BTreeMap::new();
        for item in input {
            if !phase && let Some(object) = item.as_object_mut() {
                object.remove("phase");
            }
            if self.lite {
                for field in ["content", "output"] {
                    for part in item
                        .get_mut(field)
                        .and_then(Value::as_array_mut)
                        .into_iter()
                        .flatten()
                    {
                        if part.get("type").and_then(Value::as_str) == Some("input_image")
                            && let Some(obj) = part.as_object_mut()
                        {
                            obj.remove("detail");
                        }
                    }
                }
            }
            match item.get("type").and_then(Value::as_str) {
                Some("function_call" | "custom_tool_call") if flat(item) => {
                    self.alias(item);
                    if self.lite {
                        set_field(item, "namespace", "functions".into())?;
                    }
                    if item.get("name").and_then(Value::as_str) == Some("apply_patch") {
                        let freeform = self.patch == Some(PatchMode::Freeform);
                        let obj = item.as_object_mut().expect("call is an object");
                        if freeform
                            && let Some(args) = obj.get("arguments").and_then(Value::as_str)
                            && let Ok(patch) = serde_json::from_str::<ApplyPatchInput>(args)
                            && parse_patch(&patch.patch).is_ok()
                        {
                            obj.remove("arguments");
                            obj.insert("type".into(), "custom_tool_call".into());
                            obj.insert("input".into(), patch.patch.into());
                        } else if !freeform && let Some(Value::String(patch)) = obj.remove("input")
                        {
                            obj.insert("type".into(), "function_call".into());
                            obj.insert(
                                "arguments".into(),
                                json!({"patch":patch}).to_string().into(),
                            );
                        }
                        let custom =
                            obj.get("type").and_then(Value::as_str) == Some("custom_tool_call");
                        let prefix = if custom { "ctc_" } else { "fc_" };
                        if obj
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.starts_with(prefix))
                        {
                            obj.remove("id");
                        }
                        if let Some(id) = obj.get("call_id").and_then(Value::as_str) {
                            patch_outputs.insert(id.to_owned(), custom);
                        }
                    }
                }
                Some("function_call_output" | "custom_tool_call_output") => {
                    if let Some(custom) = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .and_then(|id| patch_outputs.remove(id))
                    {
                        set_field(
                            item,
                            "type",
                            (if custom {
                                "custom_tool_call_output"
                            } else {
                                "function_call_output"
                            })
                            .into(),
                        )?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Explicit validation errors unrelated to the patch grammar are terminal.
/// A bare 422 on the first custom declaration is the status-only signal.
fn grammar_rejection(bytes: &[u8], sent: &Value) -> bool {
    let bare = |s: &str| {
        let s = s.trim();
        s.is_empty() || s.eq_ignore_ascii_case("unprocessable entity")
    };
    let grammar = |s: &str| {
        let lower = s.to_ascii_lowercase();
        ["custom_tool", "custom tool", "grammar", "lark", "freeform"]
            .iter()
            .any(|term| lower.contains(term))
    };
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return std::str::from_utf8(bytes).is_ok_and(|s| bare(s) || grammar(s));
    };
    let error = value.get("error").unwrap_or(&value);
    if let Some(message) = error.as_str() {
        return bare(message) || grammar(message);
    }
    let field = error
        .get("param")
        .or_else(|| error.get("field"))
        .and_then(Value::as_str);
    if let Some(field) = field {
        // A diagnostic for another tool cannot negotiate patch support.
        if field.starts_with("tools[") || field.starts_with("input[") {
            // Follow the sent declaration through Lite's additional_tools and
            // functions namespace as well as Standard's top-level tools.
            let mut tool = sent;
            let mut suffix = field;
            while let Some((group, tail)) = suffix.trim_start_matches('.').split_once('[') {
                let Some((index, rest)) = tail.split_once(']') else {
                    return false;
                };
                let Some(child) = index
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| tool.get(group)?.get(i))
                else {
                    return false;
                };
                tool = child;
                suffix = rest;
            }
            if tool.get("type").and_then(Value::as_str) != Some("custom")
                || tool.get("name").and_then(Value::as_str) != Some("apply_patch")
            {
                return false;
            }
            if suffix == ".type" || suffix.starts_with(".format") {
                return true;
            }
            if !suffix.is_empty() {
                return false;
            }
        } else if !matches!(field, "tools" | "apply_patch")
            && !field.starts_with("apply_patch.format")
        {
            return false;
        }
    }
    grammar(&error.to_string())
        || error.as_object().is_some_and(|object| {
            object.iter().all(|(key, value)| match key.as_str() {
                "message" => value.as_str().is_some_and(bare),
                "status" | "status_code" => value == 422,
                _ => value.is_null(),
            })
        })
}

pub(super) enum ResponsesTransport<'a> {
    Unary,
    Stream(&'a mut StreamSpanTiming),
    Compaction,
}

impl SamplingClient {
    /// Keep the post-restore, pre-framing request for exactly one grammar
    /// downgrade. No output or tool can have been accepted at this boundary.
    pub(super) async fn post_responses(
        &self,
        body: Value,
        headers: &GrokRequestHeaders<'_>,
        seeds: &[Value],
        mut transport: ResponsesTransport<'_>,
        mut mode: PatchMode,
    ) -> Result<(reqwest::Response, Option<String>, Attempt, Value)> {
        mode = self.effective_patch_mode(&body, seeds, mode);
        let mut source = Some(body);
        loop {
            let body = if mode == PatchMode::Freeform {
                source.as_ref().expect("initial attempt").clone()
            } else {
                source.take().expect("single JSON attempt")
            };
            let streaming = !matches!(transport, ResponsesTransport::Unary);
            let (body, attempt) =
                self.prepare_responses_attempt(body, headers, seeds, mode, streaming)?;
            self.prepare_bearer().await;
            let SentRequest {
                builder,
                sent_bearer,
            } = self.post(self.endpoint("responses"));
            let mut builder = headers.apply(self, builder);
            if self.provider.profile == RouteProfile::ChatGptPlan {
                let sid = body
                    .get("prompt_cache_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!headers.session_id.is_empty()).then_some(headers.session_id));
                if let Some(sid) = sid
                    && let Ok(val) = HeaderValue::from_str(sid)
                {
                    builder = builder.header("session-id", val);
                }
            }
            if streaming {
                builder = builder.header(ACCEPT, HeaderValue::from_static("text/event-stream"));
            }
            if matches!(transport, ResponsesTransport::Stream(_)) {
                builder = builder.headers(self.repetition_check_headers());
            }
            let request = if matches!(transport, ResponsesTransport::Compaction) {
                let mut beta_headers = HeaderMap::new();
                beta_headers.insert(
                    HeaderName::from_static(X_CODEX_BETA_FEATURES_HEADER),
                    self.codex_remote_compaction_v2_beta_header()?,
                );
                builder
                    .headers(beta_headers)
                    .timeout(std::time::Duration::from_secs(
                        CODEX_REMOTE_COMPACTION_V2_TIMEOUT_SECS,
                    ))
                    .json(&body)
                    .build()?
            } else {
                self.build_json_request(builder, &body).await?
            };
            Self::log_request_headers(&request, "responses");
            let response = match &mut transport {
                ResponsesTransport::Stream(timing) => {
                    self.execute_stream_request(request, timing).await?
                }
                ResponsesTransport::Unary | ResponsesTransport::Compaction => {
                    self.send(request).await?
                }
            };
            let status = response.status();
            if status.as_u16() != 422 || attempt.patch.is_none() || self.is_compaction() {
                return Ok((response, sent_bearer, attempt, body));
            }
            let model_metadata = extract_model_metadata(response.headers());
            let bytes = response.bytes().await?;
            if let Some(policy) =
                self.classify_rejection_with_lease(ApiBackend::Responses, status, Some(false), &bytes)
            {
                return Err(policy);
            }
            if !self.reject_patch_grammar(mode, status, &bytes, &body) {
                return Err(SamplingError::Api {
                    status,
                    message: user_facing_api_error_message(status, &bytes),
                    model_metadata,
                    retry_after_secs: None,
                    should_retry: Some(false),
                    error_code: parse_error_code(&bytes),
                });
            }
            mode = PatchMode::Json;
        }
    }
}

fn bad_call() -> SamplingError {
    SamplingError::serialization_message("invalid or mismatched Responses tool call")
}

impl Attempt {
    fn normalize_item(&self, item: &mut rs::OutputItem) -> Result<()> {
        match item {
            rs::OutputItem::FunctionCall(call) => {
                match call.namespace.as_deref() {
                    Some(ns) if ns.is_empty() || ns == call.name => return Err(bad_call()),
                    Some("functions") if self.lite => call.namespace = None,
                    Some(_) => return Ok(()),
                    None if self.lite => return Err(bad_call()),
                    None => {}
                }
                if let Some(original) = self.aliases.get(&call.name) {
                    call.name = original.clone();
                } else if RESERVED.contains(&call.name.as_str())
                    || call.name == "apply_patch" && self.patch == Some(PatchMode::Freeform)
                {
                    return Err(bad_call());
                }
            }
            rs::OutputItem::CustomToolCall(call) if call.name == "apply_patch" => {
                if self.patch != Some(PatchMode::Freeform)
                    || call.call_id.is_empty()
                    || call.id.is_empty()
                    || call.namespace.as_deref() != self.lite.then_some("functions")
                {
                    return Err(bad_call());
                }
                call.namespace = None;
            }
            rs::OutputItem::CustomToolCall(call) if self.aliases.contains_key(&call.name) => {
                return Err(bad_call());
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn terminal(&self, response: &mut rs::Response) -> Result<()> {
        if response.output.iter().any(|item| {
            matches!(item, rs::OutputItem::Message(m)
            if m.content.iter().any(|part| matches!(part, rs::OutputMessageContent::Refusal(_))))
        }) {
            return Ok(());
        }
        let mut ids = BTreeSet::new();
        for (index, item) in response.output.iter_mut().enumerate() {
            self.normalize_item(item)?;
            if let rs::OutputItem::CustomToolCall(call) = item
                && call.name == "apply_patch"
            {
                if !matches!(response.status, rs::Status::Completed)
                    || !ids.insert(call.call_id.clone())
                    || call.input.is_empty()
                    || self.hosted.contains_key(&(index as u32))
                {
                    return Err(bad_call());
                }
                if !self.custom.is_empty() && !self.custom.contains_key(&(index as u32)) {
                    return Err(bad_call());
                }
                if let Some(partial) = self.custom.get(&(index as u32))
                    && (partial.item_id != call.id
                        || partial.call_id != call.call_id
                        || !partial.item_done
                        || partial.input != call.input)
                {
                    return Err(bad_call());
                }
            }
        }
        if self.custom.values().any(|p| !ids.contains(&p.call_id)) {
            return Err(bad_call());
        }
        Ok(())
    }

    pub(crate) fn normalize_event(
        &mut self,
        mut item: ResponsesStreamItem,
    ) -> Result<ResponsesStreamItem> {
        use rs::ResponseStreamEvent as Event;
        let ResponsesStreamItem::Event(event) = &mut item else {
            return Ok(item);
        };
        match event {
            Event::ResponseOutputItemAdded(added) => {
                self.normalize_item(&mut added.item)?;
                if let rs::OutputItem::CustomToolCall(call) = &added.item {
                    if self.custom.contains_key(&added.output_index)
                        || self.hosted.contains_key(&added.output_index)
                    {
                        return Err(bad_call());
                    }
                    if call.name != "apply_patch" {
                        self.hosted.insert(added.output_index, call.id.clone());
                        return Ok(item);
                    }
                    if self
                        .custom
                        .insert(
                            added.output_index,
                            PatchStream {
                                item_id: call.id.clone(),
                                call_id: call.call_id.clone(),
                                input: call.input.clone(),
                                input_done: false,
                                item_done: false,
                            },
                        )
                        .is_some()
                    {
                        return Err(bad_call());
                    }
                }
            }
            Event::ResponseCustomToolCallInputDelta(delta) => {
                if let Some(p) = self.custom.get_mut(&delta.output_index) {
                    if p.item_id != delta.item_id || p.input_done || p.item_done {
                        return Err(bad_call());
                    }
                    p.input.push_str(&delta.delta);
                } else if self.patch == Some(PatchMode::Freeform)
                    && self.hosted.get(&delta.output_index) != Some(&delta.item_id)
                {
                    return Err(bad_call());
                }
            }
            Event::ResponseCustomToolCallInputDone(done) => {
                if let Some(p) = self.custom.get_mut(&done.output_index) {
                    if p.item_id != done.item_id
                        || p.input_done
                        || p.item_done
                        || (!p.input.is_empty() && p.input != done.input)
                    {
                        return Err(bad_call());
                    }
                    p.input.clone_from(&done.input);
                    p.input_done = true;
                    return Ok(ResponsesStreamItem::Heartbeat);
                } else if self.patch == Some(PatchMode::Freeform)
                    && self.hosted.get(&done.output_index) != Some(&done.item_id)
                {
                    return Err(bad_call());
                }
            }
            Event::ResponseOutputItemDone(done) => {
                self.normalize_item(&mut done.item)?;
                if let rs::OutputItem::CustomToolCall(call) = &done.item
                    && call.name == "apply_patch"
                {
                    let p = self
                        .custom
                        .get_mut(&done.output_index)
                        .ok_or_else(bad_call)?;
                    if p.item_id != call.id
                        || p.call_id != call.call_id
                        || p.item_done
                        || (!p.input.is_empty() && p.input != call.input)
                    {
                        return Err(bad_call());
                    }
                    p.input.clone_from(&call.input);
                    p.item_done = true;
                }
            }
            Event::ResponseCompleted(done) => self.terminal(&mut done.response)?,
            Event::ResponseIncomplete(done) => self.terminal(&mut done.response)?,
            _ => {}
        }
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Bytes, routing::post};
    use std::sync::{Arc, Mutex};
    use xai_grok_sampling_types::{ModelFamily, RawInputItemReplacement};
    use xai_grok_shell_base::env::PROD_CLI_CHAT_PROXY_BASE_URL;

    fn client(url: &str) -> SamplingClient {
        SamplingClient::new(SamplerConfig {
            base_url: url.into(),
            uses_session_token: url == PROD_CLI_CHAT_PROXY_BASE_URL,
            api_backend: ApiBackend::Responses,
            model_family: Some(ModelFamily::Codex),
            model: "gpt-6.2-fixture".into(),
            ..Default::default()
        })
        .unwrap()
    }

    const PATCH: &str = "*** Begin Patch\n*** Add File: a.txt\n+  exact  \n*** End Patch\n";

    fn test_headers(model_id: &str) -> GrokRequestHeaders<'_> {
        GrokRequestHeaders {
            conv_id: "thread",
            req_id: "req",
            model_id,
            session_id: "thread",
            turn_idx: None,
            transient_retry: None,
            agent_id: "",
            deployment_id: None,
            user_id: None,
        }
    }

    #[test]
    fn responses_function_schema_keeps_properties_and_nested_constraints() {
        let client = client("https://api.openai.com/v1");
        let nested = json!({"oneOf":[{"const":"a"},{"enum":["b","c"]}]});
        let tool = json!({
            "type":"function", "name":"use_tool", "parameters":{
                "type":"object", "properties":{"choice":nested}, "required":["choice"],
                "oneOf":[{"required":["choice"]}], "anyOf":[{"properties":{"extra":{"type":"string"}}}],
                "allOf":[], "not":{}, "enum":[], "const":{}
            }
        });
        let body = json!({
            "model":"gpt-4.1-mini","input":"hi","max_output_tokens":100,"store":false,
            "tools":[tool,{"type":"namespace","name":"workflow","tools":[tool]}]
        });
        let (sent, _) = client
            .prepare_responses_attempt(
                body,
                &test_headers("gpt-4.1-mini"),
                &[],
                PatchMode::Json,
                false,
            )
            .unwrap();
        for schema in [
            &sent["tools"][0]["parameters"],
            &sent["tools"][1]["tools"][0]["parameters"],
        ] {
            assert_eq!(
                schema,
                &json!({
                    "type":"object","properties":{"choice":nested,"extra":{"type":"string"}},"required":["choice"]
                })
            );
        }
    }

    #[test]
    fn responses_reasoning_is_gated_on_the_wire_model() {
        let client = client("https://api.openai.com/v1");
        for (model, supported) in [
            ("gpt-4.1-mini", false),
            ("gpt-4.1", false),
            ("gpt-4o", false),
            ("openai/gpt-4o-mini-2024-07-18", false),
            ("unknown", false),
            ("o3-mini", true),
            ("gpt-5.4", true),
        ] {
            let mut body = json!({
                "model":model, "input":"hello", "max_output_tokens":1024, "stream":true, "store":false,
                "reasoning":{"summary":"concise"}, "include":["reasoning.encrypted_content"]
            });
            if model != "unknown" {
                body["reasoning"]["effort"] = json!("medium");
            }
            let (sent, _) = client
                .prepare_responses_attempt(body, &test_headers(model), &[], PatchMode::Json, true)
                .unwrap();
            assert_eq!(sent.get("reasoning").is_some(), supported, "{model}");
            assert_eq!(
                sent["include"].as_array().unwrap().len(),
                usize::from(supported)
            );
        }
    }

    #[test]
    fn apply_patch_replay_drops_only_mismatched_item_ids_and_keeps_call_pairs() {
        let client = client("https://api.openai.com/v1");
        for (mode, original, expected) in [
            (PatchMode::Freeform, "fc_old", None),
            (PatchMode::Json, "ctc_old", None),
            (PatchMode::Json, "fc_valid", Some("fc_valid")),
            (PatchMode::Freeform, "ctc_valid", Some("ctc_valid")),
        ] {
            let mut body = patch_request();
            body["input"][1]["id"] = json!(original);
            client
                .frame_responses(&mut body, "thread", &[], mode)
                .unwrap();
            let call = &body["input"][1];
            let result = &body["input"][2];
            assert_eq!(call.get("id").and_then(Value::as_str), expected);
            assert_eq!(call["call_id"], "c");
            assert_eq!(call["call_id"], result["call_id"]);
            let kind = if mode == PatchMode::Json {
                "function_call"
            } else {
                "custom_tool_call"
            };
            assert_eq!(call["type"], kind);
            assert_eq!(result["type"], format!("{kind}_output"));
        }
    }

    #[tokio::test]
    async fn ws_headers_recheck_destination_and_match_stream_policy() {
        #[derive(Debug)]
        struct Injector;
        impl crate::HeaderInjector for Injector {
            fn inject(&self, headers: &mut HeaderMap) {
                headers.insert("traceparent", HeaderValue::from_static("trace"));
                headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer injected"));
                headers.insert("x-api-key", HeaderValue::from_static("injected"));
            }
        }
        #[derive(Debug)]
        struct BaseOnly;
        impl crate::config::BearerResolver for BaseOnly {
            fn current_bearer(&self) -> Option<String> {
                Some("test".into())
            }
            fn is_session_token(&self) -> bool {
                true
            }
            fn permits_destination(&self, destination: &str) -> bool {
                destination == PROD_CLI_CHAT_PROXY_BASE_URL
            }
        }
        let headers = test_headers("gpt-5");
        for url in ["https://api.openai.com/v1", PROD_CLI_CHAT_PROXY_BASE_URL] {
            let mut client = client(url);
            client.defaults.doom_loop_recovery = Some(Default::default());
            client.header_injector = Some(Arc::new(Injector));
            let ws = client.build_ws_base_headers(&headers).await.unwrap();
            assert_eq!(ws["traceparent"], "trace");
            assert!(!ws.contains_key(AUTHORIZATION));
            assert!(!ws.contains_key("x-api-key"));
            for name in [DOOM_LOOP_CHECK_HEADER, EXACT_REPETITION_CHECK_HEADER] {
                assert_eq!(ws.contains_key(name), url == PROD_CLI_CHAT_PROXY_BASE_URL);
            }
            assert!(client.ws_auth_admitted());
            client.uses_mtls = true;
            assert!(!client.ws_auth_admitted());
            client.uses_mtls = false;
            client.bearer_resolver = Some(Arc::new(BaseOnly));
            assert_eq!(
                client.ws_auth_admitted(),
                url == PROD_CLI_CHAT_PROXY_BASE_URL
            );
            assert!(client.build_ws_base_headers(&headers).await.is_err());
        }
    }

    fn request() -> Value {
        json!({
            "model":"gpt-6.2-fixture","prompt_cache_key":"thread-a","store":false,
            "prompt_cache_retention":"24h","prompt_cache_options":{"retention":"24h"},
            "tools":[{"type":"tool_search","execution":"client"},{"type":"function","name":"task"}],
            "input":[
                {"type":"message","role":"system","content":"trusted head"},
                {"type":"message","role":"assistant","content":"reply","phase":"commentary","id":"prior"},
                {"type":"message","role":"user","content":[{"type":"input_image","detail":"auto","image_url":"data:"}]}
            ]
        })
    }

    fn patch_request() -> Value {
        json!({"model":"gpt-6.2","tools":[{"type":"function","name":"apply_patch"}],
            "input":[{"type":"message","role":"system","content":JSON_PATCH_EXAMPLE},
                {"type":"function_call","arguments":json!({"patch":PATCH}).to_string(),"call_id":"c","name":"apply_patch"},
                {"type":"function_call_output","call_id":"c","output":"ok"}]})
    }

    #[test]
    fn freeform_preserves_invalid_historical_patch_pairs_individually() {
        let client = client("https://api.openai.com/v1");
        let mut body = patch_request();
        let input = body["input"].as_array_mut().unwrap();
        for (index, arguments) in [
            "{}".to_owned(),
            "{".to_owned(),
            json!({"patch":PATCH,"extra":true}).to_string(),
            json!({"patch":"not a V4A patch"}).to_string(),
            json!({"patch":42}).to_string(),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("failed-{index}");
            input.push(json!({"type":"function_call","call_id":id,"name":"apply_patch","arguments":arguments}));
            input.push(json!({"type":"function_call_output","call_id":id,"output":"parse error"}));
        }
        let failed = input[3..].to_vec();
        client
            .frame_responses(&mut body, "thread", &[], PatchMode::Freeform)
            .unwrap();
        assert_eq!(body["tools"][0]["type"], "custom");
        assert_eq!(body["input"][1]["type"], "custom_tool_call");
        assert_eq!(body["input"][1]["input"], PATCH);
        assert_eq!(body["input"][2]["type"], "custom_tool_call_output");
        assert_eq!(&body["input"].as_array().unwrap()[3..], failed.as_slice());
    }

    #[test]
    fn function_namespaces_are_validated_before_alias_and_patch_checks() {
        let call = |name: &str, namespace: Option<&str>| -> rs::OutputItem {
            serde_json::from_value(json!({"type":"function_call","name":name,
                "namespace":namespace,"call_id":"c","arguments":"{}"}))
            .unwrap()
        };
        for lite in [false, true] {
            let attempt = Attempt {
                lite,
                patch: Some(PatchMode::Freeform),
                aliases: BTreeMap::from([("client_web_search".into(), "web_search".into())]),
                ..Default::default()
            };
            let flat = lite.then_some("functions");
            for name in RESERVED.into_iter().chain(["apply_patch"]) {
                for namespace in [flat, Some(""), Some(name)] {
                    assert!(
                        attempt.normalize_item(&mut call(name, namespace)).is_err(),
                        "{name}: {namespace:?}"
                    );
                }
            }
            if lite {
                for name in ["client_web_search", "ordinary"] {
                    assert!(attempt.normalize_item(&mut call(name, None)).is_err());
                }
            }
            let mut alias = call("client_web_search", flat);
            attempt.normalize_item(&mut alias).unwrap();
            assert!(matches!(alias, rs::OutputItem::FunctionCall(c)
                if c.name == "web_search" && c.namespace.is_none()));
            let mut mcp = call("client_web_search", Some("mcp__foo"));
            attempt.normalize_item(&mut mcp).unwrap();
            assert!(matches!(mcp, rs::OutputItem::FunctionCall(c)
                if c.name == "client_web_search" && c.namespace.as_deref() == Some("mcp__foo")));
        }
    }

    #[test]
    fn responses_lite_after_raw_replacement_keeps_policy_order_and_stable_ids() {
        for url in [
            PROD_CLI_CHAT_PROXY_BASE_URL,
            "https://api.openai.com/v1",
            "https://api.x.ai/v1",
            "https://example.openai.azure.com/v1",
            "https://example.org/v1",
        ] {
            let mut client = client(url);
            client.wire.responses_framing = ResponsesFraming::Lite;
            client.provider.quirks.sends_internal_lite_header = true;
            client.wire.supports_prompt_cache_options = true;
            client.wire.supports_phase = true;
            let lite = url == "https://api.x.ai/v1";
            let managed = url == PROD_CLI_CHAT_PROXY_BASE_URL;
            let mut http = client
                .post(client.endpoint("responses"))
                .builder
                .header(LITE_HEADER, "injected")
                .header("x-codex-parent-thread-id", "spoofed")
                .build()
                .unwrap();
            client.finalize_headers(&mut http).unwrap();
            assert_eq!(
                http.headers().get(LITE_HEADER).map(|v| v.to_str().unwrap()),
                lite.then_some("true")
            );
            assert!(!http.headers().contains_key("x-codex-parent-thread-id"));
            let mut body = request();
            let replacement = RawInputItemReplacement {
                input_item_index: 1,
                value: json!({
                "type":"message","role":"assistant","content":"restored","id":"prior","phase":"commentary"}),
            };
            let replacements = [replacement];
            let slots = RawInputReplacementRebase::capture(&body, &replacements).unwrap();
            let injected = crate::provider::patch_responses_request_with_policy(
                &mut body,
                Some(ModelFamily::Codex),
                None,
                false,
                None,
                &mut DAnchorState::Legacy,
                true,
            );
            slots.restore(&mut body, injected).unwrap();
            let mut again = body.clone();
            client
                .frame_responses(&mut body, "thread-a", &[], PatchMode::Json)
                .unwrap();
            client
                .frame_responses(&mut again, "thread-a", &[], PatchMode::Json)
                .unwrap();
            assert_eq!(body, again);
            assert_eq!(body.get("prompt_cache_retention").is_some(), managed);
            assert_eq!(
                body.pointer("/prompt_cache_options/retention").is_some(),
                managed
            );
            let mut input = body.get("input").unwrap().as_array().unwrap().iter();
            if lite {
                let first = input.next().unwrap();
                assert_eq!(first.get("type").unwrap(), "additional_tools");
                assert_eq!(
                    first.get("id").unwrap(),
                    "at_aa7e9540f127574099d67e64d1890c1a"
                );
                assert!(body.get("tools").is_none());
                assert_eq!(body.pointer("/reasoning/context").unwrap(), "all_turns");
                assert_eq!(body.get("parallel_tool_calls").unwrap(), false);
            } else {
                assert_eq!(body.pointer("/tools/0/type").unwrap(), "tool_search");
            }
            let first = input.next().unwrap();
            if lite || managed || url == "https://api.openai.com/v1" {
                assert_eq!(first.get("role").unwrap(), "developer");
                assert_eq!(
                    first.get("id").unwrap(),
                    "msg_a887b9687bf95710b0e18acc5f3650de"
                );
            } else {
                assert_eq!(first.get("role").unwrap(), "system");
            }
            assert!(body.get("instructions").is_none());
            let history = input.next().unwrap();
            assert_eq!(history.get("id").unwrap(), "prior");
            assert_eq!(history.get("content").unwrap(), "restored");
            assert!(
                input
                    .next()
                    .unwrap()
                    .to_string()
                    .contains("<multi_agent_mode>")
            );
            assert_eq!(
                input.next().unwrap().pointer("/content/0/detail").is_none(),
                lite
            );
            assert!(input.next().is_none());
        }
    }

    #[test]
    fn lite_requires_both_gates_and_only_seeds_change_tools_id() {
        let mut client = client("https://api.x.ai/v1");
        client.wire.responses_framing = ResponsesFraming::Lite;
        assert!(!client.responses_lite());
        client.wire.responses_framing = ResponsesFraming::Standard;
        client.provider.quirks.sends_internal_lite_header = true;
        assert!(!client.responses_lite());
        client.wire.responses_framing = ResponsesFraming::Lite;
        let frame = |thread: &str, seeds: &[Value], prompt: &str| {
            let mut body = request();
            body["input"][0]["content"] = prompt.into();
            client
                .frame_responses(&mut body, thread, seeds, PatchMode::Json)
                .unwrap();
            body
        };
        let plain = frame("a", &[], "head");
        let changed = frame("a", &[], "changed");
        let seeded = frame(
            "a",
            &[json!({"type":"function","name":"preloaded"})],
            "head",
        );
        let fork = frame("b", &[], "head");
        for (path, same, other) in [
            ("/input/0/id", &changed, &seeded),
            ("/input/1/id", &seeded, &changed),
        ] {
            assert_eq!(plain.pointer(path), same.pointer(path));
            assert_ne!(plain.pointer(path), other.pointer(path));
            assert_ne!(plain.pointer(path), fork.pointer(path));
        }
        assert_eq!(seeded.to_string().matches("additional_tools").count(), 1);
        let mut compact = request();
        compact.as_object_mut().unwrap().remove("tools");
        compact["instructions"] = "compact".into();
        compact["input"] = json!([{"type":"compaction_trigger"}]);
        client
            .frame_responses(&mut compact, "a", &[], PatchMode::Json)
            .unwrap();
        assert_eq!(
            compact.pointer("/input/0/content/0/text").unwrap(),
            "compact"
        );
        assert_eq!(
            compact.pointer("/input/1/type").unwrap(),
            "compaction_trigger"
        );
        assert!(compact.get("instructions").is_none());
    }

    #[test]
    fn live_child_and_reserved_aliases_require_provenance() {
        let mut client = client(PROD_CLI_CHAT_PROXY_BASE_URL);
        client.wire.multi_agent.supports_subagent_headers = true;
        client.codex_child = Some(crate::config::CodexChild {
            parent_thread_id: "parent".into(),
            window_id: "child".into(),
        });
        let mut http = client
            .post(client.endpoint("responses"))
            .builder
            .header("x-openai-subagent", "spoof")
            .build()
            .unwrap();
        client.finalize_headers(&mut http).unwrap();
        assert_eq!(
            http.headers().get("x-openai-subagent").unwrap(),
            "collab_spawn"
        );
        assert!(!http.headers().contains_key("openai-beta"));
        assert_eq!(
            http.headers().get("x-codex-parent-thread-id").unwrap(),
            "parent"
        );
        client.wire.multi_agent.supports_subagent_headers = false;
        client.finalize_headers(&mut http).unwrap();
        assert!(!http.headers().contains_key("x-openai-subagent"));
        let mut body = request();
        body["tools"] = json!([
            {"type":"function","name":"web_search"},
            {"type":"function","name":"client_web_search"},
            {"type":"web_search"},
            {"type":"function","name":"clock"}
        ]);
        body["tool_choice"] = json!({"type":"function","name":"web_search"});
        body["input"] =
            json!([{"type":"function_call","name":"web_search","call_id":"c","arguments":"{}"}]);
        let attempt = client
            .frame_responses(&mut body, "a", &[], PatchMode::Json)
            .unwrap();
        for path in ["/tools/0/name", "/tool_choice/name", "/input/0/name"] {
            assert_eq!(body.pointer(path).unwrap(), "client_web_search_");
        }
        assert_eq!(body.pointer("/tools/2/type").unwrap(), "web_search");
        let mut alias: rs::OutputItem = serde_json::from_value(body["input"][0].clone()).unwrap();
        attempt.normalize_item(&mut alias).unwrap();
        assert!(matches!(alias, rs::OutputItem::FunctionCall(c) if c.name == "web_search"));
    }

    #[test]
    fn openai_public_api_stamps_collab_spawn_only_when_supported_and_blocks_spoofing() {
        let mut client = client("https://api.openai.com/v1");
        client.wire.multi_agent.supports_subagent_headers = true;
        client.codex_child = Some(crate::config::CodexChild {
            parent_thread_id: "parent-1".into(),
            window_id: "child-1".into(),
        });
        let mut http = client
            .post(client.endpoint("responses"))
            .builder
            .header("x-openai-subagent", "spoof")
            .header("x-codex-parent-thread-id", "spoof-parent")
            .build()
            .unwrap();
        client.finalize_headers(&mut http).unwrap();
        assert_eq!(
            http.headers().get("x-openai-subagent").unwrap(),
            "collab_spawn"
        );
        assert!(!http.headers().contains_key("x-codex-parent-thread-id"));
        assert!(!http.headers().contains_key("x-codex-window-id"));
        assert!(!http.headers().contains_key("openai-beta"));

        // When supports_subagent_headers is false, user spoofing stays blocked.
        client.wire.multi_agent.supports_subagent_headers = false;
        let mut spoofed = client
            .post(client.endpoint("responses"))
            .builder
            .header("x-openai-subagent", "spoof")
            .build()
            .unwrap();
        client.finalize_headers(&mut spoofed).unwrap();
        assert!(!spoofed.headers().contains_key("x-openai-subagent"));
        assert!(!spoofed.headers().contains_key("openai-beta"));
    }

    #[test]
    fn deferred_alias_collision_keeps_the_static_catalog_stable() {
        let client = client("https://api.openai.com/v1");
        let mut before = json!({"model":"gpt-6.2","input":[],
            "tools":[{"type":"function","name":"clock"},{"type":"tool_search","execution":"client"}]});
        let mut loaded = before.clone();
        loaded["input"] = json!([
            {"type":"tool_search_output","call_id":"search","tools":[
                {"type":"function","name":"client_clock"},
                {"type":"function","name":"search_files"}
            ]},
            {"type":"function_call","call_id":"a","name":"clock","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"client_clock","arguments":"{}"},
            {"type":"function_call","call_id":"c","name":"search_files","arguments":"{}"}
        ]);
        client
            .frame_responses(&mut before, "thread", &[], PatchMode::Json)
            .unwrap();
        let attempt = client
            .frame_responses(&mut loaded, "thread", &[], PatchMode::Json)
            .unwrap();
        assert_eq!(
            serde_json::to_vec(&before["tools"]).unwrap(),
            serde_json::to_vec(&loaded["tools"]).unwrap()
        );
        for (i, original) in ["clock", "client_clock", "search_files"]
            .into_iter()
            .enumerate()
        {
            let item = &loaded["input"][i + 1];
            let declared = if i == 0 {
                &loaded["tools"][0]
            } else {
                &loaded["input"][0]["tools"][i - 1]
            };
            assert_eq!(item["name"], declared["name"]);
            let mut call = serde_json::from_value(item.clone()).unwrap();
            attempt.normalize_item(&mut call).unwrap();
            assert!(matches!(call,rs::OutputItem::FunctionCall(c) if c.name == original));
        }
    }

    #[test]
    fn developer_instruction_quoting_mode_is_not_the_policy_item() {
        let quote = json!({"type":"message","id":"msg_current","role":"developer","content":[{
            "type":"input_text","text":"<multi_agent_mode>proactive</multi_agent_mode>"}]});
        let mut body =
            json!({"input":[quote.clone(),{"type":"message","role":"user","content":"ask"}]});
        crate::provider::patch_responses_request_with_policy(
            &mut body,
            Some(ModelFamily::Codex),
            None,
            false,
            None,
            &mut DAnchorState::Legacy,
            true,
        );
        assert_eq!(body["input"][0], quote);
        assert!(crate::provider::is_multi_agent_mode_item(&body["input"][1]));
        assert_eq!(body["input"][2]["role"], "user");
    }

    #[tokio::test]
    async fn compact_grammar_422_reframes_once_and_latches_json() {
        use xai_grok_sampling_types::{ConversationItem, ToolSpec};

        let seen = Arc::new(Mutex::new(Vec::<(HeaderMap, Value)>::new()));
        let requests = seen.clone();
        let app = Router::new().route(
            "/responses",
            post(move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                let requests = requests.clone();
                async move {
                    let mut requests = requests.lock().unwrap();
                    requests.push((headers, body));
                    if requests.len() == 1 {
                        (
                            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                            [(CONTENT_TYPE, "application/json")],
                            r#"{"error":{"message":"unsupported custom tool grammar","param":"tools[0].format"}}"#,
                        )
                    } else {
                        (
                            reqwest::StatusCode::OK,
                            [(CONTENT_TYPE, "text/event-stream")],
                            concat!(
                                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-compact\"}}\n\n",
                            ),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut request =
            ConversationRequest::from_items(vec![ConversationItem::user("compact me")]);
        request.max_output_tokens = Some(20_000);
        request.tools.push(ToolSpec {
            name: "apply_patch".into(),
            description: None,
            parameters: json!({"type":"object"}),
            exposure: Default::default(),
            namespace: None,
        });
        let result = client
            .compact_codex_conversation_v2_with_mode(
                request,
                "summarize",
                true,
                PatchMode::Freeform,
            )
            .await;
        server.abort();
        assert_eq!(result.unwrap().response_id, "resp-compact");
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        for (headers, body) in captured.iter() {
            assert_eq!(
                headers[X_CODEX_BETA_FEATURES_HEADER],
                REMOTE_COMPACTION_V2_FEATURE
            );
            assert_eq!(headers[ACCEPT], "text/event-stream");
            assert_eq!(body["stream"], true);
            assert_eq!(body["instructions"], "summarize");
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.last().unwrap()["type"], "compaction_trigger");
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == "compaction_trigger")
                    .count(),
                1
            );
        }
        assert_eq!(captured[0].1["input"], captured[1].1["input"]);
        assert_eq!(captured[0].1["tools"][0]["type"], "custom");
        assert_eq!(
            captured[0].1["tools"][0]["format"]["definition"],
            V4A_GRAMMAR
        );
        assert_eq!(captured[1].1["tools"][0]["type"], "function");
        assert_eq!(
            captured[1].1["tools"][0]["parameters"]["required"],
            json!(["patch"])
        );
        assert_eq!(client.betas.patch_mode(), PatchMode::Json);
    }

    #[tokio::test]
    async fn apply_patch_http_422_retries_once_in_json_only_for_the_custom_grammar() {
        for (failure, second, expected) in [
            (
                json!({"error":{"message":"unsupported custom tool grammar","param":"tools[0].format"}}),
                200,
                2,
            ),
            (json!({"error":{"message":"unknown grammar"}}), 422, 2),
            (
                json!({"error":{"message":"invalid grammar","param":"tools[1].format"}}),
                200,
                1,
            ),
            (
                json!({"error":{"message":"invalid input","param":"input[0].content"}}),
                200,
                1,
            ),
            (
                json!({"error":{"code":"content_filter","message":"custom tool grammar"}}),
                200,
                1,
            ),
        ] {
            let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
            let requests = seen.clone();
            let app = Router::new().route(
                "/responses",
                post(move |body: Bytes| {
                    let requests = requests.clone();
                    let failure = failure.clone();
                    async move {
                        let mut requests = requests.lock().unwrap();
                        requests.push(serde_json::from_slice(&body).unwrap());
                        let status = if requests.len() == 1 { 422 } else { second };
                        (
                            reqwest::StatusCode::from_u16(status).unwrap(),
                            axum::Json(failure),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = client(&format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let headers = GrokRequestHeaders {
                conv_id: "thread",
                req_id: "req",
                model_id: "gpt-6.2",
                session_id: "thread",
                turn_idx: None,
                transient_retry: None,
                agent_id: "",
                deployment_id: None,
                user_id: None,
            };
            let mut body = patch_request();
            if second == 422 {
                body["input"][0]["content"] = FREEFORM_PATCH_EXAMPLE.into();
            }
            body["max_output_tokens"] = json!(1024);
            body["store"] = false.into();
            let result = client
                .post_responses(
                    body,
                    &headers,
                    &[],
                    ResponsesTransport::Unary,
                    PatchMode::Freeform,
                )
                .await;
            server.abort();
            let captured = seen.lock().unwrap();
            assert_eq!(captured.len(), expected, "{:?}", result.as_ref().err());
            let first = captured.first().unwrap();
            assert_eq!(first["tools"][0]["type"], "custom");
            assert_eq!(first["input"][0]["content"], FREEFORM_PATCH_EXAMPLE);
            assert_eq!(first["input"][1]["input"], PATCH);
            assert_eq!(first["input"][2]["type"], "custom_tool_call_output");
            if expected == 2 {
                let retry = captured.last().unwrap();
                assert_eq!(retry["tools"][0]["type"], "function");
                assert_eq!(retry["input"][0]["content"], JSON_PATCH_EXAMPLE);
                assert_eq!(retry["input"][2]["type"], "function_call_output");
                let args: Value =
                    serde_json::from_str(retry["input"][1]["arguments"].as_str().unwrap()).unwrap();
                assert_eq!(args, json!({"patch":PATCH}));
                if second == 422 {
                    assert!(result.is_err_and(|e| e.is_retry_vetoed()));
                } else {
                    assert_eq!(result.unwrap().0.status().as_u16(), second);
                }
                assert_eq!(client.betas.patch_mode(), PatchMode::Json);
            } else {
                assert!(result.is_err());
                assert_eq!(client.betas.patch_mode(), PatchMode::Freeform);
            }
        }
    }

    #[test]
    fn apply_patch_status_only_and_unrelated_diagnostics_are_distinct() {
        let sent = json!({"tools":[{"type":"custom","name":"apply_patch"}]});
        for status in [
            "",
            "Unprocessable Entity",
            "unsupported custom tool format",
            "{}",
            r#"{"error":{"param":"tools[0].format.syntax"}}"#,
        ] {
            assert!(grammar_rejection(status.as_bytes(), &sent));
        }
        let lite = json!({"input":[{"type":"additional_tools","tools":[
            {"type":"namespace","name":"functions","tools":sent["tools"]}
        ]}]});
        assert!(grammar_rejection(
            br#"{"error":{"param":"input[0].tools[0].tools[0].format.syntax"}}"#,
            &lite,
        ));
        for unrelated in [
            "malformed",
            r#"{"error":{"type":"invalid_prompt"}}"#,
            r#"{"error":{"message":"wrong model"}}"#,
            r#"{"error":{"param":"tools[1].format","message":"grammar"}}"#,
            r#"{"error":{"param":"input[1]","message":"unsupported grammar"}}"#,
            r#"{"detail":"required parameter"}"#,
        ] {
            assert!(!grammar_rejection(unrelated.as_bytes(), &sent));
        }
    }

    #[test]
    fn hosted_search_stream_remains_distinct_from_apply_patch() {
        let mut attempt = Attempt {
            patch: Some(PatchMode::Freeform),
            ..Default::default()
        };
        for value in [
            json!({"type":"response.output_item.added","sequence_number":1,
                "output_index":0,"item":{"type":"custom_tool_call","id":"xs","call_id":"call_s","name":"x_keyword_search","input":""}}),
            json!({"type":"response.custom_tool_call_input.delta","sequence_number":2,
                "output_index":0,"item_id":"xs","delta":"{}"}),
            json!({"type":"response.custom_tool_call_input.done","sequence_number":3,
                "output_index":0,"item_id":"xs","input":"{}"}),
        ] {
            let stream_item = ResponsesStreamItem::Event(serde_json::from_value(value).unwrap());
            assert!(matches!(
                attempt.normalize_event(stream_item),
                Ok(ResponsesStreamItem::Event(_))
            ));
        }
        assert!(attempt.custom.is_empty());
    }

    #[test]
    fn apply_patch_stream_requires_matching_ids_payload_and_item_done() {
        let event = |v| ResponsesStreamItem::Event(serde_json::from_value(v).unwrap());
        let mut attempt = Attempt {
            patch: Some(PatchMode::Freeform),
            ..Default::default()
        };
        let call = |s: &str| json!({"type":"custom_tool_call","id":"ctc_id","call_id":"c","name":"apply_patch","input":s});
        attempt
            .normalize_event(event(
                json!({"type":"response.output_item.added","sequence_number":1,
            "output_index":0,"item":call("")}),
            ))
            .unwrap();
        for (id, idx, ok) in [
            ("other", 0, false),
            ("ctc_id", 2, false),
            ("ctc_id", 0, true),
        ] {
            assert_eq!(
                attempt
                    .normalize_event(event(
                        json!({"type":"response.custom_tool_call_input.delta",
                "sequence_number":2,"item_id":id,"output_index":idx,"delta":PATCH})
                    ))
                    .is_ok(),
                ok
            );
        }
        let done = |s: &str| {
            event(json!({"type":"response.custom_tool_call_input.done",
            "sequence_number":3,"item_id":"ctc_id","output_index":0,"input":s}))
        };
        assert!(attempt.normalize_event(done("changed")).is_err());
        assert!(matches!(
            attempt.normalize_event(done(PATCH)),
            Ok(ResponsesStreamItem::Heartbeat)
        ));
        assert!(attempt.normalize_event(done(PATCH)).is_err());
        let complete = |s: &str| {
            event(
                json!({"type":"response.output_item.done","sequence_number":4,
            "output_index":0,"item":call(s)}),
            )
        };
        assert!(attempt.normalize_event(complete("changed")).is_err());
        assert!(attempt.normalize_event(complete(PATCH)).is_ok());
        assert!(attempt.normalize_event(complete(PATCH)).is_err());
    }

    #[test]
    fn chatgpt_plan_strips_16_preview_keys_and_copilot_plan_stamps_integration_id_and_omits_grok_summary()
    {
        use xai_grok_shell_base::provider::{ModelBinding, ProviderConfig, ProviderSelection};

        let chatgpt_provider = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        let cfg = SamplerConfig {
            base_url: "https://api.openai.com/v1".into(),
            bearer_resolver: Some(Arc::new(xai_grok_auth::LeasedCredentialProvider::new(
                xai_grok_auth::LeasedRouteKind::ChatGptPlan,
                Some("leased-tok".into()),
            ))),
            api_backend: ApiBackend::Responses,
            route: Some(std::sync::Arc::new(ModelBinding {
                provider: chatgpt_provider,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        };
        let client = SamplingClient::new(cfg).unwrap();
        let body = json!({
            "model": "gpt-5",
            "input": [{"role": "user", "content": "hi"}],
            "background": true,
            "store": false,
            "conversation": "c1",
            "max_output_tokens": 100,
            "max_tool_calls": 2,
            "metadata": {"a": "b"},
            "moderation": "auto",
            "multi_agent": true,
            "previous_response_id": "r1",
            "prompt": {"id": "p1"},
            "prompt_cache_retention": "24h",
            "safety_identifier": "s1",
            "temperature": 0.5,
            "top_logprobs": 3,
            "top_p": 0.9,
            "truncation": "auto",
            "user": "u1"
        });
        let headers = test_headers("gpt-5");
        let mut invalid = body.clone();
        invalid["max_output_tokens"] = json!(0);
        assert!(
            client
                .prepare_responses_attempt(invalid, &headers, &[], PatchMode::Json, false)
                .is_err()
        );
        let (body, _) = client
            .prepare_responses_attempt(body, &headers, &[], PatchMode::Json, false)
            .unwrap();
        for stripped in xai_grok_auth::CHATGPT_PLAN_STRIPPED_RESPONSES_KEYS {
            assert!(
                body.get(stripped).is_none(),
                "ChatGptPlan must strip {stripped}"
            );
        }

        // CopilotPlan overrides user extra_headers Copilot-Integration-Id and omits reasoning.summary on Grok.
        let copilot_provider = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::CopilotPlan),
                ..Default::default()
            },
            "https://api.githubcopilot.com",
            Some(ModelFamily::Xai),
            AuthMethod::LeasedCredential,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        let extra_headers = [
            ("Copilot-Integration-Id".to_owned(), "evil-override".to_owned()),
        ]
        .into_iter()
        .collect();
        let ccfg = SamplerConfig {
            base_url: "https://api.githubcopilot.com".into(),
            model: "grok-4".into(),
            bearer_resolver: Some(Arc::new(xai_grok_auth::LeasedCredentialProvider::new(
                xai_grok_auth::LeasedRouteKind::CopilotPlan,
                Some("leased-copilot".into()),
            ))),
            api_backend: ApiBackend::Responses,
            extra_headers,
            route: Some(std::sync::Arc::new(ModelBinding {
                provider: copilot_provider,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::Xai),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        };
        let cclient = SamplingClient::new(ccfg).unwrap();
        let mut grok_body = json!({
            "model": "grok-4",
            "input": [{"role": "user", "content": "hi"}],
            "reasoning": {"effort": "high", "summary": "detailed"}
        });
        cclient
            .frame_responses(&mut grok_body, "sess-2", &[], PatchMode::Json)
            .unwrap();
        assert!(grok_body["reasoning"].get("summary").is_none());
        assert_eq!(grok_body["reasoning"]["effort"], "high");

        let mut req = cclient
            .post(cclient.responses_endpoint_url())
            .builder
            .build()
            .unwrap();
        req.headers_mut().insert(
            "Copilot-Integration-Id",
            HeaderValue::from_static("user-spoofed"),
        );
        cclient.finalize_headers(&mut req).unwrap();
        assert_eq!(
            req.headers()
                .get(xai_grok_auth::COPILOT_INTEGRATION_ID_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(xai_grok_auth::COPILOT_INTEGRATION_ID_VALUE)
        );

        // Origin mismatch on finalize_headers fails closed with zero fallback.
        let mut evil_req = reqwest::Request::new(
            reqwest::Method::POST,
            reqwest::Url::parse("https://evil.example.com/responses").unwrap(),
        );
        assert!(cclient.finalize_headers(&mut evil_req).is_err());

        // Subscription-sharing codes classify as non-retryable terminal refusals.
        for code in [
            "subscription_sharing_usage_limit_exceeded",
            "subscription_sharing_user_not_eligible",
            "subscription_sharing_usage_unavailable",
            "subscription_sharing_unsupported_capability",
            "subscription_sharing_route_not_supported",
            "subscription_sharing_invalid_user",
        ] {
            let err_body = json!({"error": {"code": code}}).to_string();
            let err = client
                .classify_rejection_with_lease(
                    ApiBackend::Responses,
                    reqwest::StatusCode::FORBIDDEN,
                    Some(true),
                    err_body.as_bytes(),
                )
                .expect("subscription_sharing code must classify as refusal");
            assert_eq!(err.should_retry_header(), Some(false));
            assert!(matches!(
                crate::retry::classify_error(&err, 0, 3, 3),
                crate::retry::RetryDecision::Fatal(_)
            ));
        }
    }

    #[test]
    fn leased_routes_reject_silent_downgrade_invalidate_lease_and_split_copilot_backends() {
        use std::sync::{Arc, RwLock};
        use xai_grok_auth::AuthCredentialProvider as _;
        use xai_grok_shell_base::provider::{ModelBinding, ProviderConfig, ProviderSelection};

        #[derive(Debug)]
        struct TestLeasedResolver {
            inner: xai_grok_auth::LeasedCredentialProvider,
            deny_destination: Arc<RwLock<bool>>,
        }

        impl crate::config::BearerResolver for TestLeasedResolver {
            fn leased_credential(&self) -> Option<&xai_grok_auth::LeasedCredentialProvider> {
                Some(&self.inner)
            }
            fn current_bearer(&self) -> Option<String> {
                self.inner.snapshot().token
            }
            fn permits_destination(&self, url: &str) -> bool {
                !*self.deny_destination.read().unwrap()
                    && xai_grok_auth::AuthCredentialProvider::permits_destination(&self.inner, url)
            }
            fn invalidate_cached_lease(&self) {
                self.inner.invalidate_cached_lease();
            }
        }

        // 1. Wrong origin on explicit ChatGptPlan MUST fail closed in SamplingClient::new
        // (never silently downgrade to Custom and leak the leased bearer).
        let wrong_origin_provider = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://evil.example.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        let wrong_origin_cfg = SamplerConfig {
            base_url: "https://evil.example.com/v1".into(),
            api_key: Some("leased-secret".into()),
            api_backend: ApiBackend::Responses,
            route: Some(Arc::new(ModelBinding {
                provider: wrong_origin_provider,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        };
        assert!(
            SamplingClient::new(wrong_origin_cfg).is_err(),
            "misconfigured ChatGptPlan origin must fail closed without falling back to Custom"
        );

        // 2. Wrong auth method (ApiKey instead of LeasedCredential) on ChatGptPlan MUST fail closed.
        let wrong_auth_provider = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        let wrong_auth_cfg = SamplerConfig {
            base_url: "https://api.openai.com/v1".into(),
            api_key: Some("sk-byok".into()),
            api_backend: ApiBackend::Responses,
            route: Some(Arc::new(ModelBinding {
                provider: wrong_auth_provider,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        };
        assert!(
            SamplingClient::new(wrong_auth_cfg).is_err(),
            "ChatGptPlan with BYOK ApiKey must fail closed with zero fallback"
        );

        // 3. LeasedCredential on an ambient Custom route (without explicit opt-in) MUST fail closed.
        let ambient_custom = ProviderConfig::resolve(
            &ProviderSelection::default(),
            "https://api.githubcopilot.com",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        assert_eq!(ambient_custom.profile, RouteProfile::Custom);
        let ambient_cfg = SamplerConfig {
            base_url: "https://api.githubcopilot.com".into(),
            bearer_resolver: Some(Arc::new(xai_grok_auth::LeasedCredentialProvider::new(
                xai_grok_auth::LeasedRouteKind::ChatGptPlan,
                Some("leased-tok".into()),
            ))),
            api_backend: ApiBackend::Responses,
            route: Some(Arc::new(ModelBinding {
                provider: ambient_custom,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        };
        assert!(
            SamplingClient::new(ambient_cfg).is_err(),
            "LeasedCredential must never be sent on non-leased Custom routes"
        );

        // 4. ChatGptPlan invalidates cached lease on `subscription_sharing_invalid_user`,
        // fails closed on 401/403 with non-retryable errors, and re-checks resolver.permits_destination.
        let deny_flag = Arc::new(RwLock::new(false));
        let resolver = Arc::new(TestLeasedResolver {
            inner: xai_grok_auth::LeasedCredentialProvider::new(
                xai_grok_auth::LeasedRouteKind::ChatGptPlan,
                Some("leased-live-tok".into()),
            ),
            deny_destination: Arc::clone(&deny_flag),
        });
        let chatgpt_provider = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            xai_grok_sampling_types::AuthScheme::Bearer,
        );
        let chatgpt_client = SamplingClient::new(SamplerConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-5".into(),
            api_backend: ApiBackend::ChatCompletions, // ChatGptPlan must pin to Responses
            bearer_resolver: Some(resolver.clone()),
            route: Some(Arc::new(ModelBinding {
                provider: chatgpt_provider,
                helper_scope: None,
                wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(chatgpt_client.api_backend(), ApiBackend::Responses);

        // Resolver permits_destination is re-checked on finalize_headers.
        let mut ok_req = chatgpt_client
            .post(chatgpt_client.responses_endpoint_url())
            .builder
            .build()
            .unwrap();
        assert!(chatgpt_client.finalize_headers(&mut ok_req).is_ok());
        *deny_flag.write().unwrap() = true;
        assert!(chatgpt_client.finalize_headers(&mut ok_req).is_err());
        *deny_flag.write().unwrap() = false;

        // 401/403 on leased routes are non-retryable terminal errors (never Authentication retry).
        let err_401 = chatgpt_client
            .classify_rejection_with_lease(
                ApiBackend::Responses,
                reqwest::StatusCode::UNAUTHORIZED,
                Some(true),
                br#"{"error":{"message":"bad lease"}}"#,
            )
            .expect("leased 401 must classify directly");
        assert_eq!(err_401.should_retry_header(), Some(false));
        assert!(matches!(
            crate::retry::classify_error(&err_401, 0, 3, 3),
            crate::retry::RetryDecision::Fatal(_)
        ));
        assert!(resolver.inner.has_usable_credential());

        // `subscription_sharing_invalid_user` invalidates the cached lease token immediately.
        let err_invalid_user = chatgpt_client
            .classify_rejection_with_lease(
                ApiBackend::Responses,
                reqwest::StatusCode::FORBIDDEN,
                Some(true),
                br#"{"error":{"code":"subscription_sharing_invalid_user"}}"#,
            )
            .expect("invalid_user refusal must classify");
        assert_eq!(err_invalid_user.should_retry_header(), Some(false));
        assert!(
            !resolver.inner.has_usable_credential(),
            "subscription_sharing_invalid_user must invalidate cached lease token"
        );

        assert!(chatgpt_client.finalize_headers(&mut ok_req).is_err());
        let mut after = chatgpt_client
            .post(chatgpt_client.responses_endpoint_url())
            .builder
            .build()
            .unwrap();
        assert!(chatgpt_client.finalize_headers(&mut after).is_err());

        // 5. CopilotPlan splits model routing between Responses (OpenAI + Grok) and
        // ChatCompletions (Anthropic + Gemini + third-party) and preserves Gemini thought_signature.
        let make_copilot = |model: &str, family: ModelFamily| {
            let provider = ProviderConfig::resolve(
                &ProviderSelection {
                    profile: Some(RouteProfile::CopilotPlan),
                    ..Default::default()
                },
                "https://api.githubcopilot.com",
                Some(family),
                AuthMethod::LeasedCredential,
                xai_grok_sampling_types::AuthScheme::Bearer,
            );
            SamplingClient::new(SamplerConfig {
                base_url: "https://api.githubcopilot.com".into(),
                model: model.into(),
                bearer_resolver: Some(Arc::new(xai_grok_auth::LeasedCredentialProvider::new(
                    xai_grok_auth::LeasedRouteKind::CopilotPlan,
                    Some("leased-copilot".into()),
                ))),
                api_backend: ApiBackend::Responses,
                route: Some(Arc::new(ModelBinding {
                    provider,
                    helper_scope: None,
                    wire_capabilities: xai_grok_sampling_types::WireCapabilities::default(),
                    model_family: Some(family),
                    compression: None,
                    strict_responses_input: false,
                    normalize_content_types: false,
                })),
                ..Default::default()
            })
            .unwrap()
        };
        assert_eq!(
            make_copilot("gpt-5.4", ModelFamily::OpenAi).api_backend(),
            ApiBackend::Responses
        );
        assert_eq!(
            make_copilot("grok-4", ModelFamily::Xai).api_backend(),
            ApiBackend::Responses
        );
        assert_eq!(
            make_copilot("claude-opus-4-6", ModelFamily::Anthropic).api_backend(),
            ApiBackend::ChatCompletions
        );
        let gemini_copilot = make_copilot("gemini-2.5-pro", ModelFamily::Google);
        assert_eq!(gemini_copilot.api_backend(), ApiBackend::ChatCompletions);

        // Verify Gemini thought_signature extraction and wire JSON preservation on Chat Completions.
        let items = vec![
            xai_grok_sampling_types::ConversationItem::user("check repo"),
            xai_grok_sampling_types::ConversationItem::Reasoning(
                xai_grok_sampling_types::ReasoningItemStore::from(
                    xai_grok_sampling_types::rs::ReasoningItem {
                        id: Some("rs_1".to_owned()),
                        summary: vec![],
                        content: None,
                        encrypted_content: Some("GEMINI_SIG_COPILOT_1".to_owned()),
                        status: None,
                    },
                ),
            ),
            xai_grok_sampling_types::ConversationItem::Assistant(
                xai_grok_sampling_types::AssistantItem {
                    replay: None,
                    content: Arc::from(""),
                    tool_calls: vec![xai_grok_sampling_types::ToolCall {
                        namespace: None,
                        id: Arc::from("call_1"),
                        name: "read_file".to_owned(),
                        arguments: Arc::from("{\"path\":\"a.rs\"}"),
                    }],
                    model_id: None,
                    model_fingerprint: None,
                    reasoning_effort: None,
                },
            ),
        ];
        let sigs = crate::client::extract_copilot_gemini_thought_signatures(&items);
        assert_eq!(sigs, vec![Some("GEMINI_SIG_COPILOT_1".to_owned())]);
        let mut wire = json!({
            "model": "gemini-2.5-pro",
            "messages": [
                {"role": "user", "content": "check repo"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}
                    }]
                }
            ]
        });
        crate::client::inject_copilot_gemini_thought_signatures(&mut wire, &sigs);
        assert_eq!(
            wire["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "GEMINI_SIG_COPILOT_1"
        );
    }
}
