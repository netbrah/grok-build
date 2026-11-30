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
  if (mode === 'server' && !tools.some((t) => t && t.defer_loading === true)) {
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
    const t = tools.find((x) => x && (x.name === name || x?.function?.name === name));
    if (!t) continue; // absence is the declaration's business, not this rule's
    if (t.defer_loading !== true) out.push(v('U2.DeferLoadingKept', name, 'deferred tool lost defer_loading:true'));
  }
  return out;
}

// server body vs client body for the same session: identical except the one
// declaration entry, and the non-declaration tools keep order and bytes.
export function checkServerVsClient(serverBody, clientBody) {
  const out = [];
  const strip = (b) => {
    const c = structuredClone(b);
    c.tools = (c.tools || []).filter((t) => typeOf(t) !== TOOL_SEARCH);
    return c;
  };
  const a = JSON.stringify(strip(serverBody));
  const b = JSON.stringify(strip(clientBody));
  if (a !== b) out.push(v('U2.OnlyDeclarationDiffers', 'body', 'server and client bodies differ outside the declaration'));
  return out;
}

// off/client rows: byte-identical to the baseline body captured before u2.
export function checkByteIdentical(bodyText, baselineText) {
  return bodyText === baselineText ? [] : [v('U2.ByteIdentical', 'body', 'bytes differ from baseline')];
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
// {wire, mode?, deferred?, body} | {kind:"u2-pair", client, server, deferred?}
export function checkLine(line) {
  if (line.kind === 'u2-pair') {
    return [
      ...checkDeclaration(line.server, 'server'),
      ...checkDeclaration(line.client, 'client'),
      ...checkDeferLoading(line.server, line.deferred || []),
      ...checkServerVsClient(line.server, line.client),
    ];
  }
  if (line.kind === 'u2-identity') return checkByteIdentical(line.body_text, line.baseline_text);
  const out = [...checkNoMixedSend(line.body, line.wire), ...checkNoRawAfterRemote(line.body?.input)];
  if (line.wire === 'responses') {
    if (line.mode) out.push(...checkDeclaration(line.body, line.mode));
    if (line.mode === 'server') out.push(...checkDeferLoading(line.body, line.deferred || []));
    out.push(...checkReplayInput(line.body?.input, { wireAdjacent: !!line.wire_adjacent, allowList: !!line.allow_list, stored: line.stored }));
  }
  return out;
}
