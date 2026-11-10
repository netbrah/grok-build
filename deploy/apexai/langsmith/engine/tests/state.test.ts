import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { TestContext } from 'node:test';
import { chmodSync, lstatSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { createRunIdentity } from '../vendor/plugins-base/src/tracing/lifecycle/identity.js';
import { allocateTurnNumber, atomicJson, lineagePath, loadState, loadSubagentLineage, MAX_LINEAGE_BYTES, MAX_STATE_BYTES, publishSubagentLineage, serializeState, stableId, statePath, withState } from '../src/state.js';
import { makeRedactor } from '../src/security.js';
import type { HookPayload, SessionState, Turn } from '../src/types.js';

const timestamp = '2026-11-09T20:00:00.000Z';
const payload: HookPayload = { hook_event_name: 'UserPromptSubmit', session_id: 'fixture-session', timestamp };
function fixture(t: TestContext): string {
  const root = mkdtempSync(join(tmpdir(), 'grok-state-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}
function fresh(): SessionState {
  return { version: 1, sessionId: payload.session_id, threadId: payload.session_id, updated: timestamp, turns: {}, seen: [] };
}
function turn(number: number, closed = false, text = 'fixture'): Turn {
  const promptId = `prompt-${number}`;
  return { promptId, number, closed, tools: {}, children: [],
    run: { ...createRunIdentity({ id: stableId(promptId), start_time: timestamp }), name: 'fixture', run_type: 'chain', inputs: {}, outputs: { text } },
    metadata: { integration: 'grok', integrationVersion: '0.1.0', threadId: payload.session_id,
      turnId: promptId, agentType: 'root', runType: 'root' } };
}

test('turn allocation initializes legacy state from the maximum number, not its size', () => {
  const state = fresh();
  assert.equal(allocateTurnNumber(state), 1);
  delete state.nextTurnNumber;
  state.turns = { high: turn(42, true), low: turn(7) };
  assert.equal(allocateTurnNumber(state), 43);
  assert.equal(allocateTurnNumber(state), 44);
  assert.equal(state.nextTurnNumber, 45);
  state.turns.newer = turn(80);
  assert.equal(allocateTurnNumber(state), 81);
});

test('turn allocation stays monotonic across 25 writes, pruning, reloads, and empty history', async t => {
  const root = fixture(t);
  for (let number = 1; number <= 25; number++) {
    const allocated = await withState(root, payload, async state => {
      const next = allocateTurnNumber(state);
      const current = turn(next, true);
      state.turns[current.promptId] = current;
      state.currentTurn = current.promptId;
      return next;
    });
    assert.equal(allocated, number);
  }
  const saved = loadState(root, payload.session_id);
  assert.ok(saved);
  assert.equal(Object.keys(saved.turns).length, 16);
  assert.equal(saved.nextTurnNumber, 26);
  assert.equal(saved.currentTurn, 'prompt-25');
  assert.deepEqual(Object.values(saved.turns).map(item => item.number), Array.from({ length: 16 }, (_, i) => i + 10));
  await withState(root, payload, async state => { state.turns = {}; });
  assert.equal(loadState(root, payload.session_id)?.currentTurn, undefined);
  assert.equal(await withState(root, payload, async state => allocateTurnNumber(state)), 26);
});

test('saving legacy state preserves timestamp, transcript path, seen tail, and counter before pruning', async t => {
  const root = fixture(t);
  const state = fresh();
  for (let number = 1; number <= 18; number++) state.turns[`prompt-${number}`] = turn(number, true);
  state.currentTurn = 'prompt-1';
  state.seen = Array.from({ length: 2100 }, (_, i) => `record-${i}`);
  atomicJson(statePath(root, payload.session_id), state);
  const next = { ...payload, timestamp: '2026-11-09T20:01:00.000Z', transcript_path: join(root, 'fixture-updates.jsonl') };
  await withState(root, next, async saved => saved.seen.push('latest'));
  const saved = loadState(root, payload.session_id);
  assert.ok(saved);
  assert.equal(saved.updated, next.timestamp);
  assert.equal(saved.transcriptPath, next.transcript_path);
  assert.equal(saved.seen.length, 2048);
  assert.equal(saved.seen[0], 'record-53');
  assert.equal(saved.seen.at(-1), 'latest');
  assert.equal(saved.currentTurn, undefined);
  assert.equal(Object.keys(saved.turns).length, 16);
  assert.equal(saved.nextTurnNumber, 19);
});

test('byte pressure evicts closed turns in number order without losing any open turn', () => {
  const state = fresh();
  const firstOpen = turn(4);
  const secondOpen = turn(5);
  state.turns = { newestClosed: turn(3, true), large: turn(1, true, '\u00e9'.repeat(8192)),
    nextLarge: turn(2, true, 'x'.repeat(8192)), firstOpen, secondOpen };
  state.currentTurn = 'firstOpen';
  const encoded = serializeState(state, value => value, 4096);
  assert.ok(Buffer.byteLength(encoded) <= 4096);
  assert.deepEqual(Object.keys(state.turns), ['newestClosed', 'firstOpen', 'secondOpen']);
  assert.equal(state.turns.firstOpen, firstOpen);
  assert.equal(state.turns.secondOpen, secondOpen);
  assert.equal(state.currentTurn, 'firstOpen');
  assert.equal(state.nextTurnNumber, 6);
});

test('evicting a closed current turn preserves its legacy counter and every open turn', () => {
  const state = fresh();
  state.turns = { closed: turn(99, true, 'x'.repeat(8192)), open: turn(2) };
  state.currentTurn = 'closed';
  serializeState(state, value => value, 2048);
  assert.equal(state.currentTurn, undefined);
  assert.deepEqual(Object.keys(state.turns), ['open']);
  assert.equal(state.nextTurnNumber, 100);
});

test('budget measures UTF-8 bytes and cannot exceed the production read limit', () => {
  const state = fresh();
  state.turns.open = turn(1, false, '\u00e9'.repeat(1024));
  const encoded = serializeState(state);
  assert.equal(MAX_STATE_BYTES, 16 * 1024 * 1024);
  assert.throws(() => serializeState(state, value => value, encoded.length), /adapter-state-too-large/);
  assert.ok(state.turns.open);
  assert.throws(() => serializeState(state, value => value, MAX_STATE_BYTES + 1), /invalid-adapter-state-budget/);
});

test('oversized open publication leaves the previous readable state and no temporary file', async t => {
  const root = fixture(t);
  await withState(root, payload, async state => {
    const current = turn(allocateTurnNumber(state));
    state.turns[current.promptId] = current;
    state.currentTurn = current.promptId;
    state.seen.push('before');
  });
  const path = statePath(root, payload.session_id);
  const before = readFileSync(path, 'utf8');
  await assert.rejects(withState(root, { ...payload, timestamp: '2026-11-09T20:02:00.000Z' }, async state => {
    const current = turn(allocateTurnNumber(state), false, 'x'.repeat(8192));
    state.turns[current.promptId] = current;
    state.currentTurn = current.promptId;
    state.seen.push('after');
  }, value => value, 2048), /adapter-state-too-large/);
  assert.equal(readFileSync(path, 'utf8'), before);
  const saved = loadState(root, payload.session_id);
  assert.ok(saved);
  assert.equal(saved.updated, timestamp);
  assert.equal(saved.currentTurn, 'prompt-1');
  assert.equal(saved.nextTurnNumber, 2);
  assert.deepEqual(saved.seen, ['before']);
  assert.equal(readdirSync(dirname(path)).some(name => name.endsWith('.tmp')), false);
});

test('exhausted counters reject allocation without changing the persisted next number', () => {
  const state = fresh();
  state.nextTurnNumber = Number.MAX_SAFE_INTEGER;
  assert.throws(() => allocateTurnNumber(state), /turn-counter-exhausted/);
  assert.equal(state.nextTurnNumber, Number.MAX_SAFE_INTEGER);
});

const childId = 'fixture-child';
function parentState(number = 1): SessionState {
  const state = fresh();
  const parent = turn(number);
  state.turns[parent.promptId] = parent;
  state.childLineage = { [childId]: { parent, promptId: parent.promptId } };
  return state;
}
function startPayload(number = 1): HookPayload {
  return { ...payload, hook_event_name: 'SubagentStart', subagentId: childId,
    promptId: `prompt-${number}`, timestamp: new Date(Date.parse(timestamp) + number * 1000).toISOString() };
}

test('reverse lineage is private, redacted, and contains only parent identity rather than content', async t => {
  const root = fixture(t);
  const state = parentState();
  const secret = 'synthetic-lineage-secret-0123456789';
  state.turns['prompt-1']!.run.inputs = { messages: ['private-input-marker'] };
  state.turns['prompt-1']!.run.outputs = { messages: ['private-output-marker'] };
  state.turns['prompt-1']!.metadata.base = { api_key: secret, workspace_root: secret };
  await publishSubagentLineage(root, state, startPayload(), makeRedactor({ TEST_KEY: secret }));
  const path = lineagePath(root, childId);
  const encoded = readFileSync(path, 'utf8');
  assert.equal(lstatSync(dirname(path)).mode & 0o777, 0o700);
  assert.equal(lstatSync(path).mode & 0o777, 0o600);
  for (const marker of [secret, 'private-input-marker', 'private-output-marker']) assert.equal(encoded.includes(marker), false);
  const lineage = loadSubagentLineage(root, childId);
  assert.ok(lineage);
  assert.equal(lineage.bindings.length, 1);
  assert.deepEqual(lineage.bindings[0]!.parent.run.inputs, {});
  assert.equal(lineage.bindings[0]!.parent.run.outputs, undefined);
  assert.equal(lineage.bindings[0]!.parentSessionId, state.sessionId);
  assert.equal(lineage.bindings[0]!.promptId, 'prompt-1');
  assert.equal(loadSubagentLineage(root, 'unrelated-child'), undefined);
});

test('reverse lineage rejects public files, symlinks, and malformed bindings without changing targets', async t => {
  const root = fixture(t);
  await publishSubagentLineage(root, parentState(), startPayload());
  const path = lineagePath(root, childId);
  const before = readFileSync(path, 'utf8');
  chmodSync(path, 0o644);
  assert.throws(() => loadSubagentLineage(root, childId), /unsafe-state/);
  assert.equal(lstatSync(path).mode & 0o777, 0o644);
  unlinkSync(path);
  const target = join(root, 'protected.json');
  writeFileSync(target, before, { mode: 0o600 });
  symlinkSync(target, path);
  assert.throws(() => loadSubagentLineage(root, childId), /unsafe-state/);
  assert.equal(readFileSync(target, 'utf8'), before);
  unlinkSync(path);
  writeFileSync(path, JSON.stringify({ version: 1, sessionId: childId, bindings: [] }), { mode: 0o600 });
  assert.throws(() => loadSubagentLineage(root, childId), /invalid-subagent-lineage/);
});

test('reverse lineage retains the latest 32 bindings in spawn-time order despite delayed publication', async t => {
  const root = fixture(t);
  for (const number of [...Array.from({ length: 35 }, (_, i) => i + 1), 1]) {
    await publishSubagentLineage(root, parentState(number), startPayload(number));
  }
  const lineage = loadSubagentLineage(root, childId);
  assert.ok(lineage);
  assert.equal(lineage.bindings.length, 32);
  assert.deepEqual(lineage.bindings.map(binding => binding.promptId), Array.from({ length: 32 }, (_, i) => `prompt-${i + 4}`));
  assert.ok(lstatSync(lineagePath(root, childId)).size <= MAX_LINEAGE_BYTES);
});

test('lineage byte pressure evicts old bindings but an oversized single binding preserves the previous file', async t => {
  const root = fixture(t);
  for (let number = 1; number <= 8; number++) {
    const state = parentState(number);
    state.turns[`prompt-${number}`]!.metadata.base = { fixture: 'x'.repeat(200_000) };
    await publishSubagentLineage(root, state, startPayload(number));
  }
  const path = lineagePath(root, childId);
  const before = readFileSync(path, 'utf8');
  const lineage = loadSubagentLineage(root, childId);
  assert.ok(lineage);
  assert.ok(lineage.bindings.length < 8);
  assert.equal(lineage.bindings.at(-1)!.promptId, 'prompt-8');
  assert.ok(Buffer.byteLength(before) <= MAX_LINEAGE_BYTES);
  const oversized = parentState(9);
  oversized.turns['prompt-9']!.metadata.base = { fixture: 'x'.repeat(MAX_LINEAGE_BYTES) };
  await assert.rejects(publishSubagentLineage(root, oversized, startPayload(9)), /subagent-lineage-too-large/);
  assert.equal(readFileSync(path, 'utf8'), before);
  assert.equal(readdirSync(dirname(path)).some(name => name.endsWith('.tmp')), false);
});

test('a repeated native attempt cannot replace its immutable parent prompt binding', async t => {
  const root = fixture(t);
  const first = startPayload();
  await publishSubagentLineage(root, parentState(), first, undefined, [{ parentSessionId: payload.session_id,
    parentPromptId: 'prompt-1', timestamp: first.timestamp, attemptId: 'at1.synthetic' }]);
  const path = lineagePath(root, childId);
  const before = readFileSync(path, 'utf8');
  const second = startPayload(2);
  await assert.rejects(publishSubagentLineage(root, parentState(2), second, undefined, [{ parentSessionId: payload.session_id,
    parentPromptId: 'prompt-2', timestamp: second.timestamp, attemptId: 'at1.synthetic' }]), /subagent-attempt-lineage-conflict/);
  assert.equal(readFileSync(path, 'utf8'), before);
});
