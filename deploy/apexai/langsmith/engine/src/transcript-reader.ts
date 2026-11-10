import { closeSync, constants, fstatSync, openSync, readSync } from 'node:fs';

const MAX_READ_BYTES = 32 * 1024 * 1024;
export interface TranscriptRecord {
  timestamp: number;
  method: string;
  params: { sessionId: string; update: Record<string, unknown>; _meta?: Record<string, unknown> };
}
export function readTranscriptTail(path: string): { records: TranscriptRecord[]; truncated: boolean } {
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid?.()) throw new Error('unsafe-transcript');
    const start = Math.max(0, stat.size - MAX_READ_BYTES);
    const buffer = Buffer.alloc(Math.min(stat.size, MAX_READ_BYTES));
    const length = readSync(fd, buffer, 0, buffer.length, start);
    let raw = buffer.subarray(0, length).toString('utf8');
    if (start > 0) raw = raw.slice(raw.indexOf('\n') + 1);
    raw = raw.slice(0, raw.lastIndexOf('\n') + 1);
    const records: TranscriptRecord[] = [];
    for (const line of raw.split('\n')) {
      if (!line) continue;
      try {
        const record = JSON.parse(line);
        if (typeof record.timestamp === 'number' && typeof record.method === 'string'
          && typeof record.params?.sessionId === 'string' && record.params.update?.sessionUpdate) records.push(record);
      } catch { /* Incomplete or corrupt records cannot establish completion. */ }
    }
    return { records, truncated: start > 0 };
  } finally { closeSync(fd); }
}
export function recordTime(record: TranscriptRecord): string {
  const meta = record.params._meta;
  const ms = typeof meta?.agentTimestampMs === 'number' ? meta.agentTimestampMs
    : record.timestamp > 100_000_000_000 ? record.timestamp : record.timestamp * 1000;
  return new Date(ms).toISOString();
}
