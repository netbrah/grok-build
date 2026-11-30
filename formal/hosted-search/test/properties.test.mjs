import { test } from 'node:test';
import assert from 'node:assert/strict';
import fc from 'fast-check';
import * as M from '../lib/model.mjs';
import * as C from '../lib/contracts.mjs';
import * as A from './arbitraries.mjs';

const RUNS = Number(process.env.FC_RUNS || 300);
const holds = (prop) => fc.check(prop, { numRuns: RUNS, seed: 42 });

// ---- u2 --------------------------------------------------------------------
const u2Props = (mut) => [
  fc.property(A.tools, A.hosted, fc.constantFrom('off', 'client'), (ts, hs, mode) =>
    JSON.stringify(M.encodeTools(mode, ts, hs, mut)) === JSON.stringify(M.encodeToolsToday(mode, ts, hs))),
  fc.property(A.tools, A.hosted, (ts, hs) => {
    const s = M.body(M.encodeTools('server', ts, hs, mut));
    const c = M.body(M.encodeTools('client', ts, hs, mut));
    const deferred = ts.filter((t) => t.deferred).map((t) => t.name);
    return [...C.checkDeclaration(s, 'server'), ...C.checkDeferLoading(s, deferred), ...C.checkServerVsClient(s, c)].length === 0;
  }),
];
test('u2: off/client byte-identical; server = client with one bare declaration, defer_loading kept', () => {
  for (const p of u2Props('none')) assert.equal(holds(p).failed, false);
});
for (const mut of ['server_with_params', 'drop_defer_loading', 'double_declaration', 'client_changed']) {
  test(`u2 mutant ${mut} is caught`, () => assert.ok(u2Props(mut).some((p) => holds(p).failed)));
}

// ---- u3 --------------------------------------------------------------------
function runU3(shapes, mut) {
  const hist = [];
  const violations = [];
  for (const s of shapes) {
    hist.push({ type: 'message', role: 'user', content: 'q' });
    violations.push(...C.checkReplayInput(M.replay(hist, mut)));
    const resp = M.ingest(M.providerResponse(s, 'lookup_eta'), mut);
    hist.push(...resp);
    if (s !== 'text') {
      hist.push(...M.answer(resp, mut));
      violations.push(...C.checkReplayInput(M.replay(hist, mut)));
    }
  }
  return violations;
}
const u3Prop = (mut) => fc.property(A.shapes, (shapes) => runU3(shapes, mut).length === 0);
test('u3: replay strips created_by, keeps pairing and namespace, no client answer', () => {
  assert.equal(holds(u3Prop('none')).failed, false);
});
const u3Mut = {
  replay_created_by: 'U3.ReplayStripsResponseOnly',
  strip_discovery_only: 'U3.ReplayStripsResponseOnly',
  drop_namespace_ingest: 'U3.NamespaceKept',
  drop_namespace_replay: 'U3.NamespaceKept',
  drop_output_ingest: 'U3.PairingKept',
  skip_server_replay: 'U3.PairingKept',
  reorder_replay: 'U3.PairingKept',
  client_answer: 'U3.NoClientAnswerForServer',
};
for (const [mut, rule] of Object.entries(u3Mut)) {
  test(`u3 mutant ${mut} is caught by ${rule}`, () => {
    const r = holds(u3Prop(mut));
    assert.ok(r.failed, 'property should fail');
    const rules = new Set(runU3(r.counterexample[0], mut).map((x) => x.rule));
    assert.ok(rules.has(rule), `rules hit: ${[...rules]}`);
  });
}

// ---- u4 --------------------------------------------------------------------
function runU4(ops, mut, startWire = 'responses') {
  let wire = startWire;
  let hist = [];
  const born = new Set(); const gone = new Set(); const seen = new Set();
  const viol = [];
  const send = () => {
    viol.push(...C.checkNoMixedSend({ input: hist }, wire));
    // pairing must survive projection and compaction (U4-c)
    viol.push(...C.checkReplayInput(M.replay(hist)).filter((x) => x.rule === 'U3.PairingKept'));
    const ids = new Set(hist.map((x) => x.id || x.tool_use_id).filter(Boolean));
    for (const id of born) if (!ids.has(id) && !gone.has(id) && !seen.has(id)) viol.push({ rule: 'U4.SurvivesCompaction', at: id });
  };
  for (const o of ops) {
    if (o.op === 'turn') {
      send();
      hist.push({ type: 'message', role: 'user', content: 'q' });
      const items = !o.search ? [{ type: 'message', role: 'assistant', content: 'a' }]
        : wire === 'responses' ? (() => { const r = M.providerResponse('search', 'f'); return [...r, ...M.answer(r)]; })()
        : M.messagesSearchTurn('f');
      for (const it of items) if (['tool_search_call', 'tool_search_output', 'server_tool_use'].includes(it.type)) born.add(it.id);
      hist.push(...items);
    } else if (o.op === 'switch') {
      const target = wire === 'responses' ? 'messages' : 'responses';
      const next = M.project(hist, target, mut);
      const keep = new Set(next.map((x) => x.id).filter(Boolean));
      for (const it of hist) if (it.id && born.has(it.id) && !keep.has(it.id)) gone.add(it.id);
      hist = next; wire = target;
    } else {
      const r = M.compact(hist, o.cut, mut);
      for (const it of r.req) if (it.id) seen.add(it.id);
      hist = r.history;
    }
  }
  send();
  return viol;
}
const u4Prop = (mut) => fc.property(A.ops, fc.constantFrom('responses', 'messages'), (ops, w) => runU4(ops, mut, w).length === 0);
test('u4: no mixed send, hosted items survive compaction, pairing survives projection', () => {
  assert.equal(holds(u4Prop('none')).failed, false);
});
const u4Mut = {
  compact_drops_hosted: 'U4.SurvivesCompaction',
  cut_anywhere: 'U3.PairingKept',
  project_one_direction: 'U4.NoMixedSend',
  project_half_pair: 'U3.PairingKept',
  today_no_arm: 'U4.NoMixedSend',
};
for (const [mut, rule] of Object.entries(u4Mut)) {
  test(`u4 mutant ${mut} is caught by ${rule}`, () => {
    const r = holds(u4Prop(mut));
    assert.ok(r.failed, 'property should fail');
    const rules = new Set(runU4(r.counterexample[0], mut, r.counterexample[1]).map((x) => x.rule));
    assert.ok(rules.has(rule), `rules hit: ${[...rules]}`);
  });
}
