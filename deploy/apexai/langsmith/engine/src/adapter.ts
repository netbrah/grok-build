import { createRunIdentity } from '../vendor/plugins-base/src/tracing/lifecycle/identity.js';
import type { LifecycleCaptureInput } from '../vendor/plugins-base/src/tracing/lifecycle/models.js';
import type { TracingEngineSession } from '../vendor/plugins-base/src/tracing/engine/models.js';
import type { CodingAgentMetadataOptions } from '../vendor/plugins-base/src/metadata/models.js';
import { HOOK_EVENTS, type HookPayload, type SessionState, type Span, type Turn } from './types.js';
import { allocateTurnNumber, hash, canonicalJson, stableId, withState, refreshTurnState, publishSubagentLineage, subagentSpawnsFor, subagentMetaFor, type SubagentSpawn } from './state.js';
import { transcriptPath } from './security.js';

export const VERSION = '0.1.0';
type Session = Pick<TracingEngineSession, 'capture' | 'queueReconstruction'>;
const snake = (value: string): string => value.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase();
const aliases: Record<string, string> = {
  sessionId: 'session_id', transcriptPath: 'transcript_path', tool_name: 'toolName',
  tool_use_id: 'toolUseId', tool_input: 'toolInput', tool_response: 'toolResult',
  duration_ms: 'durationMs', is_interrupt: 'isInterrupt', prompt_id: 'promptId',
};
const text = (value: unknown): string | undefined => typeof value === 'string' && value.length ? value : undefined;
const asObject = (value: unknown): Record<string, unknown> => value && typeof value === 'object' && !Array.isArray(value)
  ? value as Record<string, unknown> : { value };

export function decodeToolOutput(value: unknown, bytePosition = true): unknown {
  if (Array.isArray(value)) {
    if (bytePosition && value.length && value.every(item => Number.isInteger(item) && item >= 0 && item <= 255)) {
      const decoded = new TextDecoder('utf-8', { fatal: true });
      try {
        const result = decoded.decode(Uint8Array.from(value));
        if (/[\x00-\x08\x0e-\x1f]/.test(result)) return '[binary output omitted]';
        try { return JSON.parse(result); } catch { return result; }
      } catch { return '[binary output omitted]'; }
    }
    return value.map(item => decodeToolOutput(item, false));
  }
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key,
      decodeToolOutput(item, /^(output|stdout|stderr|text|content)$/i.test(key))]));
  }
  return value;
}

export function normalizeHook(raw: unknown, redact: <T>(value: T) => T): HookPayload | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined;
  const value = { ...raw } as Record<string, unknown>;
  for (const [alias, canonical] of Object.entries(aliases)) {
    if (value[alias] !== undefined && (value[canonical] === undefined || alias === 'sessionId' || alias === 'transcriptPath')) value[canonical] = value[alias];
    delete value[alias];
  }
  const name = value.hookEventName ?? value.hook_event_name;
  const event = name === 'SubagentEnd' || name === 'subagent_end' ? 'SubagentStop'
    : HOOK_EVENTS.find(item => item === name || snake(item) === name);
  if (!event || typeof value.session_id !== 'string' || !/^[A-Za-z0-9_.:-]{1,200}$/.test(value.session_id)) return undefined;
  if (typeof value.timestamp !== 'string' || !Number.isFinite(Date.parse(value.timestamp))) return undefined;
  if (value.promptId !== undefined && (typeof value.promptId !== 'string' || !/^[A-Za-z0-9_.:-]{1,200}$/.test(value.promptId))) return undefined;
  value.hook_event_name = event;
  delete value.hookEventName;
  value.transcript_path = transcriptPath(value.transcript_path, value.session_id);
  if (value.toolResult !== undefined) value.toolResult = decodeToolOutput(value.toolResult);
  return redact(JSON.parse(JSON.stringify(value))) as HookPayload;
}

function identity(id: string, timestamp: string, parent?: Span) {
  return createRunIdentity({ id, start_time: timestamp,
    ...(parent ? { parent: { ...parent.run, trace_id: parent.run.trace_id!, dotted_order: parent.run.dotted_order! } } : {}) });
}
function metadata(state: SessionState, payload: HookPayload, agentType: CodingAgentMetadataOptions['agentType'],
  runType: CodingAgentMetadataOptions['runType'], turn?: Turn): CodingAgentMetadataOptions {
  return {
    integration: 'grok', integrationVersion: VERSION,
    ...(process.env.APEXAI_LANGSMITH_HARNESS_VERSION ? { runtimeVersion: process.env.APEXAI_LANGSMITH_HARNESS_VERSION } : {}),
    threadId: state.threadId, agentType, runType,
    ...(turn ? { turnId: turn.promptId, turnNumber: turn.number } : {}),
    ...(state.model ? { modelName: state.model } : {}),
    ...(agentType === 'subagent' ? { subagentId: state.sessionId } : {}),
    ...(text(payload.subagentType) ? { subagentType: text(payload.subagentType) } : {}),
    ...(text(payload.permissionMode) ? { approvalPolicy: text(payload.permissionMode) } : {}),
    base: { session_id: state.sessionId, ...(process.env.USER ? { user_id: process.env.USER } : {}),
      ...(payload.workspaceRoot || payload.cwd ? { workspace_root: payload.workspaceRoot ?? payload.cwd } : {}),
      ...(state.parentSessionId ? { parent_session_id: state.parentSessionId } : {}),
      ...(state.attemptId ? { attempt_id: state.attemptId } : {}),
      ...(state.isSubagent && !state.parent ? { grok_subagent_parent_unresolved: true } : {}),
      langsmith_agent_id: 'apexai', langsmith_agent_environment: 'scs' },
  };
}
function eventEntry(payload: HookPayload) {
  return { name: payload.hook_event_name, time: payload.timestamp };
}
function evidence(turn: Turn, authoritative = false) {
  return { rootRunId: turn.run.id, childRunIds: [...turn.children],
    closureState: authoritative ? 'authoritative' as const : 'open' as const };
}
const postId = (span: Span): string => `run:${span.run.id}:post`;

export class GrokAdapter {
  constructor(readonly root: string, readonly session: Session, readonly redact: <T>(value: T) => T = value => value) {}

  async capture(input: LifecycleCaptureInput): Promise<void> {
    const result = await this.session.capture(this.redact(input));
    if (result.status !== 'published' && result.status !== 'duplicate') throw new Error('capture-not-saved');
  }
  async post(span: Span, turnId: string, turnEvidence: LifecycleCaptureInput['turnEvidence'], sessionId: string): Promise<void> {
    span.run = this.redact(span.run);
    span.metadata = this.redact(span.metadata);
    const externalParent = span.metadata.runType === 'subagent' && span.metadata.base?.parent_session_id;
    await this.capture({ turnId, eventId: postId(span), turnEvidence,
      submission: { operation: 'post', integration: 'grok', privacyMode: 'full', run: span.run, metadata: span.metadata },
      ...(span.run.parent_run_id
        ? { dependencies: [{ integration: 'grok', sessionId: externalParent ? String(externalParent) : sessionId,
          turnId: externalParent ? String(span.metadata.base?.parent_prompt_id ?? turnId) : turnId,
          eventId: `run:${span.run.parent_run_id}:post` }] } : {}) });
  }
  async patch(span: Span, turn: Turn, payload: HookPayload, values: Record<string, unknown>, authoritative = false): Promise<void> {
    await this.capture({ turnId: turn.promptId, eventId: `run:${span.run.id}:patch:${hash(canonicalJson(payload))}`,
      turnEvidence: evidence(turn, authoritative),
      dependencies: [{ integration: 'grok', sessionId: payload.session_id, turnId: turn.promptId, eventId: postId(span) }],
      submission: { operation: 'patch', integration: 'grok', privacyMode: 'full', run: span.run,
        metadata: span.metadata, privacyContext: { status: values.error ? 'error' : values.end_time ? 'completed' : 'running' },
        patch: { fields: Object.keys(values) as ('outputs' | 'error' | 'end_time' | 'events' | 'inputs')[], values } } });
  }
  async ensureTurn(state: SessionState, payload: HookPayload): Promise<Turn | undefined> {
    const promptId = text(payload.promptId);
    if (!promptId) return state.currentTurn ? state.turns[state.currentTurn] : undefined;
    if (state.turns[promptId]) return state.turns[promptId];
    const number = allocateTurnNumber(state);
    await refreshTurnState(this.root, state, payload);
    const child = Boolean(state.isSubagent || state.parentSessionId);
    const run = { ...identity(stableId(`${state.sessionId}:turn:${promptId}`), payload.timestamp, state.parent),
      name: child ? 'APEXAI subagent' : 'APEXAI', run_type: 'chain',
      inputs: { messages: text(payload.prompt) ? [{ role: 'user', content: payload.prompt }] : [] },
      events: [eventEntry(payload)] };
    const turn: Turn = { promptId, number, run, metadata: metadata(state, payload, child ? 'subagent' : 'root', child ? 'subagent' : 'root'),
      tools: Object.create(null), children: [] };
    turn.metadata.turnId = promptId;
    turn.metadata.turnNumber = number;
    if (state.parentPromptId) turn.metadata.base = { ...turn.metadata.base, parent_prompt_id: state.parentPromptId };
    await this.post(turn, promptId, evidence(turn), state.sessionId);
    state.turns[promptId] = turn;
    state.currentTurn = promptId;
    return turn;
  }
  async point(state: SessionState, payload: HookPayload, turn?: Turn): Promise<Span> {
    const eventId = hash(canonicalJson(payload));
    const id = stableId(`${state.sessionId}:hook:${eventId}`);
    const parent = turn && !turn.closed ? turn : undefined;
    const span: Span = { run: { ...identity(id, payload.timestamp, parent),
      name: `APEXAI ${payload.hook_event_name}`, run_type: 'chain', start_time: payload.timestamp,
      end_time: payload.timestamp, inputs: { event: payload.hook_event_name },
      outputs: asObject(Object.fromEntries(Object.entries(payload).filter(([key]) => !['transcript_path', 'prompt', 'session_id'].includes(key)))),
      events: [eventEntry(payload)] }, metadata: metadata(state, payload, 'middleware', 'root', parent) };
    if (parent) parent.children.push(id);
    const turnId = parent?.promptId ?? `hook:${eventId}`;
    await this.post(span, turnId, parent ? evidence(parent) : { rootRunId: id, childRunIds: [], closureState: 'authoritative' }, state.sessionId);
    return span;
  }
  async tool(state: SessionState, payload: HookPayload, turn: Turn): Promise<void> {
    const useId = text(payload.toolUseId);
    const name = text(payload.toolName);
    if (!useId || !name) { await this.point(state, payload, turn); return; }
    let span = turn.tools[useId];
    if (!span) {
      const duration = typeof payload.durationMs === 'number' && payload.durationMs >= 0 ? payload.durationMs : 0;
      const start = new Date(Date.parse(payload.timestamp) - duration).toISOString();
      const id = stableId(`${state.sessionId}:turn:${turn.promptId}:tool:${useId}`);
      span = { run: { ...identity(id, start, turn), name, run_type: 'tool', inputs: asObject(payload.toolInput ?? {}),
        events: [eventEntry(payload)] }, metadata: { ...metadata(state, payload, state.isSubagent || state.parentSessionId ? 'subagent' : 'root', 'tool', turn),
          toolName: name, runSpecific: { tool_use_id: useId,
            tool_input_truncated: payload.toolInputTruncated === true } } };
      turn.children.push(id);
      await this.post(span, turn.promptId, evidence(turn), state.sessionId);
      span.run.inputs = {};
      turn.tools[useId] = span;
    }
    if (payload.hook_event_name === 'PreToolUse') return;
    const failure = payload.hook_event_name === 'PermissionDenied' ? 'Permission denied'
      : payload.hook_event_name === 'PostToolUseFailure' ? String(payload.error ?? 'Tool failed') : undefined;
    span.metadata.runSpecific = { ...span.metadata.runSpecific,
      tool_result_truncated: payload.toolResultTruncated === true,
      is_backgrounded: payload.isBackgrounded === true,
      is_interrupt: payload.isInterrupt === true,
      hook_event_name: payload.hook_event_name };
    const events = [...(span.run.events ?? []), eventEntry(payload)];
    await this.patch(span, turn, payload, { outputs: failure ? { error: failure } : asObject(payload.toolResult ?? {}),
      end_time: payload.timestamp, events, ...(failure ? { error: failure } : {}) });
    span.closed = true;
  }
  async queueCompletion(state: SessionState, turn: Turn): Promise<void> {
    if (!state.transcriptPath || turn.closed) return;
    const result = await this.session.queueReconstruction({ turnId: turn.promptId,
      eventId: `complete:${turn.run.id}:${hash(state.transcriptPath)}`,
      sourceRefs: [hash(state.transcriptPath)], privacyMode: 'full',
      turnEvidence: { rootRunId: turn.run.id, childRunIds: [], closureState: 'provisional' },
      sourceSnapshots: [{ sourceRef: hash(state.transcriptPath), sourceAgeStartedAtMs: Date.parse(String(turn.run.start_time)),
        submission: { operation: 'post', integration: 'grok', privacyMode: 'full', run: turn.run, metadata: turn.metadata } }] });
    if (result.status !== 'published' && result.status !== 'duplicate') throw new Error('completion-not-saved');
  }
  async queueSubagentStart(state: SessionState, payload: HookPayload, span: Span, spawns: SubagentSpawn[]): Promise<void> {
    const childId = text(payload.subagentId);
    if (!state.transcriptPath || !childId || !/^[A-Za-z0-9_.:-]{1,200}$/.test(childId)) return;
    const key = hash(canonicalJson(payload));
    const native = subagentMetaFor(state, payload);
    const previous = spawns.at(-1);
    const metadata = { ...span.metadata, runSpecific: { ...span.metadata.runSpecific,
      grok_subagent_id: childId, grok_subagent_hook_timestamp: payload.timestamp,
      ...(native ? { grok_subagent_attempt_id: native.attemptId, grok_subagent_started_at: native.startedAt } : {}),
      ...(previous ? { grok_subagent_previous_attempt_id: previous.attemptId,
        grok_subagent_previous_spawn_timestamp: previous.timestamp } : {}) } };
    const sourceRef = hash(state.transcriptPath);
    const result = await this.session.queueReconstruction(this.redact({ turnId: `lineage:${key}`,
      eventId: `lineage:${hash(childId)}:${key}`, sourceRefs: [sourceRef], privacyMode: 'full',
      turnEvidence: { rootRunId: span.run.id, childRunIds: [], closureState: 'provisional' },
      sourceSnapshots: [{ sourceRef, sourceAgeStartedAtMs: Date.parse(payload.timestamp),
        submission: { operation: 'post', integration: 'grok', privacyMode: 'full', run: span.run, metadata } }] }));
    if (result.status !== 'published' && result.status !== 'duplicate') throw new Error('lineage-not-saved');
  }
  async compact(state: SessionState, payload: HookPayload, turn?: Turn): Promise<void> {
    if (payload.hook_event_name === 'PreCompact') {
      const id = stableId(`${state.sessionId}:compact:${hash(canonicalJson(payload))}`);
      const span: Span = { run: { ...identity(id, payload.timestamp, turn), name: 'APEXAI compaction', run_type: 'chain',
        inputs: { source: payload.source }, events: [eventEntry(payload)] }, metadata: metadata(state, payload, 'compaction', 'root', turn) };
      if (turn) turn.children.push(id);
      const turnId = turn?.promptId ?? `compact:${id}`;
      await this.post(span, turnId, turn ? evidence(turn) : { rootRunId: id, childRunIds: [], closureState: 'open' }, state.sessionId);
      state.compaction = { span, turnId, rootId: turn?.run.id ?? id };
    } else if (state.compaction) {
      const { span, turnId, rootId } = state.compaction;
      const owner = state.turns[turnId];
      await this.capture({ turnId, eventId: `run:${span.run.id}:compact-complete`,
        turnEvidence: { rootRunId: rootId, childRunIds: owner?.children ?? [], closureState: owner ? 'open' : 'authoritative' },
        dependencies: [{ integration: 'grok', sessionId: state.sessionId, turnId, eventId: postId(span) }],
        submission: { operation: 'patch', integration: 'grok', privacyMode: 'full', run: span.run, metadata: span.metadata,
          privacyContext: { status: 'completed' }, patch: { fields: ['end_time', 'outputs', 'events'],
            values: { end_time: payload.timestamp, outputs: { source: payload.source, completed: true },
              events: [...(span.run.events ?? []), eventEntry(payload)] } } } });
      delete state.compaction;
    } else { await this.point(state, payload, turn); }
  }
  async handle(payload: HookPayload): Promise<void> {
    await withState(this.root, payload, async state => {
      const key = hash(canonicalJson(payload));
      if (state.seen.includes(key)) return;
      if (text(payload.modelId)) state.model = text(payload.modelId);
      const event = payload.hook_event_name;
      if (event === 'SessionStart' || event === 'SessionEnd') {
        await this.point(state, payload);
        if (event === 'SessionEnd') for (const turn of Object.values(state.turns)) await this.queueCompletion(state, turn);
      } else {
        const spawns = event === 'SubagentStart' ? await subagentSpawnsFor(state, payload) : [];
        const spawned = spawns.at(-1);
        const attributed = spawned ? { ...payload, promptId: spawned.parentPromptId } : payload;
        const turn = event === 'SubagentStart'
          ? text(attributed.promptId) ? state.turns[String(attributed.promptId)] : undefined
          : await this.ensureTurn(state, attributed);
        if (event === 'SubagentStart' && turn && text(payload.subagentId)) {
          state.childLineage ??= Object.create(null);
          state.childLineage![String(payload.subagentId)] = {
            parent: { run: { ...turn.run, inputs: {}, events: [] }, metadata: turn.metadata }, promptId: turn.promptId };
          await publishSubagentLineage(this.root, state, attributed, this.redact, spawns);
        }
        if (['PreToolUse', 'PostToolUse', 'PostToolUseFailure', 'PermissionDenied'].includes(event) && turn) {
          await this.tool(state, payload, turn);
        } else if (event === 'PreCompact' || event === 'PostCompact') {
          await this.compact(state, payload, turn && !turn.closed ? turn : undefined);
        } else {
          const span = await this.point(state, payload, turn);
          if (event === 'SubagentStart' && !text(payload.promptId)) await this.queueSubagentStart(state, payload, span, spawns);
          if (turn && !turn.closed && ['Stop', 'StopFailure', 'StopCancelled', 'SubagentStop'].includes(event)) {
            // Root patches require durable completion and an end time.
            await this.queueCompletion(state, turn);
          }
        }
      }
      state.seen.push(key);
    }, this.redact);
  }
}
