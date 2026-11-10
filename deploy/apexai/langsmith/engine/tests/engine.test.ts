import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createServer } from 'node:http';
import { appendFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { openPluginSession } from '../vendor/plugins-base/src/plugin/session.js';
import { createLifecycleBridge } from '../vendor/plugins-base/src/tracing/lifecycle/bridge.js';
import { createRunIdentity } from '../vendor/plugins-base/src/tracing/lifecycle/identity.js';
import { GrokAdapter, normalizeHook } from '../src/adapter.js';
import { makeRedactor } from '../src/security.js';
import { stableId, loadState } from '../src/state.js';
import { durableCaptureSession } from '../src/session.js';
import { reconstructTurn } from '../src/transcript.js';
import type { LifecycleCaptureInput } from '../vendor/plugins-base/src/tracing/lifecycle/models.js';

async function api(failures = 0, requirePatchEndTime = false) {
  const requests: Array<{ path: string; headers: Record<string, unknown>; body: Record<string, unknown>; status: number }> = [];
  let attempts = 0;
  const server = createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(Buffer.from(chunk));
    const body = Buffer.concat(chunks).toString('utf8');
    if (req.url === '/info') {
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify({ version: 'fixture', batch_ingest_config: { use_multipart_endpoint: false } }));
      return;
    }
    const payload = body ? JSON.parse(body) as Record<string, unknown> : {};
    const invalidPatch = requirePatchEndTime && (payload.patch as Record<string, unknown>[] ?? [])
      .some(patch => patch.end_time === undefined);
    const status = invalidPatch ? 422 : ++attempts <= failures ? 503 : 200;
    requests.push({ path: req.url!, headers: req.headers, body: payload, status });
    res.setHeader('content-type', 'application/json');
    res.statusCode = status;
    res.end(status === 422 ? '{"detail":"batch schema error patch.0: end_time is required"}'
      : status === 503 ? '{"error":"fixture temporary failure"}' : '{"message":"ok"}');
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  const address = server.address() as { port: number };
  return { url: `http://127.0.0.1:${address.port}`, requests,
    allowDelivery() { failures = 0; },
    async close() { server.closeAllConnections(); await new Promise<void>(resolve => server.close(() => resolve())); } };
}
function rootCapture(id: string): LifecycleCaptureInput {
  return { turnId: 'prompt-1', eventId: `run:${id}:post`,
    turnEvidence: { rootRunId: id, childRunIds: [], closureState: 'authoritative' },
    submission: { operation: 'post', integration: 'grok', privacyMode: 'full',
      run: { ...createRunIdentity({ id, start_time: '2026-11-09T20:00:00.000Z' }), name: 'APEXAI', run_type: 'chain',
        end_time: '2026-11-09T20:00:01.000Z', inputs: { prompt: 'fixture prompt' }, outputs: { result: 'done' } },
      metadata: { integration: 'grok', integrationVersion: '0.1.0', threadId: 'session-1', turnId: 'prompt-1',
        agentType: 'root', runType: 'root' } } };
}
function files(root: string): string[] {
  return readdirSync(root, { withFileTypes: true }).flatMap(entry => entry.isDirectory()
    ? files(join(root, entry.name)) : [join(root, entry.name)]);
}

test('shared engine posts readable roots, tools and observed responses to the sole configured sink and settles durable completion', async () => {
  const sink = await api();
  const root = mkdtempSync(join(tmpdir(), 'grok-delivery-test-'));
  const oldHome = process.env.GROK_HOME;
  process.env.GROK_HOME = join(root, 'home');
  try {
    const directory = join(process.env.GROK_HOME, 'sessions', 'encoded', 'session-1');
    mkdirSync(directory, { recursive: true, mode: 0o700 });
    const transcript = join(directory, 'updates.jsonl');
    writeFileSync(transcript, '', { mode: 0o600 });
    writeFileSync(join(directory, 'summary.json'), '{"info":{"id":"session-1"},"current_model_id":"fixture-model"}', { mode: 0o600 });
    const storage = join(root, 'storage');
    mkdirSync(storage, { mode: 0o700 });
    const writer = { destinations: [{ apiKey: 'fixture-api-key', apiUrl: sink.url, projectName: 'ApeXAI' }], replicas: [], redact: true, projectLocked: true };
    const redact = makeRedactor({ LANGSMITH_API_KEY: 'fixture-content-secret' });
    const plugin = openPluginSession({ storageRoot: storage, integration: 'grok', sessionId: 'session-1', writer,
      currentWriter: () => writer, scheduleWake: async () => 2_147_483_647, startupWaitMs: 1,
      reconstruct: job => reconstructTurn(storage, job, redact) });
    const adapter = new GrokAdapter(storage, durableCaptureSession(plugin), redact);
    const start = new Date(Date.now() - 2000).toISOString();
    const toolEnd = new Date(Date.parse(start) + 100).toISOString();
    const end = new Date(Date.parse(start) + 1000).toISOString();
    const hook = async (event: string, extra: Record<string, unknown> = {}) => adapter.handle(normalizeHook({
      hookEventName: event, sessionId: 'session-1', promptId: 'prompt-1', cwd: '/fixture', transcriptPath: transcript,
      timestamp: start, ...extra }, redact)!);
    await hook('UserPromptSubmit', { prompt: 'readable fixture prompt with fixture-content-secret' });
    await hook('PreToolUse', { toolName: 'read_file', toolUseId: 'tool-1', toolInput: { path: '/fixture' } });
    await hook('PostToolUse', { toolName: 'read_file', toolUseId: 'tool-1', toolInput: { path: '/fixture' },
      toolResult: { output: Array.from(Buffer.from('readable output fixture-content-secret')) }, durationMs: 100,
      timestamp: toolEnd });
    await hook('Stop', { reason: 'end_turn', lastAssistantMessage: 'readable final answer' });
    const responseEnd = Date.parse(start) + 750;
    appendFileSync(transcript, [
      { timestamp: responseEnd / 1000, method: 'session/update', params: { sessionId: 'session-1',
        update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'observed fixture-content-secret response' } },
        _meta: { promptId: 'prompt-1', eventId: 'session-1-41', agentTimestampMs: responseEnd - 100 } } },
      { timestamp: responseEnd / 1000, method: '_x.ai/session/update', params: { sessionId: 'session-1',
        update: { sessionUpdate: 'response_completed', model: 'fixture-response-model', elapsed_ms: 250,
          usage: { input_tokens: 10, output_tokens: 25, cache_read_input_tokens: 70, cache_creation_input_tokens: 20, reasoning_tokens: 5 },
          cost_usd_ticks: 2_000_000, signature: 'fixture encrypted field', stop_reason: 'end_turn' },
        _meta: { promptId: 'prompt-1', eventId: 'session-1-42', agentTimestampMs: responseEnd } } },
      { timestamp: Date.parse(end) / 1000, method: '_x.ai/session/update',
        params: { sessionId: 'session-1', update: { sessionUpdate: 'turn_completed', prompt_id: 'prompt-1',
          stop_reason: 'end_turn', agent_result: 'readable final answer', usage: { inputTokens: 1000, outputTokens: 500, costUsdTicks: 99999999 } },
          _meta: { agentTimestampMs: Date.parse(end) } } },
    ].map(row => JSON.stringify(row)).join('\n') + '\n');
    const result = await plugin.session.drain();
    assert.equal(result, 'completed');
    assert.ok(sink.requests.length > 0);
    assert.ok(sink.requests.every(request => request.path === '/runs/batch'));
    assert.ok(sink.requests.every(request => request.headers['x-api-key'] === 'fixture-api-key'));
    const runs = sink.requests.flatMap(request => [...(request.body.post as Record<string, unknown>[] ?? []), ...(request.body.patch as Record<string, unknown>[] ?? [])]);
    const rootId = stableId('session-1:turn:prompt-1');
    const roots = runs.filter(run => run.id === rootId);
    assert.ok(roots.some(run => run.end_time));
    const metadata = (roots.at(-1)!.extra as { metadata: Record<string, unknown> }).metadata;
    assert.equal(metadata.ls_integration, 'grok');
    assert.equal(metadata.ls_agent_runtime, 'Grok');
    assert.equal(metadata.ls_agent_purpose, 'coding');
    assert.equal(metadata.thread_id, 'session-1');
    assert.equal(metadata.usage_metadata, undefined, 'inclusive prompt usage must not be indexed twice');
    assert.equal(metadata.grok_prompt_usage_scope, 'prompt_including_subagents');
    const llms = runs.filter(run => run.run_type === 'llm');
    assert.equal(llms.length, 1);
    assert.equal(llms[0]!.name, 'fixture-response-model');
    assert.equal(llms[0]!.parent_run_id, rootId);
    const llmMetadata = (llms[0]!.extra as { metadata: Record<string, unknown> }).metadata;
    const usage = llmMetadata.usage_metadata as Record<string, unknown>;
    assert.equal(usage.input_tokens, 100);
    assert.equal(usage.output_tokens, 25);
    assert.equal(usage.total_tokens, 125);
    assert.equal(usage.total_cost, 0.0002);
    assert.equal(usage.input_cost, null);
    assert.equal(usage.output_cost, null);
    assert.equal(llmMetadata.ls_provider, undefined);
    assert.equal(llmMetadata.grok_native_response_event_id, 'session-1-42');
    assert.equal(llmMetadata.grok_response_timing_reconstructed, true);
    assert.match(JSON.stringify(llms[0]!.outputs), /observed/);
    assert.equal(JSON.stringify(llms).includes('encrypted field'), false);
    assert.ok(runs.some(run => run.name === 'read_file' && run.parent_run_id));
    const toolId = stableId('session-1:turn:prompt-1:tool:tool-1');
    const toolRuns = runs.filter(run => run.id === toolId);
    assert.ok(toolRuns.some(run => run.end_time), 'tool completion must reach the transport');
    assert.match(JSON.stringify(toolRuns), /readable output/);
    assert.equal(JSON.stringify(runs).includes('fixture-content-secret'), false);
    assert.match(JSON.stringify(runs), /readable final answer/);
    assert.equal((await plugin.store.enumerate('grok', 'session-1')).length, 0);
    for (const path of files(storage)) {
      assert.equal(statSync(path).mode & 0o077, 0, path);
      assert.equal(readFileSync(path, 'utf8').includes('fixture-content-secret'), false, path);
    }
  } finally {
    if (oldHome === undefined) delete process.env.GROK_HOME; else process.env.GROK_HOME = oldHome;
    await sink.close(); rmSync(root, { recursive: true, force: true });
  }
});

for (const durableToolResult of [false, true]) test(`streamed tool completion after root acknowledgement, durable result=${durableToolResult}`, async () => {
  const sink = await api(0, true);
  const root = mkdtempSync(join(tmpdir(), 'grok-streamed-delivery-test-'));
  const oldHome = process.env.GROK_HOME;
  process.env.GROK_HOME = join(root, 'home');
  try {
    const directory = join(process.env.GROK_HOME, 'sessions', 'encoded', 'session-1');
    mkdirSync(directory, { recursive: true, mode: 0o700 });
    const transcript = join(directory, 'updates.jsonl');
    writeFileSync(transcript, '', { mode: 0o600 });
    const storage = join(root, 'storage');
    mkdirSync(storage, { mode: 0o700 });
    const writer = { destinations: [{ apiKey: 'fixture-api-key', apiUrl: sink.url, projectName: 'ApeXAI' }],
      replicas: [], redact: true, projectLocked: true };
    const redact = makeRedactor();
    const plugin = openPluginSession({ storageRoot: storage, integration: 'grok', sessionId: 'session-1', writer,
      currentWriter: () => writer, scheduleWake: async () => 2_147_483_647, startupWaitMs: 1,
      reconstruct: job => reconstructTurn(storage, job, redact) });
    const adapter = new GrokAdapter(storage, durableCaptureSession(plugin), redact);
    const start = new Date(Date.now() - 2000).toISOString();
    const nativeStart = start.slice(0, -1) + '123456+00:00';
    const toolEnd = new Date(Date.parse(start) + 100).toISOString();
    const end = new Date(Date.parse(start) + 1000).toISOString();
    const hook = async (event: string, extra: Record<string, unknown> = {}) => adapter.handle(normalizeHook({
      hookEventName: event, sessionId: 'session-1', promptId: 'prompt-1', transcriptPath: transcript,
      timestamp: nativeStart, ...extra }, redact)!);
    await hook('UserPromptSubmit', { prompt: 'streamed prompt' });
    await plugin.session.drain();
    await hook('PreToolUse', { toolName: 'read_file', toolUseId: 'tool-1', toolInput: { path: '/fixture' } });
    await plugin.session.drain();
    const toolId = stableId('session-1:turn:prompt-1:tool:tool-1');
    assert.ok(sink.requests.some(request => (request.body.post as Record<string, unknown>[] ?? [])
      .some(run => run.id === toolId)), 'the tool post must be acknowledged before its completion');
    await hook('PostToolUse', { toolName: 'read_file', toolUseId: 'tool-1', toolResult: { output: 'streamed tool output' },
      timestamp: toolEnd.slice(0, -1) + '987654+00:00' });
    await plugin.session.drain();
    if (durableToolResult) appendFileSync(transcript, JSON.stringify({ timestamp: Date.parse(toolEnd) / 1000,
      method: 'session/update', params: { sessionId: 'session-1', update: { sessionUpdate: 'tool_call_update',
        toolCallId: 'tool-1', status: 'completed', rawOutput: { output: 'streamed tool output' } },
      _meta: { promptId: 'prompt-1', agentTimestampMs: Date.parse(toolEnd) } } }) + '\n');
    appendFileSync(transcript, JSON.stringify({ timestamp: Date.parse(end) / 1000, method: '_x.ai/session/update',
      params: { sessionId: 'session-1', update: { sessionUpdate: 'turn_completed', prompt_id: 'prompt-1',
        stop_reason: 'end_turn', agent_result: 'streamed final answer' }, _meta: { agentTimestampMs: Date.parse(end) } } }) + '\n');
    await hook('Stop', { reason: 'end_turn', lastAssistantMessage: 'provisional gate answer' });
    assert.equal(await plugin.session.drain(), 'completed');
    assert.equal(sink.requests.filter(request => request.status === 422).length, 0, 'every standalone patch must satisfy the private sink schema');
    const runs = sink.requests.filter(request => request.status === 200).flatMap(request =>
      [...(request.body.post as Record<string, unknown>[] ?? []), ...(request.body.patch as Record<string, unknown>[] ?? [])]);
    const tools = runs.filter(run => run.id === toolId);
    assert.ok(tools.some(run => run.end_time), 'the acknowledged tool must receive its completion');
    assert.equal(tools.at(-1)!.end_time, durableToolResult ? toolEnd : toolEnd.slice(0, -1) + '987654+00:00');
    assert.match(JSON.stringify(tools), /streamed tool output/);
    assert.match(JSON.stringify(runs.filter(run => run.id === stableId('session-1:turn:prompt-1'))), /streamed final answer/);
    assert.equal((await plugin.store.enumerate('grok', 'session-1')).length, 0);
  } finally {
    if (oldHome === undefined) delete process.env.GROK_HOME; else process.env.GROK_HOME = oldHome;
    await sink.close(); rmSync(root, { recursive: true, force: true });
  }
});

test('shared worker reconciles a native spawn persisted after the hook and delivers its child after parent settlement', async () => {
  const sink = await api(0, true);
  const root = mkdtempSync(join(tmpdir(), 'grok-child-delivery-test-'));
  const oldHome = process.env.GROK_HOME;
  process.env.GROK_HOME = join(root, 'home');
  try {
    const storage = join(root, 'storage');
    mkdirSync(storage, { mode: 0o700 });
    const writer = { destinations: [{ apiKey: 'fixture-api-key', apiUrl: sink.url, projectName: 'ApeXAI' }],
      replicas: [], redact: true, projectLocked: true };
    const redact = makeRedactor();
    const start = new Date(Date.now() - 2000).toISOString();
    const at = (ms: number) => new Date(Date.parse(start) + ms).toISOString();
    const fixture = (id: string, summary: Record<string, unknown> = {}) => {
      const directory = join(process.env.GROK_HOME!, 'sessions', 'encoded', id);
      mkdirSync(directory, { recursive: true, mode: 0o700 });
      const transcript = join(directory, 'updates.jsonl');
      writeFileSync(transcript, '', { mode: 0o600 });
      writeFileSync(join(directory, 'summary.json'), JSON.stringify({ info: { id }, ...summary }), { mode: 0o600 });
      const plugin = openPluginSession({ storageRoot: storage, integration: 'grok', sessionId: id, writer,
        currentWriter: () => writer, scheduleWake: async () => 2_147_483_647, startupWaitMs: 1,
        reconstruct: job => reconstructTurn(storage, job, redact, 500) });
      const adapter = new GrokAdapter(storage, durableCaptureSession(plugin), redact);
      return { directory, transcript, plugin,
        hook: (event: string, extra: Record<string, unknown> = {}) => adapter.handle(normalizeHook({
          hookEventName: event, sessionId: id, transcriptPath: transcript, timestamp: start, ...extra }, redact)!),
        append: (update: Record<string, unknown>, timestamp: string) => appendFileSync(transcript, JSON.stringify({
          timestamp: Date.parse(timestamp) / 1000, method: '_x.ai/session/update',
          params: { sessionId: id, update, _meta: { agentTimestampMs: Date.parse(timestamp) } } }) + '\n') };
    };
    const parent = fixture('parent');
    const child = fixture('child', { session_kind: 'subagent', current_model_id: 'fixture-child-model' });
    const metaDirectory = join(parent.directory, 'subagents', 'child');
    mkdirSync(metaDirectory, { recursive: true, mode: 0o700 });
    writeFileSync(join(metaDirectory, 'meta.json'), JSON.stringify({ subagent_id: 'child', child_session_id: 'child',
      parent_session_id: 'parent', attempt_id: 'at1.fixture', started_at: at(10) }), { mode: 0o600 });
    await parent.hook('UserPromptSubmit', { promptId: 'parent-p', prompt: 'parent fixture prompt' });
    await parent.plugin.session.drain();
    await parent.hook('SubagentStart', { subagentId: 'child', timestamp: at(100) });
    const childPrompt = child.hook('UserPromptSubmit', { promptId: 'child-p', prompt: 'child fixture prompt', timestamp: at(200) });
    const parentDrain = parent.plugin.session.drain();
    await new Promise(resolve => setTimeout(resolve, 25));
    parent.append({ sessionUpdate: 'subagent_spawned', subagent_id: 'child', child_session_id: 'child',
      parent_session_id: 'parent', parent_prompt_id: 'parent-p', attempt_id: 'at1.fixture' }, at(20));
    await Promise.all([childPrompt, parentDrain]);
    const parentId = stableId('parent:turn:parent-p');
    const childId = stableId('child:turn:child-p');
    const turn = loadState(storage, 'child')!.turns['child-p']!;
    assert.equal(turn.run.parent_run_id, parentId);
    assert.equal(turn.metadata.base?.attempt_id, 'at1.fixture');
    await child.hook('PreToolUse', { promptId: 'child-p', toolName: 'run_terminal_command', toolUseId: 'child-tool',
      toolInput: { command: 'printf fixture' }, timestamp: at(300) });
    await child.hook('PostToolUse', { promptId: 'child-p', toolName: 'run_terminal_command', toolUseId: 'child-tool',
      toolResult: { output: 'readable child output' }, timestamp: at(400) });
    parent.append({ sessionUpdate: 'turn_completed', prompt_id: 'parent-p', stop_reason: 'end_turn',
      agent_result: 'parent final answer' }, at(1000));
    await parent.hook('Stop', { promptId: 'parent-p', timestamp: at(1000) });
    assert.equal(await parent.plugin.session.drain(), 'completed');
    child.append({ sessionUpdate: 'turn_completed', prompt_id: 'child-p', stop_reason: 'end_turn',
      agent_result: 'child final answer' }, at(900));
    await child.hook('SubagentStop', { promptId: 'child-p', timestamp: at(900) });
    assert.equal(await child.plugin.session.drain(), 'completed');
    assert.equal(sink.requests.filter(request => request.status === 422).length, 0);
    const runs = sink.requests.flatMap(request => [...(request.body.post as Record<string, unknown>[] ?? []),
      ...(request.body.patch as Record<string, unknown>[] ?? [])]);
    const posts = runs.filter(run => run.id === childId);
    assert.ok(posts.some(run => run.name === 'APEXAI subagent' && run.parent_run_id === parentId));
    assert.ok(posts.some(run => run.end_time));
    assert.match(JSON.stringify(posts), /child final answer/);
    const metadata = (posts.at(-1)!.extra as { metadata: Record<string, unknown> }).metadata;
    assert.equal(metadata.thread_id, 'parent');
    assert.equal(metadata.attempt_id, 'at1.fixture');
    assert.ok(runs.some(run => run.name === 'run_terminal_command' && run.parent_run_id === childId));
    assert.match(JSON.stringify(runs), /readable child output/);
    assert.equal((await parent.plugin.store.enumerate('grok', 'parent')).length, 0);
    const childEntries = await child.plugin.store.enumerate('grok', 'child');
    assert.ok(childEntries.length > 0, 'the shared engine retains acknowledged nested child receipts for its grace period');
    for (const entry of childEntries) {
      const outcomes = Object.values(entry.record.delivery?.outcomes ?? {});
      assert.equal(outcomes.length, 1, entry.record.eventId);
      assert.equal(outcomes[0]!.outcome, 'delivered', entry.record.eventId);
      assert.deepEqual(entry.record.delivery?.retries, {}, entry.record.eventId);
    }
  } finally {
    if (oldHome === undefined) delete process.env.GROK_HOME; else process.env.GROK_HOME = oldHome;
    await sink.close(); rmSync(root, { recursive: true, force: true });
  }
});

test('delivery survives a temporary sink failure; duplicate and conflicting capture identities are distinguished', async () => {
  const sink = await api(10_000);
  const root = mkdtempSync(join(tmpdir(), 'grok-retry-test-'));
  try {
    const bridge = createLifecycleBridge({ storageRoot: root, integration: 'grok', sessionId: 'session-1',
      writer: { destinations: [{ apiKey: 'fixture-api-key', apiUrl: sink.url, projectName: 'ApeXAI' }], replicas: [], redact: true },
      policy: { retryBaseMs: 1 } });
    const capture = rootCapture(stableId('fixture-retry-root'));
    assert.equal((await bridge.capture(capture)).status, 'published');
    assert.equal((await bridge.capture(capture)).status, 'duplicate');
    const conflicting = structuredClone(capture);
    if (conflicting.submission.operation === 'post') conflicting.submission.run.inputs = { prompt: 'different content' };
    assert.equal((await bridge.capture(conflicting)).status, 'conflict');
    const first = await bridge.drain();
    assert.equal(first.status, 'drained');
    if (first.status !== 'drained') return;
    assert.ok(first.failed > 0);
    assert.ok(first.pending > 0);
    assert.ok(sink.requests.every(request => request.status === 503));
    const failedAttempts = sink.requests.length;
    sink.allowDelivery();
    await new Promise(resolve => setTimeout(resolve, 20));
    const second = await bridge.drain({ now: Date.now() + 10_000 });
    assert.equal(second.status, 'drained');
    if (second.status !== 'drained') return;
    assert.equal(second.failed, 0);
    assert.ok(second.delivered > 0);
    assert.ok(sink.requests.length > failedAttempts);
    assert.ok(sink.requests.slice(failedAttempts).every(request => request.status === 200));
  } finally { await sink.close(); rmSync(root, { recursive: true, force: true }); }
});

test('a saved capture is retained when worker launch fails, and changed credentials stop delivery', async () => {
  const sink = await api();
  const root = mkdtempSync(join(tmpdir(), 'grok-wake-failure-test-'));
  try {
    const writer = { destinations: [{ apiKey: 'fixture-key-old', apiUrl: sink.url, projectName: 'ApeXAI' }], replicas: [], redact: true };
    let current = writer;
    const plugin = openPluginSession({ storageRoot: root, integration: 'grok', sessionId: 'session-1', writer,
      currentWriter: () => current, scheduleWake: () => { throw new Error('fixture launch failure'); },
      reconstruct: async () => ({ status: 'deferred', reason: 'missing-thread-identity' }), startupWaitMs: 1 });
    const capture = rootCapture(stableId('fixture-wake-failure-root'));
    const result = await durableCaptureSession(plugin).capture(capture);
    assert.equal(result.status, 'published');
    assert.equal((await plugin.store.enumerate('grok', 'session-1')).length, 1);
    current = { ...writer, destinations: [{ ...writer.destinations[0]!, apiKey: 'fixture-key-new' }] };
    assert.equal(await plugin.session.drain(), 'scope-mismatch');
    assert.equal(sink.requests.length, 0);
    assert.equal((await plugin.store.enumerate('grok', 'session-1')).length, 1);
  } finally { await sink.close(); rmSync(root, { recursive: true, force: true }); }
});
