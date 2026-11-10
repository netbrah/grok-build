import { createSecretAnonymizer } from 'langsmith/anonymizer';
import { constants, lstatSync, mkdirSync, openSync, closeSync, readFileSync, realpathSync, fstatSync } from 'node:fs';
import { dirname, resolve, sep, basename } from 'node:path';
import type { LangSmithUploadWriterOptions } from '../vendor/plugins-base/src/tracing/upload/models.js';

export const API_URL = 'https://langsmith.ai.eng.redacted.invalid.com/api/v1';
export const PROJECT = 'ApeXAI';
export const MAX_PAYLOAD_BYTES = 2 * 1024 * 1024;
const SENSITIVE_KEY = /(?:api[_-]?key|authorization|password|passwd|credential|secret|access[_-]?token|refresh[_-]?token|private[_-]?key|(?:^|[_-])token$)/i;
const SENSITIVE_ENV = /(?:key|token|secret|password|passwd|credential)/i;

export function makeRedactor(env: NodeJS.ProcessEnv = process.env): <T>(value: T) => T {
  const secrets = [...new Set(Object.entries(env)
    .filter(([key, value]) => SENSITIVE_ENV.test(key) && value && value.length >= 8)
    .map(([, value]) => value!))].sort((a, b) => b.length - a.length);
  const anonymize = createSecretAnonymizer();
  const visit = (value: unknown, depth = 0): unknown => {
    if (depth > 40) return '[nested content omitted]';
    if (typeof value === 'string') {
      let result = value;
      for (const secret of secrets) result = result.split(secret).join('[REDACTED]');
      return result.length > 131072 ? result.slice(0, 131072) + '\n[truncated]' : result;
    }
    if (Array.isArray(value)) {
      const identities = value.every(item => typeof item === 'string' && /^(?:[a-f0-9-]{36}|[a-f0-9]{64})$/.test(item));
      const limit = identities ? value.length : 2048;
      const result = value.slice(0, limit).map(item => visit(item, depth + 1));
      if (value.length > limit) result.push('[additional items omitted]');
      return result;
    }
    if (value && typeof value === 'object') {
      const result: Record<string, unknown> = Object.create(null);
      for (const [key, item] of Object.entries(value)) {
        if (key === '__proto__' || key === 'constructor' || key === 'prototype') continue;
        result[key] = SENSITIVE_KEY.test(key) ? '[REDACTED]' : visit(item, depth + 1);
      }
      return result;
    }
    return value;
  };
  return <T>(value: T): T => {
    const result = visit(anonymize(value));
    const encoded = JSON.stringify(result);
    return (encoded === undefined ? result : JSON.parse(encoded)) as T;
  };
}

export function privateDirectory(path: string): string {
  const absolute = resolve(path);
  const uid = process.getuid?.();
  let current: string = sep;
  for (const component of absolute.split(sep).filter(Boolean)) {
    current = resolve(current, component);
    try { mkdirSync(current, { mode: 0o700 }); }
    catch (error) { if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error; }
    const stat = lstatSync(current);
    if (!stat.isDirectory() || stat.isSymbolicLink()) throw new Error('unsafe-directory');
  }
  const stat = lstatSync(absolute);
  if (uid === undefined || stat.uid !== uid || (stat.mode & 0o077) !== 0) {
    throw new Error('non-private-directory');
  }
  return absolute;
}

export function readPrivateJson(path: string, maxBytes = 4 * 1024 * 1024): unknown {
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.isSymbolicLink() || stat.uid !== process.getuid?.()
      || (stat.mode & 0o077) !== 0 || stat.size > maxBytes) throw new Error('unsafe-state');
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try { return JSON.parse(readFileSync(fd, 'utf8')); }
  finally { closeSync(fd); }
}

export function transcriptPath(path: unknown, sessionId: string, home = process.env.GROK_HOME): string | undefined {
  if (typeof path !== 'string' || !home || basename(path) !== 'updates.jsonl') return undefined;
  try {
    const root = realpathSync(resolve(home, 'sessions'));
    const file = realpathSync(path);
    if (!file.startsWith(root + sep) || basename(dirname(file)) !== sessionId) return undefined;
    const stat = lstatSync(file);
    if (!stat.isFile() || stat.uid !== process.getuid?.()) return undefined;
    return file;
  } catch { return undefined; }
}

export function writerOptions(storageRoot: string, env: NodeJS.ProcessEnv = process.env): LangSmithUploadWriterOptions | undefined {
  const key = env.LANGSMITH_API_KEY;
  if (!key?.trim() || env.LANGSMITH_TRACING === 'false' || env.APEXAI_LANGSMITH_ACTIVE !== '1') return undefined;
  return {
    destinations: [{ apiKey: key, apiUrl: API_URL, projectName: PROJECT }],
    replicas: [], redact: true, projectLocked: true, storageRoot,
  };
}

export function ensurePrivateWorkerLog(root: string): void {
  privateDirectory(root);
  const path = resolve(root, 'worker.log');
  const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_APPEND | constants.O_NOFOLLOW, 0o600);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid?.() || (stat.mode & 0o077) !== 0 || stat.nlink !== 1) {
      throw new Error('unsafe-worker-log');
    }
  } finally { closeSync(fd); }
}

export function installPrivateFetchGuard(): void {
  const original = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : String(input));
    const base = new URL(API_URL);
    if (url.origin !== base.origin || !(url.pathname === base.pathname || url.pathname.startsWith(base.pathname + '/'))
        || url.username || url.password) throw new Error('destination-not-allowed');
    const headers = new Headers(input instanceof Request ? input.headers : undefined);
    new Headers(init?.headers).forEach((value, key) => headers.set(key, value));
    headers.set('Langsmith-Agent-Id', 'apexai');
    headers.set('Langsmith-Agent-Environment', 'scs');
    return original(input, { ...init, headers, redirect: 'error' });
  }) as typeof fetch;
}
