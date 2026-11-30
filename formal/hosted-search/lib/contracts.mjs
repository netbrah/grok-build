// Contracts for hs-u2..u4 as predicates over request bodies (JSON values).
// Each check returns a list of violations: [{rule, at, detail}]. Empty = holds.
// Rule names match the TLA+ invariants in spec/ and the README table.

export const TOOL_SEARCH = 'tool_search';
export const TSC = 'tool_search_call';
export const TSO = 'tool_search_output';
export const R_HOSTED = new Set([TSC, TSO]);
export const M_HOSTED = new Set(['server_tool_use', 'tool_search_tool_result']);
// Keys measured as rejected on a replayed item (brief :20). Extend only with evidence.
export const RESPONSE_ONLY_KEYS = ['created_by'];

const v = (rule, at, detail) => ({ rule, at, detail });
const isServer = (it) => it && it.execution === 'server';
const typeOf = (it) => (it && typeof it === 'object' ? it.type : undefined);

// ---- u2: the declaration -------------------------------------------------
// Deferred tools, as the provider's declare-iff rule counts them (r6, EL 2026-11-30).
// - a top-level tool with defer_loading:true (function; also `type: mcp`, which docs and
//   openapi allow but no capture covers: tools-tool-search.md:14, openapi.yaml:57691-57694@abe304d);
// - each member function of a `type: namespace` with defer_loading:true. Docs: "For
//   namespaces, defer_loading applies to the functions inside the namespace, not to the
//   namespace object itself" (harness-lab docs/openai/.../tools-tool-search.md:20). Measured
//   200 with bare tool_search and deferred namespace members only, zero top-level deferred
//   tools: P1-mini/mcp_hosted_t1.req.json, u2u4-sol/t1_ns.req.json (first-party captures,
//   @0a8f2a5 / @b3f06f4). F2 brief: F1's predicate "must count deferred namespace members"
//   (hs-f2-mcp-deferred.md:50-52, harness-lab PR #59 @aa110842).
// - NOT defer_loading on the namespace object: NamespaceToolParam has no such field
//   (openapi.yaml:85387-85420@abe304d); U2.NoDoubleExposure.NamespaceDefer rejects it.
const isNamespace = (t) => typeOf(t) === 'namespace';
const membersOf = (t) => (Array.isArray(t?.tools) ? t.tools : []);
export function deferredToolCount(tools) {
  let n = 0;
  for (const t of tools || []) {
    if (!t || typeOf(t) === TOOL_SEARCH) continue;
    if (isNamespace(t)) n += membersOf(t).filter((m) => m && m.defer_loading === true).length;
    else if (t.defer_loading === true) n++;
  }
  return n;
}

// mode: 'off' | 'client' | 'server'. strictBare: server entry must be exactly {"type":"tool_search"}.
export function checkDeclaration(body, mode, { strictBare = true } = {}) {
  const out = [];
  const tools = Array.isArray(body?.tools) ? body.tools : [];
  const decls = tools.map((t, i) => [t, i]).filter(([t]) => typeOf(t) === TOOL_SEARCH);
  if (mode === 'off') {
    if (decls.length) out.push(v('U2.OffNoDeclaration', `tools[${decls[0][1]}]`, 'off row declares tool_search'));
    return out;
  }
  // Server rows declare iff at least one tool carries defer_loading:true. A bare
  // declaration with no deferred tool is a provider 400: "Invalid Value:
  // 'tools.tool_search'. tools.tool_search requires at least one deferred tool."
  // (hs-live P2, EL 2026-11-30; grok-build responses.rs:919-932@6448546d declares
  // unconditionally on Server rows). Zero deferred tools: no declaration, and the
  // body is otherwise the Off body (checked against the model in fast-check).
  // r6: deferred namespace members count (see deferredToolCount).
  if (mode === 'server' && deferredToolCount(tools) === 0) {
    if (decls.length) out.push(v('U2.ExactlyOneDeclaration', `tools[${decls[0][1]}]`, `server row declares tool_search with zero defer_loading tools (measured 400, hs-live P2)`));
    return out;
  }
  if (decls.length !== 1) {
    out.push(v('U2.ExactlyOneDeclaration', 'tools', `found ${decls.length} tool_search entries`));
    return out;
  }
  const [d, i] = decls[0];
  if (mode === 'server') {
    if ('description' in d || 'parameters' in d)
      out.push(v('U2.ServerBare', `tools[${i}]`, 'server declaration carries description/parameters (measured 400, brief :18)'));
    if (d.execution !== undefined && d.execution !== 'server')
      out.push(v('U2.ServerBare', `tools[${i}]`, `execution=${JSON.stringify(d.execution)}`));
    if (strictBare && JSON.stringify(d) !== '{"type":"tool_search"}')
      out.push(v('U2.ServerBare', `tools[${i}]`, `not bare: ${Object.keys(d).join(',')}`));
  }
  if (mode === 'client' && d.execution !== 'client')
    out.push(v('U2.ClientUnchanged', `tools[${i}]`, 'client declaration lost execution:"client"'));
  return out;
}

// deferred: names of tools that must carry defer_loading:true on this row.
export function checkDeferLoading(body, deferred) {
  const out = [];
  const tools = Array.isArray(body?.tools) ? body.tools : [];
  for (const name of deferred) {
    const flat = tools.flatMap((x) => (isNamespace(x) ? membersOf(x) : [x]));
    const t = flat.find((x) => x && (x.name === name || x?.function?.name === name));
    if (!t) continue; // absence is the declaration's business, not this rule's
    if (t.defer_loading !== true) out.push(v('U2.DeferLoadingKept', name, 'deferred tool lost defer_loading:true'));
  }
  return out;
}

// server body vs client body for the same session: identical except the one
// declaration entry, and the non-declaration tools keep order and bytes.
// r6: the F2 delta (mcp__ namespaces added on the server body, search_tool/use_tool
// withheld) is set aside ONLY on an eligible row: a Codex-dialect Responses Server row
// (`dialect:"codex"` on the u2-pair line) with >=1 MCP member (F2 brief :16-21, :47;
// øp knowledge/lead/sitrep.md:60@744160e "Codex-dialect Responses server rows only").
// The delta itself is judged by U2.NoDoubleExposure*. Any other row, including a pair
// with no dialect tag, stays byte-strict, so the F2 delta on an ineligible row fails here.
export function checkServerVsClient(serverBody, clientBody, { dialect } = {}) {
  const out = [];
  const f2 = dialect === 'codex' && mcpMembers(serverBody?.tools || []).length > 0;
  const strip = (b, side) => {
    const c = structuredClone(b);
    c.tools = (c.tools || []).filter((t) => typeOf(t) !== TOOL_SEARCH
      && !(f2 && isBridge(t)) && !(f2 && side === 'server' && isMcpNamespace(t)));
    return c;
  };
  const a = JSON.stringify(strip(serverBody, 'server'));
  const b = JSON.stringify(strip(clientBody, 'client'));
  if (a !== b) out.push(v('U2.OnlyDeclarationDiffers', 'body', 'server and client bodies differ outside the declaration'));
  return out;
}

// off/client rows: byte-identical to the baseline body captured before u2.
export function checkByteIdentical(bodyText, baselineText) {
  return bodyText === baselineText ? [] : [v('U2.ByteIdentical', 'body', 'bytes differ from baseline')];
}

// ---- u2 / F2: no double exposure ---------------------------------------------------
// F2 (harness-lab PR #59 @aa110842, brief campaigns/hosted-search/briefs/hs-f2-mcp-deferred.md)
// emits each MCP server as {"type":"namespace","name":"mcp__<server>","tools":[member
// functions with defer_loading:true]} (:39-43) on Responses + ToolSearchMode::Server +
// ResponsesReplayDialect::Codex rows only (:16-21), and withholds the bridge there
// "whenever F2 emits at least one MCP member": "Each MCP member then has exactly one call
// path, and the bridge is never present beside them" (:46-48). Invariant asked of formal
// (:100): "on a Server row, no MCP member is reachable both as a deferred function or
// namespace member and through search_tool/use_tool".
//   U2.NoDoubleExposure (a): no MCP member has two call paths on a Server row: not through
//     the bridge (search_tool/use_tool present, and the member's catalog key
//     `<server>__<tool>` (:45; xai-grok-mcp/src/tool_name.rs qualify_mcp_tool_name) is in
//     `bridge_catalog` when the line carries one; without it the whole catalog is assumed
//     reachable), and not as a top-level function named `<server>__<tool>` or
//     `mcp__<server>__<tool>` (:48 "exactly one call path").
//   U2.NoDoubleExposure.NamespaceDefer (b): defer_loading never sits on a namespace object
//     (:42; docs tools-tool-search.md:20; NamespaceToolParam has no such field).
//   U2.NoDoubleExposure.BridgeWithheld (c): on a Codex-dialect Server row (`dialect:"codex"`
//     on the trace line; the brief scopes nothing else) with at least one MCP member, neither
//     search_tool nor use_tool is in tools, whatever the bridge catalog holds (:47-48).
//     Zero MCP members: the bridge may stay (:49). Rows without a dialect tag are not judged
//     by (c); (a) still applies to them.
export const BRIDGE_NAMES = new Set(['search_tool', 'use_tool']); // search_tool/mod.rs:14, use_tool/mod.rs:15
export const MCP_NS_PREFIX = 'mcp__';
const toolName = (t) => t?.name ?? t?.function?.name;
const isBridge = (t) => typeOf(t) === 'function' && BRIDGE_NAMES.has(toolName(t));
const isMcpNamespace = (t) => isNamespace(t) && typeof t.name === 'string' && t.name.startsWith(MCP_NS_PREFIX);
// every function member of an mcp__<server> namespace, with its catalog key
export function mcpMembers(tools) {
  const out = [];
  (tools || []).forEach((t, i) => {
    if (!isMcpNamespace(t)) return;
    const server = t.name.slice(MCP_NS_PREFIX.length);
    membersOf(t).forEach((m, j) => {
      if (m && typeOf(m) === 'function' && typeof m.name === 'string')
        out.push({ at: `tools[${i}].tools[${j}]`, ns: t.name, name: m.name, key: `${server}__${m.name}`, deferred: m.defer_loading === true });
    });
  });
  return out;
}
export function checkNoDoubleExposure(body, { dialect, bridgeCatalog } = {}) {
  const out = [];
  const tools = Array.isArray(body?.tools) ? body.tools : [];
  tools.forEach((t, i) => {
    if (isNamespace(t) && 'defer_loading' in t)
      out.push(v('U2.NoDoubleExposure.NamespaceDefer', `tools[${i}]`, `defer_loading on namespace object ${t.name} (members only: tools-tool-search.md:20, brief :42)`));
  });
  const members = mcpMembers(tools);
  if (!members.length) return out;
  const bridge = tools.map((t, i) => [t, i]).filter(([t]) => isBridge(t));
  const topLevel = new Map(tools.map((t, i) => [t, i]).filter(([t]) => typeOf(t) === 'function' && !isBridge(t)).map(([t, i]) => [toolName(t), i]));
  const catalog = Array.isArray(bridgeCatalog) ? new Set(bridgeCatalog) : null;
  for (const m of members) {
    if (bridge.length && (!catalog || catalog.has(m.key)))
      out.push(v('U2.NoDoubleExposure', m.at, `${m.ns}.${m.name} is also reachable through ${bridge.map(([t]) => toolName(t)).join('/')} (catalog key ${m.key})`));
    for (const alias of [m.key, `${m.ns}__${m.name}`])
      if (topLevel.has(alias))
        out.push(v('U2.NoDoubleExposure', m.at, `${m.ns}.${m.name} is also a top-level function tools[${topLevel.get(alias)}] (${alias})`));
  }
  if (dialect === 'codex')
    for (const [t, i] of bridge)
      out.push(v('U2.NoDoubleExposure.BridgeWithheld', `tools[${i}]`, `${toolName(t)} on a Codex-dialect Server row with ${members.length} MCP member(s) (brief :47-48)`));
  return out;
}

// ---- u3: replayed input ----------------------------------------------------
// Top-level replay allow-lists, pinned to the code: grok-build
// crates/codegen/xai-grok-sampling-types/src/conversation/tool_search.rs:230-231
// (CALL_REPLAYABLE_KEYS) and :238-239 (OUTPUT_REPLAYABLE_KEYS) @1b82c588.
// They equal the Responses input-param property sets (refs/openai__openai-openapi/
// openapi.yaml:86567-86603, 86698-86736@abe304d) and the keys of a measured 200
// replay (harness-lab knowledge/openai/probes/out/first-party/P1-mini/
// h_t2a_verbatim.req.json@0a8f2a5 input[2], input[3]). Nested tools[] entries pass
// through verbatim (that replay carried tools[0].output_schema: null).
export const CALL_REPLAYABLE_KEYS = Object.freeze(['arguments', 'call_id', 'execution', 'id', 'status', 'type']);
export const OUTPUT_REPLAYABLE_KEYS = Object.freeze(['call_id', 'execution', 'id', 'status', 'tools', 'type']);

// The set a server-minted half is stored with, when the trace carries no stored
// copy: first-party server items carry every allow-listed key (plus response-only
// ones) (harness-lab swarm/hosted-search-impl/HANDOFF-oai-harness-u2u4.md:30@b3f06f4;
// P1-mini/h_t2a_verbatim.req.json@0a8f2a5; grok-build hosted_search_u3.rs:45-68@1b82c588).
const FIRST_PARTY_SERVER_STORED = { [TSC]: CALL_REPLAYABLE_KEYS, [TSO]: OUTPUT_REPLAYABLE_KEYS };

// U3.ReplayKeysExact (EL, 2026-11-30 07:38 ET): for each replayed tool_search_call /
// tool_search_output, keys(replayed) == keys(stored) ∩ allow-list. Set equality: a
// key missing from the replay fails, an extra key fails.
// `stored`: optional array of the stored discovery items, matched to the replayed
// halves by kind and order (k-th call ↔ k-th stored call). Without it, a server half
// is compared to FIRST_PARTY_SERVER_STORED and a client half is not checked here
// (U3.AllowListKeys still bounds it from above).
export function checkReplayKeysExact(input, stored) {
  const out = [];
  if (!Array.isArray(input)) return out;
  const byKind = { [TSC]: [], [TSO]: [] };
  if (Array.isArray(stored)) for (const s of stored) if (s && byKind[typeOf(s)]) byKind[typeOf(s)].push(s);
  const seen = { [TSC]: 0, [TSO]: 0 };
  input.forEach((it, i) => {
    const k = typeOf(it);
    if (k !== TSC && k !== TSO) return;
    const allowed = k === TSC ? CALL_REPLAYABLE_KEYS : OUTPUT_REPLAYABLE_KEYS;
    const src = Array.isArray(stored) ? byKind[k][seen[k]++] : undefined;
    let storedKeys;
    if (src) storedKeys = Object.keys(src);
    else if (!Array.isArray(stored) && isServer(it)) storedKeys = FIRST_PARTY_SERVER_STORED[k];
    else return;
    const want = new Set(storedKeys.filter((x) => allowed.includes(x)));
    const got = new Set(Object.keys(it));
    for (const x of want) if (!got.has(x)) out.push(v('U3.ReplayKeysExact', `input[${i}].${x}`, `allow-listed stored key missing from the replayed ${k}`));
    for (const x of got) if (!want.has(x)) out.push(v('U3.ReplayKeysExact', `input[${i}].${x}`, `replayed ${k} key is not in stored ∩ allow-list`));
  });
  return out;
}

// opts.wireAdjacent: also require each server call to be immediately followed by
//   its output (the pre-r2 rule; now an advisory query, see README).
// opts.allowList: also require tsc/tso top-level keys within the measured sets, and
//   U3.ReplayKeysExact (opts.stored: the stored discovery items, see above).
export function checkReplayInput(input, { wireAdjacent = false, allowList = false, stored } = {}) {
  const out = [];
  if (!Array.isArray(input)) return out;
  if (allowList) out.push(...checkReplayKeysExact(input, stored));
  // created_by 400s on tool_search_call, tool_search_output and function_call
  // (harness-lab swarm/hosted-search-impl/HANDOFF-oai-harness.md:32-36@0382e12), so every item is checked.
  input.forEach((it, i) => {
    if (!it || typeof it !== 'object') return;
    for (const k of RESPONSE_ONLY_KEYS)
      if (k in it) out.push(v('U3.ReplayStripsResponseOnly', `input[${i}].${k}`, 'response-only key replayed (measured 400, brief :20)'));
    if (allowList && (typeOf(it) === TSC || typeOf(it) === TSO)) {
      const allowed = typeOf(it) === TSC ? CALL_REPLAYABLE_KEYS : OUTPUT_REPLAYABLE_KEYS;
      for (const k of Object.keys(it))
        if (!allowed.includes(k)) out.push(v('U3.AllowListKeys', `input[${i}].${k}`, `key outside the ${typeOf(it)} input-param set`));
    }
  });
  // Wire pairing (Engineering Lead's decision, harness-lab PR #32; first-party
  // probes swarm/hosted-search-impl/HANDOFF-oai-harness-u2u4.md:19-26@b3f06f4,
  // n=1 each): each server call is matched with the next unpaired server output
  // anywhere in the input, in either order. Kind and count are checked.
  // U3.StorageOrder is the separate code-side rule: the tree pairs a call with
  // the next server output LATER in history
  // (grok-build xai-grok-sampling-types/src/conversation/tool_search.rs:2496-2511@f8d726a).
  let open = 0; let calls = 0; let outsN = 0;
  input.forEach((it, i) => {
    if (typeOf(it) === TSC && isServer(it)) {
      open++; calls++;
      if (wireAdjacent) {
        const n = input[i + 1];
        if (!(typeOf(n) === TSO && isServer(n))) out.push(v('U3.WireAdjacent', `input[${i}]`, 'server call not immediately followed by its output'));
      }
    }
    if (typeOf(it) === TSO && isServer(it)) {
      outsN++;
      if (open === 0) out.push(v('U3.StorageOrder', `input[${i}]`, 'server tool_search_output before any open server call'));
      else open--;
    }
    // a client-executed output must answer a client call with its call_id;
    // one that answers nothing while a server call precedes it is the harness
    // answering a server search (brief :33 "no client answer for server items").
    if (typeOf(it) === TSO && !isServer(it)) {
      const answersClient = input.some((x, j) => j < i && typeOf(x) === TSC && !isServer(x) && x.call_id && x.call_id === it.call_id);
      const serverBefore = input.some((x, j) => j < i && typeOf(x) === TSC && isServer(x));
      if (!answersClient && serverBefore) out.push(v('U3.NoClientAnswerForServer', `input[${i}]`, 'client output with no client call, after a server call'));
    }
  });
  if (calls !== outsN) out.push(v('U3.PairingKept', 'input', `${calls} server tool_search_call vs ${outsN} server tool_search_output`));
  // namespace: only for a function_call whose name a server output in this input
  // loaded (its tools[]); eager functions are exempt (FORMAL-ANSWERS.md@b0a45ae6
  // "What I checked"). The measured 400 fires only while that output is present
  // (HANDOFF-oai-harness.md:42-44@0382e12).
  const loaded = new Set();
  for (const it of input)
    if (typeOf(it) === TSO && isServer(it))
      for (const t of Array.isArray(it.tools) ? it.tools : []) if (t && t.name) loaded.add(t.name);
  const loadedSoFar = new Set();
  input.forEach((it, i) => {
    if (typeOf(it) === TSO && isServer(it))
      for (const t of Array.isArray(it.tools) ? it.tools : []) if (t && t.name) loadedSoFar.add(t.name);
    if (typeOf(it) === 'function_call') {
      if (loaded.has(it.name) && (it.namespace === undefined || it.namespace === null || it.namespace === ''))
        out.push(v('U3.NamespaceKept', `input[${i}]`, 'function_call loaded by a server tool_search_output lost namespace (measured 400, brief :21)'));
      // code-side order: the loading output precedes the call (same exchange)
      const fco = input.findIndex((x, j) => j > i && typeOf(x) === 'function_call_output' && x.call_id === it.call_id);
      const span = input.slice(i + 1, fco < 0 ? input.length : fco);
      if (!loadedSoFar.has(it.name) && span.some((x) => typeOf(x) === TSO && isServer(x) && (x.tools || []).some((t) => t && t.name === it.name)))
        out.push(v('U3.StorageOrder', `input[${i}]`, 'function_call precedes the server output that loads it'));
      const outs = input.filter((x, j) => j > i && typeOf(x) === 'function_call_output' && x.call_id === it.call_id);
      if (outs.length !== 1) out.push(v('U3.PairingKept', `input[${i}]`, `function_call has ${outs.length} outputs`));
    }
    if (typeOf(it) === 'function_call_output') {
      const ok = input.some((x, j) => j < i && typeOf(x) === 'function_call' && x.call_id === it.call_id);
      if (!ok) out.push(v('U3.PairingKept', `input[${i}]`, 'function_call_output with no call before it'));
    }
  });
  return out;
}

// ---- u4: per-wire hosted items -------------------------------------------
function* walk(x, path = '$') {
  if (Array.isArray(x)) for (let i = 0; i < x.length; i++) yield* walk(x[i], `${path}[${i}]`);
  else if (x && typeof x === 'object') {
    yield [x, path];
    for (const [k, val] of Object.entries(x)) if (val && typeof val === 'object') yield* walk(val, `${path}.${k}`);
  }
}
// wire: 'responses' | 'messages' | 'chat' | 'gemini'
export function checkNoMixedSend(body, wire) {
  const out = [];
  for (const [node, path] of walk(body)) {
    const t = node.type;
    if (R_HOSTED.has(t) && wire !== 'responses') out.push(v('U4.NoMixedSend', path, `${t} on ${wire} wire`));
    if (M_HOSTED.has(t) && wire !== 'messages') out.push(v('U4.NoMixedSend', path, `${t} on ${wire} wire`));
  }
  return out;
}

// U4.NoRawAfterRemote (r4; EL, 2026-11-30 08:43 ET). A Codex remote v2 compaction
// installs the user tail plus one `compaction` item, and hosted search from before it
// does not come back raw (grok-build crates/codegen/xai-chat-state/src/compaction_utils.rs:1491-1505
// @3d9ee166; TLA NoRawAfterRemote in spec/HostedCompactSwitch.tla). In one body: no
// hosted tool_search item (either family) may follow a `compaction` item before the
// next user message. A user message after the compaction item opens a new turn, and
// first-party re-searches there (harness-lab swarm/hosted-search-impl/
// HANDOFF-oai-harness-u2u4.md:49-55@b3f06f4, n=2), so a fresh pair after it is legal.
// Single-body only: position markers (after_remote / after_switch_from) are deferred.
const isUserMessage = (it) => it && it.role === 'user' && (it.type === 'message' || it.type === undefined);
export function checkNoRawAfterRemote(input) {
  const out = [];
  if (!Array.isArray(input)) return out;
  let sealed = -1; // index of the compaction item this stretch follows, or -1
  input.forEach((it, i) => {
    if (typeOf(it) === 'compaction') sealed = i;
    else if (isUserMessage(it)) sealed = -1;
    else if (sealed >= 0 && (R_HOSTED.has(typeOf(it)) || M_HOSTED.has(typeOf(it))))
      out.push(v('U4.NoRawAfterRemote', `input[${i}]`, `${typeOf(it)} after the compaction item at input[${sealed}] with no user turn between`));
  });
  return out;
}

// ---- one trace line ----------------------------------------------------------
// {wire, mode?, deferred?, dialect?, bridge_catalog?, body} | {kind:"u2-pair", client, server, deferred?, dialect?, bridge_catalog?}
export function checkLine(line) {
  if (line.kind === 'u2-pair') {
    return [
      ...checkDeclaration(line.server, 'server'),
      ...checkDeclaration(line.client, 'client'),
      ...checkDeferLoading(line.server, line.deferred || []),
      ...checkServerVsClient(line.server, line.client, { dialect: line.dialect }),
      ...checkNoDoubleExposure(line.server, { dialect: line.dialect, bridgeCatalog: line.bridge_catalog }),
    ];
  }
  if (line.kind === 'u2-identity') return checkByteIdentical(line.body_text, line.baseline_text);
  const out = [...checkNoMixedSend(line.body, line.wire), ...checkNoRawAfterRemote(line.body?.input)];
  if (line.wire === 'responses') {
    if (line.mode) out.push(...checkDeclaration(line.body, line.mode));
    if (line.mode === 'server') out.push(...checkDeferLoading(line.body, line.deferred || []),
      ...checkNoDoubleExposure(line.body, { dialect: line.dialect, bridgeCatalog: line.bridge_catalog }));
    out.push(...checkReplayInput(line.body?.input, { wireAdjacent: !!line.wire_adjacent, allowList: !!line.allow_list, stored: line.stored }));
  }
  return out;
}
