import type { CodingAgentMetadataOptions } from '../vendor/plugins-base/src/metadata/models.js';
import { createRunIdentity } from '../vendor/plugins-base/src/tracing/lifecycle/identity.js';
import type { NormalizedRunSnapshot, PreparedRunPostSubmission } from '../vendor/plugins-base/src/tracing/upload/models.js';
import { canonicalJson, stableId } from './state.js';
import type { TranscriptRecord } from './transcript-reader.js';

function ownedEventId(value: unknown, sessionId: string): value is string {
  if (typeof value !== 'string' || !value.startsWith(`${sessionId}-`)) return false;
  const counter = value.slice(sessionId.length + 1);
  return /^(0|[1-9][0-9]{0,19})$/.test(counter)
    && (counter.length < 20 || counter <= '18446744073709551615');
}
const token = (value: unknown): value is number => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
const text = (value: unknown): value is string => typeof value === 'string' && value.length > 0
  && value.length <= 256 && value.trim() === value && !/[\x00-\x1f\x7f]/.test(value);

export function responseUsageMetadata(value: unknown, costTicks: unknown): Record<string, unknown> | undefined {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return undefined;
  const usage = value as Record<string, unknown>;
  const { input_tokens: fresh, output_tokens: output, cache_read_input_tokens: read,
    cache_creation_input_tokens: creation, reasoning_tokens: reasoning } = usage;
  if (!token(fresh) || !token(output) || !token(read) || !token(creation) || !token(reasoning)
      || reasoning > output || !token(fresh + read + creation) || !token(fresh + read + creation + output)) return undefined;
  const reportedCost = token(costTicks) && costTicks > 0 ? costTicks / 10_000_000_000 : null;
  return { input_tokens: fresh + read + creation, output_tokens: output,
    total_tokens: fresh + read + creation + output,
    input_token_details: { cache_read: read, cache_creation: creation }, output_token_details: { reasoning },
    total_cost: reportedCost, input_cost: null, output_cost: null };
}

interface ResponseRuns {
  posts: PreparedRunPostSubmission[];
  observed: number;
  omitted: number;
  duplicates: number;
  conflicts: number;
  chunkDuplicates: number;
  chunkConflicts: number;
}

export function reconstructResponseRuns(records: readonly TranscriptRecord[], root: NormalizedRunSnapshot,
  rootMetadata: CodingAgentMetadataOptions, sessionId: string, promptId: string, turnEnd: string,
  truncated: boolean): ResponseRuns {
  const scoped = (record: TranscriptRecord) => record.params.sessionId === sessionId
    && record.params._meta?.promptId === promptId;
  const boundary = (record: TranscriptRecord) => scoped(record) && record.method === '_x.ai/session/update'
    && record.params.update.sessionUpdate === 'response_completed';
  const chunk = (record: TranscriptRecord) => scoped(record) && record.method === 'session/update'
    && record.params.update.sessionUpdate === 'agent_message_chunk';
  const keyOf = (record: TranscriptRecord) => canonicalJson({ method: record.method,
    ...(chunk(record) ? { content: record.params.update.content } : {
      model: record.params.update.model, elapsed_ms: record.params.update.elapsed_ms,
      usage: record.params.update.usage, cost_usd_ticks: record.params.update.cost_usd_ticks,
      message_id: record.params.update.message_id, stop_reason: record.params.update.stop_reason,
    }), agentTimestampMs: record.params._meta?.agentTimestampMs });
  const observations = new Map<string, string>();
  const responseIds = new Set<string>();
  const chunkIds = new Set<string>();
  const conflicting = new Set<string>();
  for (const record of records) {
    if (!boundary(record) && !chunk(record)) continue;
    const id = record.params._meta?.eventId;
    if (!ownedEventId(id, sessionId)) continue;
    (boundary(record) ? responseIds : chunkIds).add(id);
    const previous = observations.get(id);
    const key = keyOf(record);
    if (previous !== undefined && previous !== key) conflicting.add(id);
    else observations.set(id, key);
  }
  const result: ResponseRuns = { posts: [], observed: 0, omitted: 0, duplicates: 0,
    conflicts: [...responseIds].filter(id => conflicting.has(id)).length, chunkDuplicates: 0,
    chunkConflicts: [...chunkIds].filter(id => conflicting.has(id)).length };
  const seenResponses = new Set<string>();
  const seenChunks = new Set<string>();
  const rootStart = new Date(root.start_time ?? Number.NaN).getTime();
  const finalEnd = Date.parse(turnEnd);
  let pendingChunks: string[] = [];
  let partialOutput = truncated;
  for (const record of records) {
    const id = record.params._meta?.eventId;
    if (chunk(record)) {
      if (ownedEventId(id, sessionId)) {
        if (seenChunks.has(id)) { result.chunkDuplicates++; continue; }
        seenChunks.add(id);
        if (conflicting.has(id)) { partialOutput = true; continue; }
      } else partialOutput = true;
      const content = record.params.update.content as { type?: string; text?: string } | undefined;
      if (content?.type === 'text' && typeof content.text === 'string') pendingChunks.push(content.text);
      continue;
    }
    if (!boundary(record)) continue;
    if (ownedEventId(id, sessionId)) {
      if (seenResponses.has(id)) { result.duplicates++; continue; }
      seenResponses.add(id);
    }
    result.observed++;
    const chunks = pendingChunks.join('');
    const outputPartial = partialOutput;
    pendingChunks = [];
    partialOutput = false;
    const update = record.params.update;
    const model = update.model;
    const elapsed = update.elapsed_ms;
    const ended = record.params._meta?.agentTimestampMs;
    if (!ownedEventId(id, sessionId) || conflicting.has(id)
        || !text(model) || /^unknown$/i.test(model) || !token(elapsed) || !token(ended)
        || !Number.isFinite(rootStart) || !Number.isFinite(finalEnd)
        || ended > finalEnd || ended - elapsed < rootStart) {
      result.omitted++;
      continue;
    }
    const start = new Date(ended - elapsed).toISOString();
    const end = new Date(ended).toISOString();
    const usage = responseUsageMetadata(update.usage, update.cost_usd_ticks);
    const metadata = structuredClone(rootMetadata);
    metadata.runType = 'llm';
    metadata.modelName = model;
    delete metadata.providerMetadata;
    delete metadata.usageMetadata;
    delete metadata.toolName;
    delete metadata.runName;
    delete metadata.skillName;
    if (usage) metadata.usageMetadata = usage;
    metadata.runSpecific = {
      grok_completion_source: 'durable_response_completed', grok_native_response_event_id: id,
      grok_response_elapsed_ms: elapsed,
      grok_response_timing_source: 'reconstructed_interval_from_native_elapsed_and_enqueue_timestamp',
      grok_response_timing_reconstructed: true, grok_response_anchor_timestamp_ms: ended,
      grok_model_request_available: false, grok_response_output_source: 'agent_chunks_between_response_boundaries',
      grok_response_output_partial: outputPartial,
      grok_response_usage_status: usage ? 'reported-native-projection' : 'missing-or-invalid',
      grok_response_cost_status: usage?.total_cost === null || !usage ? 'unreported' : 'reported',
      ...(usage?.total_cost !== null && usage ? { grok_reported_cost_usd_ticks: update.cost_usd_ticks } : {}),
      ...(text(update.message_id) ? { grok_provider_message_id: update.message_id } : {}),
      ...(text(update.stop_reason) ? { grok_response_stop_reason: update.stop_reason } : {}),
    };
    const run = { ...createRunIdentity({ id: stableId(`${sessionId}:turn:${promptId}:response:${id}`), start_time: start,
      parent: { ...root, trace_id: root.trace_id!, dotted_order: root.dotted_order! } }),
      name: model, run_type: 'llm', end_time: end, inputs: { grok_model_request_recorded: false },
      outputs: chunks ? { messages: [{ role: 'assistant', content: chunks }] } : {},
      ...(text(update.stop_reason) && /cancel|interrupt|error|fail|max_tokens/i.test(update.stop_reason)
        ? { error: update.stop_reason } : {}) };
    result.posts.push({ operation: 'post', integration: 'grok', privacyMode: 'full', run, metadata });
  }
  return result;
}
