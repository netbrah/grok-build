import { join } from 'node:path';
import { openPluginSession } from '../vendor/plugins-base/src/plugin/session.js';
import { launchDetachedWorker } from '../vendor/plugins-base/src/plugin/worker-launch.js';
import { resolveUploadDestinationFingerprint } from '../vendor/plugins-base/src/tracing/upload/identity.js';
import { GrokAdapter, normalizeHook, VERSION } from './adapter.js';
import { API_URL, PROJECT, MAX_PAYLOAD_BYTES, installPrivateFetchGuard, makeRedactor, privateDirectory, writerOptions, ensurePrivateWorkerLog } from './security.js';
import { atomicJson, hash } from './state.js';
import { reconstructTurn } from './transcript.js';
import { durableCaptureSession } from './session.js';
import { prunePrivateArtifacts } from './cleanup.js';

process.umask(0o077);
console.log = console.info = console.warn = console.error = () => {};

async function stdinJson(): Promise<unknown> {
  let size = 0;
  const chunks: Buffer[] = [];
  for await (const chunk of process.stdin) {
    const buffer = Buffer.from(chunk);
    size += buffer.length;
    if (size > MAX_PAYLOAD_BYTES) throw new Error('input-too-large');
    chunks.push(buffer);
  }
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

async function main(): Promise<void> {
  const [mode, requestedSession] = process.argv.slice(2);
  if (mode === '--version') {
    process.stdout.write(`apexai-langsmith-grok ${VERSION}\n`);
    return;
  }
  if (mode === '--self-test') {
    const root = privateDirectory(process.env.APEXAI_LANGSMITH_ROOT!);
    atomicJson(join(root, 'self-test.json'), { integration: 'grok', version: VERSION });
    process.stdout.write(JSON.stringify({ integration: 'grok', version: VERSION, endpoint: API_URL, project: PROJECT, standalone: Boolean((globalThis as Record<string, unknown>).Bun) }) + '\n');
    return;
  }
  const configuredRoot = process.env.APEXAI_LANGSMITH_ROOT;
  if (!configuredRoot || !writerOptions(configuredRoot)) return;
  const runtime = privateDirectory(configuredRoot);
  ensurePrivateWorkerLog(runtime);
  const initialWriter = writerOptions(runtime)!;
  const fingerprint = resolveUploadDestinationFingerprint(initialWriter);
  const storageRoot = privateDirectory(join(runtime, 'data', hash(fingerprint)));
  const writer = writerOptions(storageRoot)!;
  const redact = makeRedactor();
  if (mode === '--launch-recovery') {
    await launchDetachedWorker(['--recover'], { storageRoot: runtime });
    return;
  }
  const payload = mode === '--worker' || mode === '--recover' ? undefined : normalizeHook(await stdinJson(), redact);
  const sessionId = payload?.session_id ?? (mode === '--recover' ? `recovery-${process.getuid?.()}` : requestedSession);
  if (!sessionId || !/^[A-Za-z0-9_.:-]{1,200}$/.test(sessionId)) return;
  installPrivateFetchGuard();
  const plugin = openPluginSession({
    storageRoot, integration: 'grok', sessionId, writer,
    currentWriter: () => writerOptions(storageRoot),
    scheduleWake: id => launchDetachedWorker(['--worker', id], { storageRoot: runtime }),
    reconstruct: job => reconstructTurn(storageRoot, job, redact, 3000), startupWaitMs: 100,
  });
  if (mode === '--recover') {
    const deadline = setTimeout(() => process.exit(0), 30_000);
    deadline.unref();
    await prunePrivateArtifacts(runtime);
    await prunePrivateArtifacts(storageRoot);
    await plugin.session.recoverSessions({ optionsForSession: plugin.callbacks,
      minimumForeignAgeMs: 30_000, excludeCurrentSession: true });
    return;
  }
  if (mode === '--worker') {
    const deadline = setTimeout(() => process.exit(0), 90_000);
    deadline.unref();
    const result = await plugin.session.drain();
    privateDirectory(join(runtime, 'status'));
    atomicJson(join(runtime, 'status', hash(sessionId) + '.json'), {
      session_id: sessionId, version: VERSION, last_worker_result: result, updated: new Date().toISOString(),
    });
    return;
  }
  if (payload) await new GrokAdapter(storageRoot, durableCaptureSession(plugin), redact).handle(payload);
}

try { await main(); }
catch {
  const mode = process.argv[2];
  if (mode === '--self-test' || mode === '--version') {
    process.stderr.write('LangSmith hook runtime verification failed\n');
    process.exitCode = 1;
  } else {
    // Telemetry errors never block hooks or expose captured content.
    try {
      const root = privateDirectory(process.env.APEXAI_LANGSMITH_ROOT!);
      atomicJson(join(root, 'last-error.json'), {
        phase: mode === '--worker' ? 'worker' : 'capture', error: 'telemetry-operation-failed',
        updated: new Date().toISOString(), version: VERSION,
      });
    } catch {}
    process.exitCode = 0;
  }
}
