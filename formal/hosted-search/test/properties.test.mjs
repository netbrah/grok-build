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
  // zero deferred tools: no declaration, and the server body equals the Off body
  fc.property(A.tools, A.hosted, (ts, hs) => {
    if (ts.some((t) => t.deferred)) return true;
    const s = M.encodeTools('server', ts, hs, mut);
    return JSON.stringify(s) === JSON.stringify(M.encodeTools('off', ts, hs)) && C.checkDeclaration(M.body(s), 'server').length === 0;
  }),
];
test('u2: the generator covers both server cases (zero and at least one deferred tool)', () => {
  const seen = new Set(fc.sample(A.tools, { numRuns: RUNS, seed: 42 }).map((ts) => ts.some((t) => t.deferred)));
  assert.deepEqual([...seen].sort(), [false, true]);
});
test('u2: off/client byte-identical; server = client with one bare declaration, defer_loading kept', () => {
  for (const p of u2Props('none')) assert.equal(holds(p).failed, false);
});
for (const mut of ['server_with_params', 'drop_defer_loading', 'double_declaration', 'client_changed', 'declare_without_deferred']) {
  test(`u2 mutant ${mut} is caught`, () => assert.ok(u2Props(mut).some((p) => holds(p).failed)));
}

// ---- u2 / F2: MCP namespaces, bridge withheld, no double exposure ---------------
// harness-lab PR #59 brief hs-f2-mcp-deferred.md: gate :16-21, wire shape :39-43, bridge
// :46-49, declaration :50-52, mutants M1-M5 :85-89.
const mcpCount = (mcp) => mcp.reduce((n, s) => n + s.tools.length, 0);
const f2Violations = (ts, hs, mcp, dialect, mut) => {
  const s = M.body(M.encodeTools('server', ts, hs, mut, { mcp, dialect }));
  const c = M.body(M.encodeTools('client', ts, hs, mut, { mcp, dialect }));
  const deferred = ts.filter((t) => t.deferred).map((t) => t.name);
  return [...C.checkDeclaration(s, 'server'), ...C.checkDeferLoading(s, deferred), ...C.checkServerVsClient(s, c, { dialect }),
    ...C.checkNoDoubleExposure(s, { dialect })];
};
const f2Contracts = (mut, rule) => fc.property(A.tools, A.hosted, A.mcp, A.dialect, (ts, hs, mcp, dialect) =>
  !f2Violations(ts, hs, mcp, dialect, mut).some((x) => !rule || x.rule === rule));
// every row F2 does not change (non-Codex dialect, or no MCP member) is the pre-F2 Server body, byte for byte (:25-31, :49)
const f2Identity = (mut) => fc.property(A.tools, A.hosted, A.mcp, A.dialect, (ts, hs, mcp, dialect) =>
  (dialect === 'codex' && mcpCount(mcp) > 0)
  || JSON.stringify(M.encodeTools('server', ts, hs, mut, { mcp, dialect })) === JSON.stringify(M.encodeServerPreF2(ts, hs, mcp)));
// nothing deferred anywhere (no deferred builtin, no emitted member): no declaration, Off body
const f2ZeroDeferred = (mut) => fc.property(A.tools, A.hosted, A.mcp, A.dialect, (ts, hs, mcp, dialect) => {
  if (ts.some((t) => t.deferred) || (dialect === 'codex' && mcpCount(mcp) > 0)) return true;
  const s = M.encodeTools('server', ts, hs, mut, { mcp, dialect });
  return JSON.stringify(s) === JSON.stringify(M.encodeTools('off', ts, hs, 'none', { mcp, dialect })) && C.checkDeclaration(M.body(s), 'server').length === 0;
});
// only deferred namespace members (no deferred builtin): still exactly one bare declaration (members count, :51)
const f2MembersCount = (mut) => fc.property(A.tools, A.hosted, A.mcp, (ts, hs, mcp) => {
  if (mcpCount(mcp) === 0) return true;
  const plain = ts.map((t) => ({ ...t, deferred: false }));
  const s = M.encodeTools('server', plain, hs, mut, { mcp, dialect: 'codex' });
  return s.filter((t) => t.type === 'tool_search').length === 1 && C.deferredToolCount(s) === mcpCount(mcp);
});
test('u2/F2: the generators cover Codex rows with and without MCP members, non-Codex rows with members, and member-only deferral', () => {
  const seen = new Set(fc.sample(fc.tuple(A.tools, A.mcp, A.dialect), { numRuns: RUNS, seed: 42 })
    .map(([ts, mcp, d]) => `${d === 'codex' ? 'codex' : 'other'}/${mcpCount(mcp) > 0}/${ts.some((t) => t.deferred)}`));
  for (const k of ['codex/true/true', 'codex/true/false', 'codex/false/true', 'codex/false/false', 'other/true/true', 'other/true/false'])
    assert.ok(seen.has(k), `generator never produced ${k}`);
});
test('u2/F2: namespaces with deferred members, bridge withheld on Codex rows, no double exposure, other rows unchanged', () => {
  for (const p of [f2Contracts('none'), f2Identity('none'), f2ZeroDeferred('none'), f2MembersCount('none')]) assert.equal(holds(p).failed, false);
});
// each F2 mutant is caught, by the rule named (or by the byte-identity property for gate mutants)
for (const [mut, rule] of [
  ['bridge_left_in', 'U2.NoDoubleExposure'], // M1
  ['defer_on_namespace', 'U2.NoDoubleExposure.NamespaceDefer'], // M3
  ['member_also_top_level', 'U2.NoDoubleExposure'],
  ['members_not_counted', 'U2.ExactlyOneDeclaration'],
  ['gate_too_wide', null], // M4
  ['gate_too_wide', 'U2.OnlyDeclarationDiffers'], // M4 via the pair: F2 delta on an ineligible row
  ['bridge_withheld_everywhere', null], // M2
]) {
  test(`u2/F2 mutant ${mut} is caught${rule ? ` by ${rule}` : ' by byte identity'}`, () => {
    const p = rule ? f2Contracts(mut, rule) : f2Identity(mut);
    assert.ok(holds(p).failed);
  });
}
test('u2/F2 mutant bridge_left_in on a Codex row is also caught by U2.NoDoubleExposure.BridgeWithheld', () =>
  assert.ok(holds(f2Contracts('bridge_left_in', 'U2.NoDoubleExposure.BridgeWithheld')).failed));

// ---- u3 --------------------------------------------------------------------
function runU3(shapes, mut, opts = {}) {
  const hist = [];
  const violations = [];
  for (const s of shapes) {
    hist.push({ type: 'message', role: 'user', content: 'q' });
    violations.push(...C.checkReplayInput(M.replay(hist, mut), opts));
    const resp = M.ingest(M.providerResponse(s, 'lookup_eta'), mut);
    hist.push(...resp);
    if (s !== 'text') {
      hist.push(...M.answer(resp, mut));
      violations.push(...C.checkReplayInput(M.replay(hist, mut), opts));
    }
  }
  return violations;
}
const u3Prop = (mut, opts) => fc.property(A.shapes, (shapes) => runU3(shapes, mut, opts).length === 0);
test('u3: replay strips created_by (allow-list), keeps order pairing and namespace, no client answer', () => {
  assert.equal(holds(u3Prop('none', { allowList: true })).failed, false);
});
const u3Mut = {
  replay_created_by: 'U3.ReplayStripsResponseOnly',
  strip_discovery_only: 'U3.ReplayStripsResponseOnly',
  drop_namespace_ingest: 'U3.NamespaceKept',
  drop_namespace_replay: 'U3.NamespaceKept',
  drop_output_ingest: 'U3.PairingKept',
  skip_server_replay: 'U3.PairingKept',
  misorder_replay: 'U3.StorageOrder',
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
test('u3: the F-1 injected-row history passes order pairing and fails only the advisory WireAdjacent', () => {
  assert.deepEqual(runU3(['search_inj'], 'none'), []);
  const rules = new Set(runU3(['search_inj'], 'none', { wireAdjacent: true }).map((x) => x.rule));
  assert.deepEqual([...rules], ['U3.WireAdjacent']);
});
test('u3: swapped server halves pass wire pairing (EL, PR #32) and fail only the code-side U3.StorageOrder', () => {
  const r = M.ingest(M.providerResponse('search', 'lookup_eta'));
  const swapped = [{ type: 'message', role: 'user', content: 'q' }, r[1], r[0], r[2], ...M.answer(r)].map((x) => { const c = structuredClone(x); delete c.created_by; return c; });
  const rules = new Set(C.checkReplayInput(swapped).map((x) => x.rule));
  assert.deepEqual([...rules], ['U3.StorageOrder']);
});
test('u3: an eager function after a server output is not a namespace violation (r2 scoping)', () => {
  assert.deepEqual(runU3(['search_eager'], 'none'), []);
  // the pre-r2 unscoped rule would have flagged it: an fc without namespace after a server output exists
  const sent = M.replay((() => { const r = M.ingest(M.providerResponse('search_eager', 'lookup_eta')); return [...r, ...M.answer(r)]; })());
  const afterServer = sent.findIndex((x) => x.type === 'tool_search_output');
  assert.ok(sent.some((x, i) => i > afterServer && x.type === 'function_call' && !x.namespace), 'false-positive witness present');
});
test('u3: allow-list strip keeps nested output_schema:null and the checker accepts it', () => {
  const r = M.ingest(M.providerResponse('search', 'lookup_eta'));
  r[1].tools[0].output_schema = null;
  r[1].created_by = 'server';
  const sent = M.replay([{ type: 'message', role: 'user', content: 'q' }, ...r, ...M.answer(r)]);
  assert.equal(sent[2].tools[0].output_schema, null);
  assert.deepEqual(C.checkReplayInput(sent, { allowList: true }), []);
});

// ---- u4 --------------------------------------------------------------------
function runU4(ops, mut, startWire = 'responses') {
  let wire = startWire;
  let hist = [];
  let g = 0;
  const born = new Set(); const gone = new Set(); const seen = new Set(); const preRemote = new Set();
  const viol = [];
  const send = () => {
    viol.push(...C.checkNoMixedSend({ input: hist }, wire));
    viol.push(...C.checkReplayInput(M.replay(hist)).filter((x) => x.rule === 'U3.PairingKept'));
    const ids = new Set(hist.map((x) => x.id).filter(Boolean));
    for (const id of born) if (!ids.has(id) && !gone.has(id) && !seen.has(id)) viol.push({ rule: 'U4.SurvivesCompaction', at: id });
    for (const id of preRemote) if (ids.has(id)) viol.push({ rule: 'U4.NoRawAfterRemote', at: id });
  };
  for (const o of ops) {
    if (o.op === 'turn') {
      send();
      hist.push({ type: 'message', role: 'user', content: 'q' });
      const grp = ++g;
      const items = !o.search ? [{ type: 'message', role: 'assistant', content: 'a' }]
        : wire === 'responses'
          ? (() => { const r = M.ingest(M.providerResponse(o.inj ? 'search_inj' : 'search', 'f')); return [...r, ...M.answer(r)]; })()
          : M.messagesSearchTurn('f');
      for (const it of items) {
        if (['tool_search_call', 'tool_search_output', 'server_tool_use', 'tool_search_tool_result'].includes(it.type)) {
          if (!it.id) it.id = `tstr_${grp}`;
          born.add(it.id);
        }
      }
      if (o.search) for (const it of items) it.grp = grp;
      hist.push(...items);
    } else if (o.op === 'switch') {
      const target = wire === 'responses' ? 'messages' : 'responses';
      const next = M.project(hist, target, mut);
      const keep = new Set(next.map((x) => x.id).filter(Boolean));
      for (const it of hist) if (it.id && born.has(it.id) && !keep.has(it.id)) gone.add(it.id);
      hist = next; wire = target;
    } else if (o.op === 'compact' && o.remote && wire === 'responses') {
      for (const it of hist) if (it.id && born.has(it.id)) preRemote.add(it.id);
      const r = M.compactRemote(hist, mut);
      for (const it of r.req) if (it.id && !(mut === 'compact_drops_hosted' && born.has(it.id))) seen.add(it.id);
      hist = r.history;
    } else if (o.op === 'compact') {
      const r = M.compactLocal(hist, o.cut, mut);
      for (const it of r.req) if (it.id) seen.add(it.id);
      hist = r.history;
    }
  }
  send();
  return viol;
}
const u4Prop = (mut) => fc.property(A.ops, fc.constantFrom('responses', 'messages'), (ops, w) => runU4(ops, mut, w).length === 0);
test('u4: no mixed send, hosted items survive compaction (local and remote v2), pairing survives projection', () => {
  assert.equal(holds(u4Prop('none')).failed, false);
});
const u4Mut = {
  compact_drops_hosted: 'U4.SurvivesCompaction',
  cut_anywhere: 'U3.PairingKept',
  project_one_direction: 'U4.NoMixedSend',
  project_m_to_r_only: 'U4.NoMixedSend',
  project_half_pair: 'U3.PairingKept',
  remote_keeps_hosted: 'U4.NoRawAfterRemote',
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

// ---- U3.ReplayKeysExact: keys(replayed) == keys(stored) ∩ allow-list ----------
const EXTRA_KEYS = ['created_by', 'tools_dropped', 'encrypted_content', 'x_unknown'];
const storedHalf = fc.record({
  kind: fc.constantFrom(C.TSC, C.TSO),
  exec: fc.constantFrom('server', 'client'),
  keep: fc.subarray([...new Set([...C.CALL_REPLAYABLE_KEYS, ...C.OUTPUT_REPLAYABLE_KEYS])]),
  extra: fc.subarray(EXTRA_KEYS),
}).map(({ kind, exec, keep, extra }) => {
  const o = { type: kind, execution: exec };
  for (const k of keep) if (!(k in o)) o[k] = k === 'tools' ? [] : k === 'arguments' ? {} : null;
  for (const k of extra) o[k] = 'v';
  return o;
});
const allowFor = (it) => (it.type === C.TSC ? C.CALL_REPLAYABLE_KEYS : C.OUTPUT_REPLAYABLE_KEYS);
const project = (it) => Object.fromEntries(Object.entries(it).filter(([k]) => allowFor(it).includes(k)));
const exact = (input, stored) => C.checkReplayKeysExact(input, stored).filter((x) => x.rule === 'U3.ReplayKeysExact');

test('U3.ReplayKeysExact: the allow-list projection of any stored history passes', () => {
  assert.equal(holds(fc.property(fc.array(storedHalf, { maxLength: 6 }), (stored) =>
    exact(stored.map(project), stored).length === 0)).failed, false);
});
test('U3.ReplayKeysExact: dropping any kept key, or adding any other key, fails', () => {
  assert.equal(holds(fc.property(fc.array(storedHalf, { minLength: 1, maxLength: 6 }), fc.nat(), fc.nat(), fc.boolean(),
    (stored, pick, keyPick, drop) => {
      const sent = stored.map(project); const i = pick % sent.length;
      const kept = Object.keys(sent[i]).filter((k) => k !== 'type'); // type names the item; dropping it is not a replay of this half
      if (drop && kept.length) delete sent[i][kept[keyPick % kept.length]];
      else sent[i][EXTRA_KEYS[keyPick % EXTRA_KEYS.length]] = 'v';
      return exact(sent, stored).length > 0;
    })).failed, false);
});
test('U3.ReplayKeysExact: with no stored copy, a server half must carry the full allow-list', () => {
  for (const kind of [C.TSC, C.TSO]) {
    const full = Object.fromEntries((kind === C.TSC ? C.CALL_REPLAYABLE_KEYS : C.OUTPUT_REPLAYABLE_KEYS).map((k) => [k, k === 'type' ? kind : k === 'execution' ? 'server' : null]));
    assert.deepEqual(exact([full]), []);
    for (const k of Object.keys(full).filter((k) => k !== 'type' && k !== 'execution')) {
      const c = { ...full }; delete c[k];
      assert.equal(exact([c]).length, 1, `${kind} without ${k}`);
    }
  }
});

// ---- U4.NoRawAfterRemote (r4): no hosted item after a compaction item before the next user turn
const SHAPES = ['text', 'search', 'search_inj', 'search_eager', 'search2'];
const turnOf = (shape, q) => { const r = M.ingest(M.providerResponse(shape, 'lookup_eta')); return [{ type: 'message', role: 'user', content: q }, ...r, ...M.answer(r)]; };
const historyOf = (shapes) => shapes.flatMap((s, i) => turnOf(s, `q${i}`));
const raw = (it) => C.checkNoRawAfterRemote(it).filter((x) => x.rule === 'U4.NoRawAfterRemote');

test('U4.NoRawAfterRemote: a remote install followed by any new turns (re-search included) passes', () => {
  assert.equal(holds(fc.property(fc.array(fc.constantFrom(...SHAPES), { minLength: 1, maxLength: 4 }), fc.array(fc.constantFrom(...SHAPES), { maxLength: 3 }),
    (before, after) => raw(M.replay([...M.compactRemote(historyOf(before)).history, ...historyOf(after)])).length === 0)).failed, false);
});
test('U4.NoRawAfterRemote: a hosted pair spliced right after the compaction item fails', () => {
  assert.equal(holds(fc.property(fc.array(fc.constantFrom(...SHAPES), { minLength: 1, maxLength: 4 }), fc.constantFrom('search', 'search_inj', 'search2'),
    (before, leak) => {
      const installed = M.compactRemote(historyOf(before)).history;
      const pair = M.ingest(M.providerResponse(leak, 'lookup_eta')).filter((x) => x.type === 'tool_search_call' || x.type === 'tool_search_output');
      return raw(M.replay([...installed, ...pair])).length > 0;
    })).failed, false);
});
