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
export function checkReplayInput(input) {
  const out = [];
  if (!Array.isArray(input)) return out;
  // created_by 400s on tool_search_call, tool_search_output and function_call
  // (harness-lab swarm/hosted-search-impl/HANDOFF-oai-harness.md:32-36), so every item is checked.
  input.forEach((it, i) => {
    if (!it || typeof it !== 'object') return;
    for (const k of RESPONSE_ONLY_KEYS)
      if (k in it) out.push(v('U3.ReplayStripsResponseOnly', `input[${i}].${k}`, 'response-only key replayed (measured 400, brief :20)'));
  });
  // positional pairing of server items (null call_id)
  input.forEach((it, i) => {
    if (typeOf(it) === TSC && isServer(it)) {
      const n = input[i + 1];
      if (!(typeOf(n) === TSO && isServer(n))) out.push(v('U3.PairingKept', `input[${i}]`, 'server tool_search_call not immediately followed by its server output'));
    }
    if (typeOf(it) === TSO && isServer(it)) {
      const p = input[i - 1];
      if (!(typeOf(p) === TSC && isServer(p))) out.push(v('U3.PairingKept', `input[${i}]`, 'server tool_search_output without the call before it'));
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
  // function_call namespace after a server discovery, and call/output pairing
  let sawServerOutput = false;
  input.forEach((it, i) => {
    if (typeOf(it) === TSO && isServer(it)) sawServerOutput = true;
    if (typeOf(it) === 'function_call') {
      if (sawServerOutput && (it.namespace === undefined || it.namespace === null || it.namespace === ''))
        out.push(v('U3.NamespaceKept', `input[${i}]`, 'function_call after a server discovery lost namespace (measured 400, brief :21)'));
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
  const out = [...checkNoMixedSend(line.body, line.wire)];
  if (line.wire === 'responses') {
    if (line.mode) out.push(...checkDeclaration(line.body, line.mode));
    if (line.mode === 'server') out.push(...checkDeferLoading(line.body, line.deferred || []));
    out.push(...checkReplayInput(line.body?.input));
  }
  return out;
}
