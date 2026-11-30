// Regenerates checker/traces/*.jsonl and checker/mutants/*.jsonl.
// Item shapes follow the hosted pair already pinned in-tree
// (xai-grok-sampling-types/src/conversation/responses_tests.rs:3515-3518@f8d726a)
// with the response-only key set present on ingest. No provider was called.
import { writeFileSync, mkdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CLIENT_DECL } from '../lib/model.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const clone = (x) => structuredClone(x);
const omit = (o, k) => { const c = clone(o); delete c[k]; return c; };
const fn = { type: 'function', name: 'lookup_shipping_eta', description: 'Look up the shipping ETA for an order ID.', strict: true, defer_loading: true,
  parameters: { type: 'object', properties: { order_id: { type: 'string' } }, required: ['order_id'], additionalProperties: false } };
const user = { type: 'message', role: 'user', content: 'when does order 7 ship?' };
const tsc = { id: 'tsc_0001', type: 'tool_search_call', status: 'completed', arguments: { paths: ['lookup_shipping_eta'] }, call_id: null, execution: 'server' };
const tso = { id: 'tso_0001', type: 'tool_search_output', status: 'completed', call_id: null, execution: 'server', tools: [clone(fn)] };
const fcall = { type: 'function_call', call_id: 'call_0001', name: 'lookup_shipping_eta', namespace: 'lookup_shipping_eta', arguments: '{"order_id":"7"}' };
const fout = { type: 'function_call_output', call_id: 'call_0001', output: '{"eta":"tomorrow"}' };
const serverTools = [{ type: 'tool_search' }, clone(fn)];
const clientTools = [clone(CLIENT_DECL), clone(fn)];
const req = (input, tools = serverTools) => ({ model: 'm', store: false, input, tools });
const line = (o) => JSON.stringify(o);

const turn1 = { wire: 'responses', mode: 'server', deferred: ['lookup_shipping_eta'], body: req([user]) };
const turn2 = { wire: 'responses', mode: 'server', deferred: ['lookup_shipping_eta'], body: req([user, tsc, tso, fcall, fout]) };
const pair = { kind: 'u2-pair', deferred: ['lookup_shipping_eta'], server: req([user]), client: req([user], clientTools) };
// after a switch to Messages the hosted pair is projected away; the fc/fco pair stays
const msgs = { wire: 'messages', body: { model: 'm', messages: [
  { role: 'user', content: user.content },
  { role: 'assistant', content: [{ type: 'tool_use', id: 'call_0001', name: 'lookup_shipping_eta', input: { order_id: '7' } }] },
  { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'call_0001', content: '{"eta":"tomorrow"}' }] }] } };

const write = (rel, header, lines) => {
  const p = join(here, rel); mkdirSync(dirname(p), { recursive: true });
  writeFileSync(p, [`// ${header}`, ...lines.map(line)].join('\n') + '\n');
};

const inj = { type: 'message', role: 'system', content: 'harness-injected row' };
const eager = { type: 'function_call', call_id: 'call_0002', name: 'eager_fn', arguments: '{}' };
const eagerOut = { type: 'function_call_output', call_id: 'call_0002', output: 'r' };
const tsoNull = { ...tso, tools: [{ ...clone(fn), output_schema: null }] };
write('traces/good-u3-f1-injected-row.jsonl', 'F-1 history: a harness row between the halves; order pairing PASS (wire_adjacent off)',
  [{ ...turn2, body: req([user, tsc, inj, tso, fcall, fout]) }]);
write('traces/good-u3-stored-keys-exact.jsonl', 'U3.ReplayKeysExact with stored copies: a stored call without id replays without id; response-only keys are dropped',
  [{ ...turn2, allow_list: true,
    stored: [{ ...omit(tsc, 'id'), created_by: 'server' }, { ...tso, created_by: 'server', tools_dropped: ['x'] }],
    body: req([user, omit(tsc, 'id'), tso, fcall, fout]) }]);
const compaction = { type: 'compaction', id: 'cmp_0001', encrypted_content: 'opaque-v2-summary' };
write('traces/good-u4-research-after-remote.jsonl', 'U4.NoRawAfterRemote: post-remote body (user tail + compaction), then a new user turn that re-searches (OAI2 q6)',
  [{ ...turn2, allow_list: true, body: req([user, compaction]) },
   { ...turn2, allow_list: true, body: req([user, compaction, user, tsc, tso, fcall, fout]) }]);
write('traces/good-u2-server-deferred-iff.jsonl', 'U2 declare iff >=1 deferred: one deferred tool declares; zero deferred tools do not declare',
  [{ wire: 'responses', mode: 'server', deferred: ['lookup_shipping_eta'], body: req([user], [{ type: 'tool_search' }, clone(fn)]) },
   { wire: 'responses', mode: 'server', deferred: [], body: req([user], [(({ defer_loading, ...r }) => r)(clone(fn))]) }]);
write('traces/good-u3-eager-after-server.jsonl', 'eager fc without namespace after a server output; scoped namespace rule PASS',
  [{ ...turn2, body: req([user, tsc, tso, fcall, fout, eager, eagerOut]) }]);
write('traces/good-u3-allow-list-nested-null.jsonl', 'measured key sets, nested output_schema:null passes the allow-list',
  [{ ...turn2, allow_list: true, body: req([user, tsc, tsoNull, fcall, fout]) }]);
write('traces/good-u2-u3-u4.jsonl', 'spec-shaped: server decl, replay stripped and paired, switch drops hosted pair', [pair, turn1, turn2, msgs]);

const m = (name, rule, lines) => write(`mutants/${name}.jsonl`, `expect FAIL ${rule}`, lines);
const withInput = (input) => ({ ...turn2, body: req(input) });
m('m1-created-by-replayed', 'U3.ReplayStripsResponseOnly', [withInput([user, { ...tsc, created_by: 'server' }, tso, fcall, fout])]);
m('m13-created-by-on-function-call', 'U3.ReplayStripsResponseOnly', [withInput([user, tsc, tso, { ...fcall, created_by: 'server' }, fout])]);
m('m2-namespace-missing', 'U3.NamespaceKept', [withInput([user, tsc, tso, (({ namespace, ...r }) => r)(fcall), fout])]);
m('m3-server-output-skipped', 'U3.PairingKept', [withInput([user, tsc, fcall, fout])]);
m('m4-fc-before-output', 'U3.StorageOrder', [withInput([user, tsc, fcall, tso, fout])]);
m('m5-client-answer-for-server', 'U3.NoClientAnswerForServer', [withInput([user, tsc, tso, fcall, fout, { type: 'tool_search_output', execution: 'client', call_id: 'call_x', status: 'completed', tools: [] }])]);
m('m6-server-decl-with-params', 'U2.ServerBare', [{ ...pair, server: req([user], [{ type: 'tool_search', execution: 'server', description: CLIENT_DECL.description, parameters: CLIENT_DECL.parameters }, clone(fn)]) }]);
m('m7-defer-loading-dropped', 'U2.DeferLoadingKept', [{ ...turn1, body: req([user], [{ type: 'tool_search' }, (({ defer_loading, ...r }) => r)(fn)]) }]);
m('m8-client-row-changed', 'U2.OnlyDeclarationDiffers', [{ ...pair, client: req([user], [clone(CLIENT_DECL), { ...clone(fn), strict: false }]) }]);
m('m9-hosted-on-messages', 'U4.NoMixedSend', [{ wire: 'messages', body: { model: 'm', messages: [{ role: 'assistant', content: [clone(tsc), clone(tso)] }] } }]);
m('m10-messages-hosted-on-responses', 'U4.NoMixedSend', [withInput([user, { type: 'server_tool_use', id: 'srvtoolu_1', name: 'tool_search_tool_bm25', input: { query: 'eta' } }, { type: 'tool_search_tool_result', tool_use_id: 'srvtoolu_1', content: {} }, fcall, fout])]);
m('m11-half-pair-after-projection', 'U3.PairingKept', [withInput([user, tso, fcall, fout])]);
m('m14-output-before-call', 'U3.StorageOrder', [withInput([user, tso, tsc, fcall, fout])]);
m('m15-allow-list-extra-key', 'U3.AllowListKeys', [{ ...turn2, allow_list: true, body: req([user, { ...tsc, encrypted_content: 'x' }, tso, fcall, fout]) }]);
// U3.ReplayKeysExact (keys(replayed) == keys(stored) ∩ allow-list). "expect ONLY":
// the mutant must fail this rule and no other, so no existing rule covers it.
const mo = (name, rule, lines) => write(`mutants/${name}.jsonl`, `expect ONLY ${rule}`, lines);
mo('m17-replay-drops-call-id', 'U3.ReplayKeysExact', [{ ...turn2, allow_list: true, body: req([user, omit(tsc, 'call_id'), tso, fcall, fout]) }]);
mo('m18-replay-drops-status', 'U3.ReplayKeysExact', [{ ...turn2, allow_list: true, body: req([user, tsc, omit(tso, 'status'), fcall, fout]) }]);
// stored copy given: the stored output has status (and created_by), the replay lost status
mo('m19-stored-status-dropped', 'U3.ReplayKeysExact', [{ ...turn2, allow_list: true,
  stored: [{ ...tsc, created_by: 'server' }, { ...tso, created_by: 'server', tools_dropped: [] }],
  body: req([user, tsc, omit(tso, 'status'), fcall, fout]) }]);
// r4: the pair reappears right after the compaction item (job trace line 6 tamper t5)
mo('m20-pair-after-compaction', 'U4.NoRawAfterRemote', [{ ...turn2, allow_list: true, body: req([user, user, compaction, tsc, tso]) }]);
m('m16-f1-history-under-wire-adjacent', 'U3.WireAdjacent', [{ ...turn2, wire_adjacent: true, body: req([user, tsc, inj, tso, fcall, fout]) }]);
m('m12-double-declaration', 'U2.ExactlyOneDeclaration', [{ ...turn1, body: req([user], [{ type: 'tool_search' }, { type: 'tool_search' }, clone(fn)]) }]);
// hs-live P2 (EL 2026-11-30): a server row with zero deferred tools must not declare.
const eagerFn = (({ defer_loading, ...r }) => r)(clone(fn));
mo('m21-declaration-without-deferred', 'U2.ExactlyOneDeclaration', [{ wire: 'responses', mode: 'server', deferred: [], body: req([user], [{ type: 'tool_search' }, eagerFn]) }]);
