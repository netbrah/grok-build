import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { CodingAgentMetadataOptions } from '../vendor/plugins-base/src/metadata/models.js';
import { createRunIdentity } from '../vendor/plugins-base/src/tracing/lifecycle/identity.js';
import type { TranscriptRecord } from '../src/transcript-reader.js';
import { reconstructResponseRuns, responseUsageMetadata } from '../src/response-runs.js';

const START = '2026-11-09T20:00:00.000Z';
const END = '2026-11-09T20:00:05.000Z';
const FIRST = 'session-1-42';
const SECOND = 'session-1-45';
const USAGE = { input_tokens: 10, output_tokens: 25, cache_read_input_tokens: 70,
  cache_creation_input_tokens: 20, reasoning_tokens: 5 };
const root = { ...createRunIdentity({ id: '01a1c453-507b-7961-af88-9fad4a993fb5', start_time: START }),
  name: 'APEXAI', run_type: 'chain', inputs: {} };
const metadata: CodingAgentMetadataOptions = { integration: 'grok', integrationVersion: 'fixture', threadId: 'thread-1',
  turnId: 'prompt-1', turnNumber: 2, agentType: 'root', runType: 'root', modelName: 'last-model-not-a-call',
  base: { session_id: 'session-1', langsmith_agent_id: 'apexai', langsmith_agent_environment: 'scs' },
  providerMetadata: { ls_provider: 'root-provider-not-observed-for-this-call' },
  usageMetadata: { input_tokens: 9999, total_cost: 100 }, runSpecific: { grok_prompt_usage: { inputTokens: 9999 } } };

function record(sessionUpdate: string, update: Record<string, unknown> = {}, offset = 2000, eventId = FIRST): TranscriptRecord {
  return { timestamp: Date.parse(START) / 1000 + offset / 1000,
    method: sessionUpdate.endsWith('_chunk') ? 'session/update' : '_x.ai/session/update',
    params: { sessionId: 'session-1', _meta: { promptId: 'prompt-1', eventId,
      agentTimestampMs: Date.parse(START) + offset }, update: { sessionUpdate, ...update } } };
}
const completed = (extra: Record<string, unknown> = {}, offset = 2000, eventId = FIRST) =>
  record('response_completed', { model: 'actual-model-1', elapsed_ms: 1000, usage: USAGE, ...extra }, offset, eventId);
const chunk = (text: string, offset = 1500) => record('agent_message_chunk', { content: { type: 'text', text } },
  offset, offset < 2000 ? 'session-1-41' : 'session-1-44');
const reconstruct = (records: TranscriptRecord[], truncated = false, options: Partial<typeof metadata> = {}) =>
  reconstructResponseRuns(records, root, { ...metadata, ...options }, 'session-1', 'prompt-1', END, truncated);


test('per-response usage restores cached input, includes reasoning once and converts only actual positive USD ticks', () => {
  const value = responseUsageMetadata(USAGE, 2_000_000)!;
  assert.equal(value.input_tokens, 100);
  assert.equal(value.output_tokens, 25);
  assert.equal(value.total_tokens, 125);
  assert.deepEqual(value.input_token_details, { cache_read: 70, cache_creation: 20 });
  assert.deepEqual(value.output_token_details, { reasoning: 5 });
  assert.equal(value.total_cost, 0.0002);
  assert.equal(value.input_cost, null);
  assert.equal(value.output_cost, null);
});

test('unknown, zero, negative, fractional and unsafe costs remain null rather than free or model-priced', () => {
  for (const cost of [undefined, null, 0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, '1234']) {
    const value = responseUsageMetadata(USAGE, cost)!;
    assert.equal(value.total_cost, null);
    assert.equal(value.input_cost, null);
    assert.equal(value.output_cost, null);
  }
});

test('missing or malformed response usage cannot create a measured token vector', () => {
  for (const usage of [undefined, null, [], {}, { ...USAGE, input_tokens: -1 },
    { ...USAGE, output_tokens: 1.5 }, { ...USAGE, reasoning_tokens: 26 },
    { ...USAGE, cache_read_input_tokens: Number.MAX_SAFE_INTEGER },
    { ...USAGE, cache_creation_input_tokens: Number.NaN }]) {
    assert.equal(responseUsageMetadata(usage, 2_000_000), undefined);
  }
});

test('only an observed native response creates an LLM child with its own usage and real source event identity', () => {
  const result = reconstruct([chunk('observed response'), completed({ cost_usd_ticks: 2_000_000, message_id: 'actual-provider-message' })]);
  assert.equal(result.posts.length, 1);
  const post = result.posts[0]!;
  assert.equal(post.operation, 'post');
  assert.equal(post.run.run_type, 'llm');
  assert.equal(post.run.name, 'actual-model-1');
  assert.equal(post.run.parent_run_id, root.id);
  assert.equal(post.run.trace_id, root.trace_id);
  assert.equal(post.run.start_time, '2026-11-09T20:00:01.000Z');
  assert.equal(post.run.end_time, '2026-11-09T20:00:02.000Z');
  assert.deepEqual(post.run.inputs, { grok_model_request_recorded: false });
  assert.deepEqual(post.run.outputs, { messages: [{ role: 'assistant', content: 'observed response' }] });
  assert.equal(post.metadata.modelName, 'actual-model-1');
  assert.equal(post.metadata.usageMetadata!.input_tokens, 100);
  assert.equal(post.metadata.usageMetadata!.total_cost, 0.0002);
  assert.equal(post.metadata.runSpecific!.grok_native_response_event_id, FIRST);
  assert.equal(post.metadata.runSpecific!.grok_provider_message_id, 'actual-provider-message');
  assert.equal(post.metadata.runSpecific!.grok_model_request_available, false);
  assert.equal(post.metadata.runSpecific!.grok_prompt_usage, undefined);
  assert.equal(post.metadata.providerMetadata, undefined);
  assert.equal(metadata.usageMetadata!.input_tokens, 9999);
});

test('legacy boundaries, wrong methods, missing model, missing timing and missing actual event identity never invent calls', () => {
  const invalid = [completed({ model: undefined }), completed({ model: 'unknown' }),
    completed({ elapsed_ms: undefined }), completed({ elapsed_ms: -1 }), completed({ elapsed_ms: 2500 }),
    { ...completed(), method: 'session/update' },
    { ...completed(), params: { ...completed().params, _meta: { promptId: 'prompt-1', agentTimestampMs: Date.parse(START) + 2000 } } },
    { ...completed(), params: { ...completed().params, _meta: { promptId: 'prompt-1', eventId: 'not-an-actual-native-uuid', agentTimestampMs: Date.parse(START) + 2000 } } },
    { ...completed(), params: { ...completed().params, _meta: { promptId: 'prompt-1', eventId: FIRST } } }];
  for (const value of invalid) assert.equal(reconstruct([chunk('cannot invent a model call'), value]).posts.length, 0);
  assert.equal(reconstruct([chunk('a message alone is not a call')]).posts.length, 0);
});

test('session and prompt ownership are exact; foreign and post-completion observations are excluded', () => {
  const foreignSession = completed();
  foreignSession.params.sessionId = 'other-session';
  const foreignPrompt = completed();
  foreignPrompt.params._meta!.promptId = 'other-prompt';
  const missingPrompt = completed();
  delete missingPrompt.params._meta!.promptId;
  for (const value of [foreignSession, foreignPrompt, missingPrompt, completed({}, 6000)]) {
    assert.equal(reconstruct([value]).posts.length, 0);
  }
});

test('repeated native event identity is idempotent and conflicting usage does not become a cost claim', () => {
  const value = completed({ cost_usd_ticks: 2_000_000 });
  const once = reconstruct([chunk('observed'), value]);
  const duplicate = reconstruct([chunk('observed'), value, structuredClone(value)]);
  assert.deepEqual(duplicate.posts, once.posts);
  assert.equal(duplicate.duplicates, 1);
  const conflict = reconstruct([value, completed({ usage: { ...USAGE, output_tokens: 26 } })]);
  assert.equal(conflict.posts.length, 0);
  assert.equal(conflict.conflicts, 1);
});

test('multiple models receive separate non-inclusive usage and preserve truthful chunk boundaries', () => {
  const result = reconstruct([chunk('first response'), completed(),
    record('tool_call_update', { toolCallId: 'actual-tool', status: 'completed' }, 2500),
    chunk('second response', 3500), completed({ model: 'actual-model-2', cost_usd_ticks: 0 }, 4000, SECOND)]);
  assert.equal(result.posts.length, 2);
  assert.notEqual(result.posts[0]!.run.id, result.posts[1]!.run.id);
  assert.equal(result.posts[1]!.metadata.modelName, 'actual-model-2');
  assert.deepEqual(result.posts[0]!.run.outputs, { messages: [{ role: 'assistant', content: 'first response' }] });
  assert.deepEqual(result.posts[1]!.run.outputs, { messages: [{ role: 'assistant', content: 'second response' }] });
  assert.equal(result.posts[0]!.metadata.usageMetadata!.total_cost, null);
  assert.equal(result.posts[1]!.metadata.usageMetadata!.total_cost, null);
});

test('a real response without usage remains an observed call with explicit missingness and no fabricated token zero', () => {
  const post = reconstruct([completed({ usage: undefined, cost_usd_ticks: 2_000_000 })]).posts[0]!;
  assert.equal(post.run.run_type, 'llm');
  assert.equal(post.metadata.usageMetadata, undefined);
  assert.equal(post.metadata.runSpecific!.grok_response_usage_status, 'missing-or-invalid');
  assert.equal(post.metadata.runSpecific!.grok_response_cost_status, 'unreported');
});

test('a truncated transcript tail qualifies first-response output and never substitutes the final prompt answer', () => {
  const result = reconstruct([chunk('observed tail only'), completed(), chunk('second whole response', 3500), completed({}, 4000, SECOND)], true);
  assert.equal(result.posts[0]!.metadata.runSpecific!.grok_response_output_partial, true);
  assert.equal(result.posts[1]!.metadata.runSpecific!.grok_response_output_partial, false);
  assert.deepEqual(result.posts[0]!.run.outputs, { messages: [{ role: 'assistant', content: 'observed tail only' }] });
});

test('subagent calls keep the child session and parent prompt lineage, not inclusive parent usage', () => {
  const post = reconstruct([completed()], false, { agentType: 'subagent', subagentId: 'session-1',
    base: { ...metadata.base, parent_session_id: 'parent-session', parent_prompt_id: 'parent-prompt' } }).posts[0]!;
  assert.equal(post.metadata.agentType, 'subagent');
  assert.equal(post.metadata.subagentId, 'session-1');
  assert.equal(post.metadata.base!.session_id, 'session-1');
  assert.equal(post.metadata.base!.parent_prompt_id, 'parent-prompt');
  assert.equal(post.metadata.usageMetadata!.input_tokens, 100);
});

test('native event counters accept zero and full u64 values, rejecting foreign, UUID and noncanonical identities', () => {
  for (const id of ['session-1-0', 'session-1-9007199254740992', 'session-1-18446744073709551615']) {
    const post = reconstruct([completed({}, 2000, id)]).posts[0]!;
    assert.equal(post.metadata.runSpecific!.grok_native_response_event_id, id);
    assert.equal(post.metadata.runSpecific!.grok_response_timing_reconstructed, true);
    assert.equal(post.metadata.runSpecific!.grok_response_anchor_timestamp_ms, Date.parse(START) + 2000);
  }
  for (const id of ['other-session-42', '01a1c453-507b-7961-af88-9fad4a993fb6', 'session-1-01',
    'session-1--1', 'session-1-1.5', 'session-1-18446744073709551616', 'session-1-999999999999999999999']) {
    assert.equal(reconstruct([completed({}, 2000, id)]).posts.length, 0, id);
  }
});

test('replayed chunks and late duplicate boundaries cannot pollute the next response or discard its genuine output', () => {
  const firstChunk = chunk('first observed response');
  const firstEnd = completed();
  const secondChunk = chunk('second observed response', 3500);
  const secondEnd = completed({}, 4000, SECOND);
  for (const records of [[firstChunk, firstEnd, structuredClone(firstChunk), structuredClone(firstEnd), secondChunk, secondEnd],
    [firstChunk, firstEnd, secondChunk, structuredClone(firstChunk), structuredClone(firstEnd), secondEnd]]) {
    const result = reconstruct(records);
    assert.equal(result.posts.length, 2);
    assert.deepEqual(result.posts[1]!.run.outputs, { messages: [{ role: 'assistant', content: 'second observed response' }] });
    assert.equal(result.duplicates, 1);
    assert.equal(result.chunkDuplicates, 1);
  }
});

test('conflicting native chunk identity is omitted and qualifies only the affected response output', () => {
  const firstChunk = chunk('untrusted conflict');
  const conflict = structuredClone(firstChunk);
  conflict.params.update.content = { type: 'text', text: 'different conflict' };
  const result = reconstruct([firstChunk, completed(), conflict, chunk('second intact response', 3500), completed({}, 4000, SECOND)]);
  assert.equal(result.chunkConflicts, 1);
  assert.deepEqual(result.posts[0]!.run.outputs, {});
  assert.equal(result.posts[0]!.metadata.runSpecific!.grok_response_output_partial, true);
  assert.deepEqual(result.posts[1]!.run.outputs, { messages: [{ role: 'assistant', content: 'second intact response' }] });
  assert.equal(result.posts[1]!.metadata.runSpecific!.grok_response_output_partial, false);
});
