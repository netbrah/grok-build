// Reference model of hs-u2..u4 behaviour, written from the spec, not from the
// Rust. It is the oracle the properties run against until the units land; the
// same contracts (lib/contracts.mjs) then run on captured bodies via the checker.
// `mut` selects a deliberate break; every break must be caught by a property.

export const CLIENT_DECL = {
  type: 'tool_search',
  execution: 'client',
  description: 'Search the deferred tools. Defaults to 8.',
  parameters: { type: 'object', properties: { query: { type: 'string' }, limit: { type: 'number' } }, required: ['query'] },
};

const fnEntry = (t, deferredOn) => {
  const e = { type: 'function', name: t.name, description: t.description, parameters: t.parameters, strict: t.strict };
  if (deferredOn && t.deferred) e.defer_loading = true;
  return e;
};

// Behaviour before u2 (the baseline the off/client rows must keep, brief :32).
export function encodeToolsToday(mode, tools, hosted) {
  const searchOn = mode === 'client' || mode === 'server'; // pre-u2 had no server arm; server read as client
  const out = [];
  if (searchOn) out.push(structuredClone(CLIENT_DECL));
  for (const t of tools) out.push(fnEntry(t, searchOn));
  for (const h of hosted) out.push(structuredClone(h));
  return out;
}

// u2 (brief :32): server emits the bare declaration and keeps defer_loading.
export function encodeTools(mode, tools, hosted, mut = 'none') {
  if (mode !== 'server') {
    const base = encodeToolsToday(mode, tools, hosted);
    if (mut === 'client_changed' && mode === 'client') base[0] = { ...base[0], limit: 8 };
    return base;
  }
  const out = [];
  // Declare iff at least one tool is deferred (hs-live P2 400 on an empty surface).
  // `declare_without_deferred` is the pre-fix behaviour (responses.rs:919-932@6448546d).
  const anyDeferred = tools.some((t) => t.deferred);
  if (!anyDeferred && mut !== 'declare_without_deferred') {
    for (const t of tools) out.push(fnEntry(t, mut !== 'drop_defer_loading'));
    for (const h of hosted) out.push(structuredClone(h));
    return out;
  }
  if (mut === 'server_with_params') out.push({ type: 'tool_search', execution: 'server', description: CLIENT_DECL.description, parameters: CLIENT_DECL.parameters });
  else out.push({ type: 'tool_search' });
  if (mut === 'double_declaration') out.push({ type: 'tool_search' });
  for (const t of tools) out.push(fnEntry(t, mut !== 'drop_defer_loading'));
  for (const h of hosted) out.push(structuredClone(h));
  return out;
}

export const body = (tools, input = []) => ({ model: 'm', input, tools, store: false });

// ---- u3 ----------------------------------------------------------------------
let seq = 0;
export const INJECTED = { type: 'message', role: 'system', content: 'harness-injected row' };
const hex = () => (++seq).toString(16).padStart(8, '0');
// Provider response for one turn on a server row (brief :19). Shapes mirror spec/HostedReplay.tla.
export function providerResponse(shape, fnName) {
  if (shape === 'text') return [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'ok' }] }];
  const pair = () => [
    { id: `tsc_${hex()}`, type: 'tool_search_call', status: 'completed', arguments: { paths: [fnName] }, call_id: null, execution: 'server', created_by: 'server' },
    { id: `tso_${hex()}`, type: 'tool_search_output', status: 'completed', call_id: null, execution: 'server', created_by: 'server',
      tools: [{ type: 'function', name: fnName, defer_loading: true, parameters: { type: 'object', properties: {} } }] },
  ];
  const fc = () => ({ type: 'function_call', call_id: `call_${hex()}`, name: fnName, namespace: fnName, arguments: '{}', created_by: 'server' });
  const eager = () => ({ type: 'function_call', call_id: `call_${hex()}`, name: 'eager_fn', arguments: '{}' });
  if (shape === 'search') return [...pair(), fc()];
  if (shape === 'search_inj') { const [c, o] = pair(); return [c, INJECTED, o, fc()]; } // F-1 history
  if (shape === 'search_eager') return [...pair(), fc(), eager()];
  return [...pair(), ...pair(), fc(), fc()]; // search2
}

export function ingest(items, mut = 'none') {
  return items
    .filter((it) => !(mut === 'drop_output_ingest' && it.type === 'tool_search_output'))
    .map((it) => {
      const c = structuredClone(it); // stored verbatim (created_by kept in storage)
      if (mut === 'drop_namespace_ingest' && c.type === 'function_call') delete c.namespace;
      return c;
    });
}

export function answer(items, mut = 'none') {
  const out = [];
  if (mut === 'client_answer' && items.some((x) => x.type === 'tool_search_call'))
    out.push({ type: 'tool_search_output', execution: 'client', call_id: 'call_x', status: 'completed', tools: [] });
  for (const it of items) if (it.type === 'function_call') out.push({ type: 'function_call_output', call_id: it.call_id, output: 'r' });
  return out;
}

const CALL_KEYS = ['arguments', 'call_id', 'execution', 'id', 'status', 'type'];
const OUTPUT_KEYS = ['call_id', 'execution', 'id', 'status', 'tools', 'type'];
export function replay(history, mut = 'none') {
  const enc = [];
  for (const it of history) {
    if (mut === 'skip_server_replay' && it.type === 'tool_search_output' && it.execution === 'server') continue;
    let c = structuredClone(it);
    if (mut !== 'replay_created_by' && !(mut === 'strip_discovery_only' && c.type === 'function_call')) delete c.created_by; // every item (oai-harness :32-36)
    // top-level allow-list for discovery items (FORMAL-ANSWERS §2); nested tools[] verbatim
    const allow = c.type === 'tool_search_call' ? CALL_KEYS : c.type === 'tool_search_output' ? OUTPUT_KEYS : null;
    if (allow && mut !== 'replay_created_by' && mut !== 'no_allow_list') c = Object.fromEntries(Object.entries(c).filter(([k]) => allow.includes(k)));
    if (mut === 'drop_namespace_replay' && c.type === 'function_call') delete c.namespace;
    enc.push(c);
  }
  if (mut === 'misorder_replay')
    for (let i = 0; i + 1 < enc.length; i++)
      if (enc[i].type === 'tool_search_call' && enc[i + 1].type === 'tool_search_output') { [enc[i], enc[i + 1]] = [enc[i + 1], enc[i]]; i++; }
  if (mut === 'reorder_replay')
    for (let i = 0; i + 1 < enc.length; i++)
      if (enc[i].type === 'tool_search_output' && enc[i + 1].type === 'function_call') { [enc[i], enc[i + 1]] = [enc[i + 1], enc[i]]; i++; }
  return enc;
}

// ---- u4 ----------------------------------------------------------------------
const R_HOSTED = new Set(['tool_search_call', 'tool_search_output']);
const M_HOSTED = new Set(['server_tool_use', 'tool_search_tool_result']);
const origin = (t) => (R_HOSTED.has(t) ? 'responses' : M_HOSTED.has(t) ? 'messages' : null);

export function messagesSearchTurn(fnName) {
  const id = `srvtoolu_${hex()}`;
  const cid = `toolu_${hex()}`;
  return [
    { type: 'server_tool_use', id, name: 'tool_search_tool_bm25', input: { query: fnName } },
    { type: 'tool_search_tool_result', tool_use_id: id, content: { type: 'tool_search_tool_search_result', tool_references: [{ type: 'tool_reference', tool_name: fnName }] } },
    { type: 'function_call', call_id: cid, name: fnName, arguments: '{}' },
    { type: 'function_call_output', call_id: cid, output: 'r' },
  ];
}

// Switch-time projection: drop hosted items minted by another wire, pair-atomically.
export function project(history, target, mut = 'none') {
  if (mut === 'today_no_arm') return history.map((x) => structuredClone(x));
  const foreign = (it) => origin(it.type) && origin(it.type) !== target;
  return history.filter((it) => {
    if (!foreign(it)) return true;
    if (mut === 'project_one_direction' && target === 'responses') return true;
    if (mut === 'project_m_to_r_only' && target === 'messages') return true;
    if (mut === 'project_half_pair' && (it.type === 'tool_search_output' || it.type === 'tool_search_tool_result')) return true;
    return false;
  }).map((x) => structuredClone(x));
}

// Local compaction: the cut never splits a group (hosted pair, fc/fco, or a row
// injected between halves). `grp` tags group members (set by the harness runner).
export function compactLocal(history, cutIdx, mut = 'none') {
  const ok = (c) => !history.some((a, i) => i < c && a.grp !== undefined && history.slice(c).some((b) => b.grp === a.grp));
  const cuts = [...Array(history.length + 1).keys()].filter((c) => mut === 'cut_anywhere' || ok(c));
  const cut = cuts[cutIdx % cuts.length];
  const keep = (it) => !(mut === 'compact_drops_hosted' && origin(it.type));
  return { req: history.slice(0, cut).filter(keep), history: [{ type: 'message', role: 'user', content: '[summary]', summary: true }, ...history.slice(cut).filter(keep)] };
}
// Remote Codex v2: whole history sent; result = genuine user tail + one compaction item
// (grok-build xai-chat-state/src/compaction_utils.rs:1484-1505@f8d726a).
export function compactRemote(history, mut = 'none') {
  const keep = (it) => (it.role === 'user' && !it.summary) || (mut === 'remote_keeps_hosted' && origin(it.type));
  return { req: history.slice(), history: [...history.filter(keep).map((x) => structuredClone(x)), { type: 'compaction', encrypted_content: 'opaque' }] };
}
