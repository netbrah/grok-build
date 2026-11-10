import { existsSync, lstatSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';
import { join } from 'node:path';
import type { ReconstructionJob, ReconstructionOutput, ReconstructionResult } from '../vendor/plugins-base/src/tracing/reconstruction/models.js';
import { decodeToolOutput } from './adapter.js';
import { transcriptPath, privateDirectory, readPrivateJson } from './security.js';
import { atomicJson, hash, loadState, withState, subagentSpawnsFor, publishSubagentLineage } from './state.js';
import { readTranscriptTail, recordTime } from './transcript-reader.js';
import type { HookPayload } from './types.js';
import { reconstructResponseRuns } from './response-runs.js';

export { readTranscriptTail, recordTime } from './transcript-reader.js';
function chunkText(update: Record<string, unknown>): string | undefined {
  const content = update.content as { type?: string; text?: string } | undefined;
  return content?.type === 'text' && typeof content.text === 'string' ? content.text : undefined;
}
function scrubUsage(usage: unknown): unknown {
  if (!usage || typeof usage !== 'object' || Array.isArray(usage)) return undefined;
  const result = structuredClone(usage) as Record<string, unknown>;
  const incomplete = result.usageIsIncomplete === true;
  const scrub = (value: Record<string, unknown>) => {
    if (incomplete || value.costIsPartial === true) delete value.costUsdTicks;
  };
  scrub(result);
  for (const row of Object.values((result.modelUsage ?? {}) as Record<string, Record<string, unknown>>)) scrub(row);
  return result;
}

async function reconstructSubagentStart(root: string, job: ReconstructionJob, redact: <T>(value: T) => T,
  waitMs: number): Promise<ReconstructionResult> {
  const snapshot = job.sourceSnapshots?.[0]?.submission;
  const deferred = { status: 'deferred' as const, reason: 'missing-thread-identity' as const };
  if (snapshot?.operation !== 'post') return deferred;
  const fields = snapshot.metadata.runSpecific ?? {};
  if (typeof fields.grok_subagent_id !== 'string' || !/^[A-Za-z0-9_.:-]{1,200}$/.test(fields.grok_subagent_id)
      || typeof fields.grok_subagent_hook_timestamp !== 'string'
      || !Number.isFinite(Date.parse(fields.grok_subagent_hook_timestamp))) return deferred;
  const state = loadState(root, job.sessionId);
  const path = state?.transcriptPath && transcriptPath(state.transcriptPath, job.sessionId);
  if (!state || !path || job.sourceRefs[0] !== hash(path)) return deferred;
  const payload: HookPayload = { hook_event_name: 'SubagentStart', session_id: job.sessionId,
    subagentId: fields.grok_subagent_id, timestamp: fields.grok_subagent_hook_timestamp, transcript_path: path };
  let spawns = await subagentSpawnsFor(state, payload);
  const current = () => spawns.findLast(spawn => typeof fields.grok_subagent_attempt_id === 'string'
    ? spawn.attemptId === fields.grok_subagent_attempt_id
    : typeof fields.grok_subagent_previous_attempt_id === 'string'
      ? Boolean(spawn.attemptId && spawn.attemptId !== fields.grok_subagent_previous_attempt_id)
      : typeof fields.grok_subagent_previous_spawn_timestamp === 'string'
        ? Date.parse(spawn.timestamp) > Date.parse(fields.grok_subagent_previous_spawn_timestamp)
        : true);
  let spawned = current();
  const deadline = Date.now() + Math.min(Math.max(waitMs, 0), 3000);
  while (!spawned && Date.now() < deadline) {
    await delay(Math.min(25, deadline - Date.now()));
    spawns = await subagentSpawnsFor(state, payload);
    spawned = current();
  }
  if (!spawned || !state.turns[spawned.parentPromptId]) return deferred;
  const startedAt = fields.grok_subagent_started_at;
  if (typeof fields.grok_subagent_attempt_id === 'string' && typeof startedAt === 'string'
      && Number.isFinite(Date.parse(startedAt)) && Date.parse(startedAt) <= Date.parse(spawned.timestamp)) {
    spawns = spawns.map(spawn => spawn.attemptId === spawned!.attemptId ? { ...spawn, timestamp: startedAt } : spawn);
  }
  await publishSubagentLineage(root, state, payload, redact, spawns);
  return { status: 'ready', outputs: [] };
}

export async function reconstructTurn(root: string, job: ReconstructionJob, redact: <T>(value: T) => T,
  waitForCompletionMs = 0): Promise<ReconstructionResult> {
  if (job.eventId.startsWith('lineage:')) return reconstructSubagentStart(root, job, redact, waitForCompletionMs);
  const cache = join(root, 'finalizations', hash(`${job.sessionId}:${job.turnId}:${job.eventId}`) + '.json');
  if (existsSync(cache)) {
    const saved = readPrivateJson(cache, 64 * 1024 * 1024) as ReconstructionResult;
    if (saved.status !== 'ready' || !Array.isArray(saved.outputs)) throw new Error('invalid-finalization');
    if (loadState(root, job.sessionId)?.turns[job.turnId]) {
      await withState(root, { hook_event_name: 'Stop', session_id: job.sessionId,
        promptId: job.turnId, timestamp: new Date().toISOString() }, async state => {
        if (state.turns[job.turnId]) state.turns[job.turnId]!.closed = true;
        if (state.compaction?.turnId === job.turnId) delete state.compaction;
      }, redact);
    }
    return saved;
  }
  const source = loadState(root, job.sessionId)?.transcriptPath;
  const path = source && job.sourceRefs[0] === hash(source) ? transcriptPath(source, job.sessionId) : undefined;
  const snapshot = job.sourceSnapshots?.[0]?.submission;
  if (!path || snapshot?.operation !== 'post') return { status: 'deferred', reason: 'missing-thread-identity' };
  let { records, truncated } = readTranscriptTail(path);
  let owned = records.filter(record => record.params.sessionId === job.sessionId);
  const completion = () => owned.find(record => record.params.update.sessionUpdate === 'turn_completed'
    && record.params.update.prompt_id === job.turnId);
  let terminal = completion();
  let previous = lstatSync(path);
  const deadline = Date.now() + Math.min(Math.max(waitForCompletionMs, 0), 3000);
  while (!terminal && Date.now() < deadline) {
    await delay(Math.min(100, deadline - Date.now()));
    const current = lstatSync(path);
    if (current.size === previous.size && current.mtimeMs === previous.mtimeMs) continue;
    previous = current;
    ({ records, truncated } = readTranscriptTail(path));
    owned = records.filter(record => record.params.sessionId === job.sessionId);
    terminal = completion();
  }
  if (!terminal) return { status: 'deferred', reason: 'missing-thread-identity' };
  const completed = terminal.params.update;
  const timestamp = recordTime(terminal);
  const payload: HookPayload = { hook_event_name: 'Stop', session_id: job.sessionId,
    promptId: job.turnId, timestamp, transcript_path: path };
  return withState(root, payload, async state => {
    const turn = state.turns[job.turnId];
    const rootRun = turn?.run ?? snapshot.run;
    const children = turn?.children ?? [...job.turnEvidence.childRunIds];
    const promptRecords = owned.filter(record => record.params._meta?.promptId === job.turnId
      && Date.parse(recordTime(record)) <= Date.parse(timestamp));
    const responses = reconstructResponseRuns(promptRecords, rootRun, turn?.metadata ?? snapshot.metadata,
      job.sessionId, job.turnId, timestamp, truncated);
    for (const post of responses.posts) if (!children.includes(post.run.id)) children.push(post.run.id);
    const turnEvidence = { rootRunId: rootRun.id, childRunIds: [...children], closureState: 'authoritative' as const };
    const outputs: ReconstructionOutput[] = responses.posts.map(post => ({
      eventId: `run:${post.run.id}:post`, turnEvidence,
      dependencies: [{ integration: 'grok', sessionId: job.sessionId, turnId: job.turnId, eventId: `run:${rootRun.id}:post` }],
      submission: { ...post, privacyMode: job.privacyMode },
    }));
    const prompt = promptRecords.filter(record => record.params.update.sessionUpdate === 'user_message_chunk')
      .map(record => chunkText(record.params.update) ?? '').join('');
    const assistant = promptRecords.filter(record => record.params.update.sessionUpdate === 'agent_message_chunk')
      .map(record => chunkText(record.params.update) ?? '').join('');
    const final = typeof completed.agent_result === 'string' ? completed.agent_result : assistant;
    const reason = String(completed.stop_reason ?? 'unknown');
    const error = completed.error_kind || /cancel|interrupt|error|fail|max_tokens/i.test(reason)
      ? String(completed.error_kind ?? reason) : undefined;
    const metadata = structuredClone(turn?.metadata ?? snapshot.metadata);
    const usage = scrubUsage(completed.usage);
    delete metadata.usageMetadata;
    metadata.runSpecific = { ...metadata.runSpecific,
      grok_completion_source: 'durable_turn_completed', grok_stop_reason: reason,
      grok_transcript_tail_truncated: truncated,
      grok_observed_response_count: responses.observed, grok_llm_run_count: responses.posts.length,
      grok_response_omitted_count: responses.omitted, grok_response_duplicate_count: responses.duplicates,
      grok_response_conflict_count: responses.conflicts,
      grok_response_chunk_duplicate_count: responses.chunkDuplicates, grok_response_chunk_conflict_count: responses.chunkConflicts,
      ...(usage ? { grok_prompt_usage: usage, grok_prompt_usage_scope: 'prompt_including_subagents' } : {}),
      ...(typeof completed.elapsed_ms === 'number' ? { grok_elapsed_ms: completed.elapsed_ms } : {}) };

    if (turn) for (const [useId, span] of Object.entries(turn.tools)) {
      const result = promptRecords.findLast(record => record.params.update.sessionUpdate === 'tool_call_update'
        && record.params.update.toolCallId === useId
        && ['completed', 'failed'].includes(String(record.params.update.status)));
      if (!result && span.closed) continue;
      const status = result ? String(result.params.update.status) : 'unresolved';
      const toolError = status === 'failed' ? 'Tool result recorded as failed'
        : status === 'unresolved' ? 'Turn ended before a terminal tool result was recorded' : undefined;
      const rawOutput = result?.params.update.rawOutput ?? result?.params.update.content;
      const values = {
        outputs: rawOutput === undefined ? { status } : { result: decodeToolOutput(rawOutput) },
        end_time: result ? recordTime(result) : timestamp,
        ...(toolError ? { error: toolError } : {}),
      };
      outputs.push({ eventId: `run:${span.run.id}:durable-complete`, turnEvidence,
        dependencies: [{ integration: 'grok', sessionId: job.sessionId, turnId: job.turnId, eventId: `run:${span.run.id}:post` }],
        submission: { operation: 'patch', integration: 'grok', privacyMode: job.privacyMode,
          run: span.run, metadata: { ...span.metadata, runSpecific: { ...span.metadata.runSpecific,
            grok_completion_source: result ? 'durable_tool_result' : 'turn_ended_without_tool_result' } },
          privacyContext: { status: toolError ? 'error' : 'completed' },
          patch: { fields: ['outputs', 'end_time', ...(toolError ? ['error' as const] : [])], values: redact(values) } } });
    }
    if (state.compaction?.turnId === job.turnId) {
      const span = state.compaction.span;
      outputs.push({ eventId: `run:${span.run.id}:unresolved-compaction`, turnEvidence,
        submission: { operation: 'patch', integration: 'grok', privacyMode: job.privacyMode, run: span.run, metadata: span.metadata,
          privacyContext: { status: 'error' }, patch: { fields: ['outputs', 'end_time', 'error'],
            values: { outputs: { status: 'unresolved' }, end_time: timestamp,
              error: 'Turn ended without a PostCompact observation' } } } });
      delete state.compaction;
    }
    const values = {
      outputs: final ? { messages: [{ role: 'assistant', content: final }], stop_reason: reason } : { stop_reason: reason },
      end_time: timestamp, ...(error ? { error } : {}),
      ...(prompt ? { inputs: { messages: [{ role: 'user', content: prompt }] } } : {}),
    };
    outputs.push({ eventId: `run:${rootRun.id}:durable-complete`, turnEvidence,
      dependencies: [{ integration: 'grok', sessionId: job.sessionId, turnId: job.turnId, eventId: `run:${rootRun.id}:post` }],
      submission: { operation: 'patch', integration: 'grok', privacyMode: job.privacyMode, run: rootRun,
        metadata: redact(metadata), privacyContext: { status: error ? 'error' : 'completed' },
        patch: { fields: ['outputs', 'end_time', ...(error ? ['error' as const] : []), ...(prompt ? ['inputs' as const] : [])], values: redact(values) } } });
    const result: ReconstructionResult = { status: 'ready',
      outputs: redact(outputs.map(output => ({ ...output, sourceRef: job.sourceRefs[0]! }))) };
    privateDirectory(join(root, 'finalizations'));
    atomicJson(cache, result);
    if (turn) turn.closed = true;
    return result;
  }, redact);
}
