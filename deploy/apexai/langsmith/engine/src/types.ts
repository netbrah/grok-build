import type { CodingAgentMetadataOptions } from '../vendor/plugins-base/src/metadata/models.js';
import type { NormalizedRunSnapshot, PreparedRunPostSubmission } from '../vendor/plugins-base/src/tracing/upload/models.js';

export const HOOK_EVENTS = [
  'SessionStart', 'UserPromptSubmit', 'PreToolUse', 'PostToolUse',
  'PostToolUseFailure', 'PermissionDenied', 'Stop', 'StopFailure',
  'StopCancelled', 'Notification', 'SubagentStart', 'SubagentStop',
  'PreCompact', 'PostCompact', 'SessionEnd',
] as const;
export type HookEvent = typeof HOOK_EVENTS[number];
export interface HookPayload extends Record<string, unknown> {
  hook_event_name: HookEvent;
  session_id: string;
  timestamp: string;
  promptId?: string;
  transcript_path?: string;
}
export interface Span {
  run: NormalizedRunSnapshot;
  metadata: CodingAgentMetadataOptions;
  closed?: boolean;
}
export interface Turn extends Span {
  promptId: string;
  number: number;
  tools: Record<string, Span>;
  children: string[];
  closed?: boolean;
}
export interface SubagentBinding {
  parentSessionId: string;
  threadId: string;
  promptId: string;
  startedAt: string;
  updated: string;
  attemptId?: string;
  parent: Span;
}
export interface SubagentLineage {
  version: 1;
  sessionId: string;
  bindings: SubagentBinding[];
}
export interface SessionState {
  version: 1;
  sessionId: string;
  threadId: string;
  updated: string;
  model?: string;
  isSubagent?: boolean;
  attemptId?: string;
  parentSessionId?: string;
  parent?: Span;
  parentPromptId?: string;
  transcriptPath?: string;
  currentTurn?: string;
  nextTurnNumber?: number;
  turns: Record<string, Turn>;
  compaction?: { span: Span; turnId: string; rootId: string };
  childLineage?: Record<string, { parent: Span; promptId: string }>;
  seen: string[];
}
export interface RootSnapshot {
  sourceRef: string;
  submission: PreparedRunPostSubmission;
  sourceAgeStartedAtMs: number;
}
