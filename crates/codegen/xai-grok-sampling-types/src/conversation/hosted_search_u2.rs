//! Rust property over the real Responses encoder for hosted tool search unit 2.
//!
//! Formal's fast-check properties drive a JS reference encoder. This test drives
//! `CreateResponse` plus the same hoist the sampler uses. The pre-u2 oracle is
//! the old composition (`tool_search_declaration_entry` of `Client` when
//! admitted), not `extra_tool_entries_for_route`, so an Off-vs-Off or
//! Client-vs-Client comparison is not comparing a function to itself.
//!
//! `FORMAL_TRACE_OUT`, when set, receives one `u2-pair` and one `u2-identity`
//! line per case (and the shipping fixture) before assertions run, so a failing
//! mutant still leaves a trace for `check-trace.mjs`.

use super::responses::{
    TOOL_SEARCH_DEFAULT_LIMIT, ToolSearchExecution, ToolSearchSourceListing,
    extra_tool_entries_with_declaration, responses_route_body, splice_responses_extra_tools,
    tool_search_declaration_entry,
};
use super::*;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Write;

const CASES: usize = 300;
const SEED: u64 = 42;
const BARE: &str = r#"{"type":"tool_search"}"#;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        debug_assert!(n > 0);
        (self.next_u64() as usize) % n
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 0
    }
}

struct GenTool {
    spec: ToolSpec,
    /// Generated so the domain matches formal's `strict` axis. The encoder has
    /// no strict field and must not start emitting one.
    strict: bool,
}

fn byte_at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(b'a')
}

fn gen_name(rng: &mut Rng) -> String {
    let first = b"abcdefghijklmnopqrstuvwxyz";
    let rest = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let len = 1 + rng.below(12);
    let mut name = String::with_capacity(len);
    name.push(byte_at(first, rng.below(first.len())) as char);
    for _ in 1..len {
        name.push(byte_at(rest, rng.below(rest.len())) as char);
    }
    name
}

fn gen_description(rng: &mut Rng) -> String {
    let alphabet = b"abcdefghijklmnopqrstuvwxyz ";
    let len = rng.below(21);
    (0..len)
        .map(|_| byte_at(alphabet, rng.below(alphabet.len())) as char)
        .collect()
}

fn gen_tools(rng: &mut Rng) -> Vec<GenTool> {
    let mut names = HashSet::new();
    let count = rng.below(7);
    let mut tools = Vec::with_capacity(count);
    let mut guard = 0;
    while tools.len() < count && guard < 10_000 {
        guard += 1;
        let name = gen_name(rng);
        if !names.insert(name.clone()) {
            continue;
        }
        let deferred = rng.bool();
        let strict = rng.bool();
        tools.push(GenTool {
            spec: ToolSpec {
                name,
                description: Some(gen_description(rng)),
                parameters: json!({"type": "object", "properties": {}}),
                exposure: if deferred {
                    ToolExposure::Deferred
                } else {
                    ToolExposure::Immediate
                },
            
                namespace: None,
            },
            strict,
        });
    }
    tools
}

fn gen_hosted(rng: &mut Rng) -> Vec<HostedTool> {
    let mut hosted = Vec::new();
    if rng.bool() {
        hosted.push(HostedTool::WebSearch { options: None });
    }
    if rng.bool() {
        hosted.push(HostedTool::XSearch { options: None });
    }
    hosted
}

/// What [`inject_hosted_collision`] did to a case.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Collision {
    None,
    /// A deferred tool named after a present hosted tool, beside the generated tools.
    Beside,
    /// The same, with every other tool forced Immediate, so the colliding tool
    /// is the only deferred one in the request and none reaches the wire.
    Only,
}

/// About half of the cases that have a hosted tool get a deferred function tool
/// named after that hosted tool's wire name. The encoder drops it for the
/// collision, so it must not count toward the Server declaration. Half of those
/// make it the only deferred tool, which is the case a predicate over the raw
/// request tools gets wrong.
fn inject_hosted_collision(
    rng: &mut Rng,
    tools: &mut Vec<GenTool>,
    hosted: &[HostedTool],
) -> Collision {
    if hosted.is_empty() || !rng.bool() {
        return Collision::None;
    }
    let name = hosted[rng.below(hosted.len())].wire_name();
    if tools.iter().any(|tool| tool.spec.name == name) {
        return Collision::None;
    }
    let only = rng.bool();
    if only {
        for tool in tools.iter_mut() {
            tool.spec.exposure = ToolExposure::Immediate;
        }
    }
    tools.push(GenTool {
        spec: ToolSpec {
            name: name.to_owned(),
            description: Some(gen_description(rng)),
            parameters: json!({"type": "object", "properties": {}}),
            exposure: ToolExposure::Deferred,
        
            namespace: None,
        },
        strict: rng.bool(),
    });
    if only {
        Collision::Only
    } else {
        Collision::Beside
    }
}

fn request_for(
    tools: Vec<ToolSpec>,
    hosted: Vec<HostedTool>,
    mode: crate::ToolSearchMode,
    admission: Option<SearchAdmission>,
    prompt: &str,
) -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::user(prompt)],
        tools,
        hosted_tools: hosted,
        search_admission: admission,
        tool_search: mode,
        model: Some("m".to_owned()),
        ..Default::default()
    }
}

/// Pre-u2 body. Forces `tool_search` off, then splices hosted entries with the
/// old client declaration when the admission bit is open. Does not call
/// `extra_tool_entries_for_route`.
fn pre_u2_body(req: &ConversationRequest) -> Value {
    let mut baseline = req.clone();
    baseline.tool_search = crate::ToolSearchMode::Off;
    let mut body = serde_json::to_value(crate::rs::CreateResponse::from(&baseline))
        .expect("CreateResponse serializes");
    let declaration = if baseline.search_admission.is_some_and(|a| a.admitted()) {
        Some(tool_search_declaration_entry(
            ToolSearchExecution::Client,
            &[],
            ToolSearchSourceListing::Omit,
            TOOL_SEARCH_DEFAULT_LIMIT,
        ))
    } else {
        None
    };
    let entries = extra_tool_entries_with_declaration(&baseline.hosted_tools, declaration);
    splice_responses_extra_tools(&mut body, entries);
    body
}

fn tool_array(body: &Value) -> &[Value] {
    body.get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn declarations(body: &Value) -> Vec<&Value> {
    tool_array(body)
        .iter()
        .filter(|tool| tool.get("type").and_then(Value::as_str) == Some("tool_search"))
        .collect()
}

fn strip_declarations(body: &Value) -> Value {
    let mut cloned = body.clone();
    let filtered: Vec<Value> = tool_array(body)
        .iter()
        .filter(|tool| tool.get("type").and_then(Value::as_str) != Some("tool_search"))
        .cloned()
        .collect();
    if let Some(object) = cloned.as_object_mut() {
        object.insert("tools".to_owned(), Value::Array(filtered));
    }
    cloned
}

/// Top-level tools, with namespace members flattened the way `checkDeferLoading` does.
fn flattened_tools(body: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    for tool in tool_array(body) {
        if tool.get("type").and_then(Value::as_str) == Some("namespace") {
            if let Some(members) = tool.get("tools").and_then(Value::as_array) {
                out.extend(members);
            }
        } else {
            out.push(tool);
        }
    }
    out
}

fn carries_defer_loading(tool: &Value) -> bool {
    if tool.get("defer_loading") == Some(&Value::Bool(true)) {
        return true;
    }
    tool.get("type").and_then(Value::as_str) == Some("namespace")
        && tool.get("tools").and_then(Value::as_array).is_some_and(|members| {
            members
                .iter()
                .any(|member| member.get("defer_loading") == Some(&Value::Bool(true)))
        })
}

fn defer_held(body: &Value, deferred: &[String]) -> Result<(), String> {
    let tools = flattened_tools(body);
    for name in deferred {
        let Some(tool) = tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name.as_str()))
        else {
            continue;
        };
        if tool.get("defer_loading") != Some(&Value::Bool(true)) {
            return Err(format!("U2.DeferLoadingKept {name}"));
        }
    }
    Ok(())
}

fn push_pair(
    lines: &mut Vec<String>,
    client: &Value,
    server: &Value,
    deferred: &[String],
    dialect: Option<ResponsesReplayDialect>,
    bridge_catalog: Option<&[String]>,
) {
    let mut value = json!({
        "kind": "u2-pair",
        "client": client,
        "server": server,
        "deferred": deferred,
    });
    if let Some(dialect) = dialect {
        value
            .as_object_mut()
            .expect("pair object")
            .insert("dialect".to_owned(), json!(dialect.trace_tag()));
    }
    if let Some(catalog) = bridge_catalog {
        value
            .as_object_mut()
            .expect("pair object")
            .insert("bridge_catalog".to_owned(), json!(catalog));
    }
    lines.push(serde_json::to_string(&value).expect("pair line"));
}

fn push_identity(lines: &mut Vec<String>, body: &Value, baseline: &Value) {
    lines.push(
        serde_json::to_string(&json!({
            "kind": "u2-identity",
            "body_text": serde_json::to_string(body).expect("body"),
            "baseline_text": serde_json::to_string(baseline).expect("baseline"),
        }))
        .expect("identity line"),
    );
}

fn specs_of(tools: &[GenTool]) -> Vec<ToolSpec> {
    tools.iter().map(|tool| tool.spec.clone()).collect()
}

/// Deferred tools that reach the wire. A tool named after a hosted tool is
/// dropped by the encoder, so it is not deferred on the wire.
fn deferred_wire_name(spec: &ToolSpec) -> String {
    if spec.namespace.is_some() {
        spec.name
            .split_once(FLAT_TOOL_NAME_DELIMITER)
            .map(|(_, tool)| tool.to_owned())
            .unwrap_or_else(|| spec.name.clone())
    } else {
        spec.name.clone()
    }
}

/// Deferred tools that reach the wire. A flat tool named after a hosted tool is
/// dropped by the encoder. A namespaced member stays, and its wire name is the
/// tool segment (what `checkDeferLoading` looks up inside the namespace).
fn deferred_names(tools: &[GenTool], hosted: &[HostedTool]) -> Vec<String> {
    tools
        .iter()
        .filter(|tool| tool.spec.exposure == ToolExposure::Deferred)
        .filter(|tool| {
            tool.spec.namespace.is_some()
                || !hosted.iter().any(|hosted| hosted.wire_name() == tool.spec.name)
        })
        .map(|tool| deferred_wire_name(&tool.spec))
        .collect()
}

struct Bodies {
    server: Value,
    client: Value,
    off: Value,
    off_baseline: Value,
    client_baseline: Value,
}

fn encode_case(tools: &[GenTool], hosted: &[HostedTool], prompt: &str) -> Bodies {
    let specs = specs_of(tools);
    let server_req = request_for(
        specs.clone(),
        hosted.to_vec(),
        crate::ToolSearchMode::Server,
        Some(SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: !specs.is_empty(),
        }),
        prompt,
    );
    let client_req = request_for(
        specs.clone(),
        hosted.to_vec(),
        crate::ToolSearchMode::Client,
        Some(SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        }),
        prompt,
    );
    let off_req = request_for(
        specs,
        hosted.to_vec(),
        crate::ToolSearchMode::Off,
        None,
        prompt,
    );
    let off_baseline = pre_u2_body(&off_req);
    let client_baseline = pre_u2_body(&client_req);
    Bodies {
        server: responses_route_body(&server_req),
        client: responses_route_body(&client_req),
        off: responses_route_body(&off_req),
        off_baseline,
        client_baseline,
    }
}

fn check_bodies(bodies: &Bodies, deferred: &[String], at: &str) -> Vec<String> {
    let mut failures = Vec::new();
    let fail = |failures: &mut Vec<String>, rule: &str, detail: String| {
        failures.push(format!("{at} {rule}: {detail}"));
    };

    let server_decls = declarations(&bodies.server);
    // Declared iff an emitted tool carries defer_loading. Zero such tools:
    // the Server body is the Off body (hs-live 400 on an empty surface).
    let emitted_deferred = tool_array(&bodies.server).iter().any(carries_defer_loading);
    if emitted_deferred != !deferred.is_empty() {
        fail(
            &mut failures,
            "U2.ExactlyOneDeclaration",
            format!(
                "emitted_deferred={emitted_deferred} but the generator deferred list is empty={}",
                deferred.is_empty()
            ),
        );
    }
    if emitted_deferred {
        if server_decls.len() != 1 {
            fail(
                &mut failures,
                "U2.ExactlyOneDeclaration",
                format!(
                    "server found {} declarations with defer_loading on the wire",
                    server_decls.len()
                ),
            );
        }
    } else if !server_decls.is_empty() {
        fail(
            &mut failures,
            "U2.ExactlyOneDeclaration",
            format!(
                "server found {} declarations with zero defer_loading tools",
                server_decls.len()
            ),
        );
    } else {
        let server_text = serde_json::to_string(&bodies.server).unwrap_or_default();
        let off_text = serde_json::to_string(&bodies.off).unwrap_or_default();
        if server_text != off_text {
            fail(
                &mut failures,
                "U2.ExactlyOneDeclaration",
                "zero-deferred server body differs from the Off body".to_owned(),
            );
        }
    }
    let client_decls = declarations(&bodies.client);
    if client_decls.len() != 1 {
        fail(
            &mut failures,
            "U2.ExactlyOneDeclaration",
            format!("client found {}", client_decls.len()),
        );
    }
    if declarations(&bodies.off).len() != 0 {
        fail(
            &mut failures,
            "U2.OffNoDeclaration",
            format!("off found {}", declarations(&bodies.off).len()),
        );
    }
    if let Some(declaration) = server_decls.first() {
        let text = serde_json::to_string(declaration).unwrap_or_default();
        if text != BARE {
            fail(&mut failures, "U2.ServerBare", text);
        }
        let leads = tool_array(&bodies.server)
            .first()
            .and_then(|tool| tool.get("type"))
            .and_then(Value::as_str)
            == Some("tool_search");
        if !leads {
            fail(
                &mut failures,
                "U2.ServerBare",
                "declaration is not tools[0]".to_owned(),
            );
        }
    }
    if let Some(declaration) = client_decls.first() {
        if declaration.get("execution").and_then(Value::as_str) != Some("client") {
            fail(
                &mut failures,
                "U2.ClientUnchanged",
                "client declaration lost execution:client".to_owned(),
            );
        }
    }
    if let Err(detail) = defer_held(&bodies.server, deferred) {
        fail(&mut failures, "U2.DeferLoadingKept", detail);
    }
    let server_rest =
        serde_json::to_string(&strip_declarations(&bodies.server)).unwrap_or_default();
    let client_rest =
        serde_json::to_string(&strip_declarations(&bodies.client)).unwrap_or_default();
    if server_rest != client_rest {
        fail(
            &mut failures,
            "U2.OnlyDeclarationDiffers",
            "server and client differ outside the declaration".to_owned(),
        );
    }
    let off_text = serde_json::to_string(&bodies.off).unwrap_or_default();
    let off_base = serde_json::to_string(&bodies.off_baseline).unwrap_or_default();
    if off_text != off_base {
        fail(
            &mut failures,
            "U2.ByteIdentical",
            "off body differs from the pre-u2 encoder".to_owned(),
        );
    }
    let client_text = serde_json::to_string(&bodies.client).unwrap_or_default();
    let client_base = serde_json::to_string(&bodies.client_baseline).unwrap_or_default();
    if client_text != client_base {
        fail(
            &mut failures,
            "U2.ByteIdentical",
            "client body differs from the pre-u2 encoder".to_owned(),
        );
    }
    let _strict_ignored = bodies
        .server
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|tool| tool.get("strict").is_some());
    if _strict_ignored {
        fail(
            &mut failures,
            "U2.ByteIdentical",
            "encoder emitted strict; the pre-u2 function tool has no strict key".to_owned(),
        );
    }
    failures
}

fn shipping_tools() -> Vec<GenTool> {
    vec![GenTool {
        spec: ToolSpec {
            name: "lookup_shipping_eta".to_owned(),
            description: Some("Look up the shipping ETA for an order ID.".to_owned()),
            parameters: json!({
                "type": "object",
                "properties": {"order_id": {"type": "string"}},
                "required": ["order_id"],
                "additionalProperties": false
            }),
            exposure: ToolExposure::Deferred,
        
            namespace: None,
        },
        strict: true,
    }]
}

fn write_trace(lines: &[String]) {
    let Ok(path) = std::env::var("FORMAL_TRACE_OUT") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut file = std::fs::File::create(&path).unwrap_or_else(|error| {
        panic!("FORMAL_TRACE_OUT {path} could not be created: {error}");
    });
    for line in lines {
        writeln!(file, "{line}").expect("trace line writes");
    }
}

fn plain_spec(name: &str, exposure: ToolExposure, namespace: Option<&str>) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        parameters: json!({"type": "object", "properties": {}}),
        exposure,
        namespace: namespace.map(str::to_owned),
    }
}

fn assert_line_dialect(line: &Value, expected: Option<ResponsesReplayDialect>) {
    let got = line.get("dialect").and_then(Value::as_str);
    let want = expected.map(ResponsesReplayDialect::trace_tag);
    assert_eq!(
        got,
        want,
        "dialect tag {}, line said {}",
        want.unwrap_or("omitted"),
        got.unwrap_or("omitted")
    );
}

fn push_wire(
    lines: &mut Vec<String>,
    mode: &str,
    deferred: &[String],
    dialect: Option<ResponsesReplayDialect>,
    bridge_catalog: &[String],
    body: &Value,
) {
    let mut value = json!({
        "wire": "responses",
        "mode": mode,
        "deferred": deferred,
        "bridge_catalog": bridge_catalog,
        "body": body,
    });
    if let Some(dialect) = dialect {
        value
            .as_object_mut()
            .expect("wire object")
            .insert("dialect".to_owned(), json!(dialect.trace_tag()));
    }
    lines.push(serde_json::to_string(&value).expect("wire line"));
}

fn f2_shape(server: &Value, client: &Value) -> Vec<String> {
    let mut failures = Vec::new();
    let namespaces: Vec<&Value> = tool_array(server)
        .iter()
        .filter(|tool| tool.get("type").and_then(Value::as_str) == Some("namespace"))
        .collect();
    let Some(namespace) = namespaces.first().copied().filter(|_| namespaces.len() == 1) else {
        failures.push(format!("f2 expected one namespace, found {}", namespaces.len()));
        return failures;
    };
    if namespace.get("name").and_then(Value::as_str) != Some("mcp__crm") {
        failures.push(format!("f2 namespace name {:?}", namespace.get("name")));
    }
    if namespace.get("description").and_then(Value::as_str)
        != Some("Tools for working with crm.")
    {
        failures.push(format!("f2 description {:?}", namespace.get("description")));
    }
    if namespace.get("defer_loading").is_some() {
        failures.push("f2 namespace object carries defer_loading".to_owned());
    }
    let members = namespace.get("tools").and_then(Value::as_array);
    let member_ok = members.is_some_and(|members| {
        members.len() == 1
            && members
                .first()
                .and_then(|member| member.get("name"))
                .and_then(Value::as_str)
                == Some("list")
            && members.first().and_then(|member| member.get("defer_loading"))
                == Some(&Value::Bool(true))
    });
    if !member_ok {
        failures.push(format!("f2 member {members:?}"));
    }
    let decls = declarations(server);
    let bare = decls
        .first()
        .and_then(|declaration| serde_json::to_string(declaration).ok());
    if decls.len() != 1 || bare.as_deref() != Some(BARE) {
        failures.push(format!("f2 declaration {decls:?}"));
    }
    let bridge_on_server = flattened_tools(server).iter().any(|tool| {
        matches!(
            tool.get("name").and_then(Value::as_str),
            Some("search_tool" | "use_tool")
        )
    });
    if bridge_on_server {
        failures.push("f2 server body still has the bridge".to_owned());
    }
    let client_names: Vec<&str> = flattened_tools(client)
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    if !client_names.contains(&"search_tool") || !client_names.contains(&"use_tool") {
        failures.push(format!("f2 client bridge missing: {client_names:?}"));
    }
    if tool_array(client)
        .iter()
        .any(|tool| tool.get("type").and_then(Value::as_str) == Some("namespace"))
    {
        failures.push("f2 client body has a namespace".to_owned());
    }
    failures
}

/// Eligible Codex Server lines, plus ineligible lines that still have MCP
/// connected (`bridge_catalog`). Tags come from the row dialect. `None` stays omitted.
fn append_f2_receipt(lines: &mut Vec<String>, failures: &mut Vec<String>) {
    let catalog = vec!["crm__list".to_owned()];
    let member = plain_spec("crm__list", ToolExposure::Deferred, Some("mcp__crm"));
    let mut server = request_for(
        vec![member],
        vec![],
        crate::ToolSearchMode::Server,
        Some(SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }),
        "f2",
    );
    server.responses_dialect = Some(ResponsesReplayDialect::Codex);
    let mut client = request_for(
        vec![
            plain_spec("search_tool", ToolExposure::Immediate, None),
            plain_spec("use_tool", ToolExposure::Immediate, None),
        ],
        vec![],
        crate::ToolSearchMode::Client,
        Some(SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        }),
        "f2",
    );
    client.responses_dialect = Some(ResponsesReplayDialect::Codex);
    let server_body = responses_route_body(&server);
    let client_body = responses_route_body(&client);
    failures.extend(f2_shape(&server_body, &client_body));
    let deferred = vec!["list".to_owned()];
    let before = lines.len();
    push_pair(
        lines,
        &client_body,
        &server_body,
        &deferred,
        Some(ResponsesReplayDialect::Codex),
        Some(&catalog),
    );
    push_wire(
        lines,
        "server",
        &deferred,
        Some(ResponsesReplayDialect::Codex),
        &catalog,
        &server_body,
    );

    let connected = vec![
        GenTool {
            spec: plain_spec("lookup_order", ToolExposure::Deferred, None),
            strict: false,
        },
        GenTool {
            spec: plain_spec("search_tool", ToolExposure::Immediate, None),
            strict: false,
        },
        GenTool {
            spec: plain_spec("use_tool", ToolExposure::Immediate, None),
            strict: false,
        },
    ];
    for dialect in [ResponsesReplayDialect::Xai, ResponsesReplayDialect::Other] {
        let bodies = encode_case(&connected, &[], "ineligible");
        let names = deferred_names(&connected, &[]);
        failures.extend(check_bodies(
            &bodies,
            &names,
            dialect.trace_tag(),
        ));
        push_pair(
            lines,
            &bodies.client,
            &bodies.server,
            &names,
            Some(dialect),
            Some(&catalog),
        );
        push_wire(
            lines,
            "server",
            &names,
            Some(dialect),
            &catalog,
            &bodies.server,
        );
    }
    let client_row = encode_case(&connected, &[], "gpt-oss-client");
    let client_names = deferred_names(&connected, &[]);
    push_wire(
        lines,
        "client",
        &client_names,
        Some(ResponsesReplayDialect::Codex),
        &catalog,
        &client_row.client,
    );

    let expected = [
        ResponsesReplayDialect::Codex,
        ResponsesReplayDialect::Codex,
        ResponsesReplayDialect::Xai,
        ResponsesReplayDialect::Xai,
        ResponsesReplayDialect::Other,
        ResponsesReplayDialect::Other,
        ResponsesReplayDialect::Codex,
    ];
    let added = &lines[before..];
    if added.len() != expected.len() {
        failures.push(format!(
            "f2 receipt added {} lines, expected {}",
            added.len(),
            expected.len()
        ));
        return;
    }
    for (line, dialect) in added.iter().zip(expected) {
        let value: Value = serde_json::from_str(line).expect("f2 trace line");
        let got = value.get("dialect").and_then(Value::as_str);
        if got != Some(dialect.trace_tag()) {
            failures.push(format!(
                "dialect tag {}, line said {}",
                dialect.trace_tag(),
                got.unwrap_or("omitted")
            ));
        }
    }
}

#[test]
#[should_panic(expected = "dialect tag xai, line said codex")]
fn u2_flipped_xai_server_dialect_is_rejected() {
    let mut line = json!({
        "kind": "u2-pair",
        "dialect": "xai",
    });
    line.as_object_mut()
        .expect("object")
        .insert("dialect".to_owned(), json!("codex"));
    assert_line_dialect(&line, Some(ResponsesReplayDialect::Xai));
}

#[test]
fn u2_hosted_declaration() {
    let mut rng = Rng(SEED);
    let mut lines = Vec::with_capacity(CASES * 2 + 4);
    let mut failures = Vec::new();
    let mut strict_seen = 0usize;
    let mut collisions_beside = 0usize;
    let mut collisions_only = 0usize;

    for index in 0..CASES {
        let mut generated = gen_tools(&mut rng);
        let hosted = gen_hosted(&mut rng);
        match inject_hosted_collision(&mut rng, &mut generated, &hosted) {
            Collision::None => {}
            Collision::Beside => collisions_beside += 1,
            Collision::Only => collisions_only += 1,
        }
        strict_seen += generated.iter().filter(|tool| tool.strict).count();
        let deferred = deferred_names(&generated, &hosted);
        let bodies = encode_case(&generated, &hosted, "hi");
        push_pair(&mut lines, &bodies.client, &bodies.server, &deferred, None, None);
        if index % 2 == 0 {
            push_identity(&mut lines, &bodies.off, &bodies.off_baseline);
        } else {
            push_identity(&mut lines, &bodies.client, &bodies.client_baseline);
        }
        failures.extend(check_bodies(&bodies, &deferred, &format!("case {index}")));
    }

    let shipping = shipping_tools();
    let deferred = deferred_names(&shipping, &[]);
    let bodies = encode_case(&shipping, &[], "when does order 7 ship?");
    push_pair(&mut lines, &bodies.client, &bodies.server, &deferred, None, None);
    push_identity(&mut lines, &bodies.client, &bodies.client_baseline);
    lines.push(
        serde_json::to_string(&json!({
            "wire": "responses",
            "mode": "server",
            "deferred": deferred,
            "body": bodies.server,
        }))
        .expect("shipping wire line"),
    );
    failures.extend(check_bodies(&bodies, &deferred, "shipping"));
    let function = tool_array(&bodies.server)
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some("lookup_shipping_eta"));
    if function.and_then(|tool| tool.get("defer_loading")) != Some(&Value::Bool(true)) {
        failures.push(
            "shipping U2.DeferLoadingKept: lookup_shipping_eta lost defer_loading".to_owned(),
        );
    }

    const LAUNCH_BASE_LINES: usize = 603;
    assert_eq!(
        lines.len(),
        LAUNCH_BASE_LINES,
        "the launch-base prefix must stay 603 lines so the golden compare is the prefix"
    );
    let golden_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/f2_ineligible_goldens/u2-base.jsonl");
    let golden = std::fs::read_to_string(&golden_path)
        .unwrap_or_else(|error| panic!("missing u2 golden {}: {error}", golden_path.display()));
    let golden_lines: Vec<&str> = golden.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(golden_lines.len(), lines.len(), "golden line count");
    for (index, (got, want)) in lines.iter().zip(golden_lines.iter()).enumerate() {
        assert_eq!(got, want, "u2 prefix line {index} drifted from the launch-base golden");
    }
    for line in &lines {
        let value: Value = serde_json::from_str(line).expect("base trace line");
        assert!(
            value.get("dialect").is_none(),
            "a None dialect is omitted, never written: {line}"
        );
    }
    append_f2_receipt(&mut lines, &mut failures);

    write_trace(&lines);
    eprintln!(
        "u2 hosted-name collisions: {collisions_beside} beside other tools, {collisions_only} as the only deferred tool, of {CASES} cases"
    );
    assert!(
        collisions_only > 0 && collisions_beside > 0,
        "the generator must cover deferred tools that collide with a hosted name"
    );
    assert!(strict_seen > 0, "the generator must cover the strict axis");
    assert!(
        failures.is_empty(),
        "{} u2 contract failure(s):\n{}",
        failures.len(),
        failures
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
