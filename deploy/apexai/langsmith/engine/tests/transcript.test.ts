import assert from 'node:assert/strict';
import { test } from 'node:test';
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { LifecycleCaptureInput } from '../vendor/plugins-base/src/tracing/lifecycle/models.js';
import type { ReconstructionJobInput, ReconstructionJob } from '../vendor/plugins-base/src/tracing/reconstruction/models.js';
import { GrokAdapter, normalizeHook } from '../src/adapter.js';
import { makeRedactor } from '../src/security.js';
import { readTranscriptTail, reconstructTurn as reconstruct } from '../src/transcript.js';
import { validateJobInput, validateOutputs } from '../vendor/plugins-base/src/tracing/reconstruction/job-validation.js';

async function reconstructTurn(root: string, job: ReconstructionJob, redactor: typeof redact) {
  const result = await reconstruct(root, job, redactor);
  if (result.status === 'ready') validateOutputs(result.outputs, job, Date.now());
  return result;
}
import { atomicJson, loadState, statePath } from '../src/state.js';

const START = '2026-11-09T20:00:00.123Z';
const END = '2026-11-09T20:00:02.456Z';
const redact = makeRedactor({ LANGSMITH_API_KEY: 'fixture-secret-value' });
function fixture() {
  const root = mkdtempSync(join(tmpdir(), 'grok-reconstruction-test-'));
  const previousHome = process.env.GROK_HOME;
  process.env.GROK_HOME = join(root, 'home');
  const directory = join(process.env.GROK_HOME, 'sessions', 'encoded-cwd', 'session-1');
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  const path = join(directory, 'updates.jsonl');
  writeFileSync(path, '', { mode: 0o600 });
  writeFileSync(join(directory, 'summary.json'), JSON.stringify({ info: { id: 'session-1' }, current_model_id: 'fixture-model' }), { mode: 0o600 });
  const captures: LifecycleCaptureInput[] = [];
  const jobs: ReconstructionJobInput[] = [];
  const adapter = new GrokAdapter(root, {
    async capture(input) { captures.push(structuredClone(input)); return { status: 'published', record: {} as never }; },
    async queueReconstruction(input) { jobs.push(structuredClone(input)); return { status: 'published', record: {} as never }; },
  }, redact);
  const hook = async (name: string, extra: Record<string, unknown> = {}) => {
    const payload = normalizeHook({ hookEventName: name, sessionId: 'session-1', promptId: 'prompt-1',
      transcriptPath: path, timestamp: START, cwd: '/fixture-workspace', ...extra }, redact)!;
    await adapter.handle(payload);
  };
  const record = (sessionUpdate: string, update: Record<string, unknown> = {}, time = END) => ({
    timestamp: Math.floor(Date.parse(time) / 1000), method: sessionUpdate.includes('chunk') || sessionUpdate.includes('tool_call') ? 'session/update' : '_x.ai/session/update',
    params: { sessionId: 'session-1', update: { sessionUpdate, ...update },
      _meta: { promptId: 'prompt-1', agentTimestampMs: Date.parse(time) } },
  });
  const append = (...records: unknown[]) => appendFileSync(path, records.map(item => JSON.stringify(item) + '\n').join(''));
  const job = (): ReconstructionJob => validateJobInput(jobs.at(-1)!, 'grok', 'session-1', 'fixture-account');
  const cleanup = () => {
    if (previousHome === undefined) delete process.env.GROK_HOME; else process.env.GROK_HOME = previousHome;
    rmSync(root, { recursive: true, force: true });
  };
  return { root, path, captures, jobs, hook, record, append, job, cleanup };
}

for (const privacyMode of ['full', 'metadata'] as const) test(`observed native responses settle once with exact usage, redaction and ${privacyMode} privacy`, async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('Stop', { reason: 'end_turn' });
    const at = (ms: number) => new Date(Date.parse(START) + ms).toISOString();
    const record = (kind: string, update: Record<string, unknown>, ms: number, eventId: string) => {
      const row = f.record(kind, update, at(ms));
      return { ...row, params: { ...row.params, _meta: { ...row.params._meta, eventId } } };
    };
    const usage = { input_tokens: 10, output_tokens: 25, cache_read_input_tokens: 70,
      cache_creation_input_tokens: 20, reasoning_tokens: 5 };
    f.append(record('agent_message_chunk', { content: { type: 'text', text: 'first fixture-secret-value response' } }, 300, 'session-1-40'),
      record('response_completed', { model: 'observed-model-1', elapsed_ms: 200, usage, cost_usd_ticks: 2_000_000,
        signature: 'fixture-secret-value encrypted field' }, 500, 'session-1-41'),
      record('agent_message_chunk', { content: { type: 'text', text: 'second response' } }, 800, 'session-1-42'),
      record('response_completed', { model: 'observed-model-2', elapsed_ms: 200, usage, stop_reason: 'end_turn' }, 1000, 'session-1-43'),
      f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'whole prompt answer',
        usage: { inputTokens: 1000, outputTokens: 500, costUsdTicks: 99999999 } }));
    const priorChildren = loadState(f.root, 'session-1')!.turns['prompt-1']!.children.length;
    const job = { ...f.job(), privacyMode };
    const result = await reconstructTurn(f.root, job, redact);
    assert.equal(result.status, 'ready');
    if (result.status !== 'ready') return;
    const llms = result.outputs.filter(output => output.submission.run.run_type === 'llm');
    assert.equal(llms.length, 2);
    const root = result.outputs.at(-1)!;
    for (const child of llms) {
      assert.equal(child.submission.operation, 'post');
      assert.equal(child.submission.privacyMode, privacyMode);
      assert.equal(child.submission.run.parent_run_id, root.submission.run.id);
      assert.equal(child.submission.run.trace_id, root.submission.run.trace_id);
      assert.deepEqual(child.dependencies, [{ integration: 'grok', sessionId: 'session-1', turnId: 'prompt-1',
        eventId: `run:${root.submission.run.id}:post` }]);
      assert.ok(child.turnEvidence!.childRunIds.includes(child.submission.run.id));
      assert.equal(child.submission.metadata.usageMetadata!.input_tokens, 100);
      assert.equal(child.submission.metadata.runSpecific!.grok_response_output_partial, false);
      assert.equal(child.submission.metadata.runSpecific!.grok_model_request_available, false);
    }
    assert.equal(llms[0]!.submission.metadata.usageMetadata!.total_cost, 0.0002);
    assert.equal(llms[1]!.submission.metadata.usageMetadata!.total_cost, null);
    assert.equal(root.submission.metadata.usageMetadata, undefined);
    assert.equal(root.submission.metadata.runSpecific!.grok_llm_run_count, 2);
    assert.equal(root.submission.metadata.runSpecific!.grok_prompt_usage_scope, 'prompt_including_subagents');
    assert.equal(JSON.stringify(result).includes('fixture-secret-value'), false);
    assert.equal(JSON.stringify(llms).includes('encrypted field'), false);
    assert.equal(JSON.stringify(llms).includes('whole prompt answer'), false);
    assert.deepEqual(await reconstructTurn(f.root, job, redact), result);
    const children = loadState(f.root, 'session-1')!.turns['prompt-1']!.children;
    assert.equal(children.length, priorChildren + 2);
    assert.equal(new Set(children).size, children.length);
  } finally { f.cleanup(); }
});

test('Stop gate and partial JSONL cannot establish authoritative completion', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('Stop', { reason: 'end_turn', lastAssistantMessage: 'provisional result' });
    assert.ok(f.jobs.length > 0);
    assert.deepEqual(await reconstructTurn(f.root, f.job(), redact), { status: 'deferred', reason: 'missing-thread-identity' });
    appendFileSync(f.path, JSON.stringify(f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'final result' })));
    assert.equal(readTranscriptTail(f.path).records.length, 0);
    assert.equal((await reconstructTurn(f.root, f.job(), redact)).status, 'deferred');
    appendFileSync(f.path, '\n');
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    if (result.status !== 'ready') return;
    const root = result.outputs.at(-1)!;
    assert.equal(root.turnEvidence!.closureState, 'authoritative');
    assert.equal(root.submission.operation, 'patch');
    if (root.submission.operation === 'patch') {
      assert.equal(root.submission.patch.values.end_time, END);
      assert.deepEqual(root.submission.patch.values.outputs, { messages: [{ role: 'assistant', content: 'final result' }], stop_reason: 'end_turn' });
    }
  } finally { f.cleanup(); }
});

test('accepted prompt and final outputs are reconstructed, credentials are redacted, and LLM spans are never invented', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'provisional intake' });
    await f.hook('Stop', { reason: 'end_turn' });
    f.append(f.record('user_message_chunk', { content: { type: 'text', text: 'accepted fixture-secret-value prompt' } }, START),
      f.record('agent_message_chunk', { content: { type: 'text', text: 'streamed commentary' } }),
      f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'final fixture-secret-value result',
        elapsed_ms: 2333, usage: { inputTokens: 100, outputTokens: 50, cachedReadTokens: 20, reasoningTokens: 10,
          costUsdTicks: 12345, usageIsIncomplete: true, modelUsage: { 'fixture-model': { inputTokens: 100, costUsdTicks: 12345 } } } }));
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    if (result.status !== 'ready') return;
    const root = result.outputs.at(-1)!.submission;
    assert.equal(root.operation, 'patch');
    assert.equal(JSON.stringify(result).includes('fixture-secret-value'), false);
    assert.equal(result.outputs.some(output => output.submission.run.run_type === 'llm'), false);
    const usage = root.metadata.runSpecific!.grok_prompt_usage as Record<string, unknown>;
    assert.equal(usage.inputTokens, 100);
    assert.equal(usage.costUsdTicks, undefined);
    assert.equal((usage.modelUsage as Record<string, Record<string, unknown>>)['fixture-model']!.costUsdTicks, undefined);
    assert.equal(root.metadata.runSpecific!.grok_prompt_usage_scope, 'prompt_including_subagents');
    if (root.operation === 'patch') assert.match(JSON.stringify(root.patch.values.inputs), /accepted/);
    const again = await reconstructTurn(f.root, f.job(), redact);
    assert.deepEqual(again, result);
    unlinkSync(f.path);
    assert.deepEqual(await reconstructTurn(f.root, f.job(), redact), result);
    assert.equal(loadState(f.root, 'session-1')!.turns['prompt-1']!.closed, true);
  } finally { f.cleanup(); }
});

test('SessionEnd reconciles cancellation even when no cancellation hook was delivered', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('SessionEnd', { reason: 'shutdown', promptId: undefined });
    f.append(f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'cancelled' }));
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    if (result.status === 'ready') {
      const root = result.outputs.at(-1)!.submission;
      assert.equal(root.operation, 'patch');
      if (root.operation === 'patch') assert.equal(root.patch.values.error, 'cancelled');
    }
  } finally { f.cleanup(); }
});

test('unfinished tool and compaction observations close as unresolved, without claiming actual execution success', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('PreToolUse', { toolName: 'run_terminal_command', toolUseId: 'tool-1', toolInput: { command: 'fixture only' } });
    await f.hook('PreCompact', { source: 'auto' });
    await f.hook('Stop', { reason: 'end_turn' });
    f.append(f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'cancelled' }));
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    if (result.status !== 'ready') return;
    const tool = result.outputs.find(output => output.submission.run.name === 'run_terminal_command')!.submission;
    const compact = result.outputs.find(output => output.submission.run.name === 'APEXAI compaction')!.submission;
    assert.equal(tool.operation, 'patch');
    assert.equal(compact.operation, 'patch');
    if (tool.operation === 'patch') {
      assert.equal(tool.patch.values.error, 'Turn ended before a terminal tool result was recorded');
      assert.equal(tool.metadata.runSpecific!.grok_completion_source, 'turn_ended_without_tool_result');
    }
    if (compact.operation === 'patch') assert.equal(compact.patch.values.error, 'Turn ended without a PostCompact observation');
    assert.deepEqual(await reconstructTurn(f.root, f.job(), redact), result);
  } finally { f.cleanup(); }
});

test('detached reconstruction waits for the final transcript flush without closing a Stop gate early', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('Stop', { reason: 'end_turn' });
    const waiting = reconstruct(f.root, f.job(), redact, 500);
    const timer = setTimeout(() => f.append(f.record('turn_completed', {
      prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'durably flushed result' })), 25);
    try {
      const result = await waiting;
      assert.equal(result.status, 'ready');
      if (result.status === 'ready') validateOutputs(result.outputs, f.job(), Date.now());
      assert.equal(loadState(f.root, 'session-1')!.turns['prompt-1']!.closed, true);
    } finally { clearTimeout(timer); }
  } finally { f.cleanup(); }
});

test('cached completion repairs closure after a crash between cache and state publication', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('PreCompact', { source: 'auto' });
    await f.hook('Stop', { reason: 'end_turn' });
    const before = loadState(f.root, 'session-1')!;
    f.append(f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'done' }));
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    atomicJson(statePath(f.root, 'session-1'), before);
    assert.equal(loadState(f.root, 'session-1')!.turns['prompt-1']!.closed, undefined);
    assert.ok(loadState(f.root, 'session-1')!.compaction);
    assert.deepEqual(await reconstructTurn(f.root, f.job(), redact), result);
    assert.equal(loadState(f.root, 'session-1')!.turns['prompt-1']!.closed, true);
    assert.equal(loadState(f.root, 'session-1')!.compaction, undefined);
  } finally { f.cleanup(); }
});

test('durable tool result can recover a missing PostToolUse hook', async () => {
  const f = fixture();
  try {
    await f.hook('UserPromptSubmit', { prompt: 'fixture prompt' });
    await f.hook('PreToolUse', { toolName: 'read_file', toolUseId: 'tool-1', toolInput: { path: '/fixture' } });
    await f.hook('Stop', { reason: 'end_turn' });
    f.append(f.record('tool_call_update', { toolCallId: 'tool-1', status: 'completed', rawOutput: { output: Array.from(Buffer.from('safe fixture output')) } }),
      f.record('turn_completed', { prompt_id: 'prompt-1', stop_reason: 'end_turn', agent_result: 'done' }));
    const result = await reconstructTurn(f.root, f.job(), redact);
    assert.equal(result.status, 'ready');
    if (result.status !== 'ready') return;
    const tool = result.outputs.find(output => output.submission.run.name === 'read_file')!.submission;
    if (tool.operation === 'patch') {
      assert.equal(tool.patch.values.error, undefined);
      assert.match(JSON.stringify(tool.patch.values.outputs), /safe fixture output/);
    }
  } finally { f.cleanup(); }
});
