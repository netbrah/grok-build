import assert from 'node:assert/strict';
import { appendFileSync, lstatSync, mkdirSync, mkdtempSync, rmSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test, { type TestContext } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { decodeToolOutput, GrokAdapter, normalizeHook } from '../src/adapter.js';
import { makeRedactor } from '../src/security.js';
import { hash, loadState, stableId } from '../src/state.js';
import { reconstructTurn } from '../src/transcript.js';
import { HOOK_EVENTS, type HookEvent } from '../src/types.js';
import type { CaptureWriteResult } from '../vendor/plugins-base/src/storage/capture/models.js';
import type { ReconstructionJob } from '../vendor/plugins-base/src/tracing/reconstruction/models.js';

type Session = ConstructorParameters<typeof GrokAdapter>[1];
type Capture = Parameters<Session['capture']>[0];
type Queue = Parameters<Session['queueReconstruction']>[0];
const SECRET = 'synthetic-adapter-secret-0123456789';
const redact = makeRedactor({ TEST_SECRET: SECRET });
const time = (seconds = 0): string => new Date(Date.UTC(2026, 10, 9) + seconds * 1000).toISOString();
const bytes = (value: string): number[] => [...Buffer.from(value, 'utf8')];
const EVENTS = [
  ['SessionStart', 'session_start'], ['UserPromptSubmit', 'user_prompt_submit'],
  ['PreToolUse', 'pre_tool_use'], ['PostToolUse', 'post_tool_use'],
  ['PostToolUseFailure', 'post_tool_use_failure'], ['PermissionDenied', 'permission_denied'],
  ['Stop', 'stop'], ['StopFailure', 'stop_failure'], ['StopCancelled', 'stop_cancelled'],
  ['Notification', 'notification'], ['SubagentStart', 'subagent_start'], ['SubagentStop', 'subagent_stop'],
  ['PreCompact', 'pre_compact'], ['PostCompact', 'post_compact'], ['SessionEnd', 'session_end'],
] as const;

function fixture(t: TestContext) {
  const directory = mkdtempSync(join(tmpdir(), 'apexai-adapter-test-'));
  const home = join(directory, 'grok-home');
  const root = join(directory, 'engine');
  mkdirSync(join(home, 'sessions'), { recursive: true, mode: 0o700 });
  const previousHome = process.env.GROK_HOME;
  process.env.GROK_HOME = home;
  t.after(() => {
    if (previousHome === undefined) delete process.env.GROK_HOME;
    else process.env.GROK_HOME = previousHome;
    rmSync(directory, { recursive: true, force: true });
  });
  return {
    root,
    addSession(id = 'session', summary: Record<string, unknown> = {}) {
      const folder = join(home, 'sessions', id);
      mkdirSync(folder, { mode: 0o700 });
      const transcript = join(folder, 'updates.jsonl');
      writeFileSync(transcript, '', { mode: 0o600 });
      writeFileSync(join(folder, 'summary.json'), JSON.stringify({ info: { id }, ...summary }), { mode: 0o600 });
      assert.equal(lstatSync(folder).mode & 0o777, 0o700);
      assert.equal(lstatSync(transcript).mode & 0o777, 0o600);
      const captures: Capture[] = [];
      const queues: Queue[] = [];
      const captureIds = new Set<string>();
      const queueIds = new Set<string>();
      const saved = (seen: Set<string>, turnId: string, eventId: string, runId: string): CaptureWriteResult => {
        const key = `${turnId}:${eventId}`;
        const status = seen.has(key) ? 'duplicate' : 'published';
        seen.add(key);
        return { status, record: {
          version: 1, capturedAtMs: 0, integration: 'grok', sessionId: id, turnId, eventId, runId,
          destinationFingerprint: 'offline-fixture', eventKind: 'fixture',
          normalizedPayload: null, turnEvidence: null, metadataProvenance: null,
        } };
      };
      const session: Session = {
        async capture(input) {
          captures.push(structuredClone(input));
          return saved(captureIds, input.turnId, input.eventId, input.submission.run.id);
        },
        async queueReconstruction(input) {
          queues.push(structuredClone(input));
          return saved(queueIds, input.turnId, input.eventId, input.turnEvidence.rootRunId ?? 'fixture');
        },
      };
      const adapter = new GrokAdapter(root, session, redact);
      const payload = (event: HookEvent, extra: Record<string, unknown> = {}) => {
        const value = normalizeHook({ hook_event_name: event, session_id: id, timestamp: time(),
          transcript_path: transcript, ...extra }, redact);
        assert.ok(value);
        return value;
      };
      return {
        id, transcript, captures, queues, adapter, payload,
        emit: (event: HookEvent, extra: Record<string, unknown> = {}) => adapter.handle(payload(event, extra)),
        state() { const state = loadState(root, id); assert.ok(state); return state; },
        rewriteSummary(summary: Record<string, unknown> | undefined) {
          const path = join(folder, 'summary.json');
          if (summary === undefined) unlinkSync(path);
          else {
            writeFileSync(path, JSON.stringify({ info: { id }, ...summary }), { mode: 0o600 });
            assert.equal(lstatSync(path).mode & 0o777, 0o600);
          }
        },
        append(promptId: string | undefined, update: Record<string, unknown>, sessionId = id, seconds = 10, method = 'session/update') {
          appendFileSync(transcript, JSON.stringify({ timestamp: Date.parse(time(seconds)) / 1000,
            method, params: { sessionId, update,
              _meta: { ...(promptId === undefined ? {} : { promptId }), agentTimestampMs: Date.parse(time(seconds)) } } }) + '\n');
        },
        job(prefix?: string): ReconstructionJob {
          const queued = prefix === undefined ? queues.at(-1) : queues.findLast(input => input.eventId.startsWith(prefix));
          assert.ok(queued);
          return { ...queued, integration: 'grok', sessionId: id, accountFingerprint: 'offline-fixture' };
        },
      };
    },
  };
}

function post(captures: Capture[], id: string) {
  const capture = captures.find(input => input.submission.operation === 'post' && input.submission.run.id === id);
  assert.ok(capture);
  assert.equal(capture.submission.operation, 'post');
  return capture;
}
function patch(captures: Capture[], id: string) {
  const capture = captures.find(input => input.submission.operation === 'patch' && input.submission.run.id === id);
  assert.ok(capture);
  const submission = capture.submission;
  assert.equal(submission.operation, 'patch');
  return submission;
}

// GROK_HOME is process-wide; fixture subtests run serially.
test('Grok standalone adapter (offline)', { concurrency: false, timeout: 30_000 }, async t => {
  const fetchMock = t.mock.method(globalThis, 'fetch', async () => { throw new Error('Network is forbidden in adapter tests'); });
  t.after(() => assert.equal(fetchMock.mock.callCount(), 0));
  assert.deepEqual(HOOK_EVENTS, EVENTS.map(([event]) => event));

  for (const [event, alias] of EVENTS) await t.test(`canonical event ${event} and ${alias}`, async t => {
    const s = fixture(t).addSession();
    if (event !== 'SessionStart' && event !== 'UserPromptSubmit') await s.emit('UserPromptSubmit', { promptId: 'p' });
    if (event === 'PostCompact') await s.emit('PreCompact', { promptId: 'p', source: 'automatic' });
    const payload = s.payload(event, { promptId: 'p', toolName: 'Bash', toolUseId: 'call',
      toolInput: { command: 'true' }, toolResult: { stdout: bytes('ok') }, subagentId: 'child', source: 'automatic' });
    const normalizedAlias = normalizeHook({ ...payload, hook_event_name: alias }, redact);
    assert.deepEqual(structuredClone(normalizedAlias), structuredClone(payload));
    const before = s.captures.length;
    await s.adapter.handle(payload);
    assert.ok(s.captures.slice(before).some(({ submission }) =>
      (submission.operation === 'post' ? submission.run.events : submission.patch.values.events)
        ?.some(entry => entry.name === event)), `${event} must be captured`);
    const queues = ['Stop', 'StopFailure', 'StopCancelled', 'SubagentStop', 'SessionEnd'].includes(event);
    assert.equal(s.queues.length, queues ? 1 : 0);
    const count = s.captures.length;
    await new GrokAdapter(s.adapter.root, s.adapter.session, redact).handle(payload);
    assert.equal(s.captures.length, count);
    assert.equal(s.queues.length, queues ? 1 : 0);
  });

  await t.test('normalizes every field alias and decodes bytes before secret redaction', async t => {
    const s = fixture(t).addSession();
    let beforeRedaction = '';
    const payload = normalizeHook({ hookEventName: 'post_tool_use', sessionId: s.id, timestamp: time(3),
      transcriptPath: s.transcript, prompt_id: 'p', tool_name: 'Bash', tool_use_id: 'call',
      tool_input: { api_key: SECRET }, tool_response: { stdout: bytes(`output ${SECRET}`), counts: [65, 66],
        content: bytes(JSON.stringify({ password: SECRET, note: SECRET })) },
      duration_ms: 2000, is_interrupt: true }, <T>(value: T): T => {
        beforeRedaction = JSON.stringify(value);
        return redact(value);
      });
    assert.ok(payload);
    assert.ok(beforeRedaction.includes(`"stdout":"output ${SECRET}"`));
    assert.ok(beforeRedaction.includes(`"content":{"password":"${SECRET}"`));
    assert.equal(payload.hook_event_name, 'PostToolUse');
    assert.equal(payload.session_id, s.id);
    assert.equal(payload.transcript_path, s.transcript);
    assert.equal(payload.promptId, 'p');
    assert.equal(payload.toolName, 'Bash');
    assert.equal(payload.toolUseId, 'call');
    assert.equal(payload.durationMs, 2000);
    assert.equal(payload.isInterrupt, true);
    assert.deepEqual(structuredClone(payload.toolInput), { api_key: '[REDACTED]' });
    assert.deepEqual(structuredClone(payload.toolResult), { stdout: 'output [REDACTED]', counts: [65, 66],
      content: { password: '[REDACTED]', note: '[REDACTED]' } });
    for (const key of ['hookEventName', 'sessionId', 'transcriptPath', 'prompt_id', 'tool_name',
      'tool_use_id', 'tool_input', 'tool_response', 'duration_ms', 'is_interrupt']) assert.equal(Object.hasOwn(payload, key), false);
    assert.equal(JSON.stringify(payload).includes(SECRET), false);
    await s.adapter.handle(payload);
    assert.equal(JSON.stringify(s.captures).includes(SECRET), false);
    assert.equal(s.state().turns.p.tools.call.run.start_time, time(1));
    const canonical = normalizeHook({ ...payload, sessionId: s.id, session_id: 'ignored',
      transcriptPath: s.transcript, transcript_path: '/ignored', tool_name: 'ignored' }, redact);
    assert.deepEqual(structuredClone(canonical), structuredClone(payload));
    for (const alias of ['SubagentEnd', 'subagent_end']) {
      assert.equal(normalizeHook({ ...payload, hook_event_name: alias }, redact)?.hook_event_name, 'SubagentStop');
    }
  });

  await t.test('preserves numeric arrays and omits invalid UTF-8 and binary tool output', () => {
    assert.equal(decodeToolOutput(bytes('plain output')), 'plain output');
    assert.deepEqual(decodeToolOutput(bytes('{"ok":true}')), { ok: true });
    assert.deepEqual(decodeToolOutput({ stdout: bytes('ok'), stderr: [255], counts: [65, 66], rows: [[65, 66]] }),
      { stdout: 'ok', stderr: '[binary output omitted]', counts: [65, 66], rows: [[65, 66]] });
    assert.equal(decodeToolOutput([0, 1, 2]), '[binary output omitted]');
    assert.deepEqual(decodeToolOutput([]), []);
  });

  await t.test('rejects unknown events and invalid session, prompt, or timestamp identities', () => {
    const valid = { hook_event_name: 'Stop', session_id: 'session', timestamp: time() };
    for (const raw of [null, [], { ...valid, hook_event_name: 'Unknown' }, { ...valid, session_id: '../session' },
      { ...valid, session_id: 'x'.repeat(201) }, { ...valid, timestamp: 'invalid' }, { ...valid, promptId: '../p' }]) {
      assert.equal(normalizeHook(raw, redact), undefined);
    }
  });

  await t.test('keeps turn, tool, and event IDs stable across fresh state and adapter restarts', async t => {
    const f = fixture(t);
    const s = f.addSession();
    const inputs = [s.payload('UserPromptSubmit', { promptId: 'p', prompt: 'hello' }),
      s.payload('PreToolUse', { promptId: 'p', toolName: 'Bash', toolUseId: 'call' })];
    for (const input of inputs) await s.adapter.handle(input);
    const ids = s.captures.map(input => [input.eventId, input.submission.run.id]);
    const rootId = stableId(`${s.id}:turn:p`);
    const toolId = stableId(`${s.id}:turn:p:tool:call`);
    assert.match(rootId, /^[0-9a-f]{8}-[0-9a-f]{4}-5[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    assert.notEqual(rootId, stableId(`${s.id}:turn:other`));
    assert.equal(post(s.captures, toolId).submission.run.parent_run_id, rootId);
    const fresh = new GrokAdapter(join(f.root, 'fresh'), s.adapter.session, redact);
    for (const input of inputs) await fresh.handle(input);
    assert.deepEqual(s.captures.slice(ids.length).map(input => [input.eventId, input.submission.run.id]), ids);
    const count = s.captures.length;
    for (const input of inputs) await new GrokAdapter(f.root, s.adapter.session, redact).handle(input);
    assert.equal(s.captures.length, count);
    assert.deepEqual(s.state().turns.p.children.filter(id => id === toolId), [toolId]);
  });

  await t.test('deduplicates equivalent canonical and aliased payloads regardless of key order', async t => {
    const s = fixture(t).addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p' });
    const canonical = s.payload('Notification', { promptId: 'p', message: 'same event' });
    const aliased = normalizeHook({ message: 'same event', timestamp: time(), sessionId: s.id,
      hookEventName: 'notification', transcriptPath: s.transcript, prompt_id: 'p' }, redact);
    assert.ok(aliased);
    assert.deepEqual(structuredClone(aliased), structuredClone(canonical));
    await s.adapter.handle(canonical);
    const count = s.captures.length;
    await s.adapter.handle(aliased);
    assert.equal(s.captures.length, count, 'equivalent aliases must not create a second middleware run');
  });

  for (const [event, error, interrupt] of [
    ['PostToolUse', undefined, false], ['PostToolUseFailure', 'Tool failed', false],
    ['PermissionDenied', 'Permission denied', false], ['PostToolUseFailure', 'Tool cancelled', true],
  ] as const) await t.test(`tool terminal ${event}, interrupted=${interrupt}`, async t => {
    const s = fixture(t).addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p', modelId: 'fixture-model' });
    await s.emit('PreToolUse', { promptId: 'p', timestamp: time(1), toolName: 'Bash', toolUseId: 'call',
      toolInput: { command: 'true' }, toolInputTruncated: true });
    await s.emit(event, { promptId: 'p', timestamp: time(3), toolName: 'Bash', toolUseId: 'call',
      toolResult: { stdout: bytes('ok') }, ...(interrupt ? { error } : {}), isInterrupt: interrupt,
      toolResultTruncated: true, isBackgrounded: true });
    const id = stableId(`${s.id}:turn:p:tool:call`);
    const posted = post(s.captures, id);
    const patched = patch(s.captures, id);
    assert.equal(s.captures.filter(input => input.submission.operation === 'post' && input.submission.run.id === id).length, 1);
    assert.equal(posted.submission.run.start_time, time(1));
    assert.equal(patched.patch.values.end_time, time(3));
    assert.equal(patched.patch.values.error, error);
    assert.deepEqual(patched.patch.values.outputs, error ? { error } : { stdout: 'ok' });
    assert.equal(patched.privacyContext.status, error ? 'error' : 'completed');
    assert.deepEqual(patched.patch.values.events?.map(entry => entry.name), ['PreToolUse', event]);
    assert.equal(patched.metadata.runSpecific?.is_interrupt, interrupt);
    assert.equal(patched.metadata.runSpecific?.tool_result_truncated, true);
    assert.equal(patched.metadata.runSpecific?.is_backgrounded, true);
    assert.equal(posted.submission.metadata.runSpecific?.tool_input_truncated, true);
    assert.equal(s.state().turns.p.tools.call.closed, true);
  });

  for (const event of ['Stop', 'StopFailure', 'StopCancelled', 'SubagentStop'] as const) {
    await t.test(`${event} queues only provisional root completion with stable job identity`, async t => {
      const s = fixture(t).addSession();
      await s.emit('UserPromptSubmit', { promptId: 'p' });
      await s.emit('PreToolUse', { promptId: 'p', toolName: 'Bash', toolUseId: 'pending' });
      await s.emit(event, { promptId: 'p', lastAssistantMessage: 'provisional answer' });
      const rootId = stableId(`${s.id}:turn:p`);
      const queued = s.queues[0];
      assert.ok(queued);
      assert.deepEqual(queued.turnEvidence, { rootRunId: rootId, childRunIds: [], closureState: 'provisional' });
      assert.deepEqual(queued.sourceRefs, [hash(s.transcript)]);
      assert.equal(queued.privacyMode, 'full');
      assert.equal(queued.sourceAgeStartedAtMs, undefined);
      assert.equal(queued.sourceSnapshots?.[0].sourceAgeStartedAtMs, Date.parse(time()));
      assert.equal(queued.sourceSnapshots?.[0].submission.run.id, rootId);
      const rootPatches = s.captures.filter(input => input.submission.operation === 'patch' && input.submission.run.id === rootId);
      assert.equal(rootPatches.length, 0, 'Stop gates must not send nonterminal root patches');
      assert.ok(s.captures.some(input => input.submission.operation === 'post'
        && input.submission.run.outputs?.lastAssistantMessage === 'provisional answer'));
      assert.equal(s.state().turns.p.closed, undefined);
      assert.equal(s.state().turns.p.tools.pending.closed, undefined);
      await s.emit(event, { promptId: 'p', timestamp: time(1), lastAssistantMessage: 'provisional answer' });
      assert.equal(s.queues.length, 2);
      assert.equal(s.queues[1].eventId, queued.eventId);
    });
  }

  await t.test('defers completion without an owned, complete turn_completed record for the prompt', async t => {
    const f = fixture(t);
    const s = f.addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p' });
    await s.emit('Stop', { promptId: 'p' });
    s.append('p', { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'not completion' } });
    s.append('p', { sessionUpdate: 'turn_completed', prompt_id: 'p', stop_reason: 'end_turn' }, 'other-session');
    s.append('other-prompt', { sessionUpdate: 'turn_completed', prompt_id: 'other-prompt', stop_reason: 'end_turn' });
    appendFileSync(s.transcript, '{"timestamp":1,"method":"session/update","params":');
    assert.deepEqual(await reconstructTurn(f.root, s.job(), redact), { status: 'deferred', reason: 'missing-thread-identity' });
    assert.equal(s.state().turns.p.closed, undefined);
  });

  for (const cancelled of [false, true]) await t.test(`durable reconstruction, cancelled=${cancelled}`, async t => {
    const f = fixture(t);
    const s = f.addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p' });
    await s.emit('PreToolUse', { promptId: 'p', toolName: 'Bash', toolUseId: 'call' });
    await s.emit(cancelled ? 'StopCancelled' : 'Stop', { promptId: 'p', lastAssistantMessage: 'provisional' });
    s.append('p', { sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'durable prompt' } });
    if (!cancelled) s.append('p', { sessionUpdate: 'tool_call_update', toolCallId: 'call', status: 'completed',
      rawOutput: { stdout: bytes(SECRET), counts: [65, 66] } });
    s.append('p', { sessionUpdate: 'turn_completed', prompt_id: 'p', stop_reason: cancelled ? 'cancelled' : 'end_turn',
      agent_result: `durable ${SECRET}` });
    const result = await reconstructTurn(f.root, s.job(), redact);
    assert.equal(result.status, 'ready');
    const rootId = stableId(`${s.id}:turn:p`);
    const toolId = stableId(`${s.id}:turn:p:tool:call`);
    for (const output of result.outputs) {
      assert.equal(output.turnEvidence?.closureState, 'authoritative');
      assert.equal(output.turnEvidence?.rootRunId, rootId);
      assert.ok(output.turnEvidence?.childRunIds.includes(toolId));
      assert.equal(output.submission.operation, 'patch');
    }
    const submissions = result.outputs.map(output => output.submission);
    const rootPatch = submissions.find(submission => submission.run.id === rootId);
    const toolPatch = submissions.find(submission => submission.run.id === toolId);
    assert.ok(rootPatch); assert.equal(rootPatch.operation, 'patch');
    assert.ok(toolPatch); assert.equal(toolPatch.operation, 'patch');
    assert.equal(rootPatch.patch.values.end_time, time(10));
    assert.equal(rootPatch.patch.values.error, cancelled ? 'cancelled' : undefined);
    assert.deepEqual(structuredClone(rootPatch.patch.values.inputs), { messages: [{ role: 'user', content: 'durable prompt' }] });
    assert.deepEqual(structuredClone(rootPatch.patch.values.outputs), { messages: [{ role: 'assistant', content: 'durable [REDACTED]' }],
      stop_reason: cancelled ? 'cancelled' : 'end_turn' });
    assert.equal(toolPatch.patch.values.error, cancelled ? 'Turn ended before a terminal tool result was recorded' : undefined);
    assert.deepEqual(structuredClone(toolPatch.patch.values.outputs), cancelled ? { status: 'unresolved' }
      : { result: { stdout: '[REDACTED]', counts: [65, 66] } });
    assert.equal(JSON.stringify(result).includes(SECRET), false);
    assert.equal(s.state().turns.p.closed, true);
    await s.emit('SessionEnd');
    assert.equal(s.queues.length, 1);
  });

  for (const inside of [false, true]) await t.test(`compaction ${inside ? 'inside' : 'outside'} a turn`, async t => {
    const s = fixture(t).addSession();
    if (inside) await s.emit('UserPromptSubmit', { promptId: 'p' });
    await s.emit('PreCompact', { source: 'automatic', timestamp: time(1) });
    const pending = s.state().compaction;
    assert.ok(pending);
    const posted = post(s.captures, pending.span.run.id);
    assert.equal(posted.submission.metadata.agentType, 'compaction');
    assert.equal(posted.submission.run.parent_run_id, inside ? s.state().turns.p.run.id : undefined);
    assert.equal(posted.turnEvidence.closureState, 'open');
    await s.emit('PostCompact', { source: 'automatic', timestamp: time(2) });
    const patched = patch(s.captures, pending.span.run.id);
    assert.equal(patched.patch.values.end_time, time(2));
    assert.deepEqual(patched.patch.values.outputs, { source: 'automatic', completed: true });
    const capturedPatch = s.captures.find(input => input.submission.operation === 'patch');
    assert.ok(capturedPatch);
    assert.equal(capturedPatch.turnId, pending.turnId);
    assert.equal(capturedPatch.turnEvidence.closureState, inside ? 'open' : 'authoritative');
    assert.equal(s.state().compaction, undefined);
    assert.equal(s.queues.length, 0);
  });

  await t.test('compaction after authoritative turn closure is standalone', async t => {
    const f = fixture(t);
    const s = f.addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p' });
    await s.emit('Stop', { promptId: 'p' });
    s.append('p', { sessionUpdate: 'turn_completed', prompt_id: 'p', stop_reason: 'end_turn' });
    assert.equal((await reconstructTurn(f.root, s.job(), redact)).status, 'ready');
    await s.emit('PreCompact', { source: 'automatic', timestamp: time(11) });
    const pending = s.state().compaction;
    assert.ok(pending);
    assert.equal(pending.span.run.parent_run_id, undefined, 'closed turns cannot parent new compaction spans');
    await s.emit('PostCompact', { source: 'automatic', timestamp: time(12) });
    assert.equal(s.captures.at(-1)?.turnEvidence.closureState, 'authoritative');
  });

  await t.test('PostCompact retains the original turn evidence when a newer prompt is active', async t => {
    const s = fixture(t).addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p1' });
    await s.emit('PreCompact', { source: 'automatic', timestamp: time(1) });
    const pending = s.state().compaction;
    assert.ok(pending);
    await s.emit('UserPromptSubmit', { promptId: 'p2', timestamp: time(2) });
    await s.emit('PostCompact', { source: 'automatic', timestamp: time(3) });
    const completed = s.captures.at(-1);
    assert.ok(completed);
    assert.equal(completed.turnId, 'p1');
    assert.equal(completed.turnEvidence.rootRunId, s.state().turns.p1.run.id);
    assert.ok(completed.turnEvidence.childRunIds.includes(pending.span.run.id));
  });

  for (const kind of ['subagent', 'subagent_fork', 'fork']) await t.test(`session kind ${kind} preserves true child identity`, async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('child', { session_kind: kind, parent_session_id: parent.id, fork_parent_prompt_id: 'parent-p' });
    await child.emit('UserPromptSubmit', { promptId: 'child-p' });
    const childTurn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    const captured = post(child.captures, childTurn.run.id);
    const isChild = kind !== 'fork';
    assert.equal(childTurn.run.name, isChild ? 'APEXAI subagent' : 'APEXAI');
    assert.equal(childTurn.metadata.agentType, isChild ? 'subagent' : 'root');
    assert.equal(childTurn.metadata.threadId, isChild ? parent.id : child.id);
    assert.equal(childTurn.metadata.base?.session_id, child.id);
    assert.equal(childTurn.run.parent_run_id, isChild ? parentTurn.run.id : undefined);
    assert.equal(childTurn.run.trace_id, isChild ? parentTurn.run.trace_id : childTurn.run.id);
    if (isChild) {
      assert.ok(childTurn.run.dotted_order?.startsWith(`${parentTurn.run.dotted_order}.`));
      assert.deepEqual(captured.dependencies, [{ integration: 'grok', sessionId: parent.id,
        turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
    } else assert.equal(captured.dependencies, undefined);
  });

  await t.test('child tool dependencies refer to the child turn, not the parent session', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('child', { session_kind: 'subagent', parent_session_id: parent.id, fork_parent_prompt_id: 'parent-p' });
    await child.emit('UserPromptSubmit', { promptId: 'child-p' });
    await child.emit('PreToolUse', { promptId: 'child-p', toolName: 'Bash', toolUseId: 'call' });
    const turn = child.state().turns['child-p'];
    const captured = post(child.captures, turn.tools.call.run.id);
    assert.equal(captured.submission.run.parent_run_id, turn.run.id);
    assert.deepEqual(captured.dependencies, [{ integration: 'grok', sessionId: child.id,
      turnId: 'child-p', eventId: `run:${turn.run.id}:post` }]);
  });

  await t.test('fresh parentless subagent summary joins the explicit parent and root dependency', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('fresh-child', { session_kind: 'subagent', current_model_id: 'fixture-child-model' });
    await parent.emit('SubagentStart', { promptId: 'parent-p', timestamp: time(1), subagentId: child.id });
    await child.emit('UserPromptSubmit', { promptId: 'child-p', timestamp: time(2) });
    const turn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    const captured = post(child.captures, turn.run.id);
    assert.equal(child.state().parentSessionId, parent.id);
    assert.equal(turn.metadata.agentType, 'subagent');
    assert.equal(turn.metadata.runType, 'subagent');
    assert.equal(turn.metadata.threadId, parent.id);
    assert.equal(turn.metadata.modelName, 'fixture-child-model');
    assert.equal(turn.metadata.base?.session_id, child.id);
    assert.equal(turn.metadata.base?.parent_prompt_id, 'parent-p');
    assert.equal(turn.run.parent_run_id, parentTurn.run.id);
    assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
    assert.ok(turn.run.dotted_order?.startsWith(`${parentTurn.run.dotted_order}.`));
    assert.deepEqual(captured.dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
  });

  await t.test('SessionStart before summary and lineage publication recovers both at the first prompt', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('late-child');
    child.rewriteSummary(undefined);
    await child.emit('SessionStart', { timestamp: time(1) });
    assert.equal(child.state().parentSessionId, undefined);
    assert.equal(child.state().model, undefined);
    assert.equal(child.state().threadId, child.id);
    child.rewriteSummary({ session_kind: 'subagent', current_model_id: 'fixture-late-child-model' });
    await parent.emit('SubagentStart', { promptId: 'parent-p', timestamp: time(2), subagentId: child.id });
    await new GrokAdapter(f.root, child.adapter.session, redact).handle(child.payload('UserPromptSubmit',
      { promptId: 'child-p', timestamp: time(3) }));
    const turn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    assert.equal(child.state().parentSessionId, parent.id);
    assert.equal(turn.metadata.agentType, 'subagent');
    assert.equal(turn.metadata.threadId, parent.id);
    assert.equal(turn.metadata.modelName, 'fixture-late-child-model');
    assert.equal(turn.run.parent_run_id, parentTurn.run.id);
    assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
    assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
  });

  await t.test('root prompt metadata refreshes a model published after SessionStart', async t => {
    const s = fixture(t).addSession('root-session');
    await s.emit('SessionStart');
    assert.equal(s.state().model, undefined);
    assert.equal(s.captures[0].submission.metadata.modelName, undefined);
    s.rewriteSummary({ current_model_id: 'fixture-published-model' });
    await s.emit('UserPromptSubmit', { promptId: 'p', timestamp: time(1) });
    const turn = s.state().turns.p;
    const captured = post(s.captures, turn.run.id);
    assert.equal(s.state().model, 'fixture-published-model');
    assert.equal(captured.submission.metadata.modelName, 'fixture-published-model');
    assert.equal(captured.submission.metadata.agentType, 'root');
    assert.equal(captured.submission.metadata.threadId, s.id);
    assert.equal(captured.submission.run.parent_run_id, undefined);
    assert.equal(captured.dependencies, undefined);
    assert.equal(s.captures[0].submission.metadata.modelName, undefined);
  });

  await t.test('an exact SubagentStart overrides ordinary fork summary ancestry', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('fork-child', { session_kind: 'fork', parent_session_id: 'unrelated-summary-parent',
      fork_parent_prompt_id: 'unrelated-summary-p' });
    await parent.emit('SubagentStart', { promptId: 'parent-p', timestamp: time(1), subagentId: child.id });
    await child.emit('UserPromptSubmit', { promptId: 'child-p', timestamp: time(2) });
    const turn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    assert.equal(child.state().parentSessionId, parent.id);
    assert.equal(turn.metadata.agentType, 'subagent');
    assert.equal(turn.metadata.threadId, parent.id);
    assert.equal(turn.metadata.base?.parent_prompt_id, 'parent-p');
    assert.equal(turn.run.parent_run_id, parentTurn.run.id);
    assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
    assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
  });

  await t.test('an unrelated child index leaves an ordinary fork as an independent root', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    await parent.emit('SubagentStart', { promptId: 'parent-p', timestamp: time(1), subagentId: 'different-child' });
    const fork = f.addSession('plain-fork', { session_kind: 'fork', parent_session_id: parent.id,
      fork_parent_prompt_id: 'parent-p' });
    await fork.emit('UserPromptSubmit', { promptId: 'fork-p', timestamp: time(2) });
    const turn = fork.state().turns['fork-p'];
    assert.deepEqual(Object.keys(parent.state().childLineage ?? {}), ['different-child']);
    assert.equal(fork.state().parentSessionId, undefined);
    assert.equal(turn.metadata.agentType, 'root');
    assert.equal(turn.metadata.runType, 'root');
    assert.equal(turn.metadata.threadId, fork.id);
    assert.equal(turn.run.parent_run_id, undefined);
    assert.equal(turn.run.trace_id, turn.run.id);
    assert.equal(post(fork.captures, turn.run.id).dependencies, undefined);
  });

  await t.test('native lineage reconstruction waits for a spawn persisted after SubagentStart returns', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('post-hook-child', { session_kind: 'subagent' });
    const attemptId = 'at1.synthetic1';
    await parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(1) });
    const queued = parent.queues.at(-1);
    assert.ok(queued);
    assert.ok(queued.eventId.startsWith('lineage:'));
    const job = parent.job('lineage:');
    assert.equal(job.eventId, queued.eventId);
    assert.equal((await reconstructTurn(f.root, job, redact, 0)).status, 'deferred');
    assert.notEqual(parent.state().turns['parent-p'].closed, true);
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p', attempt_id: attemptId },
      parent.id, 1, '_x.ai/session/update');
    const [reconstructed] = await Promise.all([
      reconstructTurn(f.root, job, redact, 0),
      child.emit('UserPromptSubmit', { promptId: 'child-p', timestamp: time(2) }),
    ]);
    assert.deepEqual(structuredClone(reconstructed), { status: 'ready', outputs: [] });
    assert.notEqual(parent.state().turns['parent-p'].closed, true);
    const turn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    const captured = post(child.captures, turn.run.id);
    assert.equal(child.state().parentSessionId, parent.id);
    assert.equal(child.state().attemptId, attemptId);
    assert.equal(captured.submission.metadata.agentType, 'subagent');
    assert.equal(captured.submission.metadata.subagentId, child.id);
    assert.equal(captured.submission.metadata.threadId, parent.id);
    assert.equal(captured.submission.metadata.base?.session_id, child.id);
    assert.equal(captured.submission.metadata.base?.parent_session_id, parent.id);
    assert.equal(captured.submission.metadata.base?.parent_prompt_id, 'parent-p');
    assert.equal(captured.submission.metadata.base?.attempt_id, attemptId);
    assert.equal(captured.submission.metadata.base?.grok_subagent_parent_unresolved, undefined);
    assert.equal(turn.run.parent_run_id, parentTurn.run.id);
    assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
    assert.deepEqual(captured.dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
  });

  await t.test('one native attempt keeps both its initial and goal-summary child prompts nested', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('continuing-child', { session_kind: 'subagent' });
    const attemptId = 'at1.synthetic1';
    const goalPrompt = 'goal-summary-00000000-0000-4000-8000-000000000002';
    await parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(1) });
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p', attempt_id: attemptId },
      parent.id, 1, '_x.ai/session/update');
    assert.deepEqual(structuredClone(await reconstructTurn(f.root, parent.job('lineage:'), redact, 0)),
      { status: 'ready', outputs: [] });
    await child.emit('UserPromptSubmit', { promptId: 'child-p', timestamp: time(2) });
    await child.emit('Stop', { promptId: 'child-p', timestamp: time(3) });
    child.append('child-p', { sessionUpdate: 'turn_completed', prompt_id: 'child-p', stop_reason: 'end_turn' }, child.id, 4);
    assert.equal((await reconstructTurn(f.root, child.job(), redact, 0)).status, 'ready');
    assert.equal(child.state().turns['child-p'].closed, true);
    await child.emit('UserPromptSubmit', { promptId: goalPrompt, timestamp: time(5) });
    const parentTurn = parent.state().turns['parent-p'];
    for (const promptId of ['child-p', goalPrompt]) {
      const turn = child.state().turns[promptId];
      const captured = post(child.captures, turn.run.id);
      assert.equal(captured.submission.metadata.agentType, 'subagent');
      assert.equal(captured.submission.metadata.threadId, parent.id);
      assert.equal(captured.submission.metadata.base?.session_id, child.id);
      assert.equal(captured.submission.metadata.base?.parent_session_id, parent.id);
      assert.equal(captured.submission.metadata.base?.parent_prompt_id, 'parent-p');
      assert.equal(captured.submission.metadata.base?.attempt_id, attemptId);
      assert.equal(captured.submission.metadata.base?.grok_subagent_parent_unresolved, undefined);
      assert.equal(turn.run.parent_run_id, parentTurn.run.id);
      assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
      assert.deepEqual(captured.dependencies, [{ integration: 'grok', sessionId: parent.id,
        turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
    }
    assert.equal(child.state().attemptId, attemptId);
    assert.equal(child.state().parentSessionId, parent.id);
    assert.notEqual(child.state().turns['child-p'].run.id, child.state().turns[goalPrompt].run.id);
  });

  await t.test('a child prompt recovers a fire-and-forget SubagentStart published shortly afterward', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p' });
    const child = f.addSession('racing-child', { session_kind: 'subagent' });
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p', attempt_id: 'at1.synthetic1' },
      parent.id, 1, '_x.ai/session/update');
    const childPrompt = child.emit('UserPromptSubmit', { promptId: 'child-p', timestamp: time(2) });
    const delayedStart = delay(25).then(() => parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(1) }));
    await Promise.all([childPrompt, delayedStart]);
    const turn = child.state().turns['child-p'];
    const parentTurn = parent.state().turns['parent-p'];
    assert.equal(turn.metadata.agentType, 'subagent');
    assert.equal(turn.metadata.threadId, parent.id);
    assert.equal(turn.run.parent_run_id, parentTurn.run.id);
    assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
    assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p', eventId: `run:${parentTurn.run.id}:post` }]);
  });

  await t.test('durable spawn attribution selects closed p1 while the parent current turn is p2', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p1' });
    const child = f.addSession('delayed-child', { session_kind: 'subagent' });
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p1', attempt_id: 'at1.synthetic1' },
      parent.id, 1, '_x.ai/session/update');
    await parent.emit('Stop', { promptId: 'parent-p1', timestamp: time(10) });
    parent.append('parent-p1', { sessionUpdate: 'turn_completed', prompt_id: 'parent-p1', stop_reason: 'end_turn' });
    assert.equal((await reconstructTurn(f.root, parent.job(), redact)).status, 'ready');
    assert.equal(parent.state().turns['parent-p1'].closed, true);
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p2', timestamp: time(20) });
    await parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(21) });
    await child.emit('UserPromptSubmit', { promptId: 'child-p1', timestamp: time(2) });
    const turn = child.state().turns['child-p1'];
    const firstParent = parent.state().turns['parent-p1'];
    assert.equal(parent.state().currentTurn, 'parent-p2');
    assert.equal(turn.run.parent_run_id, firstParent.run.id);
    assert.notEqual(turn.run.parent_run_id, parent.state().turns['parent-p2'].run.id);
    assert.equal(turn.run.trace_id, firstParent.run.trace_id);
    assert.equal(turn.metadata.base?.parent_prompt_id, 'parent-p1');
    assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
      turnId: 'parent-p1', eventId: `run:${firstParent.run.id}:post` }]);
  });

  await t.test('a delayed earlier child prompt retains its first wake binding after a second wake', async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    const child = f.addSession('reused-child', { session_kind: 'subagent' });
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p1' });
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p1', attempt_id: 'at1.synthetic1' },
      parent.id, 1, '_x.ai/session/update');
    await parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(2) });
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p2', timestamp: time(20) });
    parent.append(undefined, { sessionUpdate: 'subagent_spawned', subagent_id: child.id, child_session_id: child.id,
      parent_session_id: parent.id, parent_prompt_id: 'parent-p2', attempt_id: 'at2.synthetic2' },
      parent.id, 21, '_x.ai/session/update');
    await parent.emit('SubagentStart', { subagentId: child.id, timestamp: time(22) });
    await child.emit('UserPromptSubmit', { promptId: 'child-p2', timestamp: time(23) });
    await child.emit('UserPromptSubmit', { promptId: 'child-p1', timestamp: time(3) });
    for (const number of [1, 2]) {
      const turn = child.state().turns[`child-p${number}`];
      const parentTurn = parent.state().turns[`parent-p${number}`];
      assert.equal(turn.metadata.agentType, 'subagent');
      assert.equal(turn.metadata.threadId, parent.id);
      assert.equal(turn.run.parent_run_id, parentTurn.run.id);
      assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
      assert.equal(turn.metadata.base?.parent_prompt_id, `parent-p${number}`);
      assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
        turnId: `parent-p${number}`, eventId: `run:${parentTurn.run.id}:post` }]);
    }
  });

  for (const [label, summary] of [
    ['stale fork metadata', { session_kind: 'subagent_fork', parent_session_id: 'parent', fork_parent_prompt_id: 'parent-p1' }],
    ['parentless fresh summary', { session_kind: 'subagent' }],
  ] as const) await t.test(`named child reuse follows a second parent prompt with ${label}`, async t => {
    const f = fixture(t);
    const parent = f.addSession('parent');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p1' });
    await parent.emit('SubagentStart', { promptId: 'parent-p1', subagentId: 'named-child', taskId: 'task-1' });
    const child = f.addSession('named-child', summary);
    await child.emit('UserPromptSubmit', { promptId: 'child-p1', subagentType: 'worker' });
    await child.emit('SubagentStop', { promptId: 'child-p1' });
    child.append('child-p1', { sessionUpdate: 'turn_completed', prompt_id: 'child-p1', stop_reason: 'end_turn' });
    assert.equal((await reconstructTurn(f.root, child.job(), redact)).status, 'ready');
    await parent.emit('UserPromptSubmit', { promptId: 'parent-p2', timestamp: time(20) });
    await parent.emit('SubagentStart', { promptId: 'parent-p2', timestamp: time(21), subagentId: child.id, taskId: 'task-2' });
    await child.emit('UserPromptSubmit', { promptId: 'child-p2', timestamp: time(22), subagentType: 'worker' });
    assert.deepEqual(Object.keys(parent.state().childLineage ?? {}), [child.id]);
    for (const number of [1, 2]) {
      const turn = child.state().turns[`child-p${number}`];
      const parentTurn = parent.state().turns[`parent-p${number}`];
      assert.equal(turn.run.parent_run_id, parentTurn.run.id);
      assert.equal(turn.run.trace_id, parentTurn.run.trace_id);
      assert.equal(turn.metadata.threadId, parent.id);
      assert.equal(turn.metadata.base?.parent_prompt_id, `parent-p${number}`);
      assert.equal(turn.metadata.subagentId, child.id);
      assert.deepEqual(post(child.captures, turn.run.id).dependencies, [{ integration: 'grok', sessionId: parent.id,
        turnId: `parent-p${number}`, eventId: `run:${parentTurn.run.id}:post` }]);
    }
    assert.notEqual(child.state().turns['child-p1'].run.id, child.state().turns['child-p2'].run.id);
  });

  await t.test('parallel hook processes preserve every tool and deterministic parent identity', async t => {
    const s = fixture(t).addSession();
    await s.emit('UserPromptSubmit', { promptId: 'p' });
    const ids = Array.from({ length: 12 }, (_, index) => `parallel-${index}`);
    await Promise.all(ids.map(toolUseId => new GrokAdapter(s.adapter.root, s.adapter.session, redact)
      .handle(s.payload('PreToolUse', { promptId: 'p', toolName: 'read_file', toolUseId }))));
    assert.deepEqual(Object.keys(s.state().turns.p.tools).sort(), [...ids].sort());
    const rootId = stableId(`${s.id}:turn:p`);
    for (const id of ids) assert.equal(s.state().turns.p.tools[id].run.parent_run_id, rootId);
    await Promise.all(ids.map(toolUseId => new GrokAdapter(s.adapter.root, s.adapter.session, redact)
      .handle(s.payload('PostToolUse', { promptId: 'p', timestamp: time(3), toolName: 'read_file',
        toolUseId, toolResult: { output: 'fixture output' } }))));
    for (const id of ids) assert.equal(s.state().turns.p.tools[id].closed, true);
    assert.equal(new Set(s.state().turns.p.children).size, ids.length + 1);
  });
});
