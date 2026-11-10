import assert from 'node:assert/strict';
import { test } from 'node:test';
import { chmodSync, linkSync, mkdtempSync, mkdirSync, rmSync, statSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { API_URL, PROJECT, ensurePrivateWorkerLog, installPrivateFetchGuard, makeRedactor, privateDirectory, readPrivateJson, transcriptPath, writerOptions } from '../src/security.js';

test('writer destination and project are pinned; environment cannot add replicas or an agent route', () => {
  const env = { LANGSMITH_API_KEY: 'fixture-langsmith-key', APEXAI_LANGSMITH_ACTIVE: '1',
    LANGSMITH_ENDPOINT: 'https://public.example.test', LANGSMITH_PROJECT: 'wrong-project',
    LANGSMITH_AGENT_ID: 'unexpected-agent', LANGCHAIN_ENDPOINT: 'https://api.smith.langchain.com',
    OTEL_EXPORTER_OTLP_ENDPOINT: 'https://another.example.test' };
  const options = writerOptions('/private/runtime', env)!;
  assert.deepEqual(options.destinations, [{ apiKey: env.LANGSMITH_API_KEY, apiUrl: API_URL, projectName: PROJECT }]);
  assert.deepEqual(options.replicas, []);
  assert.equal(options.projectLocked, true);
  assert.equal(options.redact, true);
  assert.equal(env.OTEL_EXPORTER_OTLP_ENDPOINT, 'https://another.example.test');
});

test('capture requires hydrated credentials and launcher enablement, and honors tracing opt-out', () => {
  assert.equal(writerOptions('/private/runtime', {}), undefined);
  assert.equal(writerOptions('/private/runtime', { LANGSMITH_API_KEY: 'fixture-key' }), undefined);
  assert.equal(writerOptions('/private/runtime', { LANGSMITH_API_KEY: 'fixture-key', APEXAI_LANGSMITH_ACTIVE: '1', LANGSMITH_TRACING: 'false' }), undefined);
});

test('redaction covers fleet credential values, nested credential fields and unknown private keys', () => {
  const redact = makeRedactor({ LANGSMITH_API_KEY: 'fixture-langsmith-secret', APEX_LLM_PROXY_KEY: 'fixture-proxy-secret',
    JIRA_TOKEN: 'fixture-jira-secret' });
  const value = redact({ prompt: 'fixture-proxy-secret is not public',
    api_key: 'unknown-secret', nested: { authorization: 'Bearer unknown', token: 'unknown-token' },
    text: 'fixture-langsmith-secret fixture-jira-secret', inputTokens: 123, output_tokens: 45 });
  const serialized = JSON.stringify(value);
  for (const secret of ['fixture-proxy-secret', 'fixture-langsmith-secret', 'fixture-jira-secret', 'unknown-secret', 'unknown-token', 'Bearer unknown']) {
    assert.equal(serialized.includes(secret), false);
  }
  assert.equal(value.inputTokens, 123);
  assert.equal(value.output_tokens, 45);
});

test('content size and depth are bounded before private capture', () => {
  const redact = makeRedactor({});
  const value = redact({ text: 'x'.repeat(200_000), items: Array.from({ length: 3000 }, (_, i) => i) });
  assert.ok(value.text.endsWith('[truncated]'));
  assert.ok(value.text.length < 132_000);
  assert.equal(value.items.length, 2049);
});

test('private state rejects symlinks and permissive files/directories without changing permissions', () => {
  const root = mkdtempSync(join(tmpdir(), 'grok-privacy-test-'));
  try {
    assert.equal(privateDirectory(root), root);
    const file = join(root, 'state.json');
    writeFileSync(file, '{"safe":true}', { mode: 0o600 });
    assert.deepEqual(readPrivateJson(file), { safe: true });
    const link = join(root, 'state-link.json');
    symlinkSync(file, link);
    assert.throws(() => readPrivateJson(link), /unsafe-state/);
    chmodSync(file, 0o644);
    assert.throws(() => readPrivateJson(file), /unsafe-state/);
    const directory = join(root, 'public');
    mkdirSync(directory, { mode: 0o755 });
    assert.throws(() => privateDirectory(directory), /non-private-directory/);
    symlinkSync(root, join(root, 'directory-link'));
    assert.throws(() => privateDirectory(join(root, 'directory-link')), /unsafe-directory/);
  } finally { rmSync(root, { recursive: true, force: true }); }
});

test('transcripts must belong to the owning session beneath the configured Grok home', () => {
  const root = mkdtempSync(join(tmpdir(), 'grok-transcript-path-test-'));
  try {
    const home = join(root, 'home');
    const directory = join(home, 'sessions', 'encoded-cwd', 'session-1');
    mkdirSync(directory, { recursive: true, mode: 0o700 });
    const path = join(directory, 'updates.jsonl');
    writeFileSync(path, '', { mode: 0o600 });
    assert.equal(transcriptPath(path, 'session-1', home), path);
    assert.equal(transcriptPath(path, 'session-2', home), undefined);
    assert.equal(transcriptPath(join(root, 'credential.json'), 'session-1', home), undefined);
    assert.equal(transcriptPath(path, 'session-1', join(root, 'other-home')), undefined);
  } finally { rmSync(root, { recursive: true, force: true }); }
});

test('worker logging rejects public files and links without changing their permissions', () => {
  const root = mkdtempSync(join(tmpdir(), 'grok-worker-log-test-'));
  try {
    const path = join(root, 'worker.log');
    ensurePrivateWorkerLog(root);
    assert.equal(statSync(path).mode & 0o777, 0o600);
    chmodSync(path, 0o644);
    assert.throws(() => ensurePrivateWorkerLog(root), /unsafe-worker-log/);
    assert.equal(statSync(path).mode & 0o777, 0o644);
    unlinkSync(path);
    const target = join(root, 'other.log');
    writeFileSync(target, 'fixture', { mode: 0o600 });
    symlinkSync(target, path);
    assert.throws(() => ensurePrivateWorkerLog(root));
    unlinkSync(path);
    linkSync(target, path);
    assert.throws(() => ensurePrivateWorkerLog(root), /unsafe-worker-log/);
  } finally { rmSync(root, { recursive: true, force: true }); }
});

test('production fetch guard permits only private API requests and disables redirects', async () => {
  const original = globalThis.fetch;
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    return new Response('{}', { status: 200 });
  }) as typeof fetch;
  try {
    installPrivateFetchGuard();
    await fetch(API_URL + '/runs/batch', { method: 'POST', headers: { 'x-api-key': 'fixture-key' } });
    assert.equal(requests.length, 1);
    assert.equal(requests[0]!.init!.redirect, 'error');
    const headers = new Headers(requests[0]!.init!.headers);
    assert.equal(headers.get('x-api-key'), 'fixture-key');
    assert.equal(headers.get('Langsmith-Agent-Id'), 'apexai');
    assert.equal(headers.get('Langsmith-Agent-Environment'), 'scs');
    await assert.rejects(fetch('https://api.smith.langchain.com/runs/batch'), /destination-not-allowed/);
    await assert.rejects(fetch('https://langsmith.ai.eng.redacted.invalid.com/other/runs'), /destination-not-allowed/);
    await assert.rejects(fetch('https://someone@langsmith.ai.eng.redacted.invalid.com/api/v1/runs'), /destination-not-allowed/);
    assert.equal(requests.length, 1);
  } finally { globalThis.fetch = original; }
});
