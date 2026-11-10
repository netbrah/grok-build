import { createHash, randomUUID } from 'node:crypto';
import { closeSync, constants, existsSync, fsyncSync, lstatSync, openSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { withFileLock } from '../vendor/plugins-base/src/storage/index.js';
import { privateDirectory, readPrivateJson, transcriptPath } from './security.js';
import { readTranscriptTail, recordTime } from './transcript-reader.js';
import type { HookPayload, SessionState, Span, SubagentBinding, SubagentLineage } from './types.js';

export const MAX_STATE_BYTES = 16 * 1024 * 1024;
export const MAX_LINEAGE_BYTES = 1024 * 1024;
const SESSION_ID = /^[A-Za-z0-9_.:-]{1,200}$/;
export const hash = (value: string): string => createHash('sha256').update(value).digest('hex');
export function canonicalJson(value: unknown): string {
  return JSON.stringify(value, (_key, item) => item && typeof item === 'object' && !Array.isArray(item)
    ? Object.fromEntries(Object.entries(item).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)) : item);
}
export function stableId(value: string): string {
  const bytes = createHash('sha256').update('apexai-langsmith-grok-v1:' + value).digest().subarray(0, 16);
  bytes[6] = (bytes[6]! & 0x0f) | 0x50;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  const text = bytes.toString('hex');
  return `${text.slice(0, 8)}-${text.slice(8, 12)}-${text.slice(12, 16)}-${text.slice(16, 20)}-${text.slice(20)}`;
}

function nextTurnNumber(state: SessionState): number {
  let next = state.nextTurnNumber ?? 1;
  for (const turn of Object.values(state.turns)) next = Math.max(next, turn.number + 1);
  if (!Number.isSafeInteger(next) || next < 1) throw new Error('invalid-turn-counter');
  return next;
}
export function allocateTurnNumber(state: SessionState): number {
  const number = nextTurnNumber(state);
  if (number >= Number.MAX_SAFE_INTEGER) throw new Error('turn-counter-exhausted');
  state.nextTurnNumber = number + 1;
  return number;
}

export function serializeState(state: SessionState, redact: <V>(value: V) => V = value => value,
  maxBytes = MAX_STATE_BYTES): string {
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 1 || maxBytes > MAX_STATE_BYTES) {
    throw new RangeError('invalid-adapter-state-budget');
  }
  // Preserve the counter before pruning legacy state.
  state.nextTurnNumber = nextTurnNumber(state);
  state.seen = state.seen.slice(-2048);
  const closed = Object.entries(state.turns).filter(([, turn]) => turn.closed)
    .sort(([, a], [, b]) => a.number - b.number);
  let evicted = Math.max(0, closed.length - 16);
  for (const [id] of closed.slice(0, evicted)) delete state.turns[id];
  const encode = (): string => {
    if (state.currentTurn && !Object.hasOwn(state.turns, state.currentTurn)) delete state.currentTurn;
    return JSON.stringify(redact(state));
  };
  let serialized = encode();
  while (Buffer.byteLength(serialized, 'utf8') > maxBytes && evicted < closed.length) {
    const [id] = closed[evicted++];
    delete state.turns[id];
    serialized = encode();
  }
  if (Buffer.byteLength(serialized, 'utf8') > maxBytes) throw new Error('adapter-state-too-large');
  return serialized;
}

export function statePath(root: string, sessionId: string): string {
  return join(root, 'adapter-state', hash(sessionId) + '.json');
}
export function loadState(root: string, sessionId: string): SessionState | undefined {
  const path = statePath(root, sessionId);
  if (!existsSync(path)) return undefined;
  const state = readPrivateJson(path, MAX_STATE_BYTES) as SessionState;
  if (state.version !== 1 || state.sessionId !== sessionId || !state.turns || !Array.isArray(state.seen)) {
    throw new Error('invalid-adapter-state');
  }
  return state;
}
function atomicText(path: string, serialized: string): void {
  privateDirectory(dirname(path));
  const temp = `${path}.${randomUUID()}.tmp`;
  const fd = openSync(temp, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
  try {
    try { writeFileSync(fd, serialized); fsyncSync(fd); }
    finally { closeSync(fd); }
    renameSync(temp, path);
  } catch (error) { unlinkSync(temp); throw error; }
}
export function atomicJson(path: string, value: unknown): void {
  atomicText(path, JSON.stringify(value));
}

function summaryFor(payload: HookPayload): Record<string, unknown> {
  if (!payload.transcript_path) return {};
  try {
    const path = join(dirname(payload.transcript_path), 'summary.json');
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.isSymbolicLink() || stat.uid !== process.getuid?.() || stat.size > 512 * 1024) return {};
    const summary = JSON.parse(readFileSync(path, 'utf8'));
    if (summary?.info?.id !== payload.session_id) return {};
    return summary;
  } catch { return {}; }
}

export interface SubagentSpawn {
  parentSessionId: string;
  parentPromptId: string;
  attemptId?: string;
  timestamp: string;
}
function readSubagentSpawns(state: SessionState, payload: HookPayload): SubagentSpawn[] {
  const path = transcriptPath(payload.transcript_path ?? state.transcriptPath, state.sessionId);
  if (!path || typeof payload.subagentId !== 'string') return [];
  const { records } = readTranscriptTail(path);
  const spawns: SubagentSpawn[] = [];
  for (const record of records) {
    const update = record.params.update;
    if (record.params.sessionId !== state.sessionId || update.sessionUpdate !== 'subagent_spawned'
        || !['session/update', '_x.ai/session/update'].includes(record.method)
        || update.child_session_id !== payload.subagentId || update.subagent_id !== payload.subagentId
        || update.parent_session_id !== state.sessionId
        || typeof update.parent_prompt_id !== 'string' || !SESSION_ID.test(update.parent_prompt_id)) continue;
    let timestamp: string;
    try { timestamp = recordTime(record); } catch { continue; }
    if (Date.parse(timestamp) > Date.parse(payload.timestamp)) continue;
    spawns.push({ parentSessionId: state.sessionId, parentPromptId: update.parent_prompt_id, timestamp,
      ...(typeof update.attempt_id === 'string' && SESSION_ID.test(update.attempt_id) ? { attemptId: update.attempt_id } : {}) });
  }
  return spawns.sort((a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp));
}
export async function subagentSpawnsFor(state: SessionState, payload: HookPayload): Promise<SubagentSpawn[]> {
  return readSubagentSpawns(state, payload);
}
export function subagentMetaFor(state: SessionState, payload: HookPayload): { attemptId: string; startedAt: string } | undefined {
  const transcript = transcriptPath(payload.transcript_path ?? state.transcriptPath, state.sessionId);
  const childId = payload.subagentId;
  if (!transcript || typeof childId !== 'string' || !SESSION_ID.test(childId)) return undefined;
  try {
    const directory = join(dirname(transcript), 'subagents');
    const childDirectory = join(directory, childId);
    for (const path of [directory, childDirectory]) {
      const stat = lstatSync(path);
      if (!stat.isDirectory() || stat.isSymbolicLink() || stat.uid !== process.getuid?.()) return undefined;
    }
    const path = join(childDirectory, 'meta.json');
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.isSymbolicLink() || stat.uid !== process.getuid?.() || stat.size > 512 * 1024) return undefined;
    const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
    let record: Record<string, unknown>;
    try { record = JSON.parse(readFileSync(fd, 'utf8')); } finally { closeSync(fd); }
    if (record.subagent_id !== childId || record.child_session_id !== childId || record.parent_session_id !== state.sessionId
        || typeof record.attempt_id !== 'string' || !SESSION_ID.test(record.attempt_id)
        || typeof record.started_at !== 'string' || !Number.isFinite(Date.parse(record.started_at))) return undefined;
    return { attemptId: record.attempt_id, startedAt: record.started_at };
  } catch { return undefined; }
}

export function lineagePath(root: string, sessionId: string): string {
  return join(root, 'subagent-lineage', hash(sessionId) + '.json');
}
export function loadSubagentLineage(root: string, sessionId: string): SubagentLineage | undefined {
  const path = lineagePath(root, sessionId);
  if (!existsSync(path)) return undefined;
  const record = readPrivateJson(path, MAX_LINEAGE_BYTES) as SubagentLineage | null;
  if (!record || record.version !== 1 || record.sessionId !== sessionId || !Array.isArray(record.bindings)
      || !record.bindings.length || record.bindings.length > 32 || !record.bindings.every(binding =>
        binding && typeof binding.parentSessionId === 'string' && SESSION_ID.test(binding.parentSessionId)
        && binding.parentSessionId !== sessionId && typeof binding.promptId === 'string' && SESSION_ID.test(binding.promptId)
        && typeof binding.threadId === 'string' && SESSION_ID.test(binding.threadId)
        && typeof binding.startedAt === 'string' && Number.isFinite(Date.parse(binding.startedAt))
        && typeof binding.updated === 'string' && Number.isFinite(Date.parse(binding.updated))
        && (binding.attemptId === undefined || typeof binding.attemptId === 'string' && SESSION_ID.test(binding.attemptId))
        && typeof binding.parent?.run?.id === 'string' && typeof binding.parent.run.trace_id === 'string'
        && typeof binding.parent.run.dotted_order === 'string' && binding.parent.metadata?.integration === 'grok')) {
    throw new Error('invalid-subagent-lineage');
  }
  return record;
}
const bindingKey = (binding: SubagentBinding): string => binding.attemptId
  ?? `${binding.parentSessionId}:${binding.promptId}:${binding.startedAt}`;
function parentIdentity(span: Span): Span {
  const run = span.run;
  return { run: { id: run.id, trace_id: run.trace_id, dotted_order: run.dotted_order,
    start_time: run.start_time, name: run.name, run_type: run.run_type, inputs: {} }, metadata: span.metadata };
}
export async function publishSubagentLineage(root: string, state: SessionState, payload: HookPayload,
  redact: <V>(value: V) => V = value => value, spawns: SubagentSpawn[] = []): Promise<void> {
  const childId = payload.subagentId;
  if (typeof childId !== 'string' || !SESSION_ID.test(childId) || childId === state.sessionId) return;
  const lineage = state.childLineage?.[childId];
  const additions: SubagentBinding[] = spawns.flatMap(spawn => {
    const turn = state.turns[spawn.parentPromptId];
    return turn ? [{ parentSessionId: state.sessionId, threadId: state.threadId,
      promptId: turn.promptId, startedAt: spawn.timestamp, updated: payload.timestamp,
      ...(spawn.attemptId ? { attemptId: spawn.attemptId } : {}),
      parent: parentIdentity(turn) }] : [];
  });
  if (!spawns.length && lineage) additions.push({ parentSessionId: state.sessionId, threadId: state.threadId,
    promptId: lineage.promptId, startedAt: payload.timestamp, updated: payload.timestamp, parent: parentIdentity(lineage.parent) });
  if (!additions.length) return;
  privateDirectory(join(root, 'subagent-lineage'));
  const path = lineagePath(root, childId);
  await withFileLock(path, async () => {
    const previous = loadSubagentLineage(root, childId);
    const merged = new Map((previous?.bindings ?? []).map(binding => [bindingKey(binding), binding]));
    for (const binding of additions) {
      const duplicate = merged.get(bindingKey(binding));
      if (duplicate && (duplicate.parentSessionId !== binding.parentSessionId || duplicate.promptId !== binding.promptId)) {
        throw new Error('subagent-attempt-lineage-conflict');
      }
      if (!duplicate) merged.set(bindingKey(binding), binding);
    }
    const bindings = [...merged.values()].sort((a, b) => Date.parse(a.startedAt) - Date.parse(b.startedAt)).slice(-32);
    const record: SubagentLineage = { version: 1, sessionId: childId, bindings };
    let serialized = JSON.stringify(redact(record));
    while (Buffer.byteLength(serialized, 'utf8') > MAX_LINEAGE_BYTES && bindings.length > 1) {
      bindings.shift();
      serialized = JSON.stringify(redact(record));
    }
    if (Buffer.byteLength(serialized, 'utf8') > MAX_LINEAGE_BYTES) throw new Error('subagent-lineage-too-large');
    atomicText(path, serialized);
  }, { timeoutMs: 1500 });
}

export function refreshSessionState(root: string, state: SessionState, payload: HookPayload): void {
  const summary = summaryFor(payload);
  if (typeof payload.modelId === 'string' && payload.modelId) state.model = payload.modelId;
  else if (typeof summary.current_model_id === 'string' && summary.current_model_id) state.model = summary.current_model_id;
  const kind = String(summary.session_kind ?? '');
  if (kind === 'subagent' || kind === 'subagent_fork' || typeof payload.subagentType === 'string') state.isSubagent = true;
  // Fresh subagent summaries omit fork ancestry; durable spawn bindings are authoritative.
  const history = loadSubagentLineage(root, state.sessionId);
  if (history) {
    const binding = history.bindings.findLast(item => Date.parse(item.startedAt) <= Date.parse(payload.timestamp));
    state.isSubagent = true;
    state.parentSessionId = binding?.parentSessionId;
    state.parentPromptId = binding?.promptId;
    state.attemptId = binding?.attemptId;
    state.parent = binding?.parent;
    state.threadId = binding?.threadId ?? state.sessionId;
    return;
  }
  const summaryParent = state.isSubagent ? summary.parent_session_id : undefined;
  const parentId = state.parentSessionId ?? summaryParent;
  if (typeof parentId !== 'string' || !SESSION_ID.test(parentId) || parentId === state.sessionId) return;
  state.parentSessionId = parentId;
  const parent = loadState(root, parentId);
  const inherited = parent?.childLineage?.[state.sessionId];
  const promptId = inherited?.promptId ?? state.parentPromptId ?? summary.fork_parent_prompt_id;
  state.parentPromptId = typeof promptId === 'string' && SESSION_ID.test(promptId) ? promptId : undefined;
  if (parent) state.threadId = parent.threadId;
  const turn = state.parentPromptId ? parent?.turns[state.parentPromptId] : undefined;
  if (inherited) state.parent = inherited.parent;
  else if (turn) state.parent = { run: { ...turn.run, inputs: {}, events: [] }, metadata: turn.metadata };
}
export async function refreshTurnState(root: string, state: SessionState, payload: HookPayload): Promise<void> {
  refreshSessionState(root, state, payload);
  // A repeated binding may be a continuation or an asynchronous wake.
  const alreadyUsedBinding = (): boolean => Boolean(state.attemptId && Object.values(state.turns)
    .some(turn => turn.promptId !== payload.promptId && turn.metadata.base?.attempt_id === state.attemptId));
  const deadline = Date.now() + 750;
  while (state.isSubagent && (!state.parent || alreadyUsedBinding()) && Date.now() < deadline) {
    await delay(Math.min(25, deadline - Date.now()));
    refreshSessionState(root, state, payload);
  }
}

export function initialState(root: string, payload: HookPayload): SessionState {
  const state: SessionState = {
    version: 1, sessionId: payload.session_id, threadId: payload.session_id,
    updated: payload.timestamp, turns: Object.create(null), seen: [], nextTurnNumber: 1,
  };
  refreshSessionState(root, state, payload);
  return state;
}

export async function withState<T>(root: string, payload: HookPayload, fn: (state: SessionState) => Promise<T>,
  redact: <V>(value: V) => V = value => value, maxBytes = MAX_STATE_BYTES): Promise<T> {
  const directory = privateDirectory(join(root, 'adapter-state'));
  const path = join(directory, hash(payload.session_id) + '.json');
  return withFileLock(path, async () => {
    const state = loadState(root, payload.session_id) ?? initialState(root, payload);
    if (payload.transcript_path) state.transcriptPath = payload.transcript_path;
    const result = await fn(state);
    state.updated = payload.timestamp;
    atomicText(path, serializeState(state, redact, maxBytes));
    return result;
  }, { timeoutMs: 1500 });
}
